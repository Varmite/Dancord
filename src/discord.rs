//! Discord gateway (websocket) + REST, all on plain threads. Results go to the UI over an mpsc channel.

use eframe::egui::Context;
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tungstenite::{Message, stream::MaybeTlsStream};

const API: &str = "https://discord.com/api/v10";
const GATEWAY: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
// GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT (user tokens ignore this)
const INTENTS: u64 = 1 | 512 | 4096 | 32768;

pub struct Guild {
    pub id: String,
    pub name: String,
    pub channels: Vec<Channel>,
}

pub struct Channel {
    pub id: String,
    pub name: String,
}

pub struct Msg {
    pub channel_id: String,
    pub author: String,
    pub content: String,
    pub time: String,
    pub attachments: Vec<(String, String)>, // (filename, url)
}

pub enum Ev {
    Ready { me: String, guilds: Vec<Guild> },
    Guild(Guild),
    Message(Msg),
    History(String, Vec<Msg>),
    Status(String),
    AuthFailed,
    Token(String),              // a login method produced a token
    Mfa(String),                // email login needs a 2FA code; holds the ticket
    Qr(usize, Vec<bool>),       // QR code to show: width, dark modules
    QrUser(String),             // QR scanned, waiting for confirmation on the phone
}

pub type Ws = tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>;

/// Short read timeout so one thread can both read and heartbeat.
pub fn set_read_timeout(ws: &mut Ws) -> std::io::Result<()> {
    let t = Some(Duration::from_secs(1));
    match ws.get_mut() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(t),
        MaybeTlsStream::Rustls(s) => s.sock.set_read_timeout(t),
        _ => Ok(()),
    }
}

pub fn is_timeout(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut))
}

pub fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn user_name(u: &Value) -> String {
    u["global_name"].as_str().or(u["username"].as_str()).unwrap_or("?").to_owned()
}

fn parse_msg(v: &Value) -> Msg {
    let time = chrono::DateTime::parse_from_rfc3339(v["timestamp"].as_str().unwrap_or_default())
        .map(|t| t.with_timezone(&chrono::Local).format("%b %d %H:%M").to_string())
        .unwrap_or_default();
    let attachments = v["attachments"].as_array().into_iter().flatten()
        .map(|a| (s(&a["filename"]), s(&a["url"])))
        .collect();
    Msg { channel_id: s(&v["channel_id"]), author: user_name(&v["author"]), content: s(&v["content"]), time, attachments }
}

fn parse_guild(v: &Value) -> Option<Guild> {
    let name = v["name"].as_str().or(v["properties"]["name"].as_str())?; // unavailable guilds have no name
    let mut chans: Vec<&Value> = v["channels"].as_array().into_iter().flatten()
        .filter(|c| matches!(c["type"].as_u64(), Some(0 | 5))) // text + announcement
        .collect();
    // shortcut: ignores categories and permission overwrites; hidden channels show and 403 on open.
    chans.sort_by_key(|c| c["position"].as_i64());
    let channels = chans.iter().map(|c| Channel { id: s(&c["id"]), name: format!("# {}", s(&c["name"])) }).collect();
    Some(Guild { id: s(&v["id"]), name: name.to_owned(), channels })
}

fn parse_dms(d: &Value) -> Guild {
    let mut dms: Vec<&Value> = d["private_channels"].as_array().into_iter().flatten().collect();
    let last = |c: &Value| c["last_message_id"].as_str().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
    dms.sort_by_key(|c| std::cmp::Reverse(last(c)));
    let channels = dms.iter().map(|c| {
        let mut name = s(&c["name"]);
        if name.is_empty() {
            let users: Vec<String> = c["recipients"].as_array().into_iter().flatten().map(user_name).collect();
            name = if users.is_empty() { "DM".into() } else { users.join(", ") };
        }
        Channel { id: s(&c["id"]), name }
    }).collect();
    Guild { id: "@me".into(), name: "Direct Messages".into(), channels }
}

