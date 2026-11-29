//! Video attachments played in place: download the MP4, decode H.264 (openh264) frame by frame into a
//! texture, AAC (symphonia) to the speakers. Anything else (HEVC, VP9, WebM) opens in the browser.

use crate::discord::Ev;
use eframe::egui::{self, Context, TextureHandle};
use std::error::Error;
use std::io::Cursor;
use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// One video playing. The UI flips `paused` and sets `done` to stop; the thread sets `done` when it ends.
pub struct Video {
    pub url: String,
    pub done: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    pub started: Arc<AtomicBool>, // the first frame is in `tex`
    pub pos_ms: Arc<AtomicU64>,
    pub dur_ms: Arc<AtomicU64>,
    pub tex: TextureHandle,
}

pub fn play(url: String, tx: Sender<Ev>, ctx: Context) -> Video {
    let tex = ctx.load_texture("video", egui::ColorImage::filled([1, 1], egui::Color32::BLACK), Default::default());
    let v = Video { url: url.clone(), done: Arc::default(), paused: Arc::default(), started: Arc::default(),
        pos_ms: Arc::default(), dur_ms: Arc::default(), tex: tex.clone() };
    let (done, paused, started, pos, dur) = (v.done.clone(), v.paused.clone(), v.started.clone(), v.pos_ms.clone(), v.dur_ms.clone());
    std::thread::spawn(move || {
        let sh = Shared { done: &done, paused: &paused, started: &started, pos: &pos, dur: &dur, tex, ctx: &ctx, tx: &tx };
        if let Err(e) = run(&url, &sh) { // no automatic browser: right-click on the video still offers it
            let _ = tx.send(Ev::Log(format!("video failed: {url}")));
            let _ = tx.send(Ev::Status(format!("Can't play this video ({e}). Right-click it to open in the browser.")));
        }
        done.store(true, Ordering::Relaxed);
        ctx.request_repaint();
    });
    v
}

struct Shared<'a> {
    done: &'a AtomicBool,
    paused: &'a AtomicBool,
    started: &'a AtomicBool,
    pos: &'a AtomicU64,
    dur: &'a AtomicU64,
    tex: TextureHandle,
    ctx: &'a Context,
    tx: &'a Sender<Ev>,
}

fn run(url: &str, sh: &Shared) -> Result<(), Box<dyn Error>> {
    // shortcut: downloads the whole file before playing; stream it if long videos feel slow to start
    let bytes = ureq::get(url).call()?.body_mut().with_config().limit(500 << 20).read_to_vec()?;
    // mp4parse is Firefox's MP4 reader: it copes with what phones and editors write (QuickTime-style sound entries & co.)
    let file = mp4parse::read_mp4(&mut Cursor::new(&bytes[..]))?;
    let (track, avcc) = file.tracks.iter().find_map(|t| match entry(t) {
        Some(mp4parse::SampleEntry::Video(v)) => match &v.codec_specific {
            mp4parse::VideoCodecSpecific::AVCConfig(c) if v.codec_type == mp4parse::CodecType::H264 => Some((t, c)),
            _ => None,
        },
        _ => None,
    }).ok_or_else(|| { // say what it is instead, for the status line
        let kinds: Vec<String> = file.tracks.iter().filter_map(entry).map(|e| match e {
            mp4parse::SampleEntry::Video(v) => format!("{:?} video", v.codec_type),
            mp4parse::SampleEntry::Audio(a) => format!("{:?} audio", a.codec_type),
            mp4parse::SampleEntry::Unknown => "unknown".into(),
        }).collect();
        format!("not H.264: {}", if kinds.is_empty() { "nothing playable".into() } else { kinds.join(", ") })
    })?;
    let (head, len_size) = parameter_sets(avcc).ok_or("bad H.264 config")?;
    let samples = mp4parse::unstable::create_sample_table(track, 0.into()).ok_or("no sample table")?;
    let scale = track.timescale.map_or(1, |s| s.0).max(1) as f64;
    // the decoder hands frames back in display order, so the nth one out is shown at the nth earliest composition time
    let mut times: Vec<i64> = samples.iter().map(|s| s.start_composition.0).collect();
    times.sort_unstable();
    let t0 = times.first().copied().unwrap_or(0);
    let secs = samples.iter().map(|s| s.end_composition.0).max().map_or(0.0, |e| (e - t0) as f64 / scale);
    let due = |n: usize| times.get(n).map_or(secs, |&t| (t - t0) as f64 / scale);
    sh.dur.store((secs * 1000.0) as u64, Ordering::Relaxed);

    // sound: all of it decoded up front (fast, and small next to the video), then played alongside
    let audio = file.tracks.iter().find(|t| matches!(entry(t), Some(mp4parse::SampleEntry::Audio(_)))).map(|t| decode_aac(t, &bytes));
    let mut sink = rodio::DeviceSinkBuilder::open_default_sink()?;
    sink.log_on_drop(false);
    let player = rodio::Player::connect_new(sink.mixer());
    match audio {
        Some(Ok((channels, rate, pcm))) => player.append(rodio::buffer::SamplesBuffer::new(
            NonZero::new(channels).ok_or("no channels")?, NonZero::new(rate).ok_or("no rate")?, pcm)),
        Some(Err(e)) => { let _ = sh.tx.send(Ev::Status(format!("Video plays without sound ({e})"))); }
        None => {}
    }

    // no flush after each frame: forcing frames out breaks B-frame reordering (openh264 then runs out of memory)
    let config = openh264::decoder::DecoderConfig::new().flush_after_decode(openh264::decoder::Flush::NoFlush);
    let mut dec = openh264::decoder::Decoder::with_api_config(openh264::OpenH264API::from_source(), config)?;
    let (mut clock, mut shown, mut rgba, mut frame) = (Clock::new(), 0usize, Vec::new(), Vec::new());
    for s in samples.iter() {
        let Some(data) = bytes.get(s.start_offset.0 as usize..s.end_offset.0 as usize) else { continue };
        if s.sync { frame.extend(&head); } // keyframes get the parameter sets in front, as decoders like
        avcc_to_annexb(data, len_size, &mut frame);
        let decoded = dec.decode(&frame);
        frame.clear();
        if let Ok(Some(yuv)) = decoded {
            if !show(&yuv, due(shown), &mut clock, &player, &mut rgba, sh) { return Ok(()); }
            shown += 1;
        }
    }
    for yuv in dec.flush_remaining().unwrap_or_default() { // frames the decoder held back for reordering
        if !show(&yuv, due(shown), &mut clock, &player, &mut rgba, sh) { return Ok(()); }
        shown += 1;
    }
    while clock.now() < secs && clock.wait(&player, sh) {} // let the sound finish
    Ok(())
}

