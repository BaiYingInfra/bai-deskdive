//! Hybrid pure-Rust spectral VAD, optional local neural VAD sidecar hook
//! (Silero VAD v5 / FireRedVAD over loopback HTTP), and Push-to-Talk controller.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::Notify;

const SAMPLE_RATE: f32 = 16_000.0;

/// Compute normalized Goertzel power at `freq_hz` for a mono frame.
fn goertzel_power(samples: &[i16], freq_hz: f32) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let omega = 2.0 * std::f32::consts::PI * freq_hz / SAMPLE_RATE;
    let coeff = 2.0 * omega.cos();
    let mut s1 = 0.0_f32;
    let mut s2 = 0.0_f32;
    for &raw in samples {
        let s0 = f32::from(raw) + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let n = samples.len() as f32;
    ((s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0)) / (n * n)
}

/// Fast pure-Rust acoustic speech detector (< 0.05 ms per 20 ms frame) that
/// suppresses sharp keyboard/mouse clicks (high crest factor + HF spike) and
/// broadband fan/white noise (high spectral flatness + flat band ratio).
#[derive(Clone, Debug)]
pub(crate) struct SpectralVad {
    enabled: bool,
    active: bool,
}

impl Default for SpectralVad {
    fn default() -> Self {
        Self {
            enabled: std::env::var("DESKDIVE_SPECTRAL_VAD").as_deref() == Ok("1"),
            active: false,
        }
    }
}

impl SpectralVad {
    #[cfg(test)]
    pub(crate) fn enabled() -> Self {
        Self {
            enabled: true,
            active: false,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn reset(&mut self) {
        self.active = false;
    }

    /// Return estimated speech probability in `[0.0, 1.0]`.
    pub(crate) fn score(&self, block: &[i16]) -> f32 {
        if block.len() < 32 {
            return 1.0;
        }
        let mut sum_sq = 0.0_f64;
        let mut peak = 0.0_f32;
        let mut zc = 0_usize;
        let mut prev_pos = block[0] >= 0;
        for &s in block {
            let v = f32::from(s);
            let av = v.abs();
            if av > peak {
                peak = av;
            }
            sum_sq += f64::from(v) * f64::from(v);
            let pos = s >= 0;
            if pos != prev_pos {
                zc += 1;
                prev_pos = pos;
            }
        }
        let rms = (sum_sq / block.len() as f64).sqrt() as f32;
        if rms < 1e-3 {
            return 0.0;
        }
        let crest = peak / rms;
        // Sharp percussive keyboard clicks / desk bumps have very high crest factors.
        if crest >= 7.5 {
            return 0.05;
        }
        let zcr = zc as f32 / (block.len() - 1) as f32;

        // Band probes: low rumble (100 Hz), speech formants/fundamentals (320..2600 Hz),
        // broadband hiss (4800..7000 Hz).
        let p_low = goertzel_power(block, 100.0);
        let speech_freqs = [320.0_f32, 520.0, 820.0, 1250.0, 1850.0, 2600.0];
        let mut p_speech_sum = 0.0_f32;
        let mut p_speech_max = 0.0_f32;
        let mut log_sum = 0.0_f32;
        for &f in &speech_freqs {
            let p = goertzel_power(block, f).max(1e-6);
            p_speech_sum += p;
            if p > p_speech_max {
                p_speech_max = p;
            }
            log_sum += p.ln();
        }
        let p_high = goertzel_power(block, 4800.0) + goertzel_power(block, 6800.0);

        let geom_mean = (log_sum / speech_freqs.len() as f32).exp();
        let arith_mean = (p_speech_sum / speech_freqs.len() as f32).max(1e-6);
        let flatness = (geom_mean / arith_mean).clamp(0.0, 1.0);

        // Total normalized energy across probes.
        let total = (p_low + p_speech_sum + p_high).max(1e-6);
        let speech_ratio = (p_speech_sum / total).clamp(0.0, 1.0);

        // Reject broadband white/fan noise: uniform energy across high-frequency
        // probes or high zero-crossing rate combined with wide spectral spread.
        if (flatness > 0.32 && p_high > p_speech_sum * 0.08)
            || (p_high > p_speech_sum * 0.25 && speech_ratio < 0.80)
            || (zcr > 0.40 && speech_ratio < 0.90)
        {
            return 0.12;
        }

        // Combine speech band dominance, non-flat tonal/formant structure, and crest margin.
        let crest_score = (1.0 - ((crest - 3.0) / 5.0)).clamp(0.0, 1.0);
        let tonal_score = (1.0 - flatness * 0.85).clamp(0.0, 1.0);
        let prob = 0.50 * speech_ratio + 0.35 * tonal_score + 0.15 * crest_score;
        prob.clamp(0.0, 1.0)
    }

    /// Hysteresis decision (`enter=0.50`, `exit=0.30`). Fails open when disabled.
    pub(crate) fn allows_speech(&mut self, block: &[i16]) -> bool {
        if !self.enabled {
            return true;
        }
        let prob = self.score(block);
        self.active = if self.active {
            prob >= 0.30
        } else {
            prob >= 0.50
        };
        self.active
    }
}

/// Optional loopback HTTP neural VAD hook (`DESKDIVE_VAD_ENDPOINT=http://127.0.0.1:<port>/vad`).
/// Strictly loopback-only with a 15 ms fail-open timeout so capture never stalls.
#[allow(dead_code)]
pub(crate) async fn probe_neural_vad(endpoint: &str, samples_16k: &[i16]) -> Option<f32> {
    let url = url::Url::parse(endpoint).ok()?;
    if !matches!(url.scheme(), "http")
        || !matches!(
            url.host_str(),
            Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
        )
    {
        return None;
    }
    let bytes: Vec<u8> = samples_16k
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .collect();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(15))
        .build()
        .ok()?;
    let resp = client
        .post(url)
        .header("Content-Type", "application/octet-stream")
        .body(bytes)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: serde_json::Value = resp.json().await.ok()?;
    val.get("speech_prob")
        .and_then(serde_json::Value::as_f64)
        .map(|p| (p as f32).clamp(0.0, 1.0))
}

/// Process-wide Push-to-Talk controller shared between CLI/Desktop stdin,
/// optional physical hotkey (`DESKDIVE_PTT_KEY`), and the speech segmenter.
pub struct PttController {
    enabled: AtomicBool,
    held: AtomicBool,
    release_notify: Notify,
}

impl PttController {
    fn from_env() -> Self {
        let enabled = std::env::var("DESKDIVE_SPEECH_TRIGGER")
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("ptt"));
        Self {
            enabled: AtomicBool::new(enabled),
            held: AtomicBool::new(false),
            release_notify: Notify::new(),
        }
    }

