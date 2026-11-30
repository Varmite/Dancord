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
}

/// Screen sharing: send our screen, or watch someone's (the latest decoded frame lands in the slot).
pub enum Video {
    Send,
    Watch(Arc<Mutex<Option<eframe::egui::ColorImage>>>),
}

const H264: u8 = 101; // RTP payload types Discord uses (101 H.264, 102 its retransmissions, 120 Opus)
const VIDEO_W: usize = 1280;
const VIDEO_H: usize = 720;
const FPS: u64 = 30;

/// A running call; the UI flips the flags, the threads read them.
pub struct Call {
    pub stop: Arc<AtomicBool>,
    pub muted: Arc<AtomicBool>,
    pub deafened: Arc<AtomicBool>,
    pub speaking: Arc<Mutex<HashMap<String, Instant>>>, // user id -> last time we heard them (us too)
    pub connected: Arc<AtomicBool>,
    pub gate: Arc<AtomicU32>, // mic sensitivity (f32 bits), changeable mid-call
    pub volumes: Arc<Mutex<HashMap<u64, f32>>>, // per-person playback gain, changeable mid-call
}

#[derive(Clone)]
struct Shared {
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    deafened: Arc<AtomicBool>,
    speaking: Arc<Mutex<HashMap<String, Instant>>>,
    dave: Arc<Mutex<Dave>>,
    users: Arc<Mutex<HashMap<u32, u64>>>, // ssrc -> user id, from Speaking messages
    gate: Arc<AtomicU32>,
    volumes: Arc<Mutex<HashMap<u64, f32>>>,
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

/// A line in dancord.log, for diagnosing calls after the fact.
fn diag(sh: &Shared, what: &str) {
    let _ = sh.tx.send(Ev::Log(format!("call: {what}")));
}

pub fn start(t: Target, gate: f32, tx: Sender<Ev>, ctx: Context) -> Call {
    let call = Call { stop: Arc::default(), muted: Arc::default(), deafened: Arc::default(),
        speaking: Arc::default(), connected: Arc::default(), gate: Arc::new(AtomicU32::new(gate.to_bits())),
        volumes: Arc::new(Mutex::new(t.volumes.clone())) };
    let (stop, muted, deafened, speaking, connected) =
        (call.stop.clone(), call.muted.clone(), call.deafened.clone(), call.speaking.clone(), call.connected.clone());
    let (gate, volumes) = (call.gate.clone(), call.volumes.clone());
    std::thread::spawn(move || {
        let r = (|| -> Result<(), Box<dyn Error>> {
            let dave = Dave::new(t.user_id.parse()?, t.channel_id.parse()?).map_err(|e| e.to_string())?;
            let sh = Shared { stop: stop.clone(), muted, deafened, speaking, dave: Arc::new(Mutex::new(dave)), users: Arc::default(),
                gate, volumes, devices: (t.mic.clone(), t.speakers.clone()), tx: tx.clone(), stats: Arc::default() };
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

fn run(t: &Target, sh: Shared, connected: &AtomicBool, ctx: &Context) -> Result<(), Box<dyn Error>> {
    let host = t.endpoint.trim_start_matches("wss://").trim_end_matches('/');
    let (mut ws, _) = tungstenite::connect(format!("wss://{host}/?v=8"))?;
    let hello: Value = serde_json::from_str(ws.read()?.to_text()?)?;
    let interval = Duration::from_millis(hello["d"]["heartbeat_interval"].as_f64().unwrap_or(13_750.0) as u64);
    set_read_timeout(&mut ws)?;
    let mut identify = json!({"server_id": t.server_id, "user_id": t.user_id, "session_id": t.session_id,
        "token": t.token, "max_dave_protocol_version": 1});
    if t.video.is_some() {
        identify["video"] = json!(true);
        identify["streams"] = json!([{"type": "screen", "rid": "100", "quality": 100}]);
    }
    ws.send(Message::text(json!({"op": 0, "d": identify}).to_string()))?;

    let (mut seq_ack, mut next_beat) = (-1i64, Instant::now() + interval);
    let mut udp: Option<(UdpSocket, u32)> = None;
    let mut video_ssrc = (0u32, 0u32); // (video, rtx), ours, from READY
    let mut next_stats = Instant::now() + Duration::from_secs(10);
    diag(&sh, &format!("connecting to {host} (video: {})", t.video.is_some()));
    while !sh.stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_beat {
            ws.send(Message::text(json!({"op": 3, "d": {"t": now_ms(), "seq_ack": seq_ack}}).to_string()))?;
            next_beat = Instant::now() + interval;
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
                        sock.connect((d["ip"].as_str().unwrap_or_default(), d["port"].as_u64().unwrap_or(0) as u16))?;
                        let (ip, port) = discover(&sock, ssrc)?;
                        let modes: Vec<&str> = d["modes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                        let mode = if modes.contains(&"aead_aes256_gcm_rtpsize") { "aead_aes256_gcm_rtpsize" } else { "aead_xchacha20_poly1305_rtpsize" };
                        let codecs = json!([{"name": "opus", "type": "audio", "priority": 1000, "payload_type": 120},
                            {"name": "H264", "type": "video", "priority": 1000, "payload_type": H264, "rtx_payload_type": 102, "encode": true, "decode": true}]);
                        ws.send(Message::text(json!({"op": 1, "d": {"protocol": "udp", "codecs": codecs,
                            "data": {"address": ip, "port": port, "mode": mode}}}).to_string()))?;
                        video_ssrc = (d["streams"][0]["ssrc"].as_u64().unwrap_or(0) as u32, d["streams"][0]["rtx_ssrc"].as_u64().unwrap_or(0) as u32);
                        diag(&sh, &format!("voice ready: ssrc {ssrc}, modes {modes:?}, using {mode}"));
                        udp = Some((sock, ssrc));
                    }
                    Some(4) => { // session description: the transport key; media can flow
                        let key: Vec<u8> = d["secret_key"].as_array().into_iter().flatten().filter_map(|b| b.as_u64().map(|b| b as u8)).collect();
                        let transport = Arc::new(Transport::new(d["mode"].as_str().unwrap_or_default(), &key)?);
                        sh.dave.lock().unwrap().version = d["dave_protocol_version"].as_u64().unwrap_or(0) as u8;
                        diag(&sh, &format!("session ready: mode {} dave v{}", d["mode"], d["dave_protocol_version"]));
                        let (sock, ssrc) = udp.as_ref().ok_or("session before ready")?;
                        let (s1, s2, t1, t2, ssrc, me) = (sh.clone(), sh.clone(), transport.clone(), transport, *ssrc, t.user_id.clone());
                        let (u1, u2) = (sock.try_clone()?, sock.try_clone()?);
                        let (c1, c2) = (ctx.clone(), ctx.clone());
                        match &t.video {
                            None => {
                                ws.send(Message::text(json!({"op": 5, "d": {"speaking": 1, "delay": 0, "ssrc": ssrc}}).to_string()))?;
                                std::thread::spawn(move || { if let Err(e) = send_loop(u1, &t1, ssrc, &s1, &me, &c1) { problem(&s1, &c1, "Microphone", &*e) } });
                                std::thread::spawn(move || { if let Err(e) = recv_loop(u2, &t2, &s2, &c2) { problem(&s2, &c2, "Speakers", &*e) } });
                            }
                            Some(Video::Send) => {
                                ws.send(Message::text(json!({"op": 5, "d": {"speaking": 2, "delay": 0, "ssrc": ssrc}}).to_string()))?; // 2: soundshare, as Go Live uses
                                let (v, rtx) = video_ssrc;
                                ws.send(Message::text(json!({"op": 12, "d": {"audio_ssrc": ssrc, "video_ssrc": v, "rtx_ssrc": rtx,
                                    "streams": [{"type": "video", "rid": "100", "ssrc": v, "active": true, "quality": 100, "rtx_ssrc": rtx,
                                        "max_bitrate": 2_500_000, "max_framerate": FPS, "max_resolution": {"type": "fixed", "width": VIDEO_W, "height": VIDEO_H}}]}}).to_string()))?;
                                std::thread::spawn(move || { if let Err(e) = video_send_loop(u1, &t1, v, &s1, &c1) { problem(&s1, &c1, "Screen share", &*e) } });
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
                    Some(5) => if let (Some(ssrc), Some(user)) = (d["ssrc"].as_u64(), d["user_id"].as_str().and_then(|u| u.parse().ok())) {
                        sh.users.lock().unwrap().insert(ssrc as u32, user);
                    },
                    Some(12) => if let Some(user) = d["user_id"].as_str().and_then(|u| u.parse::<u64>().ok()) { // someone's video ssrcs
                        let mut users = sh.users.lock().unwrap();
                        for ssrc in [&d["video_ssrc"], &d["audio_ssrc"]].into_iter().chain(d["streams"].as_array().into_iter().flatten().map(|s| &s["ssrc"])) {
                            if let Some(n) = ssrc.as_u64().filter(|&n| n != 0) { users.insert(n as u32, user); }
                        }
                    },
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
            Ok(Message::Close(f)) => return Err(format!("voice server closed the connection ({})", f.map_or("no reason".into(), |f| format!("{} {}", f.code, f.reason))).into()),
            Ok(_) => {}
            Err(e) if is_timeout(&e) => {}
            Err(e) => return Err(e.into()),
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
enum Transport {
    Aes(Box<Aes256Gcm>),
    XChaCha(Box<XChaCha20Poly1305>),
}

impl Transport {
    fn new(mode: &str, key: &[u8]) -> Result<Self, Box<dyn Error>> {
        Ok(match mode {
            "aead_aes256_gcm_rtpsize" => Transport::Aes(Box::new(Aes256Gcm::new_from_slice(key).map_err(|_| "bad key")?)),
            "aead_xchacha20_poly1305_rtpsize" => Transport::XChaCha(Box::new(XChaCha20Poly1305::new_from_slice(key).map_err(|_| "bad key")?)),
            m => return Err(format!("unsupported encryption mode {m}").into()),
        })
    }

    fn nonce(&self, counter: [u8; 4]) -> Vec<u8> {
        let mut n = vec![0u8; if matches!(self, Transport::Aes(_)) { 12 } else { 24 }];
        n[..4].copy_from_slice(&counter);
        n
    }

    fn seal(&self, header: &[u8], payload: &[u8], counter: u32) -> Option<Vec<u8>> {
        let (c, n) = (counter.to_be_bytes(), self.nonce(counter.to_be_bytes()));
        let p = Payload { msg: payload, aad: header };
        let ct = match self { Transport::Aes(k) => k.encrypt(n.as_slice().into(), p), Transport::XChaCha(k) => k.encrypt(n.as_slice().into(), p) }.ok()?;
        Some([header, &ct, &c].concat())
    }

    fn open(&self, packet: &[u8], header_len: usize) -> Option<Vec<u8>> {
        if packet.len() < header_len + 4 + 16 { return None; }
        let (body, c) = packet.split_at(packet.len() - 4);
        let n = self.nonce(c.try_into().ok()?);
        let p = Payload { msg: &body[header_len..], aad: &packet[..header_len] };
        match self { Transport::Aes(k) => k.decrypt(n.as_slice().into(), p), Transport::XChaCha(k) => k.decrypt(n.as_slice().into(), p) }.ok()
    }
}

/// Mic -> 20 ms frames -> Opus -> DAVE -> RTP -> transport encryption -> UDP. A level gate keeps
/// silence off the wire (and lights the speaking ring only when you talk).
fn send_loop(sock: UdpSocket, tr: &Transport, ssrc: u32, sh: &Shared, me: &str, ctx: &Context) -> Result<(), Box<dyn Error>> {
    let open = || -> Result<_, Box<dyn Error>> {
        let chosen = rodio::microphone::available_inputs()?.into_iter().find(|d| !sh.devices.0.is_empty() && d.to_string() == sh.devices.0);
        let mic = match chosen { // the saved device if it's still plugged in, else the system default
            Some(d) => rodio::microphone::MicrophoneBuilder::new().device(d)?.default_config()?.open_stream()?,
            None => rodio::microphone::MicrophoneBuilder::new().default_device()?.default_config()?.open_stream()?,
        };
        Ok(rodio::source::UniformSourceIterator::new(mic, NonZero::new(1).unwrap(), NonZero::new(RATE).unwrap()))
    };
    let mut mic = open()?;
    let mut failing = 0u32; // reopens since the last sample
    let mut enc = OpusEncoder::new(RATE as i32, 1, Application::Voip)?;
    let (mut frame, mut packet) = ([0f32; FRAME], vec![0u8; MAX_PACKET_BYTES]);
    let (mut seq, mut ts, mut counter, mut hang, mut tail) = (0u16, 0u32, 0u32, 0u32, 0u32);
    while !sh.stop.load(Ordering::Relaxed) {
        for s in frame.iter_mut() { // blocks for ~20 ms of audio
            *s = loop {
                if let Some(x) = mic.next() { failing = 0; break x; }
                // rodio ends the stream for good on any driver report, even a harmless glitch (an xrun): open it again,
                // quickly the first time, then once a second while the device stays gone (unplugged)
                if sh.stop.load(Ordering::Relaxed) { return Ok(()); }
                std::thread::sleep(Duration::from_millis(if failing > 0 { 1000 } else { 20 }));
                failing += 1;
                match open() {
                    Ok(m) => { mic = m; diag(sh, "microphone stream ended; reopened it"); }
                    Err(e) if failing == 1 => problem(sh, ctx, "Microphone", &*e),
                    Err(_) => {}
                }
            };
        }
        ts = ts.wrapping_add(FRAME as u32);
        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32).sqrt();
        let quiet = sh.muted.load(Ordering::Relaxed) || sh.deafened.load(Ordering::Relaxed);
        if rms > f32::from_bits(sh.gate.load(Ordering::Relaxed)) && !quiet { hang = 15; sh.speaking.lock().unwrap().insert(me.to_owned(), Instant::now()); ctx.request_repaint(); }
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
        if let Some(p) = tr.seal(&header, &payload, counter) { let _ = sock.send(&p); bump(&sh.stats.tx); }
        (seq, counter) = (seq.wrapping_add(1), counter.wrapping_add(1));
    }
    Ok(())
}

/// UDP -> transport decryption -> DAVE -> Opus -> per-person queue, mixed into the speakers.
fn recv_loop(sock: UdpSocket, tr: &Transport, sh: &Shared, ctx: &Context) -> Result<(), Box<dyn Error>> {
    let queues: Arc<Mutex<HashMap<u32, VecDeque<f32>>>> = Arc::default();
    let chosen = rodio::speakers::available_outputs()?.into_iter().find(|d| !sh.devices.1.is_empty() && d.to_string() == sh.devices.1);
    let mut sink = match chosen {
        Some(d) => rodio::speakers::SpeakersBuilder::new().device(d)?.default_config()?.open_mixer()?,
        None => rodio::DeviceSinkBuilder::open_default_sink()?,
    };
    sink.log_on_drop(false);
    sink.mixer().add(Mix(queues.clone()));
    sock.set_read_timeout(Some(Duration::from_millis(300)))?;
    let mut decoders: HashMap<u32, OpusDecoder> = HashMap::new();
    let (mut buf, mut pcm) = ([0u8; 2048], vec![0f32; MAX_PACKET_SAMPLES * 2]);
    while !sh.stop.load(Ordering::Relaxed) {
        let Ok(n) = sock.recv(&mut buf) else { continue };
        let pkt = &buf[..n];
        if n < 12 || pkt[1] & 0x7f != 0x78 { continue; } // RTCP and anything that isn't Opus
        bump(&sh.stats.rx);
        let ssrc = u32::from_be_bytes(pkt[8..12].try_into()?);
        let cc = (pkt[0] & 0x0f) as usize;
        let ext = pkt[0] & 0x10 != 0;
        let header_len = 12 + 4 * cc + if ext { 4 } else { 0 }; // rtpsize: the extension preamble is authenticated, not encrypted
        let Some(plain) = tr.open(pkt, header_len) else { bump(&sh.stats.rx_transport); continue };
        let skip = if ext { 4 * u16::from_be_bytes([pkt[header_len - 2], pkt[header_len - 1]]) as usize } else { 0 }; // extension body
        let Some(frame) = plain.get(skip..) else { continue };
        let user = sh.users.lock().unwrap().get(&ssrc).copied();
        if user.is_none() { bump(&sh.stats.rx_unknown); }
        // unknown sender: user 0 has no key, so only plain frames with DAVE off get through
        let Some(opus) = sh.dave.lock().unwrap().decrypt(user.unwrap_or(0), frame) else { bump(&sh.stats.rx_dave); continue };
        if sh.deafened.load(Ordering::Relaxed) { continue; }
        let dec = match decoders.entry(ssrc) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(OpusDecoder::new(RATE as i32, 2)?),
        };
        let Ok(samples) = dec.decode(&opus, MAX_PACKET_SAMPLES, &mut pcm) else { bump(&sh.stats.rx_decode); continue };
        bump(&sh.stats.played);
        let mut q = queues.lock().unwrap();
        let queue = q.entry(ssrc).or_default();
        let gain = user.and_then(|u| sh.volumes.lock().unwrap().get(&u).copied()).unwrap_or(1.0);
        queue.extend(pcm[..samples * 2].iter().map(|s| s * gain));
        let max = RATE as usize; // ~0.5 s of stereo: drop the oldest instead of drifting behind
        if queue.len() > max { let extra = (queue.len() - max) & !1; queue.drain(..extra); }
        if opus != SILENCE {
            if let Some(u) = user { sh.speaking.lock().unwrap().insert(u.to_string(), Instant::now()); ctx.request_repaint(); }
        }
    }
    Ok(())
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

/// Screen -> 1280×720 -> H.264 -> DAVE -> RTP (with Discord's playout-delay extension) -> UDP, ~30 fps.
fn video_send_loop(sock: UdpSocket, tr: &Transport, ssrc: u32, sh: &Shared, ctx: &Context) -> Result<(), Box<dyn Error>> {
    use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, UsageType};
    use openh264::formats::{RgbaSliceU8, YUVBuffer};
    // shortcut: always the primary monitor; add a picker if people have several screens
    let monitor = xcap::Monitor::all()?.into_iter().find(|m| m.is_primary().unwrap_or(false)).ok_or("no screen found")?;
    let config = EncoderConfig::new().bitrate(BitRate::from_bps(2_500_000)).max_frame_rate(FrameRate::from_hz(FPS as f32))
        .usage_type(UsageType::ScreenContentRealTime);
    let mut enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)?;
    let (start, mut seq, mut counter, mut n) = (Instant::now(), 0u16, 0u32, 0u64);
    let mut scaled = Vec::new();
    while !sh.stop.load(Ordering::Relaxed) {
        let due = start + Duration::from_millis(n * 1000 / FPS);
        if let Some(wait) = due.checked_duration_since(Instant::now()) { std::thread::sleep(wait); }
        n += 1;
        let shot = monitor.capture_image()?;
        let (w, h) = fit_even(shot.width() as usize, shot.height() as usize);
        scale_nearest(shot.as_raw(), shot.width() as usize, shot.height() as usize, w, h, &mut scaled);
        if n % (FPS * 2) == 1 { enc.force_intra_frame(); } // a keyframe every 2 s, so viewers can join (we don't read their requests)
        let yuv = YUVBuffer::from_rgb_source(RgbaSliceU8::new(&scaled, (w, h)));
        let annexb = enc.encode(&yuv)?.to_vec();
        if annexb.is_empty() { continue; } // the encoder skipped this frame
        let Some(frame) = sh.dave.lock().unwrap().encrypt_h264(&annexb) else { continue };
        let ts = (start.elapsed().as_micros() * 90 / 1000) as u32; // 90 kHz video clock
        let packets = packetize(&frame);
        for (i, p) in packets.iter().enumerate() {
            let marker = if i == packets.len() - 1 { 0x80 } else { 0 }; // last packet of the frame
            let mut header = vec![0x90, marker | H264]; // version 2 + header extension
            header.extend(seq.to_be_bytes());
            header.extend(ts.to_be_bytes());
            header.extend(ssrc.to_be_bytes());
            header.extend([0xBE, 0xDE, 0, 1]); // one-byte extensions, one word long
            let mut body = vec![0x52, 0, 0, 0]; // id 5 (playout-delay), 3 bytes: zero delay
            body.extend(p);
            if let Some(pkt) = tr.seal(&header, &body, counter) { let _ = sock.send(&pkt); }
            (seq, counter) = (seq.wrapping_add(1), counter.wrapping_add(1));
        }
        ctx.request_repaint();
    }
    Ok(())
}

/// Largest even size within 1280×720 keeping the screen's shape (H.264 needs even dimensions).
fn fit_even(w: usize, h: usize) -> (usize, usize) {
    let k = (VIDEO_W as f64 / w as f64).min(VIDEO_H as f64 / h as f64).min(1.0);
    (((w as f64 * k) as usize) & !1, ((h as f64 * k) as usize) & !1)
}

/// RGBA nearest-neighbour downscale: fast, and sharp enough for text on a screen share.
fn scale_nearest(src: &[u8], sw: usize, sh: usize, w: usize, h: usize, out: &mut Vec<u8>) {
    out.resize(w * h * 4, 0);
    for y in 0..h {
        let row = (y * sh / h) * sw;
        for x in 0..w {
            let s = (row + x * sw / w) * 4;
            out[(y * w + x) * 4..][..4].copy_from_slice(&src[s..s + 4]);
        }
    }
}

/// UDP -> transport decryption -> H.264 depacketizing -> DAVE -> decode -> the latest frame for the UI.
/// Asks for a keyframe (RTCP PLI) until the picture starts and after any lost packet.
fn video_recv_loop(sock: UdpSocket, tr: &Transport, mine: u32, sh: &Shared, slot: &Mutex<Option<eframe::egui::ColorImage>>, ctx: &Context)
    -> Result<(), Box<dyn Error>> {
    let mut dec = openh264::decoder::Decoder::new()?;
    sock.set_read_timeout(Some(Duration::from_millis(300)))?;
    let (mut buf, mut frame, mut rgba) = ([0u8; 2048], Vec::new(), Vec::new());
    let (mut last_seq, mut broken, mut got_picture, mut last_pli, mut counter) = (None::<u16>, false, false, Instant::now() - Duration::from_secs(9), 0u32);
    let mut streamer = 0u32;
    while !sh.stop.load(Ordering::Relaxed) {
        if streamer != 0 && (!got_picture || broken) && last_pli.elapsed() > Duration::from_secs(1) {
            // RTCP PLI (payload-specific feedback, FMT 1): the 8-byte header is authenticated, the media ssrc encrypted
            let mut header = vec![0x81, 206, 0, 2];
            header.extend(mine.to_be_bytes());
            if let Some(p) = tr.seal(&header, &streamer.to_be_bytes(), counter) { let _ = sock.send(&p); }
            (counter, last_pli) = (counter.wrapping_add(1), Instant::now());
        }
        let Ok(n) = sock.recv(&mut buf) else { continue };
        let pkt = &buf[..n];
        if n < 12 || pkt[1] & 0x7f != H264 { continue; } // audio, retransmissions, RTCP
        let ssrc = u32::from_be_bytes(pkt[8..12].try_into()?);
        streamer = ssrc;
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        if last_seq.is_some_and(|l| seq != l.wrapping_add(1)) { broken = true; } // lost something: this frame is unusable
        last_seq = Some(seq);
        let cc = (pkt[0] & 0x0f) as usize;
        let ext = pkt[0] & 0x10 != 0;
        let header_len = 12 + 4 * cc + if ext { 4 } else { 0 };
        let Some(plain) = tr.open(pkt, header_len) else { continue };
        let skip = if ext { 4 * u16::from_be_bytes([pkt[header_len - 2], pkt[header_len - 1]]) as usize } else { 0 };
        let Some(payload) = plain.get(skip..) else { continue };
        depacketize(payload, &mut frame);
        if pkt[1] & 0x80 == 0 { continue; } // more of this frame to come
        let whole = std::mem::take(&mut frame);
        if broken { broken = false; got_picture = false; continue; } // wait for the next keyframe
        let user = sh.users.lock().unwrap().get(&ssrc).copied().unwrap_or(0);
        let Some(annexb) = sh.dave.lock().unwrap().decrypt(user, &whole) else { continue };
        let Ok(Some(yuv)) = dec.decode(&annexb) else { continue };
        let (w, h) = openh264::formats::YUVSource::dimensions(&yuv);
        rgba.resize(w * h * 4, 0);
        yuv.write_rgba8(&mut rgba);
        *slot.lock().unwrap() = Some(eframe::egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba));
        got_picture = true;
        ctx.request_repaint();
    }
    Ok(())
}

/// Sums everyone's queued audio, one stereo sample at a time; plays silence when nobody talks.
struct Mix(Arc<Mutex<HashMap<u32, VecDeque<f32>>>>);

impl Iterator for Mix {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        let mut q = self.0.lock().unwrap();
        Some(q.values_mut().filter_map(VecDeque::pop_front).sum::<f32>().clamp(-1.0, 1.0))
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
        assert_eq!(fit_even(1920, 1080), (1280, 720));
        assert_eq!(fit_even(2560, 1080), (1280, 540));
        let mut out = Vec::new();
        scale_nearest(&[1, 2, 3, 4, 5, 6, 7, 8], 2, 1, 1, 1, &mut out);
        assert_eq!(out, [1, 2, 3, 4]);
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

    /// `cargo test --release -- --ignored capture_speed --nocapture`: can this PC capture + encode at 30 fps?
    #[test]
    #[ignore]
    fn capture_speed() {
        use openh264::encoder::{Encoder, EncoderConfig, UsageType};
        use openh264::formats::{RgbaSliceU8, YUVBuffer};
        let monitor = xcap::Monitor::all().unwrap().into_iter().find(|m| m.is_primary().unwrap_or(false)).unwrap();
        let mut enc = Encoder::with_api_config(openh264::OpenH264API::from_source(),
            EncoderConfig::new().usage_type(UsageType::ScreenContentRealTime)).unwrap();
        let (t, mut scaled) = (Instant::now(), Vec::new());
        for _ in 0..30 {
            let shot = monitor.capture_image().unwrap();
            let (w, h) = fit_even(shot.width() as usize, shot.height() as usize);
            scale_nearest(shot.as_raw(), shot.width() as usize, shot.height() as usize, w, h, &mut scaled);
            enc.encode(&YUVBuffer::from_rgb_source(RgbaSliceU8::new(&scaled, (w, h)))).unwrap();
        }
        let fps = 30.0 / t.elapsed().as_secs_f64();
        println!("capture + encode: {fps:.1} fps");
        assert!(fps > 10.0);
    }

    #[test]
    fn transport_round_trip() {
        for mode in ["aead_aes256_gcm_rtpsize", "aead_xchacha20_poly1305_rtpsize"] {
            let t = Transport::new(mode, &[3; 32]).unwrap();
            let header = [0x80, 0x78, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
            let pkt = t.seal(&header, b"frame", 7).unwrap();
            assert_eq!(&pkt[..12], &header);
            assert_eq!(&pkt[pkt.len() - 4..], &7u32.to_be_bytes());
            assert_eq!(t.open(&pkt, 12).unwrap(), b"frame");
        }
    }
}