/// Waits until the frame is due (holding while paused), then puts it on screen. False: stopped.
fn show(yuv: &openh264::decoder::DecodedYUV, due: f64, clock: &mut Clock, player: &rodio::Player, rgba: &mut Vec<u8>, sh: &Shared) -> bool {
    use openh264::formats::YUVSource;
    while clock.now() < due {
        if !clock.wait(player, sh) { return false; }
    }
    let (w, h) = yuv.dimensions();
    rgba.resize(w * h * 4, 0);
    yuv.write_rgba8(rgba);
    let mut tex = sh.tex.clone();
    tex.set(egui::ColorImage::from_rgba_unmultiplied([w, h], rgba), egui::TextureOptions::LINEAR);
    sh.started.store(true, Ordering::Relaxed);
    sh.pos.store((due * 1000.0) as u64, Ordering::Relaxed);
    sh.ctx.request_repaint();
    true
}

/// Playback time in seconds; stands still while paused, and pauses the sound with it.
struct Clock { base: Instant, before: f64, paused: bool }

impl Clock {
    fn new() -> Self { Clock { base: Instant::now(), before: 0.0, paused: false } }
    fn now(&self) -> f64 { if self.paused { self.before } else { self.before + self.base.elapsed().as_secs_f64() } }

    /// One short sleep, following the pause button. False: stopped.
    fn wait(&mut self, player: &rodio::Player, sh: &Shared) -> bool {
        let want = sh.paused.load(Ordering::Relaxed);
        if want && !self.paused { self.before = self.now(); self.paused = true; player.pause(); }
        if !want && self.paused { self.base = Instant::now(); self.paused = false; player.play(); }
        std::thread::sleep(Duration::from_millis(4));
        !sh.done.load(Ordering::Relaxed)
    }
}

/// MP4 samples hold NAL units with big-endian lengths (`len_size` bytes); the decoder wants start codes.
fn avcc_to_annexb(mut sample: &[u8], len_size: usize, out: &mut Vec<u8>) {
    while sample.len() >= len_size {
        let n = sample[..len_size].iter().fold(0usize, |n, &b| n << 8 | b as usize);
        let Some(nal) = sample.get(len_size..len_size + n) else { break };
        out.extend([0, 0, 0, 1]);
        out.extend(nal);
        sample = &sample[len_size + n..];
    }
}

/// The avcC box: SPS and PPS as Annex B (to put before keyframes), and the size of the NAL length fields.
fn parameter_sets(c: &[u8]) -> Option<(Vec<u8>, usize)> {
    let len_size = (*c.get(4)? & 3) as usize + 1;
    let (mut at, mut head) = (5, Vec::new());
    for mask in [0x1f, 0xff] { // the SPS count shares its byte with reserved bits, the PPS count doesn't
        let count = (*c.get(at)? & mask) as usize;
        at += 1;
        for _ in 0..count {
            let n = u16::from_be_bytes([*c.get(at)?, *c.get(at + 1)?]) as usize;
            head.extend([0, 0, 0, 1]);
            head.extend(c.get(at + 2..at + 2 + n)?);
            at += 2 + n;
        }
    }
    Some((head, len_size))
}

