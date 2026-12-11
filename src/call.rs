//! Voice calls: the voice gateway (v8), RTP over UDP with transport encryption, DAVE end-to-end
//! encryption on top, Opus from the default microphone and to the default speakers.
//! Docs: docs.discord.com/developers/topics/voice-connections.

use crate::dave::{Dave, Out};
use crate::discord::{Ev, is_timeout, set_read_timeout};
use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::XChaCha20Poly1305;
use eframe::egui::Context;
use opus_pure::{Application, MAX_PACKET_BYTES, MAX_PACKET_SAMPLES, OpusDecoder, OpusEncoder};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::net::UdpSocket;
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::Message;

const RATE: u32 = 48_000;
const FRAME: usize = 960; // 20 ms
const TEN_MS: usize = 480; // the echo canceller's frame
const SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

/// Where to connect, from the main gateway's VOICE_STATE_UPDATE + VOICE_SERVER_UPDATE.
pub struct Target {
    pub endpoint: String,
    pub token: String,
    pub session_id: String,
    pub server_id: String, // guild id, or the channel id for DM calls
    pub user_id: String,
    pub channel_id: String,
    pub mic: String,      // device names from Settings; empty: system default
    pub speakers: String,
    pub video: Option<Video>, // a Go Live connection instead of a voice one
    pub volumes: HashMap<u64, f32>, // user id -> playback gain; missing: 1.0
    pub gains: (f32, f32), // (input, output) volume: 1.0 is as-is
    pub echo: bool, // echo cancellation
}

/// Screen sharing: send our screen, or watch someone's (the latest decoded frame lands in the slot).
pub enum Video {
    Send(Share),
    Watch(Arc<Mutex<Option<eframe::egui::ColorImage>>>),
}

const H264: u8 = 101; // RTP payload types Discord uses (101 H.264, 102 its retransmissions, 120 Opus)
const VIDEO_W: usize = 1280;
const VIDEO_H: usize = 720;
const FPS: u64 = 30; // cameras
const SCREEN: (usize, usize) = (1920, 1080); // screen sharing: up to 1080p…
const SCREEN_FPS: u64 = 60;                  // …at 60 frames a second

/// user id -> (a new camera picture not yet shown, when the last one came): pictures stop coming when a camera goes off.
pub type Tiles = Arc<Mutex<HashMap<u64, (Option<eframe::egui::ColorImage>, Instant)>>>;

/// A running call; the UI flips the flags, the threads read them.
pub struct Call {
    pub stop: Arc<AtomicBool>,
    pub muted: Arc<AtomicBool>,
    pub deafened: Arc<AtomicBool>,
    pub speaking: Arc<Mutex<HashMap<String, Instant>>>, // user id -> last time we heard them (us too)
    pub connected: Arc<AtomicBool>,
    pub gate: Arc<AtomicU32>, // mic sensitivity (f32 bits), changeable mid-call
    pub volumes: Arc<Mutex<HashMap<u64, f32>>>, // per-person playback gain, changeable mid-call
    pub input_gain: Arc<AtomicU32>,  // mic volume (f32 bits), changeable mid-call
    pub output_gain: Arc<AtomicU32>, // everyone's volume (f32 bits), on top of their own
    pub echo: Arc<AtomicBool>, // echo cancellation on, changeable mid-call
    pub camera: Arc<AtomicBool>, // our camera on (the call turns it back off if it can't open one)
    pub tiles: Tiles,            // everyone's latest camera picture, ours too
}

#[derive(Clone)]
struct Shared {
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    deafened: Arc<AtomicBool>,
    speaking: Arc<Mutex<HashMap<String, Instant>>>,
    dave: Arc<Mutex<Dave>>,
    users: Arc<Mutex<HashMap<u32, u64>>>, // ssrc -> user id, from Speaking / op 12 / DAVE
    rtx: Arc<Mutex<HashMap<u32, u32>>>,   // rtx_ssrc -> video_ssrc, from op 12
    gate: Arc<AtomicU32>,
    volumes: Arc<Mutex<HashMap<u64, f32>>>,
    gains: (Arc<AtomicU32>, Arc<AtomicU32>), // (input, output)
    echo: Arc<AtomicBool>,
    reference: Arc<Mutex<VecDeque<f32>>>, // what the speakers play, mono 48 kHz, for the echo canceller
    camera: Arc<AtomicBool>,
    camera_key: Arc<AtomicBool>, // someone watching our camera asked for a keyframe
    tiles: Tiles,
    devices: (String, String), // (mic, speakers)
    stats: Arc<Stats>,
    tx: Sender<Ev>,
}

/// Packet counters for the call log: where incoming audio gets lost, if it does.
#[derive(Default)]
struct Stats {
    rx: AtomicU64,           // RTP media packets received
    rx_transport: AtomicU64, // failed transport decryption
    rx_unknown: AtomicU64,   // from an ssrc we can't map to a user (DAVE needs the user)
    rx_dave: AtomicU64,      // failed DAVE decryption
    rx_decode: AtomicU64,    // failed Opus/H.264 decoding
    played: AtomicU64,       // decoded and queued for the speakers / screen
    tx: AtomicU64,           // packets we sent
}

impl Stats {
    fn line(&self) -> String {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!("rx={} bad_transport={} unknown_ssrc={} bad_dave={} bad_decode={} played={} tx={}",
            g(&self.rx), g(&self.rx_transport), g(&self.rx_unknown), g(&self.rx_dave), g(&self.rx_decode), g(&self.played), g(&self.tx))
    }
}

fn bump(a: &AtomicU64) { a.fetch_add(1, Ordering::Relaxed); }

/// `user` is talking. The window is redrawn only when they start (their ring lights up), not for every 20 ms of
/// audio: the call panel keeps itself fresh while a ring is lit, and each redraw lays out the whole window.
fn lit(sh: &Shared, user: &str, ctx: &Context) {
    let before = sh.speaking.lock().unwrap().insert(user.to_owned(), Instant::now());
    if before.is_none_or(|t| t.elapsed() > Duration::from_millis(250)) { ctx.request_repaint(); }
}

/// A line in dancord.log, for diagnosing calls after the fact.
fn diag(sh: &Shared, what: &str) {
    let _ = sh.tx.send(Ev::Log(format!("call: {what}")));
}

