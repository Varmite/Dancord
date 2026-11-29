//! Voice messages: download the Ogg/Opus file, decode it in pure Rust, play it on the default output.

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
}

pub fn play(url: String, tx: Sender<Ev>, ctx: Context) -> Playing {
    let p = Playing { url: url.clone(), done: Arc::default(), pos_ms: Arc::default() };
    let (done, pos) = (p.done.clone(), p.pos_ms.clone());
    std::thread::spawn(move || {
        if let Err(e) = run(&url, &done, &pos, &ctx) {
            let _ = tx.send(Ev::Status(format!("Voice message: {e}")));
        }
        done.store(true, Ordering::Relaxed);
        ctx.request_repaint();
    });
    p
}

fn run(url: &str, done: &AtomicBool, pos: &AtomicU64, ctx: &Context) -> Result<(), Box<dyn Error>> {
    let bytes = ureq::get(url).call()?.body_mut().with_config().limit(25 << 20).read_to_vec()?;
    let (channels, pcm) = decode(&bytes)?;
    let mut sink = rodio::DeviceSinkBuilder::open_default_sink()?;
    sink.log_on_drop(false);
    let player = rodio::Player::connect_new(sink.mixer());
    player.append(rodio::buffer::SamplesBuffer::new(NonZero::new(channels).ok_or("no channels")?, NonZero::new(48_000).unwrap(), pcm));
    while !player.empty() && !done.load(Ordering::Relaxed) {
        pos.store(player.get_pos().as_millis() as u64, Ordering::Relaxed);
        ctx.request_repaint(); // moves the progress bar
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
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
    fn decodes_ogg_opus() {
        let mut enc = OpusEncoder::new(48_000, 1, Application::Voip).unwrap();
        let mut w = OggOpusWriter::new(Vec::new(), OpusHead::for_encoder(&enc, 48_000)).unwrap();
        let tone: Vec<f32> = (0..48_000).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5).collect();
        let mut packet = vec![0u8; MAX_PACKET_BYTES];
        for frame in tone.chunks_exact(960) {
            let n = enc.encode(frame, 960, &mut packet).unwrap();
            w.write_packet(&packet[..n]).unwrap();
        }
        let (channels, pcm) = decode(&w.finish().unwrap()).unwrap();
        assert_eq!(channels, 1);
        assert!(pcm.len() > 45_000 && pcm.len() <= 48_000, "{} samples", pcm.len()); // ~1 s, minus the encoder delay
        assert!(pcm.iter().any(|s| s.abs() > 0.2)); // the tone survived
    }
}
