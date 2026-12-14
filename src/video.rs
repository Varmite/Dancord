//! Video attachments played in place: on Windows, Media Foundation decodes MP4/MOV/fragmented MP4 (H.264 High
//! profile, B-frames, HEVC when installed, AAC/MP3/etc.); on other platforms (or as fallback), mp4parse + openh264 +
//! symphonia play H.264/AAC MP4s.

use crate::discord::Ev;
use eframe::egui::{self, Context, TextureHandle};
use std::error::Error;
use std::io::{BufWriter, Cursor, Read, Write};
use std::num::NonZero;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
    pub volume: Arc<AtomicU32>,   // f32::to_bits(), 0.0..=1.0
    pub tex: TextureHandle,
}

impl Drop for Video {
    fn drop(&mut self) { self.done.store(true, Ordering::Relaxed); } // Log Out drops the whole App: the sound must stop with it
}

pub fn play(url: String, volume: f32, tx: Sender<Ev>, ctx: Context) -> Video {
    let tex = ctx.load_texture("video", egui::ColorImage::filled([1, 1], egui::Color32::BLACK), Default::default());
    let vol = Arc::new(AtomicU32::new(volume.clamp(0.0, 1.0).to_bits()));
    let v = Video { url: url.clone(), done: Arc::default(), paused: Arc::default(), started: Arc::default(),
        pos_ms: Arc::default(), dur_ms: Arc::default(), volume: vol.clone(), tex: tex.clone() };
    let (done, paused, started, pos, dur) = (v.done.clone(), v.paused.clone(), v.started.clone(), v.pos_ms.clone(), v.dur_ms.clone());
    std::thread::spawn(move || {
        let sh = Shared { done: &done, paused: &paused, started: &started, pos: &pos, dur: &dur, volume: &vol, tex, ctx: &ctx, tx: &tx };
        if let Err(e) = run(&url, &sh) {
            if !done.load(Ordering::Relaxed) { // don't complain if the user stopped it
                let _ = tx.send(Ev::Log(format!("video failed ({e}): {url}")));
                let _ = tx.send(Ev::Status(format!("Can't play this video ({e}). Shift-click it to download in the browser.")));
            }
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
    volume: &'a AtomicU32,
    tex: TextureHandle,
    ctx: &'a Context,
    tx: &'a Sender<Ev>,
}

/// Temp file deleted automatically when dropped (including on error or early stop).
struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
}

/// File extension from a URL's path (so Media Foundation recognizes .mp4/.mov/.webm/…); defaults to "mp4".
fn url_ext(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let name = path.rsplit('/').next().unwrap_or_default();
    name.rsplit_once('.').map(|(_, ext)| ext)
        .filter(|e| (2..=5).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("mp4")
}

/// Streams the video into a temp file (capped at 500 MiB), stopping early if the user cancels playback.
fn download_temp(url: &str, sh: &Shared) -> Result<TempFile, Box<dyn Error>> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("dancord-video-{}-{n}.{}", std::process::id(), url_ext(url)));
    let tmp = TempFile(path);
    let mut body = crate::discord::http().get(url).call()?.into_body().into_reader().take((500 << 20) + 1);
    let mut file = BufWriter::with_capacity(256 * 1024, std::fs::File::create(&tmp.0)?);
    let (mut buf, mut total) = (vec![0u8; 64 * 1024], 0u64);
    loop {
        if sh.done.load(Ordering::Relaxed) { return Ok(tmp); }
        let read = body.read(&mut buf)?;
        if read == 0 { break; }
        total += read as u64;
        if total > 500 << 20 { return Err("video is larger than 500 MB".into()); }
        file.write_all(&buf[..read])?;
    }
    file.flush()?;
    Ok(tmp)
}

fn run(url: &str, sh: &Shared) -> Result<(), Box<dyn Error>> {
    let tmp = download_temp(url, sh)?;
    if sh.done.load(Ordering::Relaxed) { return Ok(()); }
    #[cfg(windows)]
    {
        match mf::play(&tmp.0, sh) {
            Ok(()) => return Ok(()),
            Err(mf_err) => {
                if sh.done.load(Ordering::Relaxed) || sh.started.load(Ordering::Relaxed) { return Err(mf_err); }
                // Fall back to software MP4 + openh264 if Media Foundation couldn't open or decode this file.
                let bytes = std::fs::read(&tmp.0)?;
                return run_mp4(&bytes, sh).map_err(|_| mf_err);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let bytes = std::fs::read(&tmp.0)?;
        run_mp4(&bytes, sh)
    }
}

/// Optional audio sink + player: missing/busy audio devices degrade to muted video instead of failing playback.
struct AudioOut {
    _sink: rodio::MixerDeviceSink,
    player: rodio::Player,
}

impl AudioOut {
    fn start(audio: Option<(u16, u32, Vec<f32>)>, volume: f32, tx: &Sender<Ev>) -> Option<Self> {
        let (channels, rate, pcm) = audio?;
        let (Some(ch), Some(r)) = (NonZero::new(channels), NonZero::new(rate)) else { return None };
        let mut sink = match rodio::DeviceSinkBuilder::open_default_sink() {
            Ok(s) => s,
            Err(e) => { let _ = tx.send(Ev::Status(format!("Video plays without sound ({e})"))); return None; }
        };
        sink.log_on_drop(false);
        let player = rodio::Player::connect_new(sink.mixer());
        player.set_volume(volume.clamp(0.0, 1.0));
        player.append(rodio::buffer::SamplesBuffer::new(ch, r, pcm));
        Some(AudioOut { _sink: sink, player })
    }
    fn pause(&self) { self.player.pause(); }
    fn play(&self) { self.player.play(); }
    fn set_volume(&self, v: f32) { self.player.set_volume(v.clamp(0.0, 1.0)); }
}

fn run_mp4(bytes: &[u8], sh: &Shared) -> Result<(), Box<dyn Error>> {
    // mp4parse is Firefox's MP4 reader: it copes with what phones and editors write (QuickTime-style sound entries & co.)
    let file = mp4parse::read_mp4(&mut Cursor::new(bytes))?;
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
    if samples.is_empty() { return Err("fragmented MP4 without sample table".into()); }
    let scale = track.timescale.map_or(1, |s| s.0).max(1) as f64;
    // the decoder hands frames back in display order, so the nth one out is shown at the nth earliest composition time
    let mut times: Vec<i64> = samples.iter().map(|s| s.start_composition.0).collect();
    times.sort_unstable();
    let t0 = times.first().copied().unwrap_or(0);
    let secs = samples.iter().map(|s| s.end_composition.0).max().map_or(0.0, |e| (e - t0).max(0) as f64 / scale);
    let due = |n: usize| times.get(n).map_or(secs, |&t| (t - t0).max(0) as f64 / scale);
    sh.dur.store((secs * 1000.0) as u64, Ordering::Relaxed);

    // sound: all of it decoded up front (fast, and small next to the video), then played alongside
    let audio = match file.tracks.iter().find(|t| matches!(entry(t), Some(mp4parse::SampleEntry::Audio(_)))).map(|t| decode_aac(t, bytes)) {
        Some(Ok(pcm)) => Some(pcm),
        Some(Err(e)) => { let _ = sh.tx.send(Ev::Status(format!("Video plays without sound ({e})"))); None }
        None => None,
    };
    let audio_out = AudioOut::start(audio, f32::from_bits(sh.volume.load(Ordering::Relaxed)), sh.tx);

    // no flush after each frame: forcing frames out breaks B-frame reordering (openh264 then runs out of memory)
    let config = openh264::decoder::DecoderConfig::new().flush_after_decode(openh264::decoder::Flush::NoFlush);
    let mut dec = openh264::decoder::Decoder::with_api_config(openh264::OpenH264API::from_source(), config)?;
    let (mut clock, mut shown, mut rgba, mut frame) = (Clock::new(), 0usize, Vec::new(), Vec::new());
    for (i, s) in samples.iter().enumerate() {
        if sh.done.load(Ordering::Relaxed) { return Ok(()); }
        let Some(data) = bytes.get(s.start_offset.0 as usize..s.end_offset.0 as usize) else { continue };
        if i == 0 || s.sync { frame.extend(&head); } // first frame and keyframes get the parameter sets in front
        avcc_to_annexb(data, len_size, &mut frame);
        let decoded = dec.decode(&frame);
        frame.clear();
        if let Ok(Some(yuv)) = decoded {
            if !show_yuv(&yuv, due(shown), &mut clock, audio_out.as_ref(), &mut rgba, sh) { return Ok(()); }
            shown += 1;
        }
    }
    for yuv in dec.flush_remaining().unwrap_or_default() { // frames the decoder held back for reordering
        if !show_yuv(&yuv, due(shown), &mut clock, audio_out.as_ref(), &mut rgba, sh) { return Ok(()); }
        shown += 1;
    }
    if shown == 0 { return Err("could not decode any H.264 frames".into()); }
    while clock.now() < secs && clock.wait(audio_out.as_ref(), sh) {} // let the sound finish
    Ok(())
}

/// Waits until the frame is due (holding while paused), then puts it on screen. False: stopped.
fn show_rgba(w: usize, h: usize, rgba: &[u8], due: f64, clock: &mut Clock, audio: Option<&AudioOut>, sh: &Shared) -> bool {
    clock.sync(audio, sh);
    while clock.now() < due {
        if !clock.wait(audio, sh) { return false; }
    }
    let mut tex = sh.tex.clone();
    tex.set(egui::ColorImage::from_rgba_unmultiplied([w, h], rgba), egui::TextureOptions::LINEAR);
    sh.started.store(true, Ordering::Relaxed);
    sh.pos.store((due * 1000.0) as u64, Ordering::Relaxed);
    sh.ctx.request_repaint();
    true
}

fn show_yuv(yuv: &openh264::decoder::DecodedYUV, due: f64, clock: &mut Clock, audio: Option<&AudioOut>, rgba: &mut Vec<u8>, sh: &Shared) -> bool {
    use openh264::formats::YUVSource;
    let (w, h) = yuv.dimensions();
    rgba.resize(w * h * 4, 0);
    yuv.write_rgba8(rgba);
    show_rgba(w, h, rgba, due, clock, audio, sh)
}

/// Playback time in seconds; stands still while paused, and pauses/scales the sound with it.
struct Clock { base: Instant, before: f64, paused: bool, vol_bits: u32 }

impl Clock {
    fn new() -> Self { Clock { base: Instant::now(), before: 0.0, paused: false, vol_bits: u32::MAX } }
    fn now(&self) -> f64 { if self.paused { self.before } else { self.before + self.base.elapsed().as_secs_f64() } }

    fn sync(&mut self, audio: Option<&AudioOut>, sh: &Shared) {
        let want = sh.paused.load(Ordering::Relaxed);
        if want && !self.paused { self.before = self.now(); self.paused = true; if let Some(a) = audio { a.pause(); } }
        if !want && self.paused { self.base = Instant::now(); self.paused = false; if let Some(a) = audio { a.play(); } }
        let vb = sh.volume.load(Ordering::Relaxed);
        if vb != self.vol_bits {
            self.vol_bits = vb;
            if let Some(a) = audio { a.set_volume(f32::from_bits(vb)); }
        }
    }

    /// One short sleep, following the pause button and volume slider. False: stopped.
    fn wait(&mut self, audio: Option<&AudioOut>, sh: &Shared) -> bool {
        self.sync(audio, sh);
        std::thread::sleep(Duration::from_millis(4));
        !sh.done.load(Ordering::Relaxed)
    }
}

/// Converts Windows Media Foundation RGB32 (BGRX, positive top-down or negative bottom-up stride) into RGBA,
/// rotating 90/180/270° counter-clockwise per MF_MT_VIDEO_ROTATION (vertical phone clips).
#[cfg_attr(not(windows), allow(dead_code))]
fn bgrx_to_rgba(src: &[u8], w: usize, h: usize, stride: i32, rot: u32, out: &mut Vec<u8>) -> Option<(usize, usize)> {
    let abs = stride.unsigned_abs() as usize;
    if w == 0 || h == 0 || abs < w * 4 || src.len() < abs * h { return None; }
    let (ow, oh) = if rot == 90 || rot == 270 { (h, w) } else { (w, h) };
    out.resize(ow * oh * 4, 0);
    for r in 0..h {
        let sr = if stride < 0 { h - 1 - r } else { r };
        let row = &src[sr * abs..sr * abs + w * 4];
        for c in 0..w {
            let (dr, dc) = match rot {
                90 => (w - 1 - c, r),
                180 => (h - 1 - r, w - 1 - c),
                270 => (c, h - 1 - r),
                _ => (r, c),
            };
            let s = c * 4;
            let d = (dr * ow + dc) * 4;
            out[d] = row[s + 2];
            out[d + 1] = row[s + 1];
            out[d + 2] = row[s];
            out[d + 3] = 255;
        }
    }
    Some((ow, oh))
}

/// Windows Media Foundation playback: supports H.264 High profile, B-frames, fragmented MP4, MOV, HEVC (when
/// Windows' extension is installed), and AAC/MP3/Opus/PCM audio natively.
#[cfg(windows)]
mod mf {
    use super::{AudioOut, Clock, Shared, bgrx_to_rgba, show_rgba};
    use std::error::Error;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::core::HSTRING;

    const ALL: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
    const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
    const SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;

    struct Guard;
    impl Guard {
        fn start() -> windows::core::Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
            }
            Ok(Guard)
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) { unsafe { let _ = MFShutdown(); } }
    }

    unsafe fn video_layout(reader: &IMFSourceReader) -> windows::core::Result<(usize, usize, i32, u32)> {
        unsafe {
            let mt = reader.GetCurrentMediaType(VIDEO)?;
            let size = mt.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (w, h) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
            let stride = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or((w * 4) as i32);
            let rot = mt.GetUINT32(&MF_MT_VIDEO_ROTATION).unwrap_or(0);
            Ok((w, h, stride, rot))
        }
    }

    /// Decodes the first audio stream to interleaved f32 PCM, if the file has one.
    unsafe fn decode_audio(url: &HSTRING, sh: &Shared) -> Option<(u16, u32, Vec<f32>)> {
        unsafe {
            let reader = MFCreateSourceReaderFromURL(url, None).ok()?;
            reader.SetStreamSelection(ALL, false).ok()?;
            reader.SetStreamSelection(AUDIO, true).ok()?;
            let req = MFCreateMediaType().ok()?;
            req.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).ok()?;
            req.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float).ok()?;
            req.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32).ok()?;
            reader.SetCurrentMediaType(AUDIO, None, &req).ok()?;
            let cur = reader.GetCurrentMediaType(AUDIO).ok()?;
            let mut ch = cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).ok()? as u16;
            let mut rate = cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).ok()?;
            let mut pcm = Vec::<f32>::new();
            loop {
                if sh.done.load(Ordering::Relaxed) { return None; }
                let (mut flags, mut sample) = (0u32, None);
                reader.ReadSample(AUDIO, 0, None, Some(&mut flags), None, Some(&mut sample)).ok()?;
                if flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                    if let Ok(cur) = reader.GetCurrentMediaType(AUDIO) {
                        ch = cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(ch as u32) as u16;
                        rate = cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(rate);
                    }
                }
                if let Some(s) = sample {
                    let buf = s.ConvertToContiguousBuffer().ok()?;
                    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                    buf.Lock(&mut p, None, Some(&mut len)).ok()?;
                    let raw = std::slice::from_raw_parts(p, len as usize);
                    pcm.extend(raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                    let _ = buf.Unlock();
                }
                if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 { break; }
            }
            (!pcm.is_empty()).then_some((ch, rate, pcm))
        }
    }

    pub fn play(path: &Path, sh: &Shared) -> Result<(), Box<dyn Error>> {
        let _guard = Guard::start()?;
        let url = HSTRING::from(path.as_os_str());
        // SAFETY: Media Foundation COM calls; every buffer is unlocked before leaving its scope and Guard balances MFStartup.
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or("couldn't create MF attributes")?;
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromURL(&url, Some(&attrs))?;
            reader.SetStreamSelection(ALL, false)?;
            reader.SetStreamSelection(VIDEO, true)?;
            let req = MFCreateMediaType()?;
            req.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            req.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader.SetCurrentMediaType(VIDEO, None, &req)?;

            let mut secs = reader.GetPresentationAttribute(SOURCE, &MF_PD_DURATION)
                .ok().and_then(|p| u64::try_from(&p).ok())
                .map_or(0.0, |d| d as f64 / 10_000_000.0);
            if secs > 0.0 { sh.dur.store((secs * 1000.0) as u64, Ordering::Relaxed); }

            let mut layout = video_layout(&reader)?;
            let audio_out = AudioOut::start(decode_audio(&url, sh), f32::from_bits(sh.volume.load(Ordering::Relaxed)), sh.tx);
            if sh.done.load(Ordering::Relaxed) { return Ok(()); }

            let (mut clock, mut t0, mut shown, mut rgba) = (Clock::new(), None::<i64>, 0usize, Vec::new());
            loop {
                if sh.done.load(Ordering::Relaxed) { return Ok(()); }
                let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
                reader.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
                if flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
                    layout = video_layout(&reader)?;
                }
                if let Some(s) = sample {
                    let base = *t0.get_or_insert(ts);
                    let due = (ts - base).max(0) as f64 / 10_000_000.0;
                    if due > secs {
                        secs = due;
                        sh.dur.store((secs * 1000.0) as u64, Ordering::Relaxed);
                    }
                    let buf = s.ConvertToContiguousBuffer()?;
                    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                    buf.Lock(&mut p, None, Some(&mut len))?;
                    let src = std::slice::from_raw_parts(p, len as usize);
                    let dims = bgrx_to_rgba(src, layout.0, layout.1, layout.2, layout.3, &mut rgba);
                    let _ = buf.Unlock();
                    if let Some((ow, oh)) = dims {
                        if !show_rgba(ow, oh, &rgba, due, &mut clock, audio_out.as_ref(), sh) { return Ok(()); }
                        shown += 1;
                    }
                }
                if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 { break; }
            }
            if shown == 0 { return Err("no decodable video frames".into()); }
            while clock.now() < secs && clock.wait(audio_out.as_ref(), sh) {}
            Ok(())
        }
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
    if es.audio_codec != mp4parse::CodecType::AAC { return Err(format!("{:?} sound isn't supported", es.audio_codec).into()) };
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
        let (done, paused, started, pos, dur, vol) = (AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0), AtomicU32::new(1.0f32.to_bits()));
        let sh = Shared { done: &done, paused: &paused, started: &started, pos: &pos, dur: &dur, volume: &vol, tex: tex.clone(), ctx: &ctx, tx: &tx };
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

    #[test]
    fn bgrx_stride_and_rotation() {
        // 2x1 BGRX image: pixel (0,0)=red (BGRX 0,0,255,0), pixel (0,1)=blue (BGRX 255,0,0,0)
        let src = [0u8, 0, 255, 0, 255, 0, 0, 0];
        let mut out = Vec::new();
        assert_eq!(super::bgrx_to_rgba(&src, 2, 1, 8, 0, &mut out), Some((2, 1)));
        assert_eq!(out, [255, 0, 0, 255, 0, 0, 255, 255]);
        // 90° counter-clockwise (MF_MT_VIDEO_ROTATION): 2x1 becomes 1x2 (blue on top, red below)
        assert_eq!(super::bgrx_to_rgba(&src, 2, 1, 8, 90, &mut out), Some((1, 2)));
        assert_eq!(out, [0, 0, 255, 255, 255, 0, 0, 255]);
        // 270° counter-clockwise (90° clockwise): red on top, blue below
        assert_eq!(super::bgrx_to_rgba(&src, 2, 1, 8, 270, &mut out), Some((1, 2)));
        assert_eq!(out, [255, 0, 0, 255, 0, 0, 255, 255]);
        // negative stride (bottom-up 1x2): row 0 in memory is bottom (blue), row 1 is top (red)
        let bot_up = [255u8, 0, 0, 0, 0, 0, 255, 0];
        assert_eq!(super::bgrx_to_rgba(&bot_up, 1, 2, -4, 0, &mut out), Some((1, 2)));
        assert_eq!(out, [255, 0, 0, 255, 0, 0, 255, 255]);
        // url extension parsing
        assert_eq!(super::url_ext("https://cdn.discordapp.com/attachments/1/2/clip.mov?ex=1&hm=2"), "mov");
        assert_eq!(super::url_ext("https://example.com/noext"), "mp4");
    }
}