pub fn start(t: Target, gate: f32, tx: Sender<Ev>, ctx: Context) -> Call {
    let call = Call { stop: Arc::default(), muted: Arc::default(), deafened: Arc::default(),
        speaking: Arc::default(), connected: Arc::default(), gate: Arc::new(AtomicU32::new(gate.to_bits())),
        volumes: Arc::new(Mutex::new(t.volumes.clone())), input_gain: Arc::new(AtomicU32::new(t.gains.0.to_bits())),
        output_gain: Arc::new(AtomicU32::new(t.gains.1.to_bits())), echo: Arc::new(AtomicBool::new(t.echo)),
        camera: Arc::default(), tiles: Arc::default() };
    let (stop, muted, deafened, speaking, connected) =
        (call.stop.clone(), call.muted.clone(), call.deafened.clone(), call.speaking.clone(), call.connected.clone());
    let (gate, volumes, gains) = (call.gate.clone(), call.volumes.clone(), (call.input_gain.clone(), call.output_gain.clone()));
    let (echo, camera, tiles) = (call.echo.clone(), call.camera.clone(), call.tiles.clone());
    std::thread::spawn(move || {
        let r = (|| -> Result<(), Box<dyn Error>> {
            let dave = Dave::new(t.user_id.parse()?, t.channel_id.parse()?).map_err(|e| e.to_string())?;
            let sh = Shared { stop: stop.clone(), muted, deafened, speaking, dave: Arc::new(Mutex::new(dave)), users: Arc::default(), rtx: Arc::default(),
                gate, volumes, gains, echo, reference: Arc::default(), camera, camera_key: Arc::default(), tiles, devices: (t.mic.clone(), t.speakers.clone()), tx: tx.clone(), stats: Arc::default() };
            run(&t, sh, &connected, &ctx)
        })();
        stop.store(true, Ordering::Relaxed); // also ends the audio threads
        connected.store(false, Ordering::Relaxed);
        if let Err(e) = r { let _ = tx.send(Ev::Status(format!("Call ended: {e}"))); }
        ctx.request_repaint();
    });
    call
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Opens the voice connection again and resumes the session on it (op 7, with the last sequence number we got), as
/// Discord's client does when the voice server restarts or the line drops: the media (UDP), keys and end-to-end
/// encryption carry on as they were. A few tries, a second apart. The new connection and its heartbeat interval.
fn resume_voice(host: &str, t: &Target, seq_ack: i64) -> Result<(crate::discord::Ws, Duration), Box<dyn Error>> {
    let mut last = None;
    for attempt in 0..3 {
        if attempt > 0 { std::thread::sleep(Duration::from_secs(1)); }
        let tried = (|| -> Result<(crate::discord::Ws, Duration), Box<dyn Error>> {
            let (mut ws, _) = tungstenite::connect(format!("wss://{host}/?v=8"))?;
            let hello: Value = serde_json::from_str(ws.read()?.to_text()?)?;
            let interval = Duration::from_millis(hello["d"]["heartbeat_interval"].as_f64().unwrap_or(13_750.0) as u64);
            set_read_timeout(&mut ws)?;
            let resume = json!({"op": 7, "d": {"server_id": t.server_id, "session_id": t.session_id, "token": t.token, "seq_ack": seq_ack}});
            ws.send(Message::text(resume.to_string()))?;
            Ok((ws, interval))
        })();
        match tried { Ok(done) => return Ok(done), Err(e) => last = Some(e) }
    }
    Err(last.unwrap_or_else(|| "couldn't reconnect".into()))
}

fn run(t: &Target, sh: Shared, connected: &AtomicBool, ctx: &Context) -> Result<(), Box<dyn Error>> {
    let host = t.endpoint.trim_start_matches("wss://").trim_end_matches('/');
    let (mut ws, _) = tungstenite::connect(format!("wss://{host}/?v=8"))?;
    let hello: Value = serde_json::from_str(ws.read()?.to_text()?)?;
    let mut interval = Duration::from_millis(hello["d"]["heartbeat_interval"].as_f64().unwrap_or(13_750.0) as u64);
    let mut resumes = 0; // in a row without the server saying it worked (op 9): give up after a few
    set_read_timeout(&mut ws)?;
    let mut identify = json!({"server_id": t.server_id, "user_id": t.user_id, "session_id": t.session_id,
        "token": t.token, "max_dave_protocol_version": 1});
    // video either way: a Go Live connection's screen, or a call's cameras (ours, and seeing everyone else's)
    identify["video"] = json!(true);
    identify["streams"] = json!([{"type": if t.video.is_some() { "screen" } else { "video" }, "rid": "100", "quality": 100}]);
    ws.send(Message::text(json!({"op": 0, "d": identify}).to_string()))?;

    let (mut seq_ack, mut next_beat) = (-1i64, Instant::now() + interval);
    let mut udp: Option<(UdpSocket, u32)> = None;
    let mut video_ssrc = (0u32, 0u32); // (video, rtx), ours, from READY
    let mut media: Option<(UdpSocket, Arc<Transport>)> = None; // a call's socket and key, once media flows: for the camera
    let mut camera: Option<Arc<AtomicBool>> = None; // our camera sender's stop switch while it runs
    let me: u64 = t.user_id.parse().unwrap_or(0);
    let (mut viewers, connected_at) = (std::collections::HashSet::<u64>::new(), Instant::now()); // who watches our stream
    let mut next_stats = Instant::now() + Duration::from_secs(10);
    diag(&sh, &format!("connecting to {host} (video: {})", t.video.is_some()));
    while !sh.stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_beat {
            // a failed send means a dropped line: the read below notices too, and resumes
            let _ = ws.send(Message::text(json!({"op": 3, "d": {"t": now_ms(), "seq_ack": seq_ack}}).to_string()));
            next_beat = Instant::now() + interval;
        }
        // our camera turned on or off: tell the voice server about the video stream, and start or stop sending it
        if let (Some((sock, tr)), Some((_, audio))) = (&media, &udp) && sh.camera.load(Ordering::Relaxed) != camera.is_some() {
            let (v, rtx) = video_ssrc;
            if sh.camera.load(Ordering::Relaxed) {
                ws.send(Message::text(json!({"op": 12, "d": {"audio_ssrc": audio, "video_ssrc": v, "rtx_ssrc": rtx,
                    "streams": [{"type": "video", "rid": "100", "ssrc": v, "active": true, "quality": 100, "rtx_ssrc": rtx,
                        "max_bitrate": 1_500_000, "max_framerate": FPS, "max_resolution": {"type": "fixed", "width": VIDEO_W, "height": VIDEO_H}}]}}).to_string()))?;
                let stop = Arc::new(AtomicBool::new(false));
                let (u, tr, s, c, st) = (sock.try_clone()?, tr.clone(), sh.clone(), ctx.clone(), stop.clone());
                std::thread::spawn(move || {
                    if let Err(e) = video_send_loop(u, &tr, v, &s, &c, &s.camera_key, Picture::Camera, &st, me, None) {
                        s.camera.store(false, Ordering::Relaxed); // no camera after all: the button goes back off
                        problem(&s, &c, "Camera", &*e);
                    }
                });
                camera = Some(stop);
            } else {
                if let Some(stop) = camera.take() { stop.store(true, Ordering::Relaxed); }
                ws.send(Message::text(json!({"op": 12, "d": {"audio_ssrc": audio, "video_ssrc": 0, "rtx_ssrc": 0, "streams": []}}).to_string()))?;
                sh.tiles.lock().unwrap().remove(&me);
            }
        }
        let mut out = Vec::new();
        match ws.read() {
            Ok(Message::Text(text)) => {
                let v: Value = serde_json::from_str(&text)?;
                if let Some(s) = v["seq"].as_i64() { seq_ack = s; }
                let d = &v["d"];
                if !matches!(v["op"].as_u64(), Some(4 | 6)) { // 4 carries the transport key: never log it
                    diag(&sh, &format!("voice op {} {}", v["op"], d.to_string().chars().take(200).collect::<String>()));
                }
                match v["op"].as_u64() {
                    Some(2) => { // ready: our ssrc and the media server
                        let ssrc = d["ssrc"].as_u64().unwrap_or(0) as u32;
                        let sock = UdpSocket::bind("0.0.0.0:0")?;
                        // room for a 1440p keyframe's burst while a frame decodes (Windows gives 64 KB: a few dozen packets)
                        let _ = socket2::SockRef::from(&sock).set_recv_buffer_size(8 << 20);
                        let _ = socket2::SockRef::from(&sock).set_send_buffer_size(2 << 20);
                        sock.connect((d["ip"].as_str().unwrap_or_default(), d["port"].as_u64().unwrap_or(0) as u16))?;
                        let (ip, port) = discover(&sock, ssrc)?;
                        let modes: Vec<&str> = d["modes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                        let mode = if modes.contains(&"aead_aes256_gcm_rtpsize") { "aead_aes256_gcm_rtpsize" } else { "aead_xchacha20_poly1305_rtpsize" };
                        let codecs = json!([{"name": "opus", "type": "audio", "priority": 1000, "payload_type": 120},
                            {"name": "H264", "type": "video", "priority": 1000, "payload_type": H264, "rtx_payload_type": 102, "encode": true, "decode": true}]);
                        ws.send(Message::text(json!({"op": 1, "d": {"protocol": "udp", "codecs": codecs,
                            "data": {"address": ip, "port": port, "mode": mode}}}).to_string()))?;
                        video_ssrc = (d["streams"][0]["ssrc"].as_u64().unwrap_or(0) as u32, d["streams"][0]["rtx_ssrc"].as_u64().unwrap_or(0) as u32);
                        diag(&sh, &format!("voice ready: ssrc {ssrc}, modes {modes:?}, using {mode}, streams {}", d["streams"]));
                        udp = Some((sock, ssrc));
                    }
                    Some(4) => { // session description: the transport key; media can flow
                        let key: Vec<u8> = d["secret_key"].as_array().into_iter().flatten().filter_map(|b| b.as_u64().map(|b| b as u8)).collect();
                        let transport = Arc::new(Transport::new(d["mode"].as_str().unwrap_or_default(), &key)?);
                        sh.dave.lock().unwrap().version = d["dave_protocol_version"].as_u64().unwrap_or(0) as u8;
                        diag(&sh, &format!("session ready: mode {} dave v{} audio {} video {}", d["mode"], d["dave_protocol_version"], d["audio_codec"], d["video_codec"]));
                        let (sock, ssrc) = udp.as_ref().ok_or("session before ready")?;
                        let (s1, s2, t1, t2, ssrc, me) = (sh.clone(), sh.clone(), transport.clone(), transport, *ssrc, t.user_id.clone());
                        let (u1, u2) = (sock.try_clone()?, sock.try_clone()?);
                        let (c1, c2) = (ctx.clone(), ctx.clone());
                        match &t.video {
                            None => {
                                ws.send(Message::text(json!({"op": 5, "d": {"speaking": 1, "delay": 0, "ssrc": ssrc}}).to_string()))?;
                                ws.send(Message::text(json!({"op": 15, "d": {"any": 100}}).to_string()))?; // "send me everyone's camera"
                                media = Some((sock.try_clone()?, t1.clone()));
                                let (pkts, cam_rx) = std::sync::mpsc::channel(); // camera packets: recv_loop -> camera_recv_loop
                                let (u3, t3, s3, c3) = (sock.try_clone()?, t1.clone(), sh.clone(), ctx.clone());
                                std::thread::spawn(move || camera_recv_loop(cam_rx, u3, &t3, ssrc, &s3, &c3));
                                std::thread::spawn(move || { if let Err(e) = send_loop(u1, &t1, ssrc, &s1, &me, &c1) { problem(&s1, &c1, "Microphone", &*e) } });
                                std::thread::spawn(move || { if let Err(e) = recv_loop(u2, &t2, &s2, &c2, &pkts) { problem(&s2, &c2, "Speakers", &*e) } });
                            }
                            Some(Video::Send(share)) => {
                                ws.send(Message::text(json!({"op": 5, "d": {"speaking": 2, "delay": 0, "ssrc": ssrc}}).to_string()))?; // 2: soundshare, as Go Live uses
                                let (v, rtx) = video_ssrc;
                                let ((w, h), fps, bitrate) = share.quality();
                                ws.send(Message::text(json!({"op": 12, "d": {"audio_ssrc": ssrc, "video_ssrc": v, "rtx_ssrc": rtx,
                                    "streams": [{"type": "video", "rid": "100", "ssrc": v, "active": true, "quality": 100, "rtx_ssrc": rtx,
                                        "max_bitrate": bitrate, "max_framerate": fps, "max_resolution": {"type": "fixed", "width": w, "height": h}}]}}).to_string()))?;
                                let wants_key = Arc::new(AtomicBool::new(false)); // a viewer asked for a keyframe
                                let remb = Arc::new(AtomicU64::new(0)); // the viewers' bandwidth, as the server estimates it
                                let (w1, s2, r1) = (wants_key.clone(), s1.clone(), remb.clone());
                                std::thread::spawn(move || keyframe_requests(u2, &t2, &s2, &w1, &r1));
                                #[cfg(windows)]
                                if share.audio {
                                    let (u3, t3, s3, c3, sh3) = (sock.try_clone()?, t1.clone(), s1.clone(), ctx.clone(), share.clone());
                                    std::thread::spawn(move || { if let Err(e) = stream_audio_loop(u3, &t3, ssrc, &s3, &sh3) { problem(&s3, &c3, "Stream audio", &*e) } });
                                }
                                let share = share.clone();
                                std::thread::spawn(move || {
                                    if let Err(e) = video_send_loop(u1, &t1, v, &s1, &c1, &wants_key, Picture::Screen(share), &s1.stop, 0, Some(&remb)) {
                                        problem(&s1, &c1, "Screen share", &*e);
                                        s1.stop.store(true, Ordering::Relaxed);
                                    }
                                });
                            }
                            Some(Video::Watch(slot)) => {
                                ws.send(Message::text(json!({"op": 15, "d": {"any": 100}}).to_string()))?; // "send me video"
                                let (slot, mine) = (slot.clone(), video_ssrc.0.max(ssrc));
                                std::thread::spawn(move || { if let Err(e) = video_recv_loop(u2, &t2, mine, &s2, &slot, &c2) { problem(&s2, &c2, "Stream", &*e) } });
                            }
                        }
                        connected.store(true, Ordering::Relaxed);
                        ctx.request_repaint();
                    }
                    // our stream: someone started (11) or stopped (13) watching; what's listed as we connect isn't news
                    Some(op @ (11 | 13)) if matches!(t.video, Some(Video::Send(_))) => {
                        let ids: Vec<u64> = if op == 11 { d["user_ids"].as_array().into_iter().flatten().filter_map(|u| u.as_str()?.parse().ok()).collect() }
                            else { d["user_id"].as_str().and_then(|u| u.parse().ok()).into_iter().collect() };
                        for id in ids.into_iter().filter(|&id| id != me) {
                            let changed = if op == 11 { viewers.insert(id) } else { viewers.remove(&id) };
                            if changed && connected_at.elapsed() > Duration::from_secs(2) {
                                let _ = sh.tx.send(Ev::Sound(if op == 11 { crate::sound::Sfx::ViewerJoin } else { crate::sound::Sfx::ViewerLeave }));
                                ctx.request_repaint();
                            }
                        }
                    }
                    Some(5) => if let (Some(ssrc), Some(user)) = (d["ssrc"].as_u64(), d["user_id"].as_str().and_then(|u| u.parse().ok())) {
                        sh.users.lock().unwrap().insert(ssrc as u32, user);
                    },
                    Some(12) => if let Some(user) = d["user_id"].as_str().and_then(|u| u.parse::<u64>().ok()) { // someone's video ssrcs
                        let mut users = sh.users.lock().unwrap();
                        let mut rtx = sh.rtx.lock().unwrap();
                        for ssrc in [&d["video_ssrc"], &d["audio_ssrc"]].into_iter().chain(d["streams"].as_array().into_iter().flatten().map(|s| &s["ssrc"])) {
                            if let Some(n) = ssrc.as_u64().filter(|&n| n != 0) { users.insert(n as u32, user); }
                        }
                        for (v, r) in [(&d["video_ssrc"], &d["rtx_ssrc"])].into_iter()
                            .chain(d["streams"].as_array().into_iter().flatten().map(|s| (&s["ssrc"], &s["rtx_ssrc"]))) {
                            if let (Some(vs), Some(rs)) = (v.as_u64().filter(|&n| n != 0), r.as_u64().filter(|&n| n != 0)) { rtx.insert(rs as u32, vs as u32); }
                        }
                    },
                    Some(9) => { resumes = 0; diag(&sh, "voice: resumed"); } // the server took us back: the call carries on
                    Some(21) => out = sh.dave.lock().unwrap().prepare_transition(d["transition_id"].as_u64().unwrap_or(0) as u16,
                        d["protocol_version"].as_u64().unwrap_or(0) as u8),
                    Some(22) => { sh.dave.lock().unwrap().execute(); diag(&sh, &format!("op 22 execute transition {}", d["transition_id"])); }
                    Some(24) => out = sh.dave.lock().unwrap().prepare_epoch(d["epoch"].as_u64().unwrap_or(0),
                        d["protocol_version"].as_u64().unwrap_or(1) as u8).map_err(|e| e.to_string())?,
                    _ => {}
                }
            }
            Ok(Message::Binary(b)) if b.len() >= 3 => {
                seq_ack = u16::from_be_bytes([b[0], b[1]]) as i64;
                diag(&sh, &format!("voice op {} ({} bytes)", b[2], b.len()));
                out = sh.dave.lock().unwrap().handle_binary(&b).map_err(|e| format!("encryption setup: {e}"))?;
            }
            Ok(Message::Close(f)) => {
                let code = f.as_ref().map_or(0, |f| u16::from(f.code));
                let why = format!("voice server closed the connection ({})", f.map_or("no reason".into(), |f| format!("{} {}", f.code, f.reason)));
                // going away (1001: a restart), gone abnormally (1006), voice server crashed (4015): resumable, as
                // Discord's client does; anything else (disconnected, kicked, session gone, call over) really ends it
                if !matches!(code, 1001 | 1006 | 4015) || resumes >= 3 { return Err(why.into()); }
                resumes += 1;
                diag(&sh, &format!("{why}: resuming"));
                (ws, interval) = resume_voice(host, t, seq_ack).map_err(|e| format!("{why}, and resuming failed: {e}"))?;
                next_beat = Instant::now() + interval;
                continue;
            }
            Ok(_) => {}
            Err(e) if is_timeout(&e) => {}
            Err(e) => { // the line dropped: resume on a new connection
                if resumes >= 3 { return Err(e.into()); }
                resumes += 1;
                diag(&sh, &format!("voice connection lost ({e}): resuming"));
                (ws, interval) = resume_voice(host, t, seq_ack).map_err(|r| format!("voice connection lost ({e}), and resuming failed: {r}"))?;
                next_beat = Instant::now() + interval;
                continue;
            }
        }
        if let Some(note) = sh.dave.lock().unwrap().note.take() { diag(&sh, &note); }
        if Instant::now() >= next_stats {
            next_stats = Instant::now() + Duration::from_secs(10);
            diag(&sh, &format!("{} | {}", sh.stats.line(), sh.dave.lock().unwrap().summary()));
        }
        for o in out {
            ws.send(match o { Out::Binary(b) => Message::binary(b), Out::Json(v) => Message::text(v.to_string()) })?;
        }
    }
    let _ = ws.close(None);
    Ok(())
}

/// A mic or speaker failure: shown in the status line; the call keeps going without that half.
fn problem(sh: &Shared, ctx: &Context, what: &str, e: &dyn Error) {
    let _ = sh.tx.send(Ev::Status(format!("{what}: {e}")));
    ctx.request_repaint();
}

/// UDP IP discovery: the media server tells us our public address. All big endian.
fn discover(sock: &UdpSocket, ssrc: u32) -> Result<(String, u16), Box<dyn Error>> {
    let mut pkt = [0u8; 74];
    pkt[..2].copy_from_slice(&1u16.to_be_bytes()); // request
    pkt[2..4].copy_from_slice(&70u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&ssrc.to_be_bytes());
    sock.set_read_timeout(Some(Duration::from_secs(3)))?;
    for _ in 0..3 {
        sock.send(&pkt)?;
        let mut buf = [0u8; 74];
        if let Ok(74) = sock.recv(&mut buf) {
            let ip = String::from_utf8_lossy(&buf[8..72]).trim_end_matches('\0').to_owned();
            return Ok((ip, u16::from_be_bytes([buf[72], buf[73]])));
        }
    }
    Err("no answer to IP discovery (UDP blocked?)".into())
}

/// Transport encryption, `aead_*_rtpsize` modes: the RTP header is authenticated data, the payload is
/// encrypted, and a 32-bit counter is appended; the nonce is that counter (big endian) padded with zeros.
/// One counter per connection, shared by everything that sends on it (voice, camera, keyframe requests): a nonce
/// must never repeat under one key.
struct Transport {
    cipher: Cipher,
    next: AtomicU32,
    twcc: std::sync::atomic::AtomicU16, // the next transport-wide sequence number our packets carry (extension 5)
}

enum Cipher {
    Aes(Box<Aes256Gcm>),
    XChaCha(Box<XChaCha20Poly1305>),
}

impl Transport {
    fn new(mode: &str, key: &[u8]) -> Result<Self, Box<dyn Error>> {
        let cipher = match mode {
            "aead_aes256_gcm_rtpsize" => Cipher::Aes(Box::new(Aes256Gcm::new_from_slice(key).map_err(|_| "bad key")?)),
            "aead_xchacha20_poly1305_rtpsize" => Cipher::XChaCha(Box::new(XChaCha20Poly1305::new_from_slice(key).map_err(|_| "bad key")?)),
            m => return Err(format!("unsupported encryption mode {m}").into()),
        };
        Ok(Transport { cipher, next: AtomicU32::new(0), twcc: Default::default() })
    }

    fn nonce(&self, counter: [u8; 4]) -> Vec<u8> {
        let mut n = vec![0u8; if matches!(self.cipher, Cipher::Aes(_)) { 12 } else { 24 }];
        n[..4].copy_from_slice(&counter);
        n
    }

    fn seal(&self, header: &[u8], payload: &[u8]) -> Option<Vec<u8>> {
        let c = self.next.fetch_add(1, Ordering::Relaxed).to_be_bytes();
        let (n, p) = (self.nonce(c), Payload { msg: payload, aad: header });
        let ct = match &self.cipher { Cipher::Aes(k) => k.encrypt(n.as_slice().into(), p), Cipher::XChaCha(k) => k.encrypt(n.as_slice().into(), p) }.ok()?;
        Some([header, &ct, &c].concat())
    }

    fn open(&self, packet: &[u8], header_len: usize) -> Option<Vec<u8>> {
        if packet.len() < header_len + 4 + 16 { return None; }
        let (body, c) = packet.split_at(packet.len() - 4);
        let n = self.nonce(c.try_into().ok()?);
        let p = Payload { msg: &body[header_len..], aad: &packet[..header_len] };
        match &self.cipher { Cipher::Aes(k) => k.decrypt(n.as_slice().into(), p), Cipher::XChaCha(k) => k.decrypt(n.as_slice().into(), p) }.ok()
    }
}

/// The microphone, straight from cpal. Drivers report all sorts of things the stream carries on through (overruns,
/// route changes, …); treating those as the end and reopening chopped voices into pieces, many times a second. So
/// a report is only noted (`report`, for the call log), and the stream counts as ended only when it really has: cpal's
/// capture thread stops (it drops our channel), or nothing comes for 2 s.
struct Mic {
    _stream: cpal::Stream,
    rx: std::sync::mpsc::Receiver<Vec<f32>>,
    chunk: std::vec::IntoIter<f32>,
    config: cpal::StreamConfig,
}

impl Mic {
    /// The saved device (`name` as the settings list shows it) if it's still plugged in, else the system default.
    /// `report`: where the driver's latest complaint goes.
    fn open(name: &str, report: Arc<Mutex<Option<String>>>) -> Result<Self, Box<dyn Error>> {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        let chosen = rodio::microphone::available_inputs()?.into_iter().find(|d| !name.is_empty() && d.to_string() == name);
        let device = match chosen {
            Some(d) => d.into_inner(),
            None => cpal::default_host().default_input_device().ok_or("no microphone found")?,
        };
        let supported = device.default_input_config()?;
        let config = supported.config();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(64); // ~0.5 s or more; full: drop, don't fall behind
        type Report = Arc<Mutex<Option<String>>>;
        fn build<T: cpal::SizedSample>(device: &cpal::Device, config: &cpal::StreamConfig, tx: std::sync::mpsc::SyncSender<Vec<f32>>, report: Report)
            -> Result<cpal::Stream, cpal::Error> where f32: cpal::FromSample<T> {
            device.build_input_stream::<T, _, _>(config.clone(), move |data, _| { let _ = tx.try_send(data.iter().map(|s| s.to_sample::<f32>()).collect()); },
                move |e: cpal::Error| { *report.lock().unwrap() = Some(format!("{:?}: {e}", e.kind())); },
                None)
        }
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => build::<f32>(&device, &config, tx, report),
            cpal::SampleFormat::I16 => build::<i16>(&device, &config, tx, report),
            cpal::SampleFormat::I32 => build::<i32>(&device, &config, tx, report),
            cpal::SampleFormat::U16 => build::<u16>(&device, &config, tx, report),
            f => return Err(format!("unsupported microphone format {f}").into()),
        }?;
        stream.play()?;
        Ok(Mic { _stream: stream, rx, chunk: Vec::new().into_iter(), config })
    }
}

impl Iterator for Mic {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        loop {
            if let Some(s) = self.chunk.next() { return Some(s); }
            // Disconnected: cpal's capture thread has stopped. Timeout: 2 s of nothing, the device has stalled.
            self.chunk = self.rx.recv_timeout(Duration::from_secs(2)).ok()?.into_iter();
        }
    }
}

impl rodio::Source for Mic {
    fn current_span_len(&self) -> Option<usize> { None }
    fn channels(&self) -> rodio::ChannelCount { NonZero::new(self.config.channels.max(1)).unwrap() }
    fn sample_rate(&self) -> rodio::SampleRate { NonZero::new(self.config.sample_rate.max(1)).unwrap() }
    fn total_duration(&self) -> Option<Duration> { None }
}

/// Echo cancellation with WebRTC's AEC3 (what Discord and browsers use): what our speakers play is the reference,
/// and its echo is taken back out of the microphone before it's sent. AEC3 finds the speaker-to-mic delay itself.
struct Echo {
    apm: sonora::AudioProcessing,
    reference: Arc<Mutex<VecDeque<f32>>>, // mono 48 kHz, filled by Mix
}

impl Echo {
    fn new(reference: Arc<Mutex<VecDeque<f32>>>) -> Self {
        let config = sonora::Config { echo_canceller: Some(Default::default()), ..Default::default() };
        let mono = sonora::StreamConfig::new(RATE, 1);
        let mut apm = sonora::AudioProcessing::builder().config(config).capture_config(mono).render_config(mono).build();
        let _ = apm.set_stream_delay_ms(40); // a first guess (output + input buffering); AEC3 measures the real delay
        reference.lock().unwrap().clear(); // start in step: anything older is long played
        Echo { apm, reference }
    }

    /// One 20 ms mic frame, in place: first everything played since the last one, then the mic in 10 ms halves
    /// (the frame size AEC3 works in).
    fn process(&mut self, frame: &mut [f32; FRAME]) {
        let played: Vec<f32> = {
            let mut r = self.reference.lock().unwrap();
            let whole = r.len() / TEN_MS * TEN_MS;
            r.drain(..whole).collect()
        };
        let mut out = [0f32; TEN_MS];
        for chunk in played.chunks_exact(TEN_MS) { let _ = self.apm.process_render_f32(&[chunk], &mut [&mut out]); }
        for half in frame.chunks_exact_mut(TEN_MS) {
            let input: [f32; TEN_MS] = half.try_into().unwrap();
            if self.apm.process_capture_f32(&[&input], &mut [&mut out]).is_ok() { half.copy_from_slice(&out); } // on error: send it as is
        }
    }
}

