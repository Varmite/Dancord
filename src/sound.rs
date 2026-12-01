//! Sound effects at the moments Discord plays one (messages, calls, mute, people coming and going).
//! The tones are synthesised here, our own: not Discord's recordings.

use rodio::{DeviceSinkBuilder, MixerDeviceSink};
use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const RATE: u32 = 48_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sfx { Message, Mention, Join, Leave, Mute, Unmute, Deafen, Undeafen, Disconnect, StreamStart, StreamStop, ViewerJoin, ViewerLeave }

/// (frequency Hz, seconds) notes, played one after another.
fn notes(s: Sfx) -> &'static [(f32, f32)] {
    match s {
        Sfx::Message => &[(988.0, 0.07), (1319.0, 0.16)],
        Sfx::Mention => &[(1319.0, 0.06), (988.0, 0.06), (1319.0, 0.16)], // brighter and busier: someone wants you
        Sfx::Join => &[(659.0, 0.08), (880.0, 0.14)],
        Sfx::Leave => &[(880.0, 0.08), (659.0, 0.14)],
        Sfx::Mute => &[(523.0, 0.06), (392.0, 0.10)],
        Sfx::Unmute => &[(392.0, 0.06), (523.0, 0.10)],
        Sfx::Deafen => &[(440.0, 0.06), (330.0, 0.06), (262.0, 0.12)],
        Sfx::Undeafen => &[(262.0, 0.06), (330.0, 0.06), (440.0, 0.12)],
        Sfx::Disconnect => &[(784.0, 0.08), (587.0, 0.08), (392.0, 0.18)],
        // going live: a bright rising run up to a held top note; stopping: the same falling away
        Sfx::StreamStart => &[(587.0, 0.05), (784.0, 0.05), (988.0, 0.05), (1175.0, 0.18)],
        Sfx::StreamStop => &[(1175.0, 0.05), (988.0, 0.05), (784.0, 0.05), (587.0, 0.16)],
        // someone started or stopped watching your stream: short, high and quiet beside the go-live run
        Sfx::ViewerJoin => &[(1568.0, 0.05), (2093.0, 0.10)],
        Sfx::ViewerLeave => &[(2093.0, 0.05), (1568.0, 0.10)],
    }
}

/// Incoming: a quick four-note ring; outgoing: a slow two-note ringback. Each repeats after a pause.
fn ring_notes(incoming: bool) -> (&'static [(f32, f32)], f32) {
    if incoming { (&[(784.0, 0.12), (988.0, 0.12), (784.0, 0.12), (988.0, 0.16)], 1.2) } else { (&[(523.0, 0.35), (659.0, 0.45)], 1.6) }
}

/// Mono samples: each note a soft bell (sine plus a little octave), quick attack, gentle decay.
fn render(notes: &[(f32, f32)], pause: f32) -> Vec<f32> {
    let mut out = Vec::new();
    for &(f, secs) in notes {
        let n = (secs * RATE as f32) as usize;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let env = (t / 0.005).min(1.0) * (1.0 - i as f32 / n as f32).powf(1.5);
            let w = std::f32::consts::TAU * f * t;
            out.push(0.22 * env * (w.sin() + 0.25 * (2.0 * w).sin()));
        }
        out.extend(std::iter::repeat_n(0.0, (0.015 * RATE as f32) as usize)); // a breath between notes
    }
    out.extend(std::iter::repeat_n(0.0, (pause * RATE as f32) as usize));
    out
}

/// Plays `samples` once, or over and over until `stop` is set.
struct Clip { samples: Arc<[f32]>, at: usize, stop: Option<Arc<AtomicBool>> }

impl Iterator for Clip {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.at == self.samples.len() {
            match &self.stop { Some(s) if !s.load(Ordering::Relaxed) => self.at = 0, _ => return None }
        }
        if self.stop.as_ref().is_some_and(|s| s.load(Ordering::Relaxed)) { return None; }
        self.at += 1;
        Some(self.samples[self.at - 1])
    }
}

impl rodio::Source for Clip {
    fn current_span_len(&self) -> Option<usize> { None }
    fn channels(&self) -> rodio::ChannelCount { NonZero::new(1).unwrap() }
    fn sample_rate(&self) -> rodio::SampleRate { NonZero::new(RATE).unwrap() }
    fn total_duration(&self) -> Option<Duration> { None }
}

/// The speakers (opened on first use) and the ring playing, if any.
#[derive(Default)]
pub struct Sounds {
    sink: Option<MixerDeviceSink>,
    ring: Option<(bool, Arc<AtomicBool>)>, // (incoming, stop)
}

impl Sounds {
    pub fn play(&mut self, s: Sfx) {
        let samples: Arc<[f32]> = render(notes(s), 0.0).into();
        self.add(Clip { samples, at: 0, stop: None });
    }

    /// Call every frame: `want` Some(incoming) keeps that ring going, None silences it.
    pub fn ring(&mut self, want: Option<bool>) {
        if self.ring.as_ref().map(|r| r.0) == want { return; }
        if let Some((_, stop)) = self.ring.take() { stop.store(true, Ordering::Relaxed); }
        if let Some(incoming) = want {
            let (n, pause) = ring_notes(incoming);
            let stop = Arc::new(AtomicBool::new(false));
            self.add(Clip { samples: render(n, pause).into(), at: 0, stop: Some(stop.clone()) });
            self.ring = Some((incoming, stop));
        }
    }

    fn add(&mut self, clip: Clip) {
        if self.sink.is_none() {
            // no speakers: stay quiet, try again next time
            self.sink = DeviceSinkBuilder::open_default_sink().ok().map(|mut s| { s.log_on_drop(false); s });
        }
        if let Some(s) = &self.sink { s.mixer().add(clip); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_play_once_or_loop_until_stopped() {
        let samples: Arc<[f32]> = render(notes(Sfx::Message), 0.0).into();
        assert!(samples.iter().all(|s| s.abs() <= 0.3) && samples.iter().any(|s| s.abs() > 0.1)); // audible, never clipping
        assert_eq!(Clip { samples: samples.clone(), at: 0, stop: None }.count(), samples.len());
        let stop = Arc::new(AtomicBool::new(false));
        let mut ring = Clip { samples: samples.clone(), at: 0, stop: Some(stop.clone()) };
        assert_eq!(ring.by_ref().take(samples.len() * 3).count(), samples.len() * 3); // keeps going
        stop.store(true, Ordering::Relaxed);
        assert!(ring.next().is_none());
    }
}
