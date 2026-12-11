//! Logging in: email/password (+ authenticator 2FA) and QR code via Discord's remote-auth gateway.

use crate::discord::{Ev, is_timeout, s, set_read_timeout};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use eframe::egui::{Context, OpenUrl};
use rsa::pkcs8::EncodePublicKey;
use rsa::sha2::{Digest, Sha256};
use rsa::PrivateKey;
use serde_json::{Value, json};
use std::error::Error;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;

const AUTH_API: &str = "https://discord.com/api/v9";
const REMOTE_AUTH: &str = "wss://remote-auth-gateway.discord.gg/?v=2";

/// POSTs to Discord (as `token`'s account, if not empty); if it asks for a captcha, shows it in the browser and retries
/// once with the answer.
fn post(path: &str, body: Value, token: &str, ctx: &Context) -> Result<Value, String> {
    let call = |headers: &[(&str, String)]| -> Result<Value, String> {
        let mut req = ureq::post(format!("{AUTH_API}{path}"))
            .config().http_status_as_error(false).build(); // error bodies say what went wrong
        for (k, v) in headers.iter().filter(|(_, v)| !v.is_empty()) { req = req.header(*k, v); }
        if !token.is_empty() { req = req.header("Authorization", token); }
        req.send_json(&body).map_err(|e| e.to_string())?.body_mut().read_json().map_err(|e| e.to_string())
    };
    let v = call(&[])?;
    if v["captcha_sitekey"].is_null() { return Ok(v); }
    let key = solve_captcha(&v, ctx).map_err(|e| format!("captcha: {e}"))?;
    call(&[("X-Captcha-Key", key), ("X-Captcha-Rqtoken", s(&v["captcha_rqtoken"])),
           ("X-Captcha-Session-Id", s(&v["captcha_session_id"]))])
}

/// Opens Discord's hCaptcha in the browser on a one-shot local page and waits for the solved token.
fn solve_captcha(v: &Value, ctx: &Context) -> std::io::Result<String> {
    let srv = TcpListener::bind("127.0.0.1:0")?;
    let page = CAPTCHA_PAGE.replace("SITEKEY", &v["captcha_sitekey"].to_string()) // JSON strings are safe JS literals
        .replace("RQDATA", &v["captcha_rqdata"].to_string());
    ctx.open_url(OpenUrl::new_tab(format!("http://{}/", srv.local_addr()?)));
    ctx.request_repaint(); // the URL opens at the end of the next frame
    serve_captcha(srv, &page)
}

// shortcut: blocks the login thread until the captcha is solved (closing the tab hangs it), add a timeout if that bites.
fn serve_captcha(srv: TcpListener, page: &str) -> std::io::Result<String> {
    for conn in srv.incoming() {
        let mut c = conn?;
        let mut buf = [0u8; 8192];
        let n = c.read(&mut buf)?;
        let req = String::from_utf8_lossy(&buf[..n]);
        let path = req.split_whitespace().nth(1).unwrap_or("/");
        let token = path.strip_prefix("/done?t=").map(str::to_owned); // hCaptcha tokens are URL-safe
        let html = if token.is_some() { "Done, you can close this tab and go back to Dancord." } else { page };
        c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len()).as_bytes())?;
        if let Some(t) = token { return Ok(t); }
    }
    unreachable!("incoming() never ends")
}

const CAPTCHA_PAGE: &str = r#"<!DOCTYPE html><html><head><title>Dancord captcha</title></head>
<body style="font-family:sans-serif;display:grid;place-items:center;height:90vh">
<div><p>Discord wants a captcha first.</p><div id="c"></div></div>
<script>
function go() {
  const id = hcaptcha.render("c", {sitekey: SITEKEY, callback: t => location = "/done?t=" + encodeURIComponent(t)});
  if (RQDATA) hcaptcha.setData(id, {rqdata: RQDATA});
}
</script>
<script src="https://js.hcaptcha.com/1/api.js?render=explicit&onload=go" async defer></script>
</body></html>"#;