/// Mic -> 20 ms frames -> Opus -> DAVE -> RTP -> transport encryption -> UDP. A level gate keeps
/// silence off the wire (and lights the speaking ring only when you talk).
fn send_loop(sock: UdpSocket, tr: &Transport, ssrc: u32, sh: &Shared, me: &str, ctx: &Context) -> Result<(), Box<dyn Error>> {
    let report: Arc<Mutex<Option<String>>> = Arc::default(); // what the driver last complained about
    let open = || -> Result<_, Box<dyn Error>> {
        Ok(rodio::source::UniformSourceIterator::new(Mic::open(&sh.devices.0, report.clone())?, NonZero::new(1).unwrap(), NonZero::new(RATE).unwrap()))
    };
    let mut mic = open()?;
    let (mut opened, mut quick_ends) = (Instant::now(), 0u32); // when this stream started; how many in a row ended soon after
    let mut failing = 0u32; // reopens since the last sample
    let mut next_report = Instant::now(); // driver complaints the stream lives through: logged at most every 10 s
    let mut echo: Option<Echo> = None; // made when echo cancellation is on, dropped when it's turned off
    let mut enc = OpusEncoder::new(RATE as i32, 1, Application::Voip)?;
    let (mut frame, mut packet) = ([0f32; FRAME], vec![0u8; MAX_PACKET_BYTES]);
    let (mut seq, mut ts, mut hang, mut tail) = (0u16, 0u32, 0u32, 0u32);
    while !sh.stop.load(Ordering::Relaxed) {
        for s in frame.iter_mut() { // blocks for ~20 ms of audio
            *s = loop {
                if let Some(x) = mic.next() { failing = 0; break x; }
                // the stream really ended (unplugged, or Windows reset the device): open it again. Quickly the first
                // time; if fresh streams keep dying straight away, back off instead of chopping the voice up
                if sh.stop.load(Ordering::Relaxed) { return Ok(()); }
                quick_ends = if opened.elapsed() < Duration::from_secs(5) { quick_ends + 1 } else { 0 };
                let wait = if failing > 0 { 1000 } else { [20, 200, 500].get(quick_ends as usize).copied().unwrap_or(1000) };
                std::thread::sleep(Duration::from_millis(wait));
                failing += 1;
                let last = report.lock().unwrap().take().unwrap_or_else(|| "none".into()); // the latest, not necessarily the cause; taking it leaves the slot to the new stream
                match open() {
                    Ok(m) => {
                        mic = m;
                        opened = Instant::now();
                        diag(sh, &format!("microphone stream ended (last driver report: {last}); reopened it"));
                    }
                    Err(e) if failing == 1 => problem(sh, ctx, "Microphone", &*e),
                    Err(_) => {}
                }
            };
        }
        if Instant::now() >= next_report && let Some(r) = report.lock().unwrap().take() {
            diag(sh, &format!("microphone driver reported (stream carries on): {r}"));
            next_report = Instant::now() + Duration::from_secs(10);
        }
        // echo first, on the mic as it is: the gain and the talk gate come after, so others' voices from our
        // speakers no longer count as us talking
        if sh.echo.load(Ordering::Relaxed) { echo.get_or_insert_with(|| Echo::new(sh.reference.clone())).process(&mut frame); } else { echo = None; }
        let input = f32::from_bits(sh.gains.0.load(Ordering::Relaxed));
        if input != 1.0 { for s in frame.iter_mut() { *s = (*s * input).clamp(-1.0, 1.0); } }
        ts = ts.wrapping_add(FRAME as u32);
        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32).sqrt();
        let quiet = sh.muted.load(Ordering::Relaxed) || sh.deafened.load(Ordering::Relaxed);
        if quiet && hang > 0 { (hang, tail) = (0, 5); } // muting cuts the mic now, not after the 300 ms hang
        if rms > f32::from_bits(sh.gate.load(Ordering::Relaxed)) && !quiet { hang = 15; lit(sh, me, ctx); }
        let opus = if hang > 0 {
            hang -= 1;
            if hang == 0 { tail = 5; } // the docs ask for five silence frames when you stop
            let n = enc.encode(&frame, FRAME, &mut packet)?;
            packet[..n].to_vec()
        } else if tail > 0 { tail -= 1; SILENCE.to_vec() } else { continue };
        let payload = sh.dave.lock().unwrap().encrypt(&opus);
        let mut header = vec![0x80, 0x78];
        header.extend(seq.to_be_bytes());
        header.extend(ts.to_be_bytes());
        header.extend(ssrc.to_be_bytes());
        if let Some(p) = tr.seal(&header, &payload) { let _ = sock.send(&p); bump(&sh.stats.tx); }
        seq = seq.wrapping_add(1);
    }
    Ok(())
}

/// How many packets went missing between the last one decoded from a sender and `seq` (up to 5, 100 ms, are worth
/// filling in; bigger jumps are a new stream). None: `seq` is a little behind, late or repeated, and decoding it
/// now would garble the voice.
fn lost_before(last: Option<u16>, seq: u16) -> Option<usize> {
    let Some(l) = last else { return Some(0) };
    match seq.wrapping_sub(l) as i16 {
        -49..=0 => None,
        g @ 2..=6 => Some(g as usize - 1),
        _ => Some(0), // the next one, or far off
    }
}

/// UDP -> transport decryption -> DAVE -> Opus -> per-person queue, mixed into the speakers. Camera video goes on to
/// `cameras` (decoded on its own thread), and requests for a keyframe of ours to our camera sender.
fn recv_loop(sock: UdpSocket, tr: &Transport, sh: &Shared, ctx: &Context, cameras: &std::sync::mpsc::Sender<Vec<u8>>) -> Result<(), Box<dyn Error>> {
    let mut audio = AudioIn::new(sh)?;
    sock.set_read_timeout(Some(Duration::from_millis(300)))?;
    let mut rr_logged = Instant::now() - Duration::from_secs(60); // receiver reports on our voice: logged every 10 s
    let mut buf = [0u8; 2048];
    while !sh.stop.load(Ordering::Relaxed) {
        let Ok(n) = sock.recv(&mut buf) else { continue };
        let pkt = &buf[..n];
        if n >= 8 && (200..=206).contains(&pkt[1]) { // RTCP: someone watching our camera may want a keyframe
            let Some(rest) = tr.open(pkt, 8) else { continue };
            let mut rtcp = pkt[..8].to_vec();
            rtcp.extend(rest);
            if rtcp_asks_for_keyframe(&rtcp) { sh.camera_key.store(true, Ordering::Relaxed); }
            // what the server says it got of our voice, to compare with what it says of our streams' video
            if rtcp[1] == 201 && rr_logged.elapsed() > Duration::from_secs(10) {
                diag(sh, &format!("voice feedback: {}", receiver_report(&rtcp, (rtcp[0] & 0x1f) as usize)));
                rr_logged = Instant::now();
            }
            continue;
        }
        if n >= 12 && matches!(pkt[1] & 0x7f, H264 | RTX) { let _ = cameras.send(pkt.to_vec()); continue; } // cameras, and their retransmissions
        if n < 12 || pkt[1] & 0x7f != 0x78 { continue; } // anything else that isn't Opus
        audio.packet(pkt, tr, sh, ctx);
    }
    Ok(())
}

/// Received voice, for a call or a Go Live stream's sound: transport decryption -> DAVE -> Opus -> per-sender
/// queue, mixed into the speakers (chosen in Settings) for as long as this lives.
struct AudioIn {
    queues: Arc<Mutex<HashMap<u32, VecDeque<f32>>>>,
    _sink: rodio::MixerDeviceSink,
    decoders: HashMap<u32, OpusDecoder>,
    last_seq: HashMap<u32, u16>, // per sender: the last packet decoded
    pcm: Vec<f32>,
}

impl AudioIn {
    fn new(sh: &Shared) -> Result<Self, Box<dyn Error>> {
        let queues: Arc<Mutex<HashMap<u32, VecDeque<f32>>>> = Arc::default();
        let chosen = rodio::speakers::available_outputs()?.into_iter().find(|d| !sh.devices.1.is_empty() && d.to_string() == sh.devices.1);
        let mut sink = match chosen {
            Some(d) => rodio::speakers::SpeakersBuilder::new().device(d)?.default_config()?.open_mixer()?,
            None => rodio::DeviceSinkBuilder::open_default_sink()?,
        };
        sink.log_on_drop(false);
        sink.mixer().add(Mix::new(queues.clone(), sh.reference.clone()));
        Ok(AudioIn { queues, _sink: sink, decoders: HashMap::new(), last_seq: HashMap::new(), pcm: vec![0f32; MAX_PACKET_SAMPLES * 2] })
    }

    /// One Opus RTP packet (payload type 120).
    fn packet(&mut self, pkt: &[u8], tr: &Transport, sh: &Shared, ctx: &Context) {
        bump(&sh.stats.rx);
        let ssrc = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
        let cc = (pkt[0] & 0x0f) as usize;
        let ext = pkt[0] & 0x10 != 0;
        let header_len = 12 + 4 * cc + if ext { 4 } else { 0 }; // rtpsize: the extension preamble is authenticated, not encrypted
        let Some(plain) = tr.open(pkt, header_len) else { bump(&sh.stats.rx_transport); return };
        let skip = if ext { 4 * u16::from_be_bytes([pkt[header_len - 2], pkt[header_len - 1]]) as usize } else { 0 }; // extension body
        // RTP padding (the P bit): the payload's last byte says how many bytes at its end aren't part of it
        let pad = if pkt[0] & 0x20 != 0 { plain.last().copied().unwrap_or(0) as usize } else { 0 };
        let Some(frame) = plain.get(skip..plain.len().saturating_sub(pad)).filter(|f| !f.is_empty()) else { return };
        let user = sh.users.lock().unwrap().get(&ssrc).copied();
        if user.is_none() { bump(&sh.stats.rx_unknown); }
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        // unknown sender: user 0 has no key, so only plain frames with DAVE off get through; then try everyone's key,
        // and remember whose it was (some clients never send the Speaking message that says)
        let first = sh.dave.lock().unwrap().decrypt(user.unwrap_or(0), frame);
        let found = match first {
            Some(o) => Some((user, o)),
            None if user.is_none() => {
                let r = sh.dave.lock().unwrap().decrypt_unknown(frame); // own statement: the lock is let go before the next
                r.map(|(u, o)| { sh.users.lock().unwrap().insert(ssrc, u); (Some(u), o) })
            }
            None => None,
        };
        let Some((user, opus)) = found else {
            let n = sh.stats.rx_dave.fetch_add(1, Ordering::Relaxed);
            if n < 5 { // the first few, in detail, for the call log
                diag(sh, &format!("undecryptable frame: user {user:?} ssrc {ssrc} seq {seq} len {} marker {} padded {} tail {:02x?} | {}",
                    frame.len(), frame.ends_with(&[0xFA, 0xFA]), pad, &frame[frame.len().saturating_sub(4)..], sh.dave.lock().unwrap().summary()));
            }
            return;
        };
        if sh.deafened.load(Ordering::Relaxed) { return; }
        // lost (or undecryptable) packets on the way are filled in below
        let Some(lost) = lost_before(self.last_seq.get(&ssrc).copied(), seq) else { return }; // late or repeated
        self.last_seq.insert(ssrc, seq);
        let dec = match self.decoders.entry(ssrc) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => match OpusDecoder::new(RATE as i32, 2) { Ok(d) => e.insert(d), Err(_) => return },
        };
        let mut out: Vec<f32> = Vec::with_capacity((lost + 1) * FRAME * 2);
        for k in 0..lost {
            // the frame just before this packet may be in it as a redundant copy (Opus in-band FEC); older ones are
            // concealed, as Discord's own player does, rather than left as silence
            let r = if k + 1 == lost { dec.decode_fec(&opus, FRAME, &mut self.pcm) } else { dec.decode(&[], FRAME, &mut self.pcm) };
            if let Ok(n) = r { out.extend(&self.pcm[..n * 2]); }
        }
        let Ok(samples) = dec.decode(&opus, MAX_PACKET_SAMPLES, &mut self.pcm) else { bump(&sh.stats.rx_decode); return };
        out.extend(&self.pcm[..samples * 2]);
        bump(&sh.stats.played);
        let mut q = self.queues.lock().unwrap();
        let queue = q.entry(ssrc).or_default();
        let gain = user.and_then(|u| sh.volumes.lock().unwrap().get(&u).copied()).unwrap_or(1.0) * f32::from_bits(sh.gains.1.load(Ordering::Relaxed));
        queue.extend(out.iter().map(|s| s * gain));
        let max = RATE as usize; // ~0.5 s of stereo: drop the oldest instead of drifting behind
        if queue.len() > max { let extra = (queue.len() - max) & !1; queue.drain(..extra); }
        if opus != SILENCE {
            if let Some(u) = user { lit(sh, &u.to_string(), ctx); } // a stream's audio lights nobody up: its map isn't shown
        }
    }
}

const MTU: usize = 1100; // payload bytes per video packet, well under typical path MTUs

/// H.264 frame (Annex B) to RTP payloads (RFC 6184): small NAL units whole, big ones split into FU-A fragments.
fn packetize(frame: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for nal in crate::dave::nal_units(frame) {
        if nal.is_empty() { continue; }
        if nal.len() <= MTU { out.push(nal.to_vec()); continue; }
        let (head, body) = (nal[0], &nal[1..]);
        let chunks: Vec<&[u8]> = body.chunks(MTU - 2).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let mut fu = vec![(head & 0xE0) | 28, head & 0x1F];
            if i == 0 { fu[1] |= 0x80; } // start
            if i == chunks.len() - 1 { fu[1] |= 0x40; } // end
            fu.extend(*chunk);
            out.push(fu);
        }
    }
    out
}

/// One RTP payload back into Annex B (4-byte start codes, as DAVE expects), appended to `frame`.
fn depacketize(payload: &[u8], frame: &mut Vec<u8>) {
    let Some(&first) = payload.first() else { return };
    match first & 0x1F {
        24 => { // STAP-A: several small NAL units, each with a 16-bit size
            let mut rest = &payload[1..];
            while rest.len() >= 2 {
                let n = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                let Some(nal) = rest.get(2..2 + n) else { break };
                frame.extend([0, 0, 0, 1]);
                frame.extend(nal);
                rest = &rest[2 + n..];
            }
        }
        28 if payload.len() >= 2 => { // FU-A fragment
            if payload[1] & 0x80 != 0 { frame.extend([0, 0, 0, 1, (first & 0xE0) | (payload[1] & 0x1F)]); }
            frame.extend(&payload[2..]);
        }
        _ => { frame.extend([0, 0, 0, 1]); frame.extend(payload); }
    }
}

/// One DAVE-encrypted frame as sealed RTP packets, numbered on from `seq`: Discord's playout-delay extension on each,
/// the marker bit on the last.
fn video_rtp(frame: &[u8], seq: &mut u16, ts: u32, ssrc: u32, tr: &Transport) -> Vec<Vec<u8>> {
    let packets = packetize(frame);
    let last = packets.len().saturating_sub(1);
    packets.iter().enumerate().filter_map(|(i, p)| {
        let mut header = vec![0x90, if i == last { 0x80 } else { 0 } | H264]; // version 2 + header extension
        header.extend(seq.to_be_bytes());
        header.extend(ts.to_be_bytes());
        header.extend(ssrc.to_be_bytes());
        header.extend([0xBE, 0xDE, 0, 1]); // one-byte extensions, one word long
        // id 5, two bytes (0x51): the transport-wide sequence number, so the server can measure what our upload carries
        // (it was always 0 here, read as "playout delay"; Discord's docs give 5 as transport-wide-cc). One byte of padding.
        let mut body = vec![0x51];
        body.extend(tr.twcc.fetch_add(1, Ordering::Relaxed).to_be_bytes());
        body.push(0);
        body.extend(p);
        *seq = seq.wrapping_add(1);
        tr.seal(&header, &body)
    }).collect()
}

/// What a screen share shows, chosen in the picker.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Display(u32), // xcap's monitor id
    Window { id: u32, pid: u32, title: String },
}

/// A screen share: what, how good, and whether its sound goes along.
#[derive(Clone, Debug, PartialEq)]
pub struct Share {
    pub source: Source,
    pub hd: bool,    // 1080p at 60 fps (Discord allows it with Nitro), else 720p at 30
    pub audio: bool, // a display: everything but Dancord; a window: that app's sound
}

impl Default for Share {
    fn default() -> Self { Share { source: Source::Display(0), hd: false, audio: true } }
}

impl Share {
    /// (largest size, frames a second, bitrate)
    fn quality(&self) -> ((usize, usize), u64, u32) {
        if self.hd { (SCREEN, SCREEN_FPS, 8_000_000) } else { ((VIDEO_W, VIDEO_H), FPS, 2_500_000) }
    }
}

/// What a video sender shows: a screen share or the camera (video calls).
#[derive(Clone)]
enum Picture { Screen(Share), Camera }

/// The latest picture as RGBA and its size; None when there's nothing new (a still screen sends nothing new).
type Grab = Box<dyn FnMut() -> Result<Option<(Vec<u8>, usize, usize)>, Box<dyn Error>>>;

