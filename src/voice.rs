//! Voice messages and audio attachments: download the file, decode it in pure Rust (Ogg/Opus here; MP3, FLAC,
//! WAV, AAC/M4A, ALAC, Vorbis, AIFF, CAF and MKV through rodio's Symphonia), play it on the default output.

use crate::discord::Ev;
use eframe::egui::Context;
use opus_pure::{MAX_PACKET_SAMPLES, OggOpusReader, Trim};
use std::error::Error;
use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

/// One voice message playing. `done` doubles as the stop button: set it to stop, the thread sets it when finished.
pub struct Playing {
    pub url: String,
    pub done: Arc<AtomicBool>,
    pub pos_ms: Arc<AtomicU64>,
    pub len_ms: Arc<AtomicU64>, // 0 until the file is downloaded and its length known
    seek: Arc<AtomicU64>,       // a jump asked for: millionths of the length; NO_SEEK when none
}

const NO_SEEK: u64 = u64::MAX;

impl Playing {
    /// Jumps to `frac` (0–1) of the way through; asked before the file has loaded, it starts there.
    pub fn seek(&self, frac: f32) {
        self.seek.store((frac.clamp(0.0, 1.0) * 1e6) as u64, Ordering::Relaxed);
    }
}

impl Drop for Playing {
    fn drop(&mut self) { self.done.store(true, Ordering::Relaxed); } // Log Out drops the whole App: the sound must stop with it
}

pub fn play(url: String, tx: Sender<Ev>, ctx: Context) -> Playing {
    let p = Playing { url: url.clone(), done: Arc::default(), pos_ms: Arc::default(), len_ms: Arc::default(), seek: Arc::new(AtomicU64::new(NO_SEEK)) };
    let (done, pos, len, seek) = (p.done.clone(), p.pos_ms.clone(), p.len_ms.clone(), p.seek.clone());
    std::thread::spawn(move || {
        if let Err(e) = run(&url, &done, &pos, &len, &seek, &ctx) {
            let _ = tx.send(Ev::Status(format!("Audio: {e}")));
        }
        done.store(true, Ordering::Relaxed);
        ctx.request_repaint();
    });
    p
}

fn run(url: &str, done: &AtomicBool, pos: &AtomicU64, len: &AtomicU64, seek: &AtomicU64, ctx: &Context) -> Result<(), Box<dyn Error>> {
    let bytes = crate::discord::http().get(url).call()?.body_mut().with_config().limit(512 << 20).read_to_vec()?; // Nitro uploads go to 500 MB
    if done.load(Ordering::Relaxed) { return Ok(()); } // stopped while downloading
    let mut sink = rodio::DeviceSinkBuilder::open_default_sink()?;
    sink.log_on_drop(false);
    let player = rodio::Player::connect_new(sink.mixer());
    if is_ogg_opus(&bytes) { // Symphonia has no Opus decoder
        let (channels, pcm) = decode(&bytes)?;
        len.store((pcm.len() / channels.max(1) as usize / 48) as u64, Ordering::Relaxed);
        player.append(rodio::buffer::SamplesBuffer::new(NonZero::new(channels).ok_or("no channels")?, NonZero::new(48_000).unwrap(), pcm));
    } else {
        let n = bytes.len() as u64;
        let mut b = rodio::Decoder::builder().with_data(std::io::Cursor::new(bytes)).with_byte_len(n).with_seekable(true);
        let ext = url.split(['?', '#']).next().unwrap_or("").rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        if let Some(ext) = ext.filter(|e| e.len() <= 5) { b = b.with_hint(&ext); }
        let source = b.build().map_err(|e| format!("can't play this file ({e})"))?;
        len.store(rodio::Source::total_duration(&source).map_or(0, |d| d.as_millis() as u64), Ordering::Relaxed);
        player.append(source);
    }
    while !player.empty() && !done.load(Ordering::Relaxed) {
        let to = seek.swap(NO_SEEK, Ordering::Relaxed); // only the latest drag position counts
        if to != NO_SEEK {
            let _ = player.try_seek(Duration::from_millis(len.load(Ordering::Relaxed) * to / 1_000_000)); // a format that can't seek just keeps playing
        }
        pos.store(player.get_pos().as_millis() as u64, Ordering::Relaxed);
        ctx.request_repaint(); // moves the progress bar
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// An Ogg file whose first stream is Opus (its first page carries the "OpusHead" packet).
fn is_ogg_opus(bytes: &[u8]) -> bool {
    bytes.starts_with(b"OggS") && bytes.get(28..36) == Some(b"OpusHead")
}

/// Ogg/Opus bytes to interleaved 48 kHz samples.
fn decode(bytes: &[u8]) -> Result<(u16, Vec<f32>), Box<dyn Error>> {
    let mut reader = OggOpusReader::new(std::io::Cursor::new(bytes))?;
    let head = reader.head().clone();
    let channels = head.channel_count as usize;
    let mut decoder = head.decoder(48_000)?;
    let mut trim = Trim::new(&head, 48_000, channels)?; // drops the encoder delay and end padding
    let mut block = vec![0.0f32; MAX_PACKET_SAMPLES * channels];
    let mut out = Vec::new();
    for packet in reader.packets() {
        let packet = packet?;
        let n = decoder.decode(&packet.data, MAX_PACKET_SAMPLES, &mut block)?;
        out.extend_from_slice(trim.keep(&packet, &block[..n * channels]));
    }
    Ok((channels as u16, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::{Application, MAX_PACKET_BYTES, OggOpusWriter, OpusEncoder, OpusHead};

    #[test]
    fn decodes_other_formats() { // a 1 s 8 kHz mono WAV, through the same Symphonia path as MP3/FLAC/M4A
        let pcm: Vec<u8> = (0..8000).flat_map(|i| (((i as f32 * 0.3).sin() * 8000.0) as i16).to_le_bytes()).collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + pcm.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        for v in [16u32, 1 | 1 << 16, 8000, 16000, 2 | 16 << 16] { wav.extend(v.to_le_bytes()); } // PCM, mono, 8 kHz, 16-bit
        wav.extend(b"data");
        wav.extend((pcm.len() as u32).to_le_bytes());
        wav.extend(pcm);
        assert!(!is_ogg_opus(&wav));
        let n = wav.len() as u64;
        let src = rodio::Decoder::builder().with_data(std::io::Cursor::new(wav)).with_byte_len(n).with_seekable(true).with_hint("wav").build().unwrap();
        assert_eq!(rodio::Source::total_duration(&src).map(|d| d.as_millis()), Some(1000));
    }

    #[test]
    fn decodes_ogg_opus() {
        let mut enc = OpusEncoder::new(48_000, 1, Application::Voip).unwrap();
        let mut w = OggOpusWriter::new(Vec::new(), OpusHead::for_encoder(&enc, 48_000)).unwrap();
        let tone: Vec<f32> = (0..48_000).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5).collect();
        let mut packet = vec![0u8; MAX_PACKET_BYTES];
        for frame in tone.chunks_exact(960) {
            let n = enc.encode(frame, 960, &mut packet).unwrap();
            w.write_packet(&packet[..n]).unwrap();
        }
        let file = w.finish().unwrap();
        assert!(is_ogg_opus(&file) && !is_ogg_opus(b"ID3 an mp3"));
        let (channels, pcm) = decode(&file).unwrap();
        assert_eq!(channels, 1);
        assert!(pcm.len() > 45_000 && pcm.len() <= 48_000, "{} samples", pcm.len()); // ~1 s, minus the encoder delay
        assert!(pcm.iter().any(|s| s.abs() > 0.2)); // the tone survived
    }
}
