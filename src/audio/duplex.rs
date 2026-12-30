//! Full-duplex Acoustic Echo Cancellation (AEC3), high-pass filtering, and
//! noise suppression powered by pure-Rust `sonora` (WebRTC APM port).
//!
//! Feeds 24 kHz playback reference audio (resampled 3:2 to 16 kHz) and cleans
//! 16 kHz microphone capture in 10 ms (160-sample) frames so near-end barge-in
//! survives loudspeaker playback without conservative energy muting.

#[cfg(feature = "aec")]
use std::collections::VecDeque;

const RATE_16K: usize = 16_000;
const FRAME_10MS_16K: usize = RATE_16K / 100; // 160 samples
const MAX_RENDER_BACKLOG: usize = RATE_16K; // 1 s cap against runaway queue

/// Stateful 3:2 rational linear resampler converting 24 kHz mono playback PCM
/// into 16 kHz mono reference PCM without phase drift across packet boundaries.
#[cfg(feature = "aec")]
struct Resample24To16 {
    phase: u8, // 0, 1, 2 (outputs 2 samples per 3 inputs)
    prev: i16,
}

#[cfg(feature = "aec")]
impl Default for Resample24To16 {
    fn default() -> Self {
        Self { phase: 0, prev: 0 }
    }
}

#[cfg(feature = "aec")]
impl Resample24To16 {
    fn push(&mut self, input_24k: &[i16], out_16k: &mut VecDeque<i16>) {
        // Output index mapping per 3 input samples (x0, x1, x2):
        // y0 = x0
        // y1 = 0.5 * x1 + 0.5 * x2
        for &s in input_24k {
            match self.phase {
                0 => {
                    out_16k.push_back(s);
                    self.phase = 1;
                }
                1 => {
                    self.prev = s;
                    self.phase = 2;
                }
                _ => {
                    let mid = ((i32::from(self.prev) + i32::from(s)) / 2) as i16;
                    out_16k.push_back(mid);
                    self.phase = 0;
                }
            }
        }
    }
}

/// Optional full-duplex AEC3 + NS + HPF processor. Zero-cost passthrough when
/// disabled via `DESKDIVE_AEC=0` or compiled without the `aec` feature.
pub(crate) struct DuplexAec {
    enabled: bool,
    #[cfg(feature = "aec")]
    apm: sonora::AudioProcessing,
    #[cfg(feature = "aec")]
    resampler: Resample24To16,
    #[cfg(feature = "aec")]
    render_queue: VecDeque<i16>,
    #[cfg(feature = "aec")]
    capture_pending: Vec<i16>,
    #[cfg(feature = "aec")]
    capture_ready: VecDeque<i16>,
    #[cfg(feature = "aec")]
    recent_render_frames: u32,
}

impl Default for DuplexAec {
    fn default() -> Self {
        let enabled = std::env::var("DESKDIVE_AEC").as_deref() == Ok("1");
        Self::with_enabled(enabled)
    }
}