/// Windows DXGI Desktop Duplication for a single monitor, created on the exact adapter that owns it.
/// Unlike xcap's recorder (which leaks its detached thread and `IDXGIOutputDuplication` on stop, causing
/// `E_INVALIDARG (0x80070057)` on any subsequent share or monitor switch, and only checks adapter 0), this
/// runs synchronously on the video sender thread and releases duplication immediately on drop.
#[cfg(windows)]
mod dxgi {
    use std::error::Error;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{E_INVALIDARG, HMODULE};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_SINGLETHREADED,
        D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
        ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
        DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
        DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE90,
        DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
        DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter,
        IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    };
    use windows::core::Interface;

    struct Parts {
        // Declared in drop order: release duplication and staging texture before the D3D11 context and device.
        dupl: IDXGIOutputDuplication,
        staging: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
        rotation: u8,
        ctx: ID3D11DeviceContext,
        device: ID3D11Device,
    }

    pub struct Capture {
        monitor_id: u32,
        monitor: xcap::Monitor,
        parts: Option<Parts>,
        has_frame: bool,
        retry_at: Instant,
    }

    /// Quarter turns clockwise needed to show an unrotated DXGI desktop surface upright.
    pub fn rotation_turns(rot: DXGI_MODE_ROTATION) -> u8 {
        match rot {
            DXGI_MODE_ROTATION_ROTATE90 => 3,
            DXGI_MODE_ROTATION_ROTATE180 => 2,
            DXGI_MODE_ROTATION_ROTATE270 => 1,
            _ => 0,
        }
    }

    /// Converts a mapped DXGI staging surface row-by-row into packed RGBA8.
    pub fn convert_surface(src: &[u8], pitch: usize, w: usize, h: usize, fmt: DXGI_FORMAT) -> Result<Vec<u8>, Box<dyn Error>> {
        let row_bytes = w.checked_mul(4).ok_or("surface size overflow")?;
        if pitch < row_bytes || h > 0 && (h - 1) * pitch + row_bytes > src.len() {
            return Err("mapped DXGI surface smaller than expected".into());
        }
        let mut out = vec![0u8; w * h * 4];
        match fmt {
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB | DXGI_FORMAT_B8G8R8X8_UNORM => {
                for y in 0..h {
                    let srow = &src[y * pitch..y * pitch + row_bytes];
                    let drow = &mut out[y * row_bytes..(y + 1) * row_bytes];
                    for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = 255;
                    }
                }
            }
            DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => {
                for y in 0..h {
                    let srow = &src[y * pitch..y * pitch + row_bytes];
                    let drow = &mut out[y * row_bytes..(y + 1) * row_bytes];
                    for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                        d[0] = s[0];
                        d[1] = s[1];
                        d[2] = s[2];
                        d[3] = 255;
                    }
                }
            }
            DXGI_FORMAT_R10G10B10A2_UNORM => {
                for y in 0..h {
                    let srow = &src[y * pitch..y * pitch + row_bytes];
                    let drow = &mut out[y * row_bytes..(y + 1) * row_bytes];
                    for (s, d) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                        let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                        d[0] = ((v & 0x3ff) >> 2) as u8;
                        d[1] = (((v >> 10) & 0x3ff) >> 2) as u8;
                        d[2] = (((v >> 20) & 0x3ff) >> 2) as u8;
                        d[3] = 255;
                    }
                }
            }
            other => return Err(format!("unsupported DXGI surface format {}", other.0).into()),
        }
        Ok(out)
    }

    impl Capture {
        pub fn open(monitor: xcap::Monitor) -> Result<Self, Box<dyn Error>> {
            let monitor_id = monitor.id()?;
            let parts = Self::open_parts(monitor_id, 6)?;
            Ok(Capture { monitor_id, monitor, parts: Some(parts), has_frame: false, retry_at: Instant::now() })
        }

        fn open_parts(monitor_id: u32, retries: usize) -> Result<Parts, Box<dyn Error>> {
            // SAFETY: Win32 DXGI and D3D11 COM calls; all COM interfaces are owned and released by RAII.
            unsafe {
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                let mut adapter_idx = 0;
                loop {
                    let adapter = match factory.EnumAdapters1(adapter_idx) {
                        Ok(a) => a,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => return Err(e.into()),
                    };
                    adapter_idx += 1;
                    let mut output_idx = 0;
                    loop {
                        let output = match adapter.EnumOutputs(output_idx) {
                            Ok(o) => o,
                            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                            Err(e) => return Err(e.into()),
                        };
                        output_idx += 1;
                        let desc = output.GetDesc()?;
                        if desc.Monitor.0 as u32 != monitor_id { continue; }
                        let base: IDXGIAdapter = adapter.cast()?;
                        let (mut device, mut ctx) = (None, None);
                        D3D11CreateDevice(
                            Some(&base),
                            D3D_DRIVER_TYPE_UNKNOWN,
                            HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED,
                            None,
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            None,
                            Some(&mut ctx),
                        )?;
                        let device = device.ok_or("D3D11CreateDevice returned none")?;
                        let ctx = ctx.ok_or("D3D11CreateDevice returned no context")?;
                        let output1: IDXGIOutput1 = output.cast()?;
                        let mut last_err = None;
                        for attempt in 0..retries.max(1) {
                            if attempt > 0 { std::thread::sleep(Duration::from_millis(40)); }
                            match output1.DuplicateOutput(&device) {
                                Ok(dupl) => {
                                    let rotation = rotation_turns(dupl.GetDesc().Rotation);
                                    return Ok(Parts { dupl, staging: None, rotation, ctx, device });
                                }
                                Err(e) if e.code() == E_INVALIDARG || e.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => last_err = Some(e),
                                Err(e) => return Err(e.into()),
                            }
                        }
                        return Err(last_err.map(Into::into).unwrap_or_else(|| "DuplicateOutput failed".into()));
                    }
                }
                Err("display not found in DXGI".into())
            }
        }

        pub fn grab(&mut self) -> Result<Option<(Vec<u8>, usize, usize)>, Box<dyn Error>> {
            if self.parts.is_none() {
                if Instant::now() < self.retry_at { return Ok(None); }
                match Self::open_parts(self.monitor_id, 1) {
                    Ok(p) => { self.parts = Some(p); self.has_frame = false; }
                    Err(_) => { self.retry_at = Instant::now() + Duration::from_millis(250); return Ok(None); }
                }
            }
            // SAFETY: Win32 DXGI/D3D11 calls; ReleaseFrame and Unmap are always balanced via drop guards.
            unsafe {
                let mut access_lost = false;
                let mut got: Option<(Vec<u8>, usize, usize)> = None;
                if let Some(p) = &mut self.parts {
                    for _ in 0..4 {
                        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                        let mut resource: Option<IDXGIResource> = None;
                        match p.dupl.AcquireNextFrame(0, &mut info, &mut resource) {
                            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => break,
                            // Access lost (mode change, UAC, fullscreen) or device removed (driver reset): reopen, don't end the share.
                            Err(_) => { access_lost = true; break; }
                            Ok(()) => {}
                        }
                        struct FrameGuard<'a>(&'a IDXGIOutputDuplication);
                        impl Drop for FrameGuard<'_> { fn drop(&mut self) { unsafe { let _ = self.0.ReleaseFrame(); } } }
                        let guard = FrameGuard(&p.dupl);

                        // Pointer-only updates have LastPresentTime == 0 and no new desktop pixels; release and try again.
                        if info.LastPresentTime == 0 { continue; }
                        let Some(res) = resource else { continue };
                        let tex: ID3D11Texture2D = res.cast()?;
                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                        tex.GetDesc(&mut desc);
                        let (w, h, fmt) = (desc.Width as usize, desc.Height as usize, desc.Format);
                        if w < 2 || h < 2 { continue; }

                        let need_new = p.staging.as_ref().is_none_or(|(_, sw, sh, sf)| *sw != desc.Width || *sh != desc.Height || *sf != fmt);
                        if need_new {
                            let sdesc = D3D11_TEXTURE2D_DESC {
                                Width: desc.Width,
                                Height: desc.Height,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: fmt,
                                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                                Usage: D3D11_USAGE_STAGING,
                                BindFlags: 0,
                                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                                MiscFlags: 0,
                            };
                            let mut st = None;
                            p.device.CreateTexture2D(&sdesc, None, Some(&mut st))?;
                            p.staging = Some((st.ok_or("CreateTexture2D returned none")?, desc.Width, desc.Height, fmt));
                        }
                        let staging = &p.staging.as_ref().unwrap().0;
                        let dst_res: ID3D11Resource = staging.cast()?;
                        let src_res: ID3D11Resource = tex.cast()?;
                        p.ctx.CopyResource(&dst_res, &src_res);
                        // Drop all references to the desktop surface before ReleaseFrame, as DXGI requires.
                        drop(src_res);
                        drop(tex);
                        drop(res);
                        drop(guard);

                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        p.ctx.Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                        struct UnmapGuard<'a>(&'a ID3D11DeviceContext, &'a ID3D11Resource);
                        impl Drop for UnmapGuard<'_> { fn drop(&mut self) { unsafe { self.0.Unmap(self.1, 0); } } }
                        let unmap = UnmapGuard(&p.ctx, &dst_res);
                        let pitch = mapped.RowPitch as usize;
                        if mapped.pData.is_null() || pitch < w * 4 { return Err("invalid DXGI mapped surface".into()); }
                        let total = (h - 1) * pitch + w * 4;
                        let slice = std::slice::from_raw_parts(mapped.pData as *const u8, total);
                        let raw = convert_surface(slice, pitch, w, h, fmt)?;
                        drop(unmap);

                        got = Some(if p.rotation == 0 {
                            (raw, w, h)
                        } else {
                            let (rot, nw, nh) = super::rotate_rgba(&raw, w, h, p.rotation);
                            (rot.into_owned(), nw, nh)
                        });
                        break;
                    }
                }
                if access_lost {
                    self.parts = None;
                    self.retry_at = Instant::now() + Duration::from_millis(100);
                    return Ok(None);
                }
                if got.is_some() {
                    self.has_frame = true;
                    return Ok(got);
                }
                // On a completely static monitor, DXGI won't emit LastPresentTime != 0 until something redraws;
                // take one initial GDI frame immediately so viewers don't sit on a loading spinner.
                if !self.has_frame {
                    if let Ok(shot) = self.monitor.capture_image() {
                        let (w, h) = (shot.width() as usize, shot.height() as usize);
                        if w >= 2 && h >= 2 {
                            self.has_frame = true;
                            return Ok(Some((shot.into_raw(), w, h)));
                        }
                    }
                }
                Ok(None)
            }
        }
    }
}

/// A display: DXGI Desktop Duplication on Windows (falling back to GDI if unavailable), or xcap's recorder on
/// other desktop OSes. A window: a capture of that window each time (it can be behind others).
#[cfg(not(target_os = "android"))]
fn screen_grabber(share: &Share) -> Result<(Grab, String), Box<dyn Error>> {
    match &share.source {
        Source::Display(id) => {
            let monitors = xcap::Monitor::all()?;
            let primary = monitors.iter().position(|m| m.is_primary().unwrap_or(false)).unwrap_or(0);
            let monitor = monitors.iter().find(|m| m.id().ok() == Some(*id)).or(monitors.get(primary)).ok_or("no screen found")?.clone();
            #[cfg(windows)]
            {
                let chosen_id = monitor.id().unwrap_or(0);
                match dxgi::Capture::open(monitor.clone()) {
                    Ok(mut cap) => Ok((Box::new(move || cap.grab()), format!("DXGI display {chosen_id}"))),
                    Err(e) => Ok((Box::new(move || {
                        let shot = monitor.capture_image()?;
                        let (w, h) = (shot.width() as usize, shot.height() as usize);
                        Ok((w >= 2 && h >= 2).then(|| (shot.into_raw(), w, h)))
                    }), format!("GDI fallback for display {chosen_id} (DXGI: {e})"))),
                }
            }
            #[cfg(not(windows))]
            {
                let fps = share.quality().1 as u32;
                let (recorder, frames) = monitor.video_recorder_with_options(xcap::VideoRecorderOptions::default().fps(fps))?;
                recorder.start()?;
                struct Running(xcap::VideoRecorder); // stops recording when the share ends
                impl Drop for Running { fn drop(&mut self) { let _ = self.0.stop(); } }
                let running = Running(recorder);
                Ok((Box::new(move || {
                    let _keep = &running;
                    let mut latest = None;
                    loop { // only the newest: if we fell behind, skip the ones in between
                        match frames.try_recv() {
                            Ok(f) => latest = Some(f),
                            Err(std::sync::mpsc::TryRecvError::Empty) => break,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => return Err("the screen recorder stopped".into()),
                        }
                    }
                    Ok(latest.map(|f| (f.raw, f.width as usize, f.height as usize)))
                }), "recorder".into()))
            }
        }
        Source::Window { id, .. } => {
            let window = xcap::Window::all()?.into_iter().find(|w| w.id().ok() == Some(*id)).ok_or("that window has closed")?;
            Ok((Box::new(move || {
                if window.is_minimized().unwrap_or(false) { return Ok(None); } // nothing to show until it's back
                let shot = window.capture_image()?;
                let (w, h) = (shot.width() as usize, shot.height() as usize);
                Ok((w >= 2 && h >= 2).then(|| (shot.into_raw(), w, h)))
            }), "window".into()))
        }
    }
}

/// The camera, as a grabber: each call waits for its next frame.
#[cfg(not(target_os = "android"))]
fn camera_grabber() -> Result<Grab, Box<dyn Error>> {
    let mut cam = open_camera()?; // made on this thread: cameras belong to the thread that opens them
    Ok(Box::new(move || {
        let rgb = cam.frame()?.decode_image::<nokhwa::pixel_format::RgbFormat>()?;
        let (w, h) = (rgb.width() as usize, rgb.height() as usize);
        Ok(Some((rgb.into_raw().chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(), w, h)))
    }))
}

/// The first camera: at 1280×720 if it offers that, else the biggest picture it does at 30 fps, else its fastest.
#[cfg(not(target_os = "android"))]
fn open_camera() -> Result<nokhwa::Camera, Box<dyn Error>> {
    use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType as Want, Resolution};
    if nokhwa::query(nokhwa::utils::ApiBackend::Auto).is_ok_and(|cams| cams.is_empty()) { return Err("no camera found".into()); }
    let mut last = String::from("no camera found");
    for want in [Want::HighestResolution(Resolution::new(VIDEO_W as u32, VIDEO_H as u32)), Want::HighestFrameRate(30), Want::AbsoluteHighestFrameRate] {
        match nokhwa::Camera::new(CameraIndex::Index(0), RequestedFormat::new::<nokhwa::pixel_format::RgbFormat>(want)) {
            Ok(mut cam) => { cam.open_stream()?; return Ok(cam); }
            Err(e) => last = e.to_string(),
        }
    }
    Err(last.into())
}

/// Spreads packets out over time, as WebRTC's pacer does: a keyframe's hundreds of packets sent at once overflow
/// router and server queues, and every one dropped costs viewers a frozen picture until the next keyframe.
struct Pacer { next: Instant }

impl Pacer {
    /// Up to this much sending ahead of the rate goes at once: small frames aren't held back at all.
    const BURST: Duration = Duration::from_millis(5);

    /// When a packet of `bytes` may go, at `bps` bits a second (now, or later when we're ahead).
    fn slot(&mut self, now: Instant, bytes: usize, bps: u64) -> Instant {
        let at = self.next.max(now); // its place at the rate (idle time isn't saved up)
        self.next = at + Duration::from_nanos(bytes as u64 * 8 * 1_000_000_000 / bps.max(1));
        if at <= now + Self::BURST { now } else { at - Self::BURST }
    }
}

/// A thread that sends what comes down the channel at the pace `bps` says (2.5 × the video bitrate, as WebRTC
/// paces), so capturing and encoding never wait on it. Ends when the channel's sender is dropped.
fn paced_sender(sock: UdpSocket, bps: Arc<AtomicU64>) -> std::sync::mpsc::Sender<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut pacer = Pacer { next: Instant::now() };
        for pkt in rx {
            let at = pacer.slot(Instant::now(), pkt.len(), bps.load(Ordering::Relaxed));
            if let Some(wait) = at.checked_duration_since(Instant::now()) { std::thread::sleep(wait); }
            let _ = sock.send(&pkt);
        }
    });
    tx
}

// shortcut: Android has no screen sharing or camera yet (MediaProjection and Camera2 need Java glue): add them next.
#[cfg(target_os = "android")]
fn screen_grabber(_: &Share) -> Result<(Grab, String), Box<dyn Error>> { Err("screen sharing isn't in the Android app yet".into()) }
#[cfg(target_os = "android")]
fn camera_grabber() -> Result<Grab, Box<dyn Error>> { Err("the camera isn't in the Android app yet".into()) }

/// Screen or camera -> scaled to fit -> YUV -> H.264 (graphics card, else openh264) -> DAVE -> RTP (with Discord's
/// playout-delay extension) -> UDP, until `stop` or the call ends. A screen share goes at its quality (up to 1080p60);
/// the camera at 720p30, its picture also going small to `sh.tiles` under `me`: your own preview.
#[allow(clippy::too_many_arguments)]
fn video_send_loop(sock: UdpSocket, tr: &Transport, ssrc: u32, sh: &Shared, ctx: &Context, wants_key: &AtomicBool, what: Picture,
    stop: &AtomicBool, me: u64, remb: Option<&AtomicU64>) -> Result<(), Box<dyn Error>> {
    let (mut grab, (max, fps, bitrate), label) = match &what {
        Picture::Screen(share) => {
            let (grab, how) = screen_grabber(share)?;
            diag(sh, &format!("stream capture: {how}"));
            (grab, share.quality(), "stream")
        }
        Picture::Camera => (camera_grabber()?, ((VIDEO_W, VIDEO_H), FPS, 1_500_000), "camera"),
    };
    let camera = matches!(what, Picture::Camera);
    let pace = Arc::new(AtomicU64::new(bitrate as u64 * 5 / 2)); // bits a second the pacer lets out: 2.5 × the bitrate
    let out = paced_sender(sock, pace.clone());
    // the bitrate follows the viewers' bandwidth (REMB, from the server), never under a quarter of the target: a still
    // screen lowers the estimate, and the picture shouldn't turn to mush the moment it moves again
    let (mut rate, mut adapted) = (bitrate, Instant::now());
    let mut enc: Option<crate::encode::H264> = None; // made at the first picture, once its size is known
    let (start, mut seq, mut n) = (Instant::now(), 0u16, 0u64);
    let (mut scaled, mut small, mut yuv) = (Vec::new(), Vec::new(), crate::encode::Yuv::default());
    let (mut sent, mut frames, mut dropped, mut next_log) = (0u64, 0u64, 0u64, Instant::now() + Duration::from_secs(5)); // for the call log
    let (mut last_key, mut last_sent) = (Instant::now() - Duration::from_secs(9), Instant::now() - Duration::from_secs(9));
    while !sh.stop.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_log {
            next_log = Instant::now() + Duration::from_secs(5);
            let which = enc.as_ref().map_or("-", |e| e.which());
            diag(sh, &format!("{label} tx: frames={frames} dropped={dropped} packets={sent} encoder={which} {}x{} bitrate={rate} | {}", yuv.w, yuv.h, sh.dave.lock().unwrap().summary()));
        }
        let due = start + Duration::from_micros(n * 1_000_000 / fps);
        if let Some(wait) = due.checked_duration_since(Instant::now()) { std::thread::sleep(wait); }
        n += 1;
        // a keyframe now and then, and when a viewer asks (lost packets, or just joined): at most 2 a second
        let key = last_key.elapsed() > Duration::from_secs(crate::encode::KEYFRAME_SECONDS as u64) || (last_key.elapsed() > Duration::from_millis(500) && wants_key.swap(false, Ordering::Relaxed));
        match grab()? {
            Some((raw, sw, sh_)) => {
                let (w, h) = fit_even(sw, sh_, max);
                if w < 2 || h < 2 { continue; }
                scale_nearest(&raw, sw, sh_, w, h, &mut scaled);
                yuv.from_rgba(&scaled, w, h);
                if camera && n % 2 == 0 { // your own preview: small, every other frame
                    let (pw, ph) = (320, ((h * 320 / w) & !1).max(2));
                    scale_nearest(&scaled, w, h, pw, ph, &mut small);
                    sh.tiles.lock().unwrap().insert(me, (Some(eframe::egui::ColorImage::from_rgba_unmultiplied([pw, ph], &small)), Instant::now()));
                    ctx.request_repaint(); // only the preview needs the window redrawn; a screen share doesn't
                }
            }
            // nothing new on screen: send the last picture again only for a keyframe, or once a second to keep viewers alive
            None if yuv.w > 0 && (key || last_sent.elapsed() > Duration::from_secs(1)) => {}
            None => continue,
        }
        let e = match &mut enc {
            Some(e) => e,
            None => {
                let e = enc.insert(crate::encode::H264::new(yuv.w, yuv.h, fps as u32, bitrate, !camera)?);
                diag(sh, &format!("{label}: encoding {}x{} at up to {fps} fps on the {}", yuv.w, yuv.h, e.which()));
                e
            }
        };
        if let Some(estimate) = remb.map(|r| r.load(Ordering::Relaxed)).filter(|&r| r > 0) && adapted.elapsed() > Duration::from_secs(1) {
            adapted = Instant::now();
            let target = estimate.clamp(bitrate as u64 / 4, bitrate as u64) as u32;
            if target.abs_diff(rate) > rate / 10 { // only changes worth making
                e.set_bitrate(target);
                rate = target;
                pace.store(target as u64 * 5 / 2, Ordering::Relaxed);
            }
        }
        let annexb = e.encode(&yuv, key)?;
        last_sent = Instant::now();
        if key { last_key = Instant::now(); }
        if annexb.is_empty() { continue; } // still being encoded (it comes out with the next one), or skipped
        let Some(frame) = sh.dave.lock().unwrap().encrypt_h264(&annexb) else { dropped += 1; continue };
        frames += 1;
        let ts = (start.elapsed().as_micros() * 90 / 1000) as u32; // 90 kHz video clock
        for pkt in video_rtp(&frame, &mut seq, ts, ssrc, tr) { let _ = out.send(pkt); sent += 1; } // the pacer sends them
    }
    Ok(())
}