/// The most specific error message in a Discord error body (nested field errors beat the top-level one).
fn first_message(v: &Value) -> Option<String> {
    match v {
        Value::Object(m) => m.values().find_map(first_message).or_else(|| m.get("message")?.as_str().map(Into::into)),
        Value::Array(a) => a.iter().find_map(first_message),
        _ => None,
    }
}

/// Turns a login response into the next step.
fn outcome(v: Value) -> Ev {
    if let Some(t) = v["token"].as_str() {
        return Ev::Token(t.into());
    }
    if v["mfa"].as_bool() == Some(true) {
        return if v["totp"].as_bool() == Some(true) { Ev::Mfa(s(&v["ticket"])) }
            else { Ev::Status("This account's 2FA isn't an authenticator app. Use the QR code.".into()) };
    }
    if !v["captcha_key"].is_null() {
        // post() already showed the captcha once; asking again means the answer was refused.
        return Ev::Status("Discord didn't accept the captcha. Try again, or log in with a token.".into());
    }
    Ev::Status(first_message(&v).unwrap_or_else(|| "Login failed.".into()))
}

fn bg(tx: Sender<Ev>, ctx: Context, f: impl FnOnce() -> Ev + Send + 'static) {
    std::thread::spawn(move || {
        let _ = tx.send(f());
        ctx.request_repaint();
    });
}

/// Joins the server (or group) an invite leads to: Ev::Joined with its id, or why not. Discord may want a captcha
/// first (shown in the browser, as for logging in).
pub fn join_invite(token: String, code: String, tx: Sender<Ev>, ctx: Context) {
    let c = ctx.clone();
    bg(tx, ctx, move || {
        let got = match post(&format!("/invites/{code}"), json!({}), &token, &c) {
            Ok(v) if v["guild"]["id"].is_string() || v["channel"]["id"].is_string() => Ok(s(&v["guild"]["id"])),
            Ok(v) if !v["captcha_key"].is_null() => Err("Discord didn't accept the captcha. Try again.".into()),
            Ok(v) => Err(first_message(&v).unwrap_or_else(|| "Couldn't join.".into())),
            Err(e) => Err(e),
        };
        Ev::Joined(code, got)
    });
}

pub fn login_email(email: String, password: String, tx: Sender<Ev>, ctx: Context) {
    let c = ctx.clone();
    bg(tx, ctx, move || match post("/auth/login", json!({"login": email, "password": password, "undelete": false}), "", &c) {
        Ok(v) => outcome(v),
        Err(e) => Ev::Status(format!("Login failed: {e}")),
    });
}

pub fn login_mfa(ticket: String, code: String, tx: Sender<Ev>, ctx: Context) {
    let c = ctx.clone();
    bg(tx, ctx, move || match post("/auth/mfa/totp", json!({"code": code, "ticket": ticket}), "", &c) {
        Ok(v) => outcome(v),
        Err(e) => Ev::Status(format!("2FA failed: {e}")),
    });
}

/// Keeps a fresh QR code on screen (they expire after a couple of minutes) until `stop` is set.
pub fn run_qr(stop: Arc<AtomicBool>, tx: Sender<Ev>, ctx: Context) {
    while !stop.load(Ordering::Relaxed) {
        if let Err(e) = qr_session(&stop, &tx, &ctx) {
            let _ = tx.send(Ev::Status(format!("QR login: {e}")));
            ctx.request_repaint();
            std::thread::sleep(Duration::from_secs(5));
        }
    }
}