/// Runs forever on its own thread, reconnecting on errors. Stops only on auth failure.
pub fn run_gateway(token: String, tx: Sender<Ev>, ctx: Context) {
    loop {
        match session(&token, &tx, &ctx) {
            Ok(()) => return,
            Err(e) => { let _ = tx.send(Ev::Status(format!("Disconnected ({e}), reconnecting…"))); ctx.request_repaint(); }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn session(token: &str, tx: &Sender<Ev>, ctx: &Context) -> Result<(), Box<dyn std::error::Error>> {
    let send = |ev| { let _ = tx.send(ev); ctx.request_repaint(); };
    // READY lists every guild and can exceed tungstenite's 16 MiB frame default on big accounts.
    let limits = tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(Some(256 << 20)).max_message_size(Some(256 << 20));
    let (mut ws, _) = tungstenite::client::connect_with_config(GATEWAY, Some(limits), 3)?;
    let hello: Value = serde_json::from_str(ws.read()?.to_text()?)?;
    let interval = Duration::from_millis(hello["d"]["heartbeat_interval"].as_u64().unwrap_or(41_250));
    set_read_timeout(&mut ws)?;
    let identify = json!({"op": 2, "d": {"token": token, "intents": INTENTS,
        "properties": {"os": std::env::consts::OS, "browser": "dancord", "device": "dancord"}}});
    ws.send(Message::text(identify.to_string()))?;
    send(Ev::Status("Connecting…".into()));

    let mut seq = Value::Null;
    let mut next_beat = Instant::now() + interval;
    loop {
        if Instant::now() >= next_beat {
            ws.send(Message::text(json!({"op": 1, "d": seq}).to_string()))?;
            next_beat = Instant::now() + interval;
        }
        let text = match ws.read() {
            Ok(Message::Text(t)) => t,
            Ok(Message::Close(f)) => {
                if f.as_ref().is_some_and(|f| u16::from(f.code) == 4004) {
                    send(Ev::AuthFailed);
                    return Ok(());
                }
                return Err(format!("closed: {f:?}").into());
            }
            Ok(_) => continue,
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(e.into()),
        };
        let v: Value = serde_json::from_str(&text)?;
        if !v["s"].is_null() { seq = v["s"].clone(); }
        match v["op"].as_u64() {
            Some(0) => {
                let d = &v["d"];
                match v["t"].as_str() {
                    Some("READY") => {
                        let mut guilds = vec![parse_dms(d)];
                        guilds.extend(d["guilds"].as_array().into_iter().flatten().filter_map(parse_guild));
                        send(Ev::Ready { me: user_name(&d["user"]), guilds });
                    }
                    Some("GUILD_CREATE") => if let Some(g) = parse_guild(d) { send(Ev::Guild(g)) },
                    Some("MESSAGE_CREATE") => send(Ev::Message(parse_msg(d))),
                    _ => {}
                }
            }
            Some(1) => next_beat = Instant::now(),
            Some(7 | 9) => return Err("server asked to reconnect".into()),
            _ => {}
        }
    }
}

fn get(token: &str, path: &str) -> Result<Value, ureq::Error> {
    ureq::get(format!("{API}{path}")).header("Authorization", token).call()?.body_mut().read_json()
}

pub fn fetch_history(token: String, channel: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let ev = match get(&token, &format!("/channels/{channel}/messages?limit=50")) {
            Ok(v) => Ev::History(channel, v.as_array().into_iter().flatten().rev().map(parse_msg).collect()),
            Err(e) => Ev::Status(format!("Couldn't load messages: {e}")),
        };
        let _ = tx.send(ev);
        ctx.request_repaint();
    });
}

/// The sent message comes back through the gateway as MESSAGE_CREATE, so nothing is added locally.
pub fn send_message(token: String, channel: String, content: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let r = ureq::post(format!("{API}/channels/{channel}/messages"))
            .header("Authorization", &token)
            .send_json(json!({"content": content}));
        if let Err(e) = r {
            let _ = tx.send(Ev::Status(format!("Send failed: {e}")));
            ctx.request_repaint();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_guild_dms_and_msgs() {
        let g = parse_guild(&json!({"id": "1", "name": "G", "channels": [
            {"id": "b", "name": "two", "type": 0, "position": 2},
            {"id": "v", "name": "voice", "type": 2, "position": 0},
            {"id": "a", "name": "one", "type": 5, "position": 1}]})).unwrap();
        assert_eq!(g.channels.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(parse_guild(&json!({"id": "2", "unavailable": true})).is_none());

        let dms = parse_dms(&json!({"private_channels": [
            {"id": "old", "last_message_id": "5", "recipients": [{"username": "x"}]},
            {"id": "new", "last_message_id": "9", "recipients": [{"username": "y", "global_name": "Y"}]}]}));
        assert_eq!((dms.channels[0].id.as_str(), dms.channels[0].name.as_str()), ("new", "Y"));

        let m = parse_msg(&json!({"channel_id": "c", "content": "hi", "author": {"username": "u"},
            "timestamp": "2026-01-01T00:00:00+00:00", "attachments": [{"filename": "f.png", "url": "http://x"}]}));
        assert_eq!((m.author.as_str(), m.content.as_str(), m.attachments.len()), ("u", "hi", 1));
        assert!(!m.time.is_empty());
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// `cargo test -- --ignored gateway_live`: a bad token must end in AuthFailed, not a reconnect loop.
    #[test]
    #[ignore]
    fn gateway_live() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || run_gateway("not-a-token".into(), tx, Context::default()));
        loop {
            match rx.recv_timeout(Duration::from_secs(30)).expect("no answer within 30s") {
                Ev::AuthFailed => break,
                Ev::Status(m) => println!("{m}"),
                _ => {}
            }
        }
    }
}