/// A screen share's sound: Windows' capture of what's playing (see loopback.rs) -> 20 ms stereo Opus -> DAVE -> RTP on
/// the stream connection's audio ssrc. While nothing plays, nothing is sent (after Opus's five silence frames).
#[cfg(windows)]
fn stream_audio_loop(sock: UdpSocket, tr: &Transport, ssrc: u32, sh: &Shared, share: &Share) -> Result<(), Box<dyn Error>> {
    let (pid, include) = match &share.source {
        Source::Window { pid, .. } => (*pid, true),
        Source::Display(_) => (std::process::id(), false), // everything except Dancord: not the call's voices
    };
    let mut capture = crate::loopback::Loopback::new(pid, include)?;
    let mut enc = OpusEncoder::new(RATE as i32, 2, Application::Audio)?;
    let (mut pcm, mut packet) = (vec![0f32; FRAME * 2], vec![0u8; MAX_PACKET_BYTES]);
    let (mut seq, mut ts, mut quiet) = (0u16, 0u32, 0u32);
    diag(sh, &format!("stream audio: capturing {}", if include { "the window's app" } else { "everything but Dancord" }));
    while !sh.stop.load(Ordering::Relaxed) {
        capture.read(&mut pcm)?;
        ts = ts.wrapping_add(FRAME as u32);
        quiet = if pcm.iter().all(|s| s.abs() < 1e-4) { quiet + 1 } else { 0 };
        if quiet > 5 { continue; } // silence: say so five times, then send nothing until sound comes back
        let opus = if quiet > 0 { SILENCE.to_vec() } else {
            let n = enc.encode(&pcm, FRAME, &mut packet)?;
            packet[..n].to_vec()
        };
        let payload = sh.dave.lock().unwrap().encrypt(&opus);
        let mut header = vec![0x80, 0x78];
        header.extend(seq.to_be_bytes());
        header.extend(ts.to_be_bytes());
        header.extend(ssrc.to_be_bytes());
        if let Some(p) = tr.seal(&header, &payload) { let _ = sock.send(&p); }
        seq = seq.wrapping_add(1);
    }
    Ok(())
}

/// While we stream: watches for viewers asking for a keyframe (RTCP PLI or FIR, packet type 206, formats 1 and 4),
/// alone or inside a compound RTCP packet, whose parts after the first 8 bytes are encrypted.
fn keyframe_requests(sock: UdpSocket, tr: &Transport, sh: &Shared, wants: &AtomicBool, bandwidth: &AtomicU64) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(300)));
    let (mut buf, mut next_log) = ([0u8; 1500], Instant::now() + Duration::from_secs(5));
    // for the call log, everything that comes back while we stream: RTCP packets by (type, format), and anything else
    // by RTP payload type, so we can see what Discord tells a sender (receiver reports, lost-packet requests, …)
    let (mut rtcp_kinds, mut other, mut undecryptable, mut changed) = (std::collections::BTreeMap::<(u8, u8), u64>::new(), std::collections::BTreeMap::<u8, u64>::new(), 0u64, false);
    // what the latest of each says, decoded: receiver reports (what got through), REMB (bitrate), APP packets (Discord's own)
    let (mut seen, mut report, mut remb, mut apps) = (std::collections::BTreeSet::<(u8, u8)>::new(), String::new(), 0u64, std::collections::BTreeSet::<String>::new());
    while !sh.stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_log {
            next_log = Instant::now() + Duration::from_secs(5);
            if changed {
                diag(sh, &format!("stream tx feedback: rtcp (type, fmt)={rtcp_kinds:?} undecryptable={undecryptable} other_pt={other:?} | {report} | remb {remb} bps"));
            }
            changed = false;
        }
        let Ok(n) = sock.recv(&mut buf) else { continue };
        changed = true;
        if n < 8 || !(200..=206).contains(&buf[1]) { *other.entry(buf.get(1).map_or(0, |b| b & 0x7f)).or_default() += 1; continue; } // RTP, not RTCP
        let Some(rest) = tr.open(&buf[..n], 8) else { undecryptable += 1; continue };
        let mut rtcp = buf[..8].to_vec();
        rtcp.extend(rest);
        let mut rest = rtcp.as_slice();
        while rest.len() >= 4 { // every packet in a compound one
            let (kind, len) = ((rest[1], rest[0] & 0x1f), 4 * (u16::from_be_bytes([rest[2], rest[3]]) as usize + 1));
            let p = &rest[..len.min(rest.len())];
            *rtcp_kinds.entry(kind).or_default() += 1;
            if seen.insert(kind) { diag(sh, &format!("stream tx feedback, first {kind:?}: {:02x?}", &p[..p.len().min(64)])); }
            let be32 = |at: usize| p.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
            match kind.0 {
                201 => report = receiver_report(p, kind.1 as usize),
                206 if kind.1 == 15 && p.get(12..16) == Some(b"REMB") => { // bitrate: 6-bit exponent, 18-bit mantissa
                    if let Some(v) = be32(16) { remb = ((v & 0x3_ffff) as u64) << ((v >> 18) & 0x3f); bandwidth.store(remb, Ordering::Relaxed); }
                }
                204 => { // Discord's own: its 4-letter name and contents, each new one logged
                    let what = format!("{} {:02x?}", String::from_utf8_lossy(p.get(8..12).unwrap_or_default()), &p[12.min(p.len())..p.len().min(40)]);
                    if apps.len() < 20 && apps.insert(what.clone()) { diag(sh, &format!("stream tx feedback, app packet: {what}")); }
                }
                _ => {}
            }
            let Some(r) = rest.get(len..) else { break };
            rest = r;
        }
        if rtcp_asks_for_keyframe(&rtcp) { wants.store(true, Ordering::Relaxed); }
    }
}

/// A receiver report (RTCP 201, `blocks` sources) in words: per source, how much was lost and the highest sequence
/// number received, i.e. how far the server got with what we send it.
fn receiver_report(p: &[u8], blocks: usize) -> String {
    let be32 = |at: usize| p.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    (0..blocks).filter_map(|i| {
        let b = 8 + 24 * i;
        Some(format!("rr ssrc {} lost {}/256 total {} up to seq {}", be32(b)?, p.get(b + 4)?, be32(b + 4)? & 0xff_ffff, be32(b + 8)?))
    }).collect::<Vec<_>>().join(", ")
}

/// True if any packet in this (decrypted) compound RTCP packet is a PLI or FIR.
fn rtcp_asks_for_keyframe(mut rtcp: &[u8]) -> bool {
    while rtcp.len() >= 4 {
        if rtcp[1] == 206 && matches!(rtcp[0] & 0x1f, 1 | 4) { return true; }
        let len = 4 * (u16::from_be_bytes([rtcp[2], rtcp[3]]) as usize + 1);
        let Some(rest) = rtcp.get(len..) else { break };
        rtcp = rest;
    }
    false
}

/// Largest even size within `max` (width, height) keeping the picture's shape (H.264 needs even dimensions).
fn fit_even(w: usize, h: usize, max: (usize, usize)) -> (usize, usize) {
    let k = (max.0 as f64 / w as f64).min(max.1 as f64 / h as f64).min(1.0);
    (((w as f64 * k) as usize) & !1, ((h as f64 * k) as usize) & !1)
}

/// RGBA nearest-neighbour downscale: fast, and sharp enough for text on a screen share.
fn scale_nearest(src: &[u8], sw: usize, sh: usize, w: usize, h: usize, out: &mut Vec<u8>) {
    if sw == 0 || sh == 0 || w == 0 || h == 0 || src.len() < sw * sh * 4 { out.clear(); return; }
    out.resize(w * h * 4, 0);
    for y in 0..h {
        let row = (y * sh / h) * sw;
        for x in 0..w {
            let s = (row + x * sw / w) * 4;
            out[(y * w + x) * 4..][..4].copy_from_slice(&src[s..s + 4]);
        }
    }
}

/// How long a lost packet is waited for (asked for again, NACK, every `NACK_AGAIN`) before its frame is given up on and
/// a keyframe asked for instead. Retransmissions come back in about a round trip, well inside this.
const GIVE_UP: Duration = Duration::from_millis(300);
const NACK_AGAIN: Duration = Duration::from_millis(60);
const RTX: u8 = 102; // Discord's retransmissions: the original's sequence number, then its payload (RFC 4588)

/// One sender's video coming in: RTP packets, in any order, -> whole H.264 frames -> DAVE -> decoder -> pictures.
/// Like WebRTC, a lost packet is asked for again (RTCP NACK) and taken from the retransmission when it comes; only
/// one that never comes costs a keyframe (RTCP PLI), and until it arrives frames that would show garbage are skipped.
struct VideoIn {
    dec: crate::encode::H264Decoder, // Windows' own decoder, else openh264; its pictures as RGBA
    ssrc: u32,                        // the sender's video ssrc (retransmissions come on another one)
    pending: std::collections::BTreeMap<u64, (bool, Vec<u8>)>, // by extended sequence number: (marker, payload)
    next: Option<u64>,                // the first packet of the next frame to put together; None: not found yet
    top: Option<(u64, u16)>,          // the highest sequence number so far, extended and as sent
    missing: std::collections::BTreeMap<u64, (Instant, Option<Instant>)>, // gaps: when noticed, when last asked for
    need_key: bool,                   // before the first picture, and after a frame was lost: only a keyframe can follow
    turns: u8,                        // quarter turns clockwise to show it upright (phones send their camera sideways)
    last_pli: Instant,
    heard: Instant, // the last packet: a sender gone quiet (camera off) is forgotten
    // for the call log: packets, frames, frames lost, bad DAVE, decoder errors, skipped for a keyframe, shown, PLIs,
    // packets asked for again, packets recovered
    c: [u64; 10],
}

impl VideoIn {
    fn new() -> Result<Self, Box<dyn Error>> {
        Ok(VideoIn { dec: crate::encode::H264Decoder::new()?, ssrc: 0, pending: Default::default(), next: None, top: None,
            missing: Default::default(), need_key: true, turns: 0, last_pli: Instant::now() - Duration::from_secs(9), heard: Instant::now(), c: [0; 10] })
    }

    fn counts(&self) -> String {
        let c = self.c;
        format!("decoder={} video={} frames={} lost={} bad_dave={} bad_decode={} waiting_for_key={} shown={} pli={} nacked={} recovered={}",
            self.dec.which(), c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9])
    }

    /// The 16-bit sequence number as a 64-bit one that keeps counting past 65535 (relative to the highest so far).
    fn extend(&self, seq: u16) -> u64 {
        match self.top {
            None => (1 << 32) + seq as u64, // room below for packets that arrive late
            Some((ext, top)) => ext.wrapping_add_signed(seq.wrapping_sub(top) as i16 as i64),
        }
    }

    /// What has to happen without a packet arriving: ask again for lost packets, give up on ones lost too long, and
    /// ask for a keyframe while one is needed (at most every half second). `now`: the time (tests pass a later one).
    fn tick(&mut self, now: Instant, sock: &UdpSocket, tr: &Transport, sh: &Shared, mine: u32) -> Option<eframe::egui::ColorImage> {
        if self.ssrc == 0 { return None; }
        let mut shown = None;
        if let Some((&seq, &(noticed, _))) = self.missing.iter().next() && now.duration_since(noticed) > GIVE_UP {
            // gone for good: drop its frame, carry on from the next frame (after the next marker), and need a keyframe
            match self.pending.range(seq..).find(|(_, (marker, _))| *marker).map(|(&s, _)| s) {
                Some(end) => {
                    self.pending.retain(|&s, _| s > end);
                    self.missing.retain(|&s, _| s > end);
                    self.next = Some(end + 1);
                    self.need_key = true;
                    self.c[2] += 1;
                    shown = self.assemble(sh);
                }
                None if self.pending.len() > 4000 => { self.pending.clear(); self.missing.clear(); self.next = None; self.need_key = true; }
                None => {} // the rest of that frame is still on its way
            }
        }
        // NACK what's missing and not asked for lately: RTCP 205 format 1, a (first, bitmask of the 16 after) per group
        let ask: Vec<u64> = self.missing.iter().filter(|(_, (_, asked))| asked.is_none_or(|t| now.duration_since(t) > NACK_AGAIN))
            .map(|(&s, _)| s).take(16 * 50).collect();
        if !ask.is_empty() {
            let mut fci = Vec::new();
            let mut i = 0;
            while i < ask.len() {
                let (pid, mut blp) = (ask[i], 0u16);
                i += 1;
                while i < ask.len() && ask[i] - pid <= 16 { blp |= 1 << (ask[i] - pid - 1); i += 1; }
                fci.extend((pid as u16).to_be_bytes());
                fci.extend(blp.to_be_bytes());
            }
            let mut header = vec![0x81, 205];
            header.extend(((2 + fci.len() / 4) as u16).to_be_bytes());
            header.extend(mine.to_be_bytes());
            let body = [&self.ssrc.to_be_bytes()[..], &fci].concat();
            if let Some(p) = tr.seal(&header, &body) { let _ = sock.send(&p); }
            for s in &ask { if let Some(m) = self.missing.get_mut(s) { m.1 = Some(now); } }
            self.c[8] += ask.len() as u64;
        }
        if self.need_key && now.duration_since(self.last_pli) > Duration::from_millis(500) {
            // RTCP PLI (payload-specific feedback, FMT 1): the 8-byte header is authenticated, the media ssrc encrypted
            let mut header = vec![0x81, 206, 0, 2];
            header.extend(mine.to_be_bytes());
            if let Some(p) = tr.seal(&header, &self.ssrc.to_be_bytes()) { let _ = sock.send(&p); self.c[7] += 1; }
            self.last_pli = now;
        }
        shown
    }

    /// One video packet (RTP header checked by the caller), or with `rtx` a retransmission of one; the newest picture
    /// of the frames it completes, if any.
    fn packet(&mut self, pkt: &[u8], rtx: bool, tr: &Transport, sh: &Shared) -> Option<eframe::egui::ColorImage> {
        self.heard = Instant::now();
        let cc = (pkt[0] & 0x0f) as usize;
        let ext = pkt[0] & 0x10 != 0;
        let header_len = 12 + 4 * cc + if ext { 4 } else { 0 };
        let plain = tr.open(pkt, header_len)?;
        let skip = if ext { 4 * u16::from_be_bytes([pkt[header_len - 2], pkt[header_len - 1]]) as usize } else { 0 };
        // the camera's orientation, when the packet says (phones: on each frame's last packet, or on keyframes)
        if ext && pkt[header_len - 4..header_len - 2] == [0xBE, 0xDE] && let Some(t) = video_orientation(plain.get(..skip).unwrap_or_default()) { self.turns = t; }
        if !rtx && self.c[0] == 0 { // the first packet from this sender, byte for byte where it counts, to compare with what we send
            diag(sh, &format!("video from {}: rtp header {:02x?} extension {:02x?} payload starts {:02x?}", u32::from_be_bytes(pkt[8..12].try_into().ok()?),
                &pkt[..header_len], &plain[..skip.min(plain.len())], &plain[skip.min(plain.len())..(skip + 4).min(plain.len())]));
        }
        // RTP padding (the P bit), as for audio: the official client pads packets, and sends padding-only ones to probe
        // bandwidth; left in, those bytes end up inside the frame and break its DAVE trailer and the decoder
        let pad = if pkt[0] & 0x20 != 0 { plain.last().copied().unwrap_or(0) as usize } else { 0 };
        let mut payload = plain.get(skip..plain.len().saturating_sub(pad))?;
        let seq = if rtx { // the original's sequence number comes first; a padding-only one (bandwidth probing) carries nothing
            if payload.len() < 3 { return None; }
            let original = u16::from_be_bytes([payload[0], payload[1]]);
            payload = &payload[2..];
            original
        } else {
            self.c[0] += 1;
            self.ssrc = u32::from_be_bytes(pkt[8..12].try_into().ok()?);
            // padding only (bandwidth probing) still takes a sequence number: kept, empty, so it isn't taken for a lost packet
            u16::from_be_bytes([pkt[2], pkt[3]])
        };
        if self.ssrc == 0 { return None; } // a retransmission before anything else: nothing to fit it into
        let ext_seq = self.extend(seq);
        if self.next.is_some_and(|n| ext_seq < n) || self.pending.contains_key(&ext_seq) { return None; } // late or twice
        if !rtx {
            let now = Instant::now();
            if let Some((top, _)) = self.top {
                for gap in (top + 1..ext_seq).take(1000) { self.missing.entry(gap).or_insert((now, None)); } // to ask for again
            }
            if self.top.is_none_or(|(t, _)| ext_seq > t) { self.top = Some((ext_seq, seq)); }
        }
        if self.missing.remove(&ext_seq).is_some() && rtx { self.c[9] += 1; } // a hole filled by a retransmission (or just late)
        let marker = pkt[1] & 0x80 != 0;
        // joining: a keyframe (what's needed first) starts with an SPS, a delimiter, or a bundle (STAP-A) led by one
        let starts_frame = payload.first().is_some_and(|b| matches!(b & 0x1f, 7 | 9 | 24));
        self.pending.insert(ext_seq, (marker, payload.to_vec()));
        if self.next.is_none() {
            let from = if starts_frame { ext_seq } else if marker { ext_seq + 1 } else { return None }; // else after a frame's end
            self.pending.retain(|&s, _| s >= from);
            self.missing.retain(|&s, _| s >= from);
            self.next = Some(from);
        }
        self.assemble(sh)
    }

    /// Every frame now whole from `next` on, in order, through DAVE and the decoder; the newest picture.
    fn assemble(&mut self, sh: &Shared) -> Option<eframe::egui::ColorImage> {
        let mut shown = None;
        while let Some(start) = self.next {
            if self.pending.get(&start).is_some_and(|(_, p)| p.is_empty()) { // padding between frames: no frame of its own
                self.pending.remove(&start);
                self.next = Some(start + 1);
                continue;
            }
            let mut end = start;
            loop { // the frame's packets, in a row, up to its marker
                match self.pending.get(&end) {
                    Some((true, _)) => break,
                    Some(_) => end += 1,
                    None => return shown, // not all here yet
                }
            }
            let mut whole = Vec::new();
            for s in start..=end { if let Some((_, p)) = self.pending.remove(&s) { depacketize(&p, &mut whole); } }
            self.next = Some(end + 1);
            self.c[1] += 1;
            if let Some(img) = self.decode(&whole, sh) { shown = Some(img); }
        }
        shown
    }

    /// One whole frame: DAVE, then the decoder (skipped while waiting for a keyframe: it would only show garbage).
    fn decode(&mut self, whole: &[u8], sh: &Shared) -> Option<eframe::egui::ColorImage> {
        let user = sh.users.lock().unwrap().get(&self.ssrc).copied();
        let first = sh.dave.lock().unwrap().decrypt(user.unwrap_or(0), whole);
        let annexb = match first {
            Some(a) => Some(a),
            None if user.is_none() => {
                let r = sh.dave.lock().unwrap().decrypt_unknown(whole);
                r.map(|(u, a)| { sh.users.lock().unwrap().insert(self.ssrc, u); a })
            }
            None => None,
        };
        let Some(annexb) = annexb else { self.c[3] += 1; self.need_key = true; return None };
        if self.need_key {
            if !split_annexb(&annexb).iter().any(|n| n.first().is_some_and(|b| b & 0x1f == 5)) { self.c[5] += 1; return None; }
            self.need_key = false; // a keyframe (IDR): everything after it can be shown again
        }
        let (w, h) = match self.dec.decode(&annexb) {
            Ok(Some(size)) => size,
            Ok(None) => return None,
            Err(e) => {
                // the first few in full, then 1 in 200: what the stream holds that the decoder won't take
                if self.c[4] < 8 || self.c[4] % 200 == 0 {
                    diag(sh, &format!("video decode error #{} after {} shown: {e} | {} bytes, {}", self.c[4], self.c[6], annexb.len(), nal_summary(&annexb)));
                }
                self.c[4] += 1;
                self.need_key = true;
                return None;
            }
        };
        self.c[6] += 1;
        let (pixels, w, h) = rotate_rgba(&self.dec.rgba, w, h, self.turns);
        Some(eframe::egui::ColorImage::from_rgba_unmultiplied([w, h], pixels.as_ref()))
    }
}

