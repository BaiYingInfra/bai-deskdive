//! Zero-asset Hann-windowed 24 kHz PCM earcons for crisp non-intrusive voice feedback.
//! Strictly opt-in via `DESKDIVE_EARCONS=1` so headless runs and automated tests stay silent.

use std::sync::{Arc, OnceLock};

use super::AudioBackend;
use crate::models::Pcm;

const SAMPLE_RATE: f32 = 24_000.0;
const MAX_PEAK: f32 = 0.16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Earcon {
    /// Soft rising C5 -> E5 chime when ready to listen.
    Listening,
    /// Brief crisp G5 acknowledgment tap when a voice command is accepted.
    Ack,
    /// Warm resolving E5 -> G5 chime when an action finishes cleanly.
    Done,
    /// Gentle descending E5 -> C5 cue when interrupted or stopped.
    Stop,
}

pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("DESKDIVE_EARCONS")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

fn append_tone(out: &mut Vec<i16>, freq_hz: f32, duration_ms: u32, gain: f32) {
    let total = ((SAMPLE_RATE * duration_ms as f32) / 1000.0).round() as usize;
    if total < 2 {
        return;
    }
    let gain = gain.clamp(0.0, MAX_PEAK);
    let scale = f32::from(i16::MAX) * gain;
    let denom = (total - 1) as f32;
    for i in 0..total {
        let t = i as f32 / SAMPLE_RATE;
        // Raised-cosine Hann window guarantees 0.0 endpoints (zero speaker click/pop).
        let window = 0.5 * (1.0 - (std::f32::consts::TAU * (i as f32 / denom)).cos());
        let wave = (std::f32::consts::TAU * freq_hz * t).sin();
        let sample = (wave * window * scale).round() as i16;
        out.push(sample);
    }
}

pub fn synthesize(kind: Earcon) -> Pcm {
    let mut pcm = Vec::with_capacity(3_000);
    match kind {
        Earcon::Listening => {
            append_tone(&mut pcm, 523.25, 42, 0.12);
            append_tone(&mut pcm, 659.25, 52, 0.14);
        }
        Earcon::Ack => {
            append_tone(&mut pcm, 783.99, 52, 0.11);
        }
        Earcon::Done => {
            append_tone(&mut pcm, 659.25, 45, 0.12);
            append_tone(&mut pcm, 783.99, 62, 0.14);
        }
        Earcon::Stop => {
            append_tone(&mut pcm, 659.25, 45, 0.13);
            append_tone(&mut pcm, 493.88, 55, 0.14);
        }
    }
    pcm
}

pub fn play_if_enabled(audio: &Option<Arc<dyn AudioBackend>>, muted: bool, kind: Earcon) {
    if muted || !enabled() {
        return;
    }
    let Some(audio) = audio.clone() else {
        return;
    };
    if audio.is_playing() {
        return;
    }
    let pcm = synthesize(kind);
    tokio::spawn(async move {
        let _ = audio.play_24k(pcm).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_earcons_are_bounded_and_click_free() {
        let max_allowed = (f32::from(i16::MAX) * 0.18).ceil() as i32;
        for kind in [Earcon::Listening, Earcon::Ack, Earcon::Done, Earcon::Stop] {
            let pcm = synthesize(kind);
            assert!(
                (1_000..=3_600).contains(&pcm.len()),
                "{kind:?} len={} out of 40-150ms range",
                pcm.len()
            );
            assert_eq!(pcm[0], 0, "{kind:?} must start at 0 to avoid pop");
            assert_eq!(*pcm.last().unwrap(), 0, "{kind:?} must end at 0 to avoid pop");
            let peak = pcm.iter().map(|&s| i32::from(s).abs()).max().unwrap_or(0);
            assert!(peak > 500, "{kind:?} should be audible (peak={peak})");
            assert!(
                peak <= max_allowed,
                "{kind:?} peak {peak} exceeded safety cap {max_allowed}"
            );
        }
    }
}