/// A track's (first) sample description: what codec it is.
fn entry(t: &mp4parse::Track) -> Option<&mp4parse::SampleEntry> {
    t.stsd.as_ref().and_then(|s| s.descriptions.first())
}

/// The whole AAC track as interleaved f32: (channels, sample rate, samples).
fn decode_aac(track: &mp4parse::Track, bytes: &[u8]) -> Result<(u16, u32, Vec<f32>), Box<dyn Error>> {
    use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions, well_known::CODEC_ID_AAC};
    let Some(mp4parse::SampleEntry::Audio(a)) = entry(track) else { return Err("no audio entry".into()) };
    let mp4parse::AudioCodecSpecific::ES_Descriptor(es) = &a.codec_specific else { return Err(format!("{:?} sound isn't supported", a.codec_type).into()) };
    if es.audio_codec != mp4parse::CodecType::AAC { return Err(format!("{:?} sound isn't supported", es.audio_codec).into()); }
    let mut params = AudioCodecParameters::new();
    params.for_codec(CODEC_ID_AAC);
    params.extra_data = Some(es.decoder_specific_data.to_vec().into_boxed_slice()); // the AudioSpecificConfig
    let mut dec = symphonia_codec_aac::AacDecoder::try_new(&params, &AudioDecoderOptions::default())?;
    let samples = mp4parse::unstable::create_sample_table(track, 0.into()).ok_or("no audio sample table")?;
    let (mut out, mut block, mut spec) = (Vec::new(), Vec::<f32>::new(), None);
    for s in samples.iter() {
        let Some(data) = bytes.get(s.start_offset.0 as usize..s.end_offset.0 as usize) else { continue };
        let packet = symphonia_core::packet::Packet::new(0, symphonia_core::units::Timestamp::new(0), symphonia_core::units::Duration::new(1024), data);
        let Ok(buf) = dec.decode(&packet) else { continue }; // one bad packet is a blip, not a reason to go silent
        spec.get_or_insert_with(|| (buf.spec().channels().count() as u16, buf.spec().rate()));
        buf.copy_to_vec_interleaved(&mut block);
        out.extend_from_slice(&block);
    }
    let (channels, rate) = spec.ok_or("no audio decoded")?;
    Ok((channels, rate, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test --release -- --ignored plays_real_mp4 --nocapture`: the whole player on a CC0 sample clip (network, speakers).
    #[test]
    #[ignore]
    fn plays_real_mp4() {
        let (ctx, (tx, rx)) = (Context::default(), std::sync::mpsc::channel());
        let tex = ctx.load_texture("t", egui::ColorImage::filled([1, 1], egui::Color32::BLACK), Default::default());
        let (done, paused, started, pos, dur) = (AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
        let sh = Shared { done: &done, paused: &paused, started: &started, pos: &pos, dur: &dur, tex: tex.clone(), ctx: &ctx, tx: &tx };
        let t = Instant::now();
        run("https://interactive-examples.mdn.mozilla.net/media/cc0-videos/flower.mp4", &sh).unwrap();
        let notes: Vec<Ev> = rx.try_iter().collect();
        println!("took {:?}, frame {:?}, pos {} / {} ms, notes {}", t.elapsed(), tex.size(), pos.load(Ordering::Relaxed), dur.load(Ordering::Relaxed), notes.len());
        assert!(notes.is_empty(), "sound failed");
        assert!(started.load(Ordering::Relaxed) && tex.size()[0] > 1);
        assert!(pos.load(Ordering::Relaxed) * 10 > dur.load(Ordering::Relaxed) * 9); // got to the end
    }

    #[test]
    fn avcc_becomes_annexb() {
        let mut out = Vec::new();
        super::avcc_to_annexb(&[0, 0, 0, 2, 0x65, 9, 0, 0, 0, 1, 0x41, 0, 0, 0, 9], 4, &mut out); // the last length overruns: dropped
        assert_eq!(out, [0, 0, 0, 1, 0x65, 9, 0, 0, 0, 1, 0x41]);
        out.clear();
        super::avcc_to_annexb(&[0, 1, 0x41, 0, 2, 0x41, 7], 2, &mut out); // 2-byte lengths
        assert_eq!(out, [0, 0, 0, 1, 0x41, 0, 0, 0, 1, 0x41, 7]);
        // avcC: version, profile, compat, level, 0xFC | (4-1), 0xE0 | 1 SPS, len 2, SPS, 1 PPS, len 1, PPS
        let (head, len) = super::parameter_sets(&[1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 2, 0x67, 1, 1, 0, 1, 0x68]).unwrap();
        assert_eq!((head, len), (vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68], 4));
        assert!(super::parameter_sets(&[1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 9, 0x67]).is_none()); // truncated
    }
}