/// Discord's id for the camera-orientation header extension (urn:3gpp:video-orientation, "CVO").
const VIDEO_ORIENTATION: u8 = 4;
/// Discord's id for the transport-wide sequence number (transport-wide-cc): what bandwidth feedback refers to.
const TRANSPORT_SEQ: u8 = 5;

/// The value of one-byte header extension `want` in a packet's (decrypted) extension body, if it's there.
fn header_extension(ext: &[u8], want: u8) -> Option<&[u8]> {
    let mut i = 0;
    while i < ext.len() {
        if ext[i] == 0 { i += 1; continue; } // padding
        let (id, len) = (ext[i] >> 4, (ext[i] & 0x0f) as usize + 1);
        if id == 15 { return None; } // reserved: stop
        if id == want { return ext.get(i + 1..i + 1 + len); }
        i += 1 + len;
    }
    None
}

/// A packet's transport-wide sequence number: its RTP header checked, the transport opened (the extension body is
/// encrypted), one-byte extension 5 read. Every packet with one counts, video, audio or padding alike.
fn transport_seq(pkt: &[u8], tr: &Transport) -> Option<u16> {
    if pkt.len() < 12 || pkt[0] & 0x10 == 0 { return None; }
    let header_len = 12 + 4 * (pkt[0] & 0x0f) as usize + 4;
    let plain = tr.open(pkt, header_len)?;
    if pkt.get(header_len - 4..header_len - 2) != Some(&[0xBE, 0xDE][..]) { return None; }
    let skip = 4 * u16::from_be_bytes([pkt[header_len - 2], pkt[header_len - 1]]) as usize;
    header_extension(plain.get(..skip)?, TRANSPORT_SEQ).filter(|v| v.len() == 2).map(|v| u16::from_be_bytes([v[0], v[1]]))
}

/// Transport-wide congestion-control feedback (RTCP 205 format 15, draft-holmer-rmcat-transport-wide-cc-extensions):
/// which packets arrived and when, so Discord's server can tell how much this connection carries. Without it, it
/// assumes little and sends a viewer a low-bitrate, low-frame-rate stream.
struct Twcc {
    start: Instant,
    arrived: std::collections::BTreeMap<u64, i64>, // extended transport sequence number -> arrival (µs since start)
    top: Option<(u64, u16)>,                       // the highest so far, extended and as sent
    next: Option<u64>,                             // the first not reported yet
    count: u8,                                     // feedback packets sent (it wraps)
}

impl Twcc {
    fn new() -> Self { Twcc { start: Instant::now(), arrived: Default::default(), top: None, next: None, count: 0 } }

    fn arrived(&mut self, seq: u16, at: Instant) {
        let ext = match self.top {
            None => (1 << 32) + seq as u64,
            Some((t, s)) => t.wrapping_add_signed(seq.wrapping_sub(s) as i16 as i64),
        };
        if self.top.is_none_or(|(t, _)| ext > t) { self.top = Some((ext, seq)); }
        if self.next.is_none() { self.next = Some(ext); }
        if self.next.is_some_and(|n| ext >= n) { self.arrived.insert(ext, at.duration_since(self.start).as_micros() as i64); }
    }

    /// The feedback for everything since the last one (its RTCP header and sender ssrc, then the rest: what
    /// `Transport::seal` wants apart), or None if nothing arrived since.
    fn feedback(&mut self, mine: u32, media: u32) -> Option<(Vec<u8>, Vec<u8>)> {
        let (base, (last, _)) = (self.next?, self.top?);
        let first_at = *self.arrived.range(base..).next()?.1;
        let count = ((last - base + 1) as usize).min(8191 * 8); // statuses covered; anything further waits for the next one
        let reference = first_at.div_euclid(64_000); // 64 ms units, 24 bits
        let mut prev = reference * 64_000;
        let (mut chunks, mut deltas) = (Vec::new(), Vec::new());
        let mut run: Option<(u8, u16)> = None; // (status symbol, run length): run-length chunks only
        let flush = |run: (u8, u16), chunks: &mut Vec<u8>| chunks.extend((((run.0 as u16) << 13) | run.1).to_be_bytes());
        for seq in base..base + count as u64 {
            let symbol = match self.arrived.get(&seq) {
                None => 0, // not received
                Some(&at) => {
                    let d = (at - prev).div_euclid(250); // 250 µs units
                    prev += d * 250;
                    if (0..=255).contains(&d) { deltas.push(d as u8); 1 } // small delta: one byte
                    else { deltas.extend((d.clamp(i16::MIN as i64, i16::MAX as i64) as i16).to_be_bytes()); 2 } // large or negative: two
                }
            };
            run = match run {
                Some((s, n)) if s == symbol && n < 8191 => Some((s, n + 1)),
                Some(r) => { flush(r, &mut chunks); Some((symbol, 1)) }
                None => Some((symbol, 1)),
            };
        }
        if let Some(r) = run { flush(r, &mut chunks); }
        let mut rest = media.to_be_bytes().to_vec();
        rest.extend((base as u16).to_be_bytes());
        rest.extend((count as u16).to_be_bytes());
        rest.extend(&((reference as i32) << 8 | self.count as i32).to_be_bytes()); // 24-bit reference time, then the count
        rest.extend(chunks);
        rest.extend(deltas);
        let pad = (4 - rest.len() % 4) % 4;
        let padded = pad > 0;
        rest.extend(std::iter::repeat_n(0u8, pad.saturating_sub(1)));
        if padded { rest.push(pad as u8); } // RTCP padding: its last byte says how much
        let mut header = vec![if padded { 0xAF } else { 0x8F }, 205];
        header.extend((((8 + rest.len()) / 4 - 1) as u16).to_be_bytes());
        header.extend(mine.to_be_bytes());
        self.count = self.count.wrapping_add(1);
        self.next = Some(base + count as u64);
        self.arrived.retain(|&s, _| s >= base + count as u64);
        Some((header, rest))
    }
}

/// The quarter turns (clockwise) a picture needs to show upright, from a packet's one-byte header extensions (RFC 8285)
/// if they hold the orientation: its low two bits, as WebRTC reads them (0°, 90°, 180°, 270°). Its flip bit is ignored,
/// as WebRTC ignores it.
fn video_orientation(ext: &[u8]) -> Option<u8> {
    header_extension(ext, VIDEO_ORIENTATION).filter(|v| v.len() == 1).map(|v| v[0] & 0x03)
}

/// An RGBA picture turned `turns` quarter turns clockwise, and its new size (the picture as it was for no turn).
fn rotate_rgba(src: &[u8], w: usize, h: usize, turns: u8) -> (std::borrow::Cow<'_, [u8]>, usize, usize) {
    let turns = turns % 4;
    if turns == 0 { return (std::borrow::Cow::Borrowed(src), w, h); }
    let (nw, nh) = if turns == 2 { (w, h) } else { (h, w) };
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match turns { 1 => (h - 1 - y, x), 2 => (w - 1 - x, h - 1 - y), _ => (y, w - 1 - x) };
            out[(ny * nw + nx) * 4..][..4].copy_from_slice(&src[(y * w + x) * 4..][..4]);
        }
    }
    (std::borrow::Cow::Owned(out), nw, nh)
}

/// For the call log: each NAL unit of an Annex B frame: its type, and for an SPS the profile and level, for a slice
/// its type (P, B, I, …) and, for P and B, how many reference pictures it may use.
fn nal_summary(annexb: &[u8]) -> String {
    let mut out = Vec::new();
    for nal in split_annexb(annexb) {
        let Some(&h) = nal.first() else { continue };
        let t = h & 0x1f;
        out.push(match t {
            7 if nal.len() >= 4 => format!("SPS(profile {} constraints {:02x} level {})", nal[1], nal[2], nal[3]),
            1 | 5 => {
                let mut r = Bits(&nal[1..], 0);
                let (_first_mb, kind) = (r.ue(), r.ue().map(|k| ["P", "B", "I", "SP", "SI"][k as usize % 5]));
                format!("{}{}(nal_ref {})", if t == 5 { "IDR-" } else { "" }, kind.unwrap_or("?"), h >> 5)
            }
            _ => format!("nal{t}"),
        });
    }
    out.join(" ")
}

/// The NAL units of an Annex B buffer (3- or 4-byte start codes).
fn split_annexb(b: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 { starts.push(i + 3); i += 3; } else { i += 1; }
    }
    starts.iter().enumerate().map(|(k, &s)| {
        let end = starts.get(k + 1).map_or(b.len(), |&n| n - 3);
        let end = if end > s && b[end - 1] == 0 && starts.get(k + 1).is_some() { end - 1 } else { end }; // a 4-byte start code's extra 0
        &b[s..end.max(s)]
    }).collect()
}

/// Reads H.264's Exp-Golomb numbers (enough for the first fields of a slice header).
struct Bits<'a>(&'a [u8], usize);
impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let b = (*self.0.get(self.1 / 8)? >> (7 - self.1 % 8)) & 1;
        self.1 += 1;
        Some(b as u32)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 { zeros += 1; if zeros > 31 { return None; } }
        let mut v = 0;
        for _ in 0..zeros { v = (v << 1) | self.bit()?; }
        Some((1 << zeros) - 1 + v)
    }
}

/// Watching a Go Live stream: UDP -> VideoIn -> the latest frame for the UI.
fn video_recv_loop(sock: UdpSocket, tr: &Transport, mine: u32, sh: &Shared, slot: &Mutex<Option<eframe::egui::ColorImage>>, ctx: &Context)
    -> Result<(), Box<dyn Error>> {
    let mut video = VideoIn::new()?;
    // the stream's sound (when it has any); no speakers just means watching in silence
    let mut audio = AudioIn::new(sh).map_err(|e| diag(sh, &format!("stream audio: {e}"))).ok();
    sock.set_read_timeout(Some(Duration::from_millis(20)))?; // short: asking again for lost packets can't wait long
    let mut buf = [0u8; 2048];
    let mut udp = 0u64;
    let mut next_log = Instant::now() + Duration::from_secs(5);
    let mut other_types = std::collections::BTreeSet::new(); // payload types we skip, to spot a codec we don't speak
    let show = |img: Option<eframe::egui::ColorImage>| if let Some(img) = img { *slot.lock().unwrap() = Some(img); ctx.request_repaint(); };
    let (mut twcc, mut next_feedback, mut feedbacks) = (Twcc::new(), Instant::now(), 0u64);
    while !sh.stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_log {
            next_log = Instant::now() + Duration::from_secs(5);
            diag(sh, &format!("stream rx: udp={udp} {} bandwidth_feedback={feedbacks} other_pt={other_types:?} | {}", video.counts(), sh.dave.lock().unwrap().summary()));
        }
        show(video.tick(Instant::now(), &sock, tr, sh, mine));
        if Instant::now() >= next_feedback { // what arrived since the last one, ten times a second, as WebRTC reports it
            next_feedback = Instant::now() + Duration::from_millis(100);
            if let Some((header, rest)) = twcc.feedback(mine, video.ssrc) && let Some(p) = tr.seal(&header, &rest) { let _ = sock.send(&p); feedbacks += 1; }
        }
        let Ok(n) = sock.recv(&mut buf) else { continue };
        let pkt = &buf[..n];
        udp += 1;
        if n < 12 || (200..=206).contains(&pkt[1]) { continue; } // RTCP
        if let Some(seq) = transport_seq(pkt, tr) { twcc.arrived(seq, Instant::now()); } // every packet, whatever it carries
        match pkt[1] & 0x7f {
            H264 => show(video.packet(pkt, false, tr, sh)),
            RTX => show(video.packet(pkt, true, tr, sh)),
            0x78 => if let Some(a) = &mut audio && !sh.deafened.load(Ordering::Relaxed) { a.packet(pkt, tr, sh, ctx) },
            pt => { other_types.insert(pt); } // audio, or a codec we don't speak
        }
    }
    Ok(())
}

/// Cameras in a call: the video packets the voice connection gets (handed over by recv_loop, so decoding never holds
/// up the audio), one VideoIn per sender; pictures land in `sh.tiles` under the sender's user id.
fn camera_recv_loop(packets: std::sync::mpsc::Receiver<Vec<u8>>, sock: UdpSocket, tr: &Transport, mine: u32, sh: &Shared, ctx: &Context) {
    let mut senders: HashMap<u32, VideoIn> = HashMap::new();
    let mut next_log = Instant::now() + Duration::from_secs(10);
    while !sh.stop.load(Ordering::Relaxed) {
        senders.retain(|_, v| v.heard.elapsed() < Duration::from_secs(5)); // their camera went off
        let mut pictures: Vec<(u32, eframe::egui::ColorImage)> = Vec::new();
        for (&ssrc, v) in &mut senders { if let Some(img) = v.tick(Instant::now(), &sock, tr, sh, mine) { pictures.push((ssrc, img)); } }
        if Instant::now() >= next_log && !senders.is_empty() {
            next_log = Instant::now() + Duration::from_secs(10);
            for (ssrc, v) in &senders { diag(sh, &format!("camera rx {ssrc}: {}", v.counts())); }
        }
        match packets.recv_timeout(Duration::from_millis(20)) {
            Ok(pkt) => {
                let ssrc = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
                let rtx = pkt[1] & 0x7f == RTX;
                // a retransmission comes on the sender's rtx ssrc (from op 12, else the video one plus one); only for a sender we know
                let target = if rtx { sh.rtx.lock().unwrap().get(&ssrc).copied().unwrap_or_else(|| ssrc.wrapping_sub(1)) } else { ssrc };
                let video = match (rtx, senders.entry(target)) {
                    (_, std::collections::hash_map::Entry::Occupied(e)) => Some(e.into_mut()),
                    (false, std::collections::hash_map::Entry::Vacant(e)) => VideoIn::new().ok().map(|v| e.insert(v)),
                    (true, _) => None,
                };
                if let Some(v) = video && let Some(img) = v.packet(&pkt, rtx, tr, sh) { pictures.push((v.ssrc, img)); }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return, // the call's receiver stopped
        }
        for (ssrc, img) in pictures {
            if let Some(user) = sh.users.lock().unwrap().get(&ssrc).copied() {
                sh.tiles.lock().unwrap().insert(user, (Some(img), Instant::now()));
                ctx.request_repaint();
            }
        }
    }
}

/// Sums everyone's queued audio, one stereo sample at a time; plays silence when nobody talks. What it plays also
/// goes, mixed to mono, into `reference`: the echo canceller takes exactly that back out of the microphone.
/// A jitter buffer: someone starts playing once this much of them is queued (60 ms of stereo), so packets that
/// arrive a little late don't leave gaps. It starts over each time they run dry (they stopped talking, or lag).
const PREBUFFER: usize = RATE as usize * 2 * 60 / 1000;

struct Mix {
    queues: Arc<Mutex<HashMap<u32, VecDeque<f32>>>>,
    reference: Arc<Mutex<VecDeque<f32>>>,
    playing: std::collections::HashSet<u32>, // whose buffer has filled and is being played
    left: Option<f32>, // the left half of the stereo sample being played
    batch: Vec<f32>,   // mono reference, handed over 10 ms at a time to keep locking rare
}

impl Mix {
    fn new(queues: Arc<Mutex<HashMap<u32, VecDeque<f32>>>>, reference: Arc<Mutex<VecDeque<f32>>>) -> Self {
        Mix { queues, reference, playing: Default::default(), left: None, batch: Vec::with_capacity(TEN_MS) }
    }
}

impl Iterator for Mix {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        let mut sum = 0.0;
        for (ssrc, queue) in self.queues.lock().unwrap().iter_mut() {
            if !self.playing.contains(ssrc) {
                // start only on a left sample: queues hold whole stereo pairs, so the channels stay the right way round
                if queue.len() < PREBUFFER || self.left.is_some() { continue; }
                self.playing.insert(*ssrc);
            }
            match queue.pop_front() {
                Some(x) => sum += x,
                None => { self.playing.remove(ssrc); } // ran dry: buffer up again
            }
        }
        let s = sum.clamp(-1.0, 1.0);
        match self.left.take() {
            None => self.left = Some(s),
            Some(l) => {
                self.batch.push((l + s) / 2.0);
                if self.batch.len() == TEN_MS {
                    let mut r = self.reference.lock().unwrap();
                    r.extend(self.batch.drain(..));
                    let extra = r.len().saturating_sub(RATE as usize); // nobody reading (echo cancellation off): keep 1 s
                    r.drain(..extra);
                }
            }
        }
        Some(s)
    }
}