impl DuplexAec {
    pub(crate) fn with_enabled(enabled: bool) -> Self {
        #[cfg(feature = "aec")]
        {
            use sonora::{
                AudioProcessing, Config, StreamConfig,
                config::{
                    AdaptiveDigital, EchoCanceller, FixedDigital, GainController2, HighPassFilter,
                    NoiseSuppression, NoiseSuppressionLevel,
                },
            };
            let config = Config {
                high_pass_filter: Some(HighPassFilter {
                    apply_in_full_band: true,
                }),
                echo_canceller: Some(EchoCanceller::default()),
                noise_suppression: Some(NoiseSuppression {
                    level: NoiseSuppressionLevel::Low,
                    analyze_linear_aec_output_when_available: true,
                }),
                gain_controller2: Some(GainController2 {
                    input_volume_controller: false,
                    adaptive_digital: Some(AdaptiveDigital {
                        headroom_db: 5.0,
                        max_gain_db: 24.0,
                        initial_gain_db: 12.0,
                        max_gain_change_db_per_second: 10.0,
                        max_output_noise_level_dbfs: -40.0,
                    }),
                    fixed_digital: FixedDigital::default(),
                }),
                ..Default::default()
            };
            let stream = StreamConfig::new(RATE_16K as u32, 1);
            let mut apm = AudioProcessing::builder()
                .config(config)
                .capture_config(stream)
                .render_config(stream)
                .echo_detector(true)
                .build();
            let _ = apm.set_stream_delay_ms(0);
            Self {
                enabled,
                apm,
                resampler: Resample24To16::default(),
                render_queue: VecDeque::with_capacity(FRAME_10MS_16K * 8),
                capture_pending: Vec::with_capacity(FRAME_10MS_16K * 2),
                capture_ready: VecDeque::with_capacity(FRAME_10MS_16K * 4),
                recent_render_frames: 0,
            }
        }
        #[cfg(not(feature = "aec"))]
        {
            let _ = enabled;
            Self { enabled: false }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[allow(dead_code)]
    pub(crate) fn has_recent_render(&self) -> bool {
        #[cfg(feature = "aec")]
        {
            self.enabled && self.recent_render_frames > 0
        }
        #[cfg(not(feature = "aec"))]
        {
            false
        }
    }

    #[allow(dead_code)]
    pub(crate) fn erle_db(&self) -> Option<f64> {
        #[cfg(feature = "aec")]
        {
            self.enabled
                .then(|| self.apm.statistics().echo_return_loss_enhancement)
                .flatten()
        }
        #[cfg(not(feature = "aec"))]
        {
            None
        }
    }

    /// Feed 24 kHz mono playback PCM as far-end echo cancellation reference.
    pub(crate) fn feed_playback_24k(&mut self, samples_24k: &[i16]) {
        #[cfg(feature = "aec")]
        {
            if !self.enabled || samples_24k.is_empty() {
                return;
            }
            self.resampler.push(samples_24k, &mut self.render_queue);
            if self.render_queue.len() > MAX_RENDER_BACKLOG {
                let drop = self.render_queue.len() - MAX_RENDER_BACKLOG;
                self.render_queue.drain(..drop);
            }
            self.drain_render_frames();
        }
        #[cfg(not(feature = "aec"))]
        {
            let _ = samples_24k;
        }
    }

    /// Feed 16 kHz mono playback PCM directly as far-end echo reference.
    #[cfg(test)]
    pub(crate) fn feed_playback_16k(&mut self, samples_16k: &[i16]) {
        #[cfg(feature = "aec")]
        {
            if !self.enabled || samples_16k.is_empty() {
                return;
            }
            self.render_queue.extend(samples_16k);
            if self.render_queue.len() > MAX_RENDER_BACKLOG {
                let drop = self.render_queue.len() - MAX_RENDER_BACKLOG;
                self.render_queue.drain(..drop);
            }
            self.drain_render_frames();
        }
        #[cfg(not(feature = "aec"))]
        {
            let _ = samples_16k;
        }
    }

    #[cfg(feature = "aec")]
    fn drain_render_frames(&mut self) {
        let mut frame = [0_i16; FRAME_10MS_16K];
        let mut out = [0_i16; FRAME_10MS_16K];
        while self.render_queue.len() >= FRAME_10MS_16K {
            for slot in &mut frame {
                *slot = self.render_queue.pop_front().unwrap_or(0);
            }
            let _ = self.apm.process_render_i16(&frame, &mut out);
            // Hold "recent render" for ~500 ms (50 x 10 ms frames) to cover room tail.
            self.recent_render_frames = 50;
        }
    }

    /// Clean 16 kHz mono microphone capture in place. Preserves exact packet
    /// length across arbitrary chunk sizes while running AEC3 on 10 ms frames.
    pub(crate) fn process_capture_16k(&mut self, samples_16k: &mut [i16]) {
        #[cfg(feature = "aec")]
        {
            if !self.enabled || samples_16k.is_empty() {
                return;
            }
            self.capture_pending.extend_from_slice(samples_16k);
            let mut frame = [0_i16; FRAME_10MS_16K];
            let mut out = [0_i16; FRAME_10MS_16K];
            let mut offset = 0;
            while self.capture_pending.len() - offset >= FRAME_10MS_16K {
                frame.copy_from_slice(&self.capture_pending[offset..offset + FRAME_10MS_16K]);
                offset += FRAME_10MS_16K;
                if self.apm.process_capture_i16(&frame, &mut out).is_ok() {
                    self.capture_ready.extend(out);
                } else {
                    self.capture_ready.extend(frame);
                }
                self.recent_render_frames = self.recent_render_frames.saturating_sub(1);
            }
            if offset > 0 {
                self.capture_pending.drain(..offset);
            }
            if self.capture_ready.len() >= samples_16k.len() {
                for slot in samples_16k.iter_mut() {
                    *slot = self.capture_ready.pop_front().unwrap_or(0);
                }
            } else {
                // During the first <10 ms warm-up, emit zero-padded silence rather
                // than unaligned raw echo to preserve fixed chunk cadence.
                samples_16k.fill(0);
            }
        }
        #[cfg(not(feature = "aec"))]
        {
            let _ = samples_16k;
        }
    }

    #[allow(dead_code)]
    pub(crate) fn reset_render_state(&mut self) {
        #[cfg(feature = "aec")]
        {
            self.render_queue.clear();
            self.recent_render_frames = 0;
        }
    }
}

#[cfg(all(test, feature = "aec"))]
mod tests {
    use super::*;

    fn rms(samples: &[i16]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum / samples.len() as f64).sqrt()
    }

    #[test]
    fn prop_duplex_aec3_attenuates_playback_echo_and_preserves_barge_in() {
        let mut aec = DuplexAec::with_enabled(true);
        assert!(aec.is_enabled());
        // Verify 24 kHz -> 16 kHz resampler exact ratio (300 -> 200 samples).
        let mut r = Resample24To16::default();
        let mut q = VecDeque::new();
        r.push(&vec![1000_i16; 300], &mut q);
        assert_eq!(q.len(), 200);

        // Simulate 2.4 s of loudspeaker playback (multi-tone speech-like band)
        // coupled into the microphone with 15 ms (240 samples) acoustic delay and 0.65 gain.
        let total = RATE_16K * 24 / 10;
        let delay = 240;
        let mut far = vec![0_i16; total];
        for (i, slot) in far.iter_mut().enumerate() {
            let t = i as f64 / RATE_16K as f64;
            let sig = 0.45 * (2.0 * std::f64::consts::PI * 310.0 * t).sin()
                + 0.30 * (2.0 * std::f64::consts::PI * 690.0 * t).sin()
                + 0.25 * (2.0 * std::f64::consts::PI * 1430.0 * t).sin();
            *slot = (sig * 12_000.0) as i16;
        }
        let mut echo_tail_in = Vec::new();
        let mut echo_tail_out = Vec::new();
        let mut barge_out = Vec::new();

        // Feed in irregular chunk sizes (1..=370) to prove arbitrary-chunk invariance.
        let chunks = [160, 128, 320, 77, 255, 193, 370];
        let mut pos = 0;
        let mut ci = 0;
        while pos < total {
            let len = chunks[ci % chunks.len()].min(total - pos);
            ci += 1;
            aec.feed_playback_16k(&far[pos..pos + len]);
            let mut mic = vec![0_i16; len];
            for (k, slot) in mic.iter_mut().enumerate() {
                let idx = pos + k;
                let echo = if idx >= delay {
                    0.65 * f64::from(far[idx - delay])
                } else {
                    0.0
                };
                // Near-end user barge-in during the final 0.4 s (distinct 520 Hz + 1180 Hz voice).
                let near = if idx >= RATE_16K * 20 / 10 {
                    let t = idx as f64 / RATE_16K as f64;
                    (0.6 * (2.0 * std::f64::consts::PI * 520.0 * t).sin()
                        + 0.4 * (2.0 * std::f64::consts::PI * 1180.0 * t).sin())
                        * 10_000.0
                } else {
                    0.0
                };
                *slot = (echo + near).clamp(-32_767.0, 32_767.0) as i16;
            }
            let raw_copy = mic.clone();
            aec.process_capture_16k(&mut mic);
            assert_eq!(mic.len(), len);
            if pos >= RATE_16K * 12 / 10 && pos + len <= RATE_16K * 19 / 10 {
                echo_tail_in.extend_from_slice(&raw_copy);
                echo_tail_out.extend_from_slice(&mic);
            }
            if pos >= RATE_16K * 21 / 10 {
                barge_out.extend_from_slice(&mic);
            }
            pos += len;
        }
        let in_rms = rms(&echo_tail_in);
        let out_rms = rms(&echo_tail_out).max(1.0);
        let atten_db = 20.0 * (in_rms / out_rms).log10();
        assert!(
            atten_db >= 10.0,
            "expected >= 10 dB AEC3 attenuation on delayed echo, got {atten_db:.2} dB (in={in_rms:.1}, out={out_rms:.1})"
        );
        let barge_rms = rms(&barge_out);
        assert!(
            barge_rms >= 1_500.0,
            "near-end barge-in must survive AEC3, got rms={barge_rms:.1}"
        );
    }

    #[test]
    fn prop_duplex_agc2_lifts_quiet_headset_speech() {
        let mut aec = DuplexAec::with_enabled(true);
        let mut input = Vec::new();
        let mut output = Vec::new();
        let total = RATE_16K * 15 / 10; // 1.5 s quiet speech (peak ~250)
        for i in (0..total).step_by(320) {
            let mut blk: Vec<i16> = (i..i + 320)
                .map(|idx| {
                    let t = idx as f64 / RATE_16K as f64;
                    let sig = 0.55 * (2.0 * std::f64::consts::PI * 220.0 * t).sin()
                        + 0.30 * (2.0 * std::f64::consts::PI * 580.0 * t).sin()
                        + 0.15 * (2.0 * std::f64::consts::PI * 1160.0 * t).sin();
                    (sig * 250.0) as i16
                })
                .collect();
            if i >= RATE_16K / 2 {
                input.extend_from_slice(&blk);
            }
            aec.process_capture_16k(&mut blk);
            if i >= RATE_16K / 2 {
                output.extend_from_slice(&blk);
            }
        }
        let in_rms = rms(&input);
        let out_rms = rms(&output);
        assert!(
            out_rms >= in_rms * 1.5,
            "expected AGC2 + Low NS to lift quiet 3.5 mm speech, got in={in_rms:.1} out={out_rms:.1}"
        );
    }
}