fn qr_session(stop: &AtomicBool, tx: &Sender<Ev>, ctx: &Context) -> Result<(), Box<dyn Error>> {
    let send = |ev| { let _ = tx.send(ev); ctx.request_repaint(); };
    let key = PrivateKey::new(&mut rand::rng(), 2048)?; // Discord rejects anything but 2048-bit (rsa 0.10 defaults to 3072)
    let decrypt = |b64: &Value| -> Result<Vec<u8>, Box<dyn Error>> {
        Ok(key.oaep_decrypt::<Sha256>(&STANDARD.decode(b64.as_str().unwrap_or_default())?)?)
    };

    let mut req = REMOTE_AUTH.into_client_request()?;
    req.headers_mut().insert("Origin", HeaderValue::from_static("https://discord.com")); // required by the server
    let (mut ws, _) = tungstenite::connect(req)?;
    let hello: Value = serde_json::from_str(ws.read()?.to_text()?)?;
    let interval = Duration::from_millis(hello["heartbeat_interval"].as_u64().unwrap_or(41_250));
    set_read_timeout(&mut ws)?;
    let spki = key.to_public_key().to_public_key_der()?;
    ws.send(Message::text(json!({"op": "init", "encoded_public_key": STANDARD.encode(spki.as_bytes())}).to_string()))?;

    let mut next_beat = Instant::now() + interval;
    while !stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_beat {
            ws.send(Message::text(r#"{"op":"heartbeat"}"#))?;
            next_beat = Instant::now() + interval;
        }
        let text = match ws.read() {
            Ok(Message::Text(t)) => t,
            Ok(Message::Close(_)) => return Ok(()), // QR expired: caller starts a new one
            Ok(_) => continue,
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(e.into()),
        };
        let v: Value = serde_json::from_str(&text)?;
        match v["op"].as_str() {
            Some("nonce_proof") => {
                let proof = URL_SAFE_NO_PAD.encode(Sha256::digest(decrypt(&v["encrypted_nonce"])?));
                ws.send(Message::text(json!({"op": "nonce_proof", "proof": proof}).to_string()))?;
            }
            Some("pending_remote_init") => {
                let qr = qrcode::QrCode::new(format!("https://discord.com/ra/{}", s(&v["fingerprint"]))).map_err(|e| e.to_string())?;
                let dark = qr.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect();
                send(Ev::Qr(qr.width(), dark));
            }
            Some("pending_ticket") => {
                // payload is "id:discriminator:avatar:username"
                let payload = String::from_utf8(decrypt(&v["encrypted_user_payload"])?)?;
                send(Ev::QrUser(payload.split(':').nth(3).unwrap_or("you").to_owned()));
            }
            Some("pending_login") => {
                let r = post("/users/@me/remote-auth/login", json!({"ticket": v["ticket"]}), "", ctx)?;
                send(match r.get("encrypted_token") {
                    Some(enc) => Ev::Token(String::from_utf8(decrypt(enc)?)?),
                    None => outcome(r),
                });
                return Ok(());
            }
            Some("cancel") => { send(Ev::Status("Login cancelled on phone.".into())); return Ok(()); }
            _ => {}
        }
    }
    let _ = ws.close(None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_outcomes() {
        assert!(matches!(outcome(json!({"token": "t"})), Ev::Token(t) if t == "t"));
        assert!(matches!(outcome(json!({"mfa": true, "totp": true, "ticket": "k"})), Ev::Mfa(t) if t == "k"));
        assert!(matches!(outcome(json!({"captcha_key": ["captcha-required"]})), Ev::Status(m) if m.contains("captcha")));
        let bad = json!({"message": "Invalid Form Body", "errors": {"login": {"_errors": [{"message": "Login or password is invalid."}]}}});
        assert!(matches!(outcome(bad), Ev::Status(m) if m == "Login or password is invalid."));
    }

    #[test]
    fn captcha_page_returns_token() {
        let srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", srv.local_addr().unwrap());
        let t = std::thread::spawn(move || serve_captcha(srv, "PAGE"));
        let agent = ureq::Agent::config_builder().proxy(None).build().new_agent();
        assert_eq!(agent.get(&url).call().unwrap().body_mut().read_to_string().unwrap(), "PAGE");
        agent.get(format!("{url}/done?t=P1_abc.def-g")).call().unwrap();
        assert_eq!(t.join().unwrap().unwrap(), "P1_abc.def-g");
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Hits Discord's real remote-auth server: `cargo test -- --ignored qr_live`
    #[test]
    #[ignore]
    fn qr_live() {
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        std::thread::spawn(move || run_qr(s2, tx, Context::default()));
        loop {
            match rx.recv_timeout(Duration::from_secs(30)).expect("no QR within 30s") {
                Ev::Qr(w, dark) => { assert_eq!(dark.len(), w * w); break; }
                Ev::Status(m) => panic!("{m}"),
                _ => {}
            }
        }
        stop.store(true, Ordering::Relaxed);
    }
}