impl rodio::Source for Mix {
    fn current_span_len(&self) -> Option<usize> { None }
    fn channels(&self) -> rodio::ChannelCount { NonZero::new(2).unwrap() }
    fn sample_rate(&self) -> rodio::SampleRate { NonZero::new(RATE).unwrap() }
    fn total_duration(&self) -> Option<Duration> { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pseudo-random noise in [-0.5, 0.5), the same every run.
    fn noise(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (*seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
    }

    fn energy(s: &[f32]) -> f64 { s.iter().map(|&x| (x as f64) * (x as f64)).sum() }

    /// A simulated room: what the speakers play comes back into the mic 30 ms later, quieter and smeared. Once AEC3
    /// has settled, most of that echo is gone; and with nobody else talking, our own voice passes almost untouched.
    #[test]
    fn echo_is_removed_and_our_voice_kept() {
        let mut seed = 7;
        let far: Vec<f32> = (0..RATE as usize * 8).map(|i| noise(&mut seed) * if i / 24_000 % 2 == 0 { 0.6 } else { 0.15 }).collect();
        let delay = RATE as usize * 30 / 1000;
        let heard = |i: usize| if i >= delay { far[i - delay] } else { 0.0 };
        let reference: Arc<Mutex<VecDeque<f32>>> = Arc::default();
        let mut echo = Echo::new(reference.clone());
        let (mut before, mut after) = (0.0, 0.0);
        for (f, played) in far.chunks_exact(FRAME).enumerate() {
            reference.lock().unwrap().extend(played); // what Mix does as it plays
            let start = f * FRAME;
            let mut frame = [0f32; FRAME];
            for (k, s) in frame.iter_mut().enumerate() { *s = 0.5 * heard(start + k) + 0.2 * heard((start + k).saturating_sub(48)); }
            let mic = frame;
            echo.process(&mut frame);
            if start >= RATE as usize * 5 { before += energy(&mic); after += energy(&frame); } // the last 3 s
        }
        let removed = 10.0 * (before / after.max(1e-12)).log10();
        assert!(removed > 20.0, "only {removed:.1} dB of echo removed");

        let reference: Arc<Mutex<VecDeque<f32>>> = Arc::default();
        let mut echo = Echo::new(reference.clone());
        let (mut before, mut after) = (0.0, 0.0);
        for f in 0..150 { // 3 s of us talking (a 300 Hz tone) while the speakers play silence
            reference.lock().unwrap().extend([0.0; FRAME]);
            let mut frame = [0f32; FRAME];
            for (k, s) in frame.iter_mut().enumerate() { *s = 0.3 * (2.0 * std::f32::consts::PI * 300.0 * (f * FRAME + k) as f32 / RATE as f32).sin(); }
            let mic = frame;
            echo.process(&mut frame);
            if f >= 100 { before += energy(&mic); after += energy(&frame); }
        }
        let kept = 10.0 * (after / before).log10();
        assert!(kept > -3.0, "our own voice lost {:.1} dB", -kept);
    }

    /// The mixer hands what it plays, mixed to mono, to the echo canceller.
    #[test]
    fn mix_feeds_the_echo_reference() {
        let (queues, reference): (Arc<Mutex<HashMap<u32, VecDeque<f32>>>>, Arc<Mutex<VecDeque<f32>>>) = Default::default();
        queues.lock().unwrap().insert(1, (0..PREBUFFER).map(|i| if i % 2 == 0 { 0.2 } else { 0.4 }).collect()); // stereo: L 0.2, R 0.4
        let played: Vec<f32> = Mix::new(queues, reference.clone()).take(PREBUFFER).collect();
        assert_eq!(played[..2], [0.2, 0.4]);
        let r = reference.lock().unwrap();
        assert_eq!(r.len(), PREBUFFER / 2);
        assert!(r.iter().all(|&m| (m - 0.3).abs() < 1e-6));
    }

    /// Someone plays once 60 ms of them is queued, starting on the left channel, and buffers up again when dry.
    #[test]
    fn jitter_buffer() {
        let queues: Arc<Mutex<HashMap<u32, VecDeque<f32>>>> = Default::default();
        let mut mix = Mix::new(queues.clone(), Default::default());
        let pairs = |n: usize| (0..n).flat_map(|_| [0.1, 0.9]).collect::<VecDeque<f32>>(); // L 0.1, R 0.9
        queues.lock().unwrap().insert(1, pairs(PREBUFFER / 2 - 1)); // just short of 60 ms
        assert!(mix.by_ref().take(10).all(|s| s == 0.0)); // waits
        assert_eq!(mix.next(), Some(0.0)); // an odd sample: the right channel of silence
        queues.lock().unwrap().get_mut(&1).unwrap().extend([0.1, 0.9]); // now 60 ms
        assert_eq!(mix.next(), Some(0.0)); // still on a right sample: not yet
        assert_eq!(mix.by_ref().take(4).collect::<Vec<_>>(), [0.1, 0.9, 0.1, 0.9]); // plays, the right way round
        assert_eq!(mix.by_ref().take(PREBUFFER - 4).filter(|&s| s != 0.0).count(), PREBUFFER - 4); // all of it
        assert!(mix.by_ref().take(4).all(|s| s == 0.0)); // dry
        queues.lock().unwrap().get_mut(&1).unwrap().extend([0.1, 0.9]);
        assert!(mix.by_ref().take(4).all(|s| s == 0.0)); // a little arriving doesn't restart it: buffering again
    }

    #[test]
    fn delimited_frames_keep_decoding() {
        // the official client's frames: each led by an access unit delimiter (NAL 9), through the decoder VideoIn uses
        let (w, h) = (640, 360);
        let mut enc = crate::encode::H264::new(w, h, 60, 4_000_000, true).unwrap();
        let mut dec = crate::encode::H264Decoder::new().unwrap();
        let (mut rgba, mut yuv, mut shown) = (vec![0u8; w * h * 4], crate::encode::Yuv::default(), 0);
        for i in 0..90usize {
            for (k, px) in rgba.chunks_mut(4).enumerate() { // something that changes a lot every frame
                let v = ((k * 7 + i * 13) ^ (k / w * 3)) as u8;
                px.copy_from_slice(&[v, v.wrapping_mul(3), v.wrapping_add(i as u8), 255]);
            }
            yuv.from_rgba(&rgba, w, h);
            let au = enc.encode(&yuv, i == 0).unwrap();
            if au.is_empty() { continue; }
            let f = [&[0, 0, 0, 1, 0x09, 0xf0][..], &au].concat(); // the delimiter first
            if dec.decode(&f).unwrap_or_else(|e| panic!("frame {i}: {e}")).is_some() { shown += 1; }
        }
        assert!(shown >= 85, "{shown} of 90 shown");
    }

    #[test]
    fn phone_cameras_turn_upright() {
        // the official client's extensions as logged (ids 3, 2, 5), and the same with an orientation of 90° (id 4, one byte)
        let logged = [0x32, 0x5d, 0x0a, 0x28, 0x22, 0x00, 0x41, 0xbe, 0x51, 0x00, 0x00, 0x00];
        assert_eq!(video_orientation(&logged), None);
        assert_eq!(video_orientation(&[0x22, 0, 0x41, 0xbe, 0x40, 0x01, 0, 0]), Some(1));
        assert_eq!(video_orientation(&[0x40, 0x07]), Some(3)); // the flip bit (4) left out
        // a 3×2 picture of numbered pixels: 1 2 3 / 4 5 6
        let px = |v: &[u8]| v.iter().flat_map(|&n| [n, 0, 0, 255]).collect::<Vec<u8>>();
        let pic = px(&[1, 2, 3, 4, 5, 6]);
        let firsts = |(p, w, h): (std::borrow::Cow<[u8]>, usize, usize)| (p.chunks(4).map(|c| c[0]).collect::<Vec<_>>(), w, h);
        assert_eq!(firsts(rotate_rgba(&pic, 3, 2, 0)), (vec![1, 2, 3, 4, 5, 6], 3, 2));
        assert_eq!(firsts(rotate_rgba(&pic, 3, 2, 1)), (vec![4, 1, 5, 2, 6, 3], 2, 3)); // clockwise: 4 1 / 5 2 / 6 3
        assert_eq!(firsts(rotate_rgba(&pic, 3, 2, 2)), (vec![6, 5, 4, 3, 2, 1], 3, 2));
        assert_eq!(firsts(rotate_rgba(&pic, 3, 2, 3)), (vec![3, 6, 2, 5, 1, 4], 2, 3)); // counter-clockwise: 3 6 / 2 5 / 1 4
    }

    #[test]
    fn nal_summaries() {
        // SPS (High 100, level 4.2), then an IDR I slice (first_mb 0 = "1", slice_type 7 = "0001000"), then a B slice (1)
        let f = [0, 0, 0, 1, 0x67, 100, 0, 42, 0xff, 0, 0, 1, 0x65, 0b1000_1000, 0, 0, 0, 1, 0x41, 0b1010_0000];
        assert_eq!(nal_summary(&f), "SPS(profile 100 constraints 00 level 42) IDR-I(nal_ref 3) B(nal_ref 2)");
    }

    #[test]
    fn keyframe_requests_found() {
        let rr = [0x81, 201, 0, 1, 0, 0, 0, 9]; // a receiver report, 8 bytes
        let pli = [0x81, 206, 0, 2, 0, 0, 0, 9, 0, 0, 0, 7];
        let nack = [0x81, 205, 0, 2, 0, 0, 0, 9, 0, 0, 0, 7];
        assert!(rtcp_asks_for_keyframe(&pli));
        assert!(rtcp_asks_for_keyframe(&[&rr[..], &pli].concat())); // inside a compound packet
        assert!(!rtcp_asks_for_keyframe(&[&rr[..], &nack].concat()));
        assert!(rtcp_asks_for_keyframe(&[0x84, 206, 0, 4, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 7, 1, 0, 0, 0])); // FIR
    }

    #[test]
    fn packet_gaps() {
        assert_eq!(lost_before(None, 7), Some(0)); // first packet
        assert_eq!(lost_before(Some(7), 8), Some(0)); // next in line
        assert_eq!(lost_before(Some(7), 10), Some(2)); // two lost: fill in
        assert_eq!(lost_before(Some(65_535), 1), Some(1)); // across the wrap
        assert_eq!(lost_before(Some(7), 7), None); // repeated
        assert_eq!(lost_before(Some(7), 5), None); // late
        assert_eq!(lost_before(Some(0), 65_534), None); // late, across the wrap
        assert_eq!(lost_before(Some(7), 30), Some(0)); // too far to fill: carry on
        assert_eq!(lost_before(Some(30_000), 7), Some(0)); // a new stream: carry on, don't wait for it to catch up
    }

    /// Needs a camera: cargo test --release camera_ -- --ignored --nocapture
    #[test]
    #[ignore]
    fn camera_gives_pictures() {
        let mut cam = open_camera().unwrap();
        let start = Instant::now();
        for _ in 0..10 {
            let rgb = cam.frame().unwrap().decode_image::<nokhwa::pixel_format::RgbFormat>().unwrap();
            assert!(rgb.width() > 0 && rgb.height() > 0);
        }
        println!("camera: {} at {:.0} fps", cam.camera_format(), 10.0 / start.elapsed().as_secs_f64());
    }

    /// Needs a real microphone: cargo test --release mic_ -- --ignored
    #[test]
    #[ignore]
    fn mic_delivers_a_second_of_audio() {
        let mut mic = rodio::source::UniformSourceIterator::new(Mic::open("", Arc::default()).unwrap(), NonZero::new(1).unwrap(), NonZero::new(RATE).unwrap());
        let start = Instant::now();
        let n = mic.by_ref().take(RATE as usize).count();
        assert_eq!(n, RATE as usize);
        assert!(start.elapsed() < Duration::from_secs(3), "took {:?}", start.elapsed()); // real time, not stalled
    }

    #[test]
    fn h264_rtp_round_trip() {
        let big: Vec<u8> = std::iter::once(0x65).chain((0..3000).map(|i| (i % 251) as u8 + 1)).collect(); // IDR slice, no zero bytes
        let frame = [&[0, 0, 0, 1, 0x67, 7, 7][..], &[0, 0, 0, 1], &big].concat();
        let packets = packetize(&frame);
        assert!(packets.len() > 3 && packets.iter().all(|p| p.len() <= MTU));
        assert_eq!(packets[1][0] & 0x1F, 28); // FU-A
        let mut back = Vec::new();
        for p in &packets { depacketize(p, &mut back); }
        assert_eq!(back, frame);
        assert_eq!(fit_even(1920, 1080, (1280, 720)), (1280, 720));
        assert_eq!(fit_even(3840, 2160, (1920, 1080)), (1920, 1080)); // a 4K screen, sent at 1080p
        assert_eq!(fit_even(2560, 1080, (1280, 720)), (1280, 540));
        let mut out = Vec::new();
        scale_nearest(&[1, 2, 3, 4, 5, 6, 7, 8], 2, 1, 1, 1, &mut out);
        assert_eq!(out, [1, 2, 3, 4]);
    }

    /// A call's state for tests: user 1, with test keys for themselves, sending from ssrc 77.
    fn test_shared() -> Shared {
        let mut dave = crate::dave::Dave::new(1, 2).unwrap();
        dave.test_keys(1);
        Shared { stop: Arc::default(), muted: Arc::default(), deafened: Arc::default(), speaking: Arc::default(), dave: Arc::new(Mutex::new(dave)),
            users: Arc::new(Mutex::new(HashMap::from([(77, 1)]))), rtx: Arc::default(), gate: Arc::default(), volumes: Arc::default(),
            gains: Default::default(), echo: Arc::default(), reference: Arc::default(), camera: Arc::default(), camera_key: Arc::default(),
            tiles: Arc::default(), devices: Default::default(), stats: Arc::default(), tx: std::sync::mpsc::channel().0 }
    }

    /// A camera (or screen) frame the way video_send_loop sends it, through VideoIn the way a call receives it: a picture,
    /// and after a lost packet, none until a keyframe (and a keyframe request in the meantime).
    #[test]
    fn video_in_rebuilds_pictures() {
        use openh264::encoder::{Encoder, EncoderConfig, UsageType};
        use openh264::formats::{RgbaSliceU8, YUVBuffer};
        let (sh, tr) = (test_shared(), Transport::new("aead_aes256_gcm_rtpsize", &[9; 32]).unwrap());
        let (w, h) = (320, 240);
        let rgba: Vec<u8> = (0..w * h).flat_map(|_| [40u8, 40, 200, 255]).collect(); // blue
        let mut enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), EncoderConfig::new().usage_type(UsageType::CameraVideoRealTime)).unwrap();
        let frame = |enc: &mut Encoder| {
            let annexb = enc.encode(&YUVBuffer::from_rgb_source(RgbaSliceU8::new(&rgba, (w, h)))).unwrap().to_vec();
            sh.dave.lock().unwrap().encrypt_h264(&annexb).unwrap()
        };
        let (mut seq, mut video) = (0u16, VideoIn::new().unwrap());
        let first = video_rtp(&frame(&mut enc), &mut seq, 0, 77, &tr);
        let pictures: Vec<_> = first.iter().filter_map(|p| video.packet(p, false, &tr, &sh)).collect();
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].size, [w, h]);
        assert!(pictures[0].pixels[0].b() > 150); // still blue
        let _lost = video_rtp(&frame(&mut enc), &mut seq, 3000, 77, &tr); // never arrives, not even when asked for again
        let after = video_rtp(&frame(&mut enc), &mut seq, 6000, 77, &tr); // depends on the lost one
        assert!(after.iter().all(|p| video.packet(p, false, &tr, &sh).is_none()));
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(sock.local_addr().unwrap()).unwrap();
        let now = Instant::now();
        assert!(video.tick(now, &sock, &tr, &sh, 5).is_none());
        assert!(video.c[8] > 0 && video.c[7] == 0); // asked for again (NACK); no keyframe asked for yet
        assert!(video.tick(now + GIVE_UP + Duration::from_millis(50), &sock, &tr, &sh, 5).is_none()); // waited long enough
        assert_eq!((video.c[2], video.c[7]), (1, 1)); // that frame given up, a keyframe asked for (PLI)
        let mut later = video_rtp(&frame(&mut enc), &mut seq, 9000, 77, &tr); // a P-frame: would show garbage, so skipped
        enc.force_intra_frame();
        later.extend(video_rtp(&frame(&mut enc), &mut seq, 12000, 77, &tr)); // the keyframe asked for
        let pictures: Vec<_> = later.iter().filter_map(|p| video.packet(p, false, &tr, &sh)).collect();
        assert_eq!((pictures.len(), video.c[5]), (1, 1)); // the keyframe shows; the frame before it was skipped

        // the official client's way: padded packets (P bit), and a padding-only one in front (bandwidth probing)
        let mut enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), EncoderConfig::new().usage_type(UsageType::CameraVideoRealTime)).unwrap();
        let annexb = enc.encode(&YUVBuffer::from_rgb_source(RgbaSliceU8::new(&rgba, (w, h)))).unwrap().to_vec();
        let mut seq = 100u16;
        let packets = video_rtp(&sh.dave.lock().unwrap().encrypt_h264(&annexb).unwrap(), &mut seq, 9000, 77, &tr);
        let repad = |p: &[u8], seq: u16, marker: bool, keep_payload: bool| {
            let hl = 12 + 4 * (p[0] & 0x0f) as usize + if p[0] & 0x10 != 0 { 4 } else { 0 };
            let skip = if p[0] & 0x10 != 0 { 4 * u16::from_be_bytes([p[hl - 2], p[hl - 1]]) as usize } else { 0 };
            let mut plain = tr.open(p, hl).unwrap();
            if !keep_payload { plain.truncate(skip); } // extension only: nothing but padding follows
            plain.extend([0, 0, 0, 4]); // 4 bytes of padding, the last one saying so
            let mut head = p[..hl].to_vec();
            head[0] |= 0x20;
            head[1] = if marker { head[1] | 0x80 } else { head[1] & 0x7f };
            head[2..4].copy_from_slice(&seq.to_be_bytes());
            tr.seal(&head, &plain).unwrap()
        };
        let mut sent = vec![repad(&packets[0], 99, false, false)]; // the probe, just before the frame
        for (i, p) in packets.iter().enumerate() { sent.push(repad(p, 100 + i as u16, i + 1 == packets.len(), true)); }
        let mut video = VideoIn::new().unwrap();
        let pictures: Vec<_> = sent.iter().filter_map(|p| video.packet(p, false, &tr, &sh)).collect();
        assert_eq!((pictures.len(), video.c[3], video.c[4]), (1, 0, 0)); // a picture; no DAVE or decoder failures

        // video arriving before op 12 maps its ssrc: decrypt_unknown identifies user 99 and remembers ssrc 88 -> 99
        let mut sender99 = crate::dave::Dave::new(99, 2).unwrap();
        sender99.test_keys(99);
        sh.dave.lock().unwrap().test_keys(99);
        sh.dave.lock().unwrap().version = 1;
        let unknown_pkts = video_rtp(&sender99.encrypt_h264(&annexb).unwrap(), &mut seq, 12000, 88, &tr);
        let mut video = VideoIn::new().unwrap();
        assert_eq!(unknown_pkts.iter().filter_map(|p| video.packet(p, false, &tr, &sh)).count(), 1);
        assert_eq!(sh.users.lock().unwrap().get(&88), Some(&99));
    }

    /// A keyframe's packets leave spread out at the rate, not all at once; a small frame isn't held back at all.
    #[test]
    fn bandwidth_feedback_says_what_arrived_when() {
        let mut t = Twcc::new();
        let t0 = t.start;
        // across the sequence wrap: 65534, 65535, 0 arrive (1 ms apart), 1 is lost, 2 comes 30 ms later
        for (seq, ms) in [(65534u16, 70u64), (65535, 71), (0, 72), (2, 102)] { t.arrived(seq, t0 + Duration::from_millis(ms)); }
        let (header, rest) = t.feedback(7, 9).unwrap();
        let p = [header, rest].concat();
        assert_eq!(p.len() % 4, 0);
        assert_eq!((p[0] & 0x1f, p[1]), (15, 205)); // transport-wide cc feedback
        assert_eq!(u16::from_be_bytes([p[2], p[3]]) as usize, p.len() / 4 - 1); // RTCP length
        assert_eq!((u32::from_be_bytes(p[4..8].try_into().unwrap()), u32::from_be_bytes(p[8..12].try_into().unwrap())), (7, 9));
        let (base, count) = (u16::from_be_bytes([p[12], p[13]]), u16::from_be_bytes([p[14], p[15]]));
        assert_eq!((base, count), (65534, 5));
        let reference = i32::from_be_bytes(p[16..20].try_into().unwrap()) >> 8; // 64 ms units
        assert_eq!((reference, p[19]), (1, 0)); // 70 ms -> 64 ms; the first feedback
        // run-length chunks: 3 received (small), 1 lost, 1 received (small); then a byte of 250 µs per arrival
        let chunk = |i: usize| u16::from_be_bytes([p[20 + 2 * i], p[21 + 2 * i]]);
        assert_eq!([chunk(0), chunk(1), chunk(2)], [1 << 13 | 3, 1, 1 << 13 | 1]);
        assert_eq!(&p[26..30], &[24, 4, 4, 120]); // 70-64 = 6 ms = 24; then 1, 1 and 30 ms
        assert!(t.feedback(7, 9).is_none()); // all reported
        t.arrived(3, t0 + Duration::from_millis(110));
        let (_, rest) = t.feedback(7, 9).unwrap();
        assert_eq!((u16::from_be_bytes([rest[4], rest[5]]), u16::from_be_bytes([rest[6], rest[7]]), rest[11]), (3, 1, 1)); // from 3 on; the second
        // a packet's number, read from what Discord sends: the logged extensions (3, 2, then 5 with 0x1234)
        assert_eq!(header_extension(&[0x32, 0x5d, 0x0a, 0x28, 0x22, 0x00, 0x41, 0xbe, 0x51, 0x12, 0x34, 0x00], TRANSPORT_SEQ), Some(&[0x12, 0x34][..]));
    }

    #[test]
    fn pacer_spreads_keyframes() {
        let t0 = Instant::now();
        let mut p = Pacer { next: t0 };
        let bps = 9_600_000; // 1200-byte packets: one per millisecond
        let slots: Vec<Duration> = (0..100).map(|_| p.slot(t0, 1200, bps) - t0).collect();
        assert!(slots[..5].iter().all(|d| d.is_zero())); // within the 5 ms burst: at once
        assert!(slots[99] >= Duration::from_millis(94) && slots[99] <= Duration::from_millis(96), "{:?}", slots[99]);
        assert!(slots.windows(2).all(|w| w[1] >= w[0])); // in order
        let later = t0 + Duration::from_secs(1); // idle since: the next small frame goes straight out
        assert_eq!(p.slot(later, 1200, bps), later);
    }

    /// The network's usual trouble, as WebRTC handles it: packets out of order still make the frame; a lost one is asked
    /// for again (NACK) and taken from its retransmission (RTX: another ssrc, the original's number first), with no
    /// keyframe needed and nothing skipped.
    #[test]
    fn video_in_recovers_lost_packets() {
        use openh264::encoder::{Encoder, EncoderConfig, UsageType};
        use openh264::formats::{RgbaSliceU8, YUVBuffer};
        let (sh, tr) = (test_shared(), Transport::new("aead_aes256_gcm_rtpsize", &[9; 32]).unwrap());
        let (w, h) = (320, 240);
        // noise never fits a bitrate: rate control off, so no frame is skipped and every one really is sent
        let cfg = EncoderConfig::new().usage_type(UsageType::CameraVideoRealTime).rate_control_mode(openh264::encoder::RateControlMode::Off);
        let mut enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg).unwrap();
        let mut noise = 1u32;
        let mut frame = |enc: &mut Encoder| { // noise: many packets a frame
            let rgba: Vec<u8> = (0..w * h * 4).map(|_| { noise ^= noise << 13; noise ^= noise >> 17; noise ^= noise << 5; noise as u8 }).collect();
            let annexb = enc.encode(&YUVBuffer::from_rgb_source(RgbaSliceU8::new(&rgba, (w, h)))).unwrap().to_vec();
            sh.dave.lock().unwrap().encrypt_h264(&annexb).unwrap()
        };
        let rtx_of = |p: &[u8], rtx_seq: u16| { // what the server sends when asked: the same packet, re-wrapped
            let hl = 12 + 4 * (p[0] & 0x0f) as usize + if p[0] & 0x10 != 0 { 4 } else { 0 };
            let skip = if p[0] & 0x10 != 0 { 4 * u16::from_be_bytes([p[hl - 2], p[hl - 1]]) as usize } else { 0 };
            let plain = tr.open(p, hl).unwrap();
            let body = [&plain[..skip], &p[2..4], &plain[skip..]].concat(); // the original sequence number, then its payload
            let mut head = p[..hl].to_vec();
            head[1] = (p[1] & 0x80) | RTX;
            head[2..4].copy_from_slice(&rtx_seq.to_be_bytes());
            head[8..12].copy_from_slice(&78u32.to_be_bytes());
            tr.seal(&head, &body).unwrap()
        };
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(sock.local_addr().unwrap()).unwrap();
        let (mut seq, mut video) = (65_500u16, VideoIn::new().unwrap()); // crosses 65535 on the way
        let key = video_rtp(&frame(&mut enc), &mut seq, 0, 77, &tr);
        assert!(key.len() > 5);
        assert_eq!(key.iter().filter_map(|p| video.packet(p, false, &tr, &sh)).count(), 1);
        // out of order: backwards
        let b = video_rtp(&frame(&mut enc), &mut seq, 1500, 77, &tr);
        let shown_b = b.iter().rev().filter_map(|p| video.packet(p, false, &tr, &sh)).count();
        assert_eq!(shown_b, 1, "{} next={:?} pending={} missing={:?}", video.counts(), video.next, video.pending.len(), video.missing.keys().collect::<Vec<_>>());
        // one lost: nothing yet, asked for again, then its retransmission completes the frame
        let c = video_rtp(&frame(&mut enc), &mut seq, 3000, 77, &tr);
        assert!(c.len() > 3);
        assert!(c.iter().enumerate().filter(|(i, _)| *i != 2).all(|(_, p)| video.packet(p, false, &tr, &sh).is_none()));
        assert!(video.tick(Instant::now(), &sock, &tr, &sh, 5).is_none());
        assert_eq!(video.c[8], 1); // that one packet asked for
        let picture = video.packet(&rtx_of(&c[2], 7), true, &tr, &sh).expect("the frame, once the lost packet is back");
        assert_eq!(picture.size, [w, h]);
        // and the next frame goes on as normal: nothing lost, skipped, failed, or asked for as a keyframe
        let d = video_rtp(&frame(&mut enc), &mut seq, 4500, 77, &tr);
        assert_eq!(d.iter().filter_map(|p| video.packet(p, false, &tr, &sh)).count(), 1);
        assert_eq!((video.c[2], video.c[3], video.c[4], video.c[5], video.c[7], video.c[9]), (0, 0, 0, 0, 0, 1), "{}", video.counts());
        assert!(video.missing.is_empty() && video.pending.is_empty());
    }

    /// The whole screen-share path minus the network: encode, DAVE, RTP and back, then decode.
    #[test]
    fn video_pipeline() {
        use openh264::encoder::{Encoder, EncoderConfig, UsageType};
        use openh264::formats::{RgbaSliceU8, YUVBuffer, YUVSource};
        let (w, h) = (320, 240);
        let rgba: Vec<u8> = (0..w * h).flat_map(|_| [200u8, 40, 40, 255]).collect(); // a red screen
        let cfg = EncoderConfig::new().usage_type(UsageType::ScreenContentRealTime);
        let mut enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg).unwrap();
        let annexb = enc.encode(&YUVBuffer::from_rgb_source(RgbaSliceU8::new(&rgba, (w, h)))).unwrap().to_vec();
        let mut dave = crate::dave::Dave::new(1, 2).unwrap();
        dave.test_keys(1);
        let sent = dave.encrypt_h264(&annexb).unwrap();
        assert_ne!(sent, annexb);
        let mut received = Vec::new();
        for p in packetize(&sent) { depacketize(&p, &mut received); }
        let plain = dave.decrypt(1, &received).unwrap();
        let mut dec = openh264::decoder::Decoder::new().unwrap();
        let yuv = dec.decode(&plain).unwrap().expect("a picture");
        assert_eq!(yuv.dimensions(), (w, h));
        let mut out = vec![0u8; w * h * 4];
        yuv.write_rgba8(&mut out);
        assert!(out[0] > 150 && out[1] < 100); // still red
    }

    /// `cargo test --release window_capture -- --ignored --nocapture`: how fast one window can be grabbed.
    #[test]
    #[ignore]
    fn window_capture_speed() {
        let me = std::process::id();
        let w = xcap::Window::all().unwrap().into_iter()
            .find(|w| w.pid().ok() != Some(me) && !w.is_minimized().unwrap_or(true) && w.width().unwrap_or(0) > 300 && !w.title().unwrap_or_default().is_empty()).unwrap();
        let title = w.title().unwrap();
        let (mut grab, _) = screen_grabber(&Share { source: Source::Window { id: w.id().unwrap(), pid: w.pid().unwrap(), title: title.clone() }, ..Default::default() }).unwrap();
        let t = Instant::now();
        let mut size = None;
        for _ in 0..20 { if let Some((_, sw, sh_)) = grab().unwrap() { size = Some((sw, sh_)); } }
        println!("window {title:?} {size:?}: {:?} per grab", t.elapsed() / 20);
    }

    /// `cargo test --release capture_speed -- --ignored --nocapture`: the screen-share pipeline on the primary screen
    /// (recorder, scale to 1080p, YUV, encode) as fast as it goes, timed per step.
    #[test]
    #[ignore]
    fn capture_speed() {
        let monitor = xcap::Monitor::all().unwrap().into_iter().find(|m| m.is_primary().unwrap_or(false)).unwrap();
        let (mut grab, _) = screen_grabber(&Share { source: Source::Display(monitor.id().unwrap()), ..Default::default() }).unwrap();
        let (mut scaled, mut yuv, mut enc) = (Vec::new(), crate::encode::Yuv::default(), None);
        let (t, mut n) = (Instant::now(), 0u32);
        let (mut capture, mut prep, mut encode) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
        while n < 120 && t.elapsed() < Duration::from_secs(10) {
            let s = Instant::now();
            let Some((raw, sw, sh_)) = grab().unwrap() else { continue };
            capture += s.elapsed();
            let s = Instant::now();
            let (w, h) = fit_even(sw, sh_, SCREEN);
            scale_nearest(&raw, sw, sh_, w, h, &mut scaled);
            yuv.from_rgba(&scaled, w, h);
            prep += s.elapsed();
            let s = Instant::now();
            enc.get_or_insert_with(|| crate::encode::H264::new(w, h, 60, 8_000_000, true).unwrap()).encode(&yuv, n == 0).unwrap();
            encode += s.elapsed();
            n += 1;
        }
        let n = n.max(1);
        println!("{} frames ({}): capture {:?}, scale + YUV {:?}, encode {:?} per frame", n, enc.map_or("-", |e| e.which()),
            capture / n, prep / n, encode / n);
    }

    #[test]
    fn transport_round_trip() {
        for mode in ["aead_aes256_gcm_rtpsize", "aead_xchacha20_poly1305_rtpsize"] {
            let t = Transport::new(mode, &[3; 32]).unwrap();
            let header = [0x80, 0x78, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
            let pkt = t.seal(&header, b"frame").unwrap();
            assert_eq!(&pkt[..12], &header);
            assert_eq!(&pkt[pkt.len() - 4..], &0u32.to_be_bytes());
            assert_eq!(t.open(&pkt, 12).unwrap(), b"frame");
            let next = t.seal(&header, b"frame").unwrap(); // whoever sends next on the connection: a fresh nonce
            assert_eq!(&next[next.len() - 4..], &1u32.to_be_bytes());
            // truncated RTP packets with extension flag and 0xBE 0xDE must return None, never panic
            assert_eq!(transport_seq(&[0x90, 101, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xBE, 0xDE], &t), None);
        }
    }

    #[cfg(windows)]
    #[test]
    fn dxgi_surface_and_rotation() {
        use windows::Win32::Graphics::Dxgi::Common::*;
        // 2x2 BGRA with RowPitch = 12 (4 bytes of row padding)
        let bgra = [
            10, 20, 30, 0,  40, 50, 60, 0,  99, 99, 99, 99,
            70, 80, 90, 0, 100, 110, 120, 0, 88, 88, 88, 88,
        ];
        assert_eq!(dxgi::convert_surface(&bgra, 12, 2, 2, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap(),
            [30, 20, 10, 255, 60, 50, 40, 255, 90, 80, 70, 255, 120, 110, 100, 255]);
        // 1x1 10-bit R10G10B10A2: R=1023 (255), G=512 (128), B=0 (0)
        let ten_bit = (1023u32 | (512u32 << 10)).to_le_bytes();
        assert_eq!(dxgi::convert_surface(&ten_bit, 4, 1, 1, DXGI_FORMAT_R10G10B10A2_UNORM).unwrap(), [255, 128, 0, 255]);
        assert!(dxgi::convert_surface(&ten_bit, 4, 1, 1, DXGI_FORMAT_R16G16B16A16_FLOAT).is_err());
        assert_eq!(dxgi::rotation_turns(DXGI_MODE_ROTATION_IDENTITY), 0);
        assert_eq!(dxgi::rotation_turns(DXGI_MODE_ROTATION_ROTATE90), 3);
        assert_eq!(dxgi::rotation_turns(DXGI_MODE_ROTATION_ROTATE180), 2);
        assert_eq!(dxgi::rotation_turns(DXGI_MODE_ROTATION_ROTATE270), 1);
    }

    /// Needs desktop access: `cargo test --release dxgi_reopen_monitors -- --ignored --nocapture`
    /// Verifies stopping and restarting DXGI capture across every monitor never hits E_INVALIDARG (0x80070057).
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn dxgi_reopen_monitors() {
        let monitors = xcap::Monitor::all().unwrap();
        assert!(!monitors.is_empty());
        for round in 0..2 {
            for m in &monitors {
                let mut cap = dxgi::Capture::open(m.clone()).unwrap_or_else(|e| panic!("round {round} monitor {:?}: {e}", m.id()));
                let frame = cap.grab().unwrap();
                println!("round {round} monitor {:?}: frame {:?}", m.id(), frame.map(|(_, w, h)| (w, h)));
                drop(cap);
            }
        }
    }
}