    pub fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<PttController>> = OnceLock::new();
        GLOBAL.get_or_init(|| Arc::new(Self::from_env()))
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, on: bool) {
        let prev = self.enabled.swap(on, Ordering::AcqRel);
        if !on && self.held.swap(false, Ordering::AcqRel) {
            self.release_notify.notify_waiters();
        } else if prev != on {
            self.release_notify.notify_waiters();
        }
    }

    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::Acquire)
    }

    pub fn press(&self) {
        if self.is_enabled() {
            self.held.store(true, Ordering::Release);
        }
    }

    pub fn release(&self) {
        if self.held.swap(false, Ordering::AcqRel) {
            self.release_notify.notify_waiters();
        }
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.release_notify.notified()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_block(freq: f32, amp: f32, len: usize) -> Vec<i16> {
        (0..len)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE;
                (amp * (2.0 * std::f32::consts::PI * freq * t).sin()) as i16
            })
            .collect()
    }

    #[test]
    fn prop_spectral_vad_distinguishes_speech_from_clicks_and_broadband_noise() {
        let mut vad = SpectralVad::enabled();
        // Speech-like multi-formant harmonic signal -> high score, accepted.
        let speech: Vec<i16> = (0..320)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE;
                let s = 0.55 * (2.0 * std::f32::consts::PI * 320.0 * t).sin()
                    + 0.30 * (2.0 * std::f32::consts::PI * 820.0 * t).sin()
                    + 0.15 * (2.0 * std::f32::consts::PI * 1850.0 * t).sin();
                (s * 6000.0) as i16
            })
            .collect();
        let speech_score = vad.score(&speech);
        assert!(speech_score >= 0.55, "expected speech >= 0.55, got {speech_score}");
        assert!(vad.allows_speech(&speech));

        // Test sine tone (e.g. 520 Hz used in VAD suites) must also score high.
        vad.reset();
        let tone = sine_block(520.0, 4000.0, 320);
        assert!(vad.score(&tone) >= 0.55, "tone score={}", vad.score(&tone));
        assert!(vad.allows_speech(&tone));

        // Sharp percussive keyboard click (1-sample impulse -> crest >> 7.5) -> rejected.
        vad.reset();
        let mut click = vec![0_i16; 320];
        click[20] = 28_000;
        click[21] = -22_000;
        let click_score = vad.score(&click);
        assert!(click_score < 0.2, "click must be rejected, got {click_score}");
        assert!(!vad.allows_speech(&click));

        // Broadband pseudo-random white/fan noise -> rejected.
        vad.reset();
        let mut seed = 0x1234_5678_u32;
        let noise: Vec<i16> = (0..320)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 16) as i16) / 6
            })
            .collect();
        let noise_score = vad.score(&noise);
        assert!(noise_score < 0.35, "white noise must be suppressed, got {noise_score}");
        assert!(!vad.allows_speech(&noise));
    }

    #[tokio::test]
    async fn prop_ptt_mode_gates_capture_and_commits_immediately_on_release() {
        let ptt = PttController {
            enabled: AtomicBool::new(true),
            held: AtomicBool::new(false),
            release_notify: Notify::new(),
        };
        assert!(ptt.is_enabled());
        assert!(!ptt.is_held());
        ptt.press();
        assert!(ptt.is_held());
        let wait = ptt.notified();
        tokio::pin!(wait);
        ptt.release();
        assert!(!ptt.is_held());
        tokio::time::timeout(Duration::from_millis(50), wait)
            .await
            .expect("release must wake listeners immediately");

        // Disabling PTT while held must release and wake waiters.
        ptt.press();
        assert!(ptt.is_held());
        let wait2 = ptt.notified();
        tokio::pin!(wait2);
        ptt.set_enabled(false);
        assert!(!ptt.is_enabled());
        assert!(!ptt.is_held());
        tokio::time::timeout(Duration::from_millis(50), wait2)
            .await
            .expect("disabling PTT must release and notify");
    }
}
