//! Logging in: email/password (+ authenticator 2FA) and QR code via Discord's remote-auth gateway.

use crate::discord::{Ev, is_timeout, s, set_read_timeout};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use eframe::egui::Context;
use rsa::pkcs8::EncodePublicKey;
use rsa::sha2::{Digest, Sha256};
use rsa::{Generate, PrivateKey};
use serde_json::{Value, json};
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;

const AUTH_API: &str = "https://discord.com/api/v9";
const REMOTE_AUTH: &str = "wss://remote-auth-gateway.discord.gg/?v=2";

fn post(path: &str, body: Value) -> Result<Value, String> {
    ureq::post(format!("{AUTH_API}{path}"))
        .config().http_status_as_error(false).build() // error bodies say what went wrong
        .send_json(body).map_err(|e| e.to_string())?
        .body_mut().read_json().map_err(|e| e.to_string())
}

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
        // Captchas are not solved here on purpose; the QR login avoids them.
        return Ev::Status("Discord wants a captcha for email login, which Dancord can't show. Use the QR code or a token.".into());
    }
    Ev::Status(first_message(&v).unwrap_or_else(|| "Login failed.".into()))
}

fn bg(tx: Sender<Ev>, ctx: Context, f: impl FnOnce() -> Ev + Send + 'static) {
    std::thread::spawn(move || {
        let _ = tx.send(f());
        ctx.request_repaint();
    });
}

pub fn login_email(email: String, password: String, tx: Sender<Ev>, ctx: Context) {
    bg(tx, ctx, move || match post("/auth/login", json!({"login": email, "password": password, "undelete": false})) {
        Ok(v) => outcome(v),
        Err(e) => Ev::Status(format!("Login failed: {e}")),
    });
}

pub fn login_mfa(ticket: String, code: String, tx: Sender<Ev>, ctx: Context) {
    bg(tx, ctx, move || match post("/auth/mfa/totp", json!({"code": code, "ticket": ticket})) {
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
    let key = PrivateKey::generate();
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
                let r = post("/users/@me/remote-auth/login", json!({"ticket": v["ticket"]}))?;
                send(match r.get("encrypted_token") {
                    Some(enc) => Ev::Token(String::from_utf8(decrypt(enc)?)?),
                    None if !r["captcha_key"].is_null() =>
                        Ev::Status("Discord wants a captcha to finish the QR login, which Dancord can't show. Log in with a token instead.".into()),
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

