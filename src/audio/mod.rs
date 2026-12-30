use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{
    sync::{broadcast, mpsc},
    time::{Instant, sleep_until, timeout},
};

use crate::{
    config::AudioTopologyConfig,
    models::{
        AudioDropCounters, AudioDropStage, AudioInterval, PlaybackKey, PlaybackPrecision, TimedPcm,
        speech::PlaybackEcho,
    },
    recording::audio::SessionClock,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::LinuxAudio;

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native;
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
mod rate;
pub(crate) mod duplex;
pub mod earcon;
pub mod tap;

mod mock;
pub use mock::MockAudio;
pub use tap::{AudioTap, AudioTapFrame, TAP_MIC_RATE_HZ, TAP_PLAYBACK_RATE_HZ, TapSource};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceDeviceState {
    #[default]
    Healthy,
    Recovering {
        attempt: u8,
    },
    Degraded {
        reason: String,
    },
}

const QUEUE_DEPTH: usize = 8;
const CAPTURE_SAMPLES: usize = 320;
const PACKET_TIMEOUT: Duration = Duration::from_secs(2);

fn packet_timeout(first: bool) -> &'static str {
    if first {
        "Timed out waiting 2 s for the first microphone packet"
    } else {
        "Microphone stalled for 2 s"
    }
}

pub use crate::models::Pcm;

type CaptureResult = Result<TimedPcm, AudioError>;
type CaptureTx = mpsc::Sender<CaptureResult>;
pub type CaptureStream = BoxStream<'static, CaptureResult>;

/// One bounded queue loss per rejected or evicted packet. Recorder tap losses
/// and intentionally gated audio are accounted for separately.
#[derive(Default)]
pub struct AudioDrops {
    capture: AtomicU64,
    forward: AtomicU64,
}

impl AudioDrops {
    pub fn record(&self, stage: AudioDropStage) {
        let counter = match stage {
            AudioDropStage::Capture => &self.capture,
            AudioDropStage::Forward => &self.forward,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn counters(&self) -> AudioDropCounters {
        AudioDropCounters {
            capture: self.capture.load(Ordering::Relaxed),
            forward: self.forward.load(Ordering::Relaxed),
        }
    }
}

/// With unknown precision the interval describes submission only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackTiming {
    pub key: Option<PlaybackKey>,
    pub interval: AudioInterval,
    pub precision: PlaybackPrecision,
}

impl PlaybackTiming {
    pub fn confirmed_interval(self) -> Option<AudioInterval> {
        (self.precision == PlaybackPrecision::Confirmed).then_some(self.interval)
    }
}

/// Opt-in analog microphone conditioning: removes DC offset, mutes the initial
/// hardware power-on pop, and applies soft-limited gain for quiet 3.5 mm headsets.
pub(crate) struct MicConditioner {
    prev_x: f32,
    prev_y: f32,
    warmup_frames: u8,
    target_gain: f32,
    gain: f32,
}

impl MicConditioner {
    const DC_POLE: f32 = 0.992;
    const WARMUP_FRAMES: u8 = 15; // 300 ms at 20 ms/frame
    const DEFAULT_GAIN: f32 = 8.0;
    const MAX_TARGET_PEAK: f32 = 24_000.0;

    pub(crate) fn from_env() -> Option<Self> {
        if std::env::var("DESKDIVE_MIC_CONDITION").as_deref() != Ok("1") {
            return None;
        }
        let target_gain = std::env::var("DESKDIVE_MIC_GAIN")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|g| g.is_finite())
            .unwrap_or(Self::DEFAULT_GAIN)
            .clamp(1.0, 24.0);
        Some(Self {
            prev_x: 0.0,
            prev_y: 0.0,
            warmup_frames: Self::WARMUP_FRAMES,
            target_gain,
            gain: target_gain,
        })
    }

    pub(crate) fn process(&mut self, samples: &mut [i16]) {
        if samples.is_empty() {
            return;
        }
        if self.warmup_frames == 0
            && self.prev_x == 0.0
            && self.prev_y.abs() < 1e-4
            && samples.iter().all(|&s| s == 0)
        {
            return;
        }
        let mut filtered = Vec::with_capacity(samples.len());
        let mut peak = 0.0_f32;
        for &raw in samples.iter() {
            let x = f32::from(raw);
            let y = x - self.prev_x + Self::DC_POLE * self.prev_y;
            self.prev_x = x;
            self.prev_y = y;
            let abs = y.abs();
            if abs > peak {
                peak = abs;
            }
            filtered.push(y);
        }
        if self.warmup_frames > 0 {
            self.warmup_frames -= 1;
            samples.fill(0);
            return;
        }
        let safe_gain = if peak * self.target_gain > Self::MAX_TARGET_PEAK {
            (Self::MAX_TARGET_PEAK / peak).max(1.0)
        } else {
            self.target_gain
        };
        let alpha = if safe_gain < self.gain { 0.6 } else { 0.05 };
        self.gain = (self.gain + alpha * (safe_gain - self.gain)).clamp(1.0, self.target_gain);
        for (slot, y) in samples.iter_mut().zip(filtered) {
            *slot = (y * self.gain).clamp(-32_767.0, 32_767.0).round() as i16;
        }
    }
}

fn frame_level_percent(samples: &[i16]) -> u8 {
    if samples.is_empty() {
        return 0;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s)).sum();
    let mean = sum / samples.len() as f64;
    let energy: f64 = samples
        .iter()
        .map(|&s| {
            let centered = f64::from(s) - mean;
            centered * centered
        })
        .sum();
    let rms = (energy / samples.len() as f64).sqrt();
    if rms < 60.0 {
        return 0;
    }
    (((rms - 50.0) / 3_950.0).clamp(0.0, 1.0) * 100.0).round() as u8
}

/// Session-local timing and diagnostics are independent of recording.
#[derive(Default)]
pub struct AudioSession {
    pub clock: SessionClock,
    echo: PlaybackEcho,
    duplex: Mutex<duplex::DuplexAec>,
    duck_until_ns: AtomicU64,
    interrupted: Mutex<Option<PlaybackPosition>>,
    tap: Option<Arc<AudioTap>>,
    playback: OnceLock<broadcast::Sender<PlaybackTiming>>,
    level_sink: OnceLock<Arc<dyn Fn(u8) + Send + Sync>>,
    last_level_ms: AtomicU64,
    last_level: AtomicU8,
}

impl AudioSession {
    pub fn set_level_sink(&self, sink: Arc<dyn Fn(u8) + Send + Sync>) {
        let _ = self.level_sink.set(sink);
    }
    fn ducked(&self) -> bool {
        self.clock.now_ns() < self.duck_until_ns.load(Ordering::Relaxed)
    }

    pub fn set_topology(
        &self,
        config: &AudioTopologyConfig,
        input: Option<&str>,
        output: Option<&str>,
    ) {
        self.echo.set_topology(config, input, output);
    }

    pub fn verified_isolation(&self) -> bool {
        self.echo.verified_isolation()
    }

    pub fn suppressed_count(&self) -> u64 {
        self.echo.suppressed_count()
    }

    pub fn drops(&self) -> &AudioDrops {
        &self.echo.drops
    }

    /// Metadata only. Subscribers can detect gaps via `RecvError::Lagged`.
    pub fn subscribe_playback(&self) -> broadcast::Receiver<PlaybackTiming> {
        self.playback
            .get_or_init(|| broadcast::channel(64).0)
            .subscribe()
    }

    fn capture_stream(&self, mut receiver: mpsc::Receiver<CaptureResult>) -> CaptureStream {
        self.echo
            .capture(futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)).boxed())
    }

    fn try_capture(
        &self,
        tx: &CaptureTx,
        interval: AudioInterval,
        mut samples: Pcm,
    ) -> Result<(), mpsc::error::TrySendError<CaptureResult>> {
        if let Ok(mut aec) = self.duplex.lock() {
            aec.process_capture_16k(&mut samples);
        }
        if let Some(sink) = self.level_sink.get() {
            let now_ms = self.clock.now_ns() / 1_000_000;
            let last_ms = self.last_level_ms.load(Ordering::Relaxed);
            if now_ms.saturating_sub(last_ms) >= 120 {
                let level = frame_level_percent(&samples);
                let prev = self.last_level.load(Ordering::Relaxed);
                let changed = level.abs_diff(prev) >= 2 || (level == 0 && prev != 0);
                if changed {
                    self.last_level_ms.store(now_ms, Ordering::Relaxed);
                    self.last_level.store(level, Ordering::Relaxed);
                    sink(level);
                }
            }
        }
        if let Some(tap) = &self.tap {
            tap.try_push_mic(self.clock.recording_ns(interval.start_ns), &samples);
        }
        let result = tx.try_send(Ok(TimedPcm { samples, interval }));
        if matches!(result, Err(mpsc::error::TrySendError::Full(_))) {
            self.drops().record(AudioDropStage::Capture);
        }
        result
    }

    fn playback(
        &self,
        key: Option<PlaybackKey>,
        interval: AudioInterval,
        precision: PlaybackPrecision,
        samples: &[i16],
    ) {
        if let Ok(mut aec) = self.duplex.lock() {
            aec.feed_playback_24k(samples);
        }
        if let Some(tx) = self.playback.get() {
            let _ = tx.send(PlaybackTiming {
                key,
                interval,
                precision,
            });
        }
        if let Some(tap) = &self.tap {
            tap.try_push_playback(self.clock.recording_ns(interval.start_ns), samples);
        }
    }
}

/// One cursor per device stream. Bursts and callback jitter must not make
/// successive packets overlap. Keep the fractional nanoseconds at 24 kHz.
#[derive(Default)]
struct SampleCursor<const RATE: u32> {
    next_ns: u64,
    remainder: u64,
}

impl<const RATE: u32> SampleCursor<RATE> {
    fn stamp(&mut self, start_ns: u64, count: usize) -> AudioInterval {
        let start_ns = start_ns.max(self.next_ns);
        let duration = count as u64 * 1_000_000_000 + self.remainder;
        self.remainder = duration % u64::from(RATE);
        self.next_ns = start_ns + duration / u64::from(RATE);
        AudioInterval {
            start_ns,
            end_ns: self.next_ns,
            sample_rate_hz: RATE,
        }
    }
}

type MicCursor = SampleCursor<TAP_MIC_RATE_HZ>;
type PlaybackCursor = SampleCursor<TAP_PLAYBACK_RATE_HZ>;

impl MicCursor {
    fn ending_at(&mut self, end_ns: u64, count: usize) -> AudioInterval {
        let duration = count as u64 * 1_000_000_000 / u64::from(TAP_MIC_RATE_HZ);
        self.stamp(end_ns.saturating_sub(duration), count)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Microphone {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MicrophoneStatus {
    NoPackets,
    Stalled,
    Silent,
    Active,
}

#[derive(Debug, Serialize)]
pub struct MicrophoneTest {
    pub device: Microphone,
    /// Rate of the mono PCM delivered to speech input.
    pub sample_rate_hz: u32,
    pub packets: usize,
    pub peak: u16,
    pub status: MicrophoneStatus,
}

/// Enumerate local inputs without starting capture.
pub async fn list_microphones() -> Result<Vec<Microphone>, AudioError> {
    #[cfg(target_os = "linux")]
    let devices = linux::list_microphones();
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let devices = native::list_microphones();
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let devices = async { Err(AudioError::Unavailable(std::env::consts::OS.into())) };
    timeout(PACKET_TIMEOUT, devices)
        .await
        .map_err(|_| AudioError::Unavailable("Microphone enumeration timed out".into()))?
}

async fn resolve_microphone(id: &str) -> Result<Microphone, AudioError> {
    let mut matches = list_microphones()
        .await?
        .into_iter()
        .filter(|mic| mic.id == id);
    let device = matches
        .next()
        .ok_or_else(|| AudioError::Unavailable("Microphone ID not found".into()))?;
    if matches.next().is_some() {
        return Err(AudioError::Unavailable("Microphone ID is ambiguous".into()));
    }
    Ok(device)
}

/// Validate an explicit ID before binding. The system default stays lazy.
pub async fn platform_audio_with_microphone(
    device: Option<&str>,
    tap: Option<Arc<AudioTap>>,
) -> Result<Arc<dyn AudioBackend>, AudioError> {
    match device {
        Some(id) => platform_audio_for(Some(resolve_microphone(id).await?.id), tap),
        None => platform_audio_with_tap(tap),
    }
}

/// Measure complete packets locally for at most 30 seconds, without a tap.
pub async fn test_microphone(
    device: Option<&str>,
    duration: Duration,
) -> Result<MicrophoneTest, AudioError> {
    let input = match device {
        Some(id) => resolve_microphone(id).await?,
        #[cfg(target_os = "linux")]
        None => Microphone {
            id: "default".into(),
            name: "System default".into(),
        },
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        None => native::default_microphone().await?,
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        None => return Err(AudioError::Unavailable(std::env::consts::OS.into())),
    };
    let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
    #[cfg(target_os = "linux")]
    let capture = linux::capture(
        "arecord".into(),
        device.map(str::to_owned),
        tx,
        Arc::default(),
        Arc::default(),
    );
    // Pin even the default endpoint for the duration of the test so the
    // reported ID always refers to the device that supplied the samples.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let capture = native::capture(tx, Some(input.id.clone()), Arc::default(), Arc::default());
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let capture = async move { drop(tx) };

    // Closing the receiver cancels capture. Wait for the stream or recorder
    // to finish shutting down before returning the diagnostic.
    let (report, ()) = tokio::join!(biased; measure(input, duration, rx), capture);
    report
}

async fn measure(
    input: Microphone,
    duration: Duration,
    mut frames: mpsc::Receiver<CaptureResult>,
) -> Result<MicrophoneTest, AudioError> {
    let mut report = MicrophoneTest {
        device: input,
        sample_rate_hz: TAP_MIC_RATE_HZ,
        packets: 0,
        peak: 0,
        status: MicrophoneStatus::NoPackets,
    };
    let mut last = Instant::now();
    let end = last + duration.min(Duration::from_secs(30));
    loop {
        // A diagnostic must also time out while WASAPI is recovering.
        let deadline = last + PACKET_TIMEOUT;
        tokio::select! {
            biased;
            _ = sleep_until(end.min(deadline)) => {
                if deadline <= end && report.packets > 0 {
                    report.status = MicrophoneStatus::Stalled;
                }
                break;
            }
            frame = frames.recv() => {
                let Some(TimedPcm { samples, .. }) = frame.transpose()? else { break };
                if samples.len() == CAPTURE_SAMPLES {
                    last = Instant::now();
                    report.packets += 1;
                    report.peak = report.peak.max(samples.iter().map(|s| s.unsigned_abs()).max().unwrap());
                    report.status = if report.peak == 0 {
                        MicrophoneStatus::Silent
                    } else {
                        MicrophoneStatus::Active
                    };
                }
            }
        }
    }
    Ok(report)
}

/// Open devices lazily, when a capture stream or playback is requested.
pub fn platform_audio() -> Result<Arc<dyn AudioBackend>, AudioError> {
    platform_audio_with_tap(None)
}

/// Open platform audio with an optional passive nonblocking tap observer.
pub fn platform_audio_with_tap(
    tap: Option<Arc<AudioTap>>,
) -> Result<Arc<dyn AudioBackend>, AudioError> {
    platform_audio_for(None, tap)
}

fn platform_audio_for(
    microphone: Option<String>,
    tap: Option<Arc<AudioTap>>,
) -> Result<Arc<dyn AudioBackend>, AudioError> {
    #[cfg(target_os = "linux")]
    {
        let mut audio = LinuxAudio::with_tap(tap);
        audio.microphone = microphone;
        Ok(Arc::new(audio))
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        Ok(Arc::new(native::CpalAudio::new(microphone, tap)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (microphone, tap);
        Err(AudioError::Unavailable(std::env::consts::OS.into()))
    }
}

/// Number of mono 24 kHz samples rendered for one output. There is no
/// word timing in BrainEvent, so this never guesses a substring of TextDelta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackPosition {
    pub key: PlaybackKey,
    pub samples: usize,
    pub precision: PlaybackPrecision,
}

impl PlaybackPosition {
    pub fn confirmed_samples(self, key: PlaybackKey) -> Option<usize> {
        (self.key == key && self.precision == PlaybackPrecision::Confirmed).then_some(self.samples)
    }
}

/// The unknown sentinel conveys no sample count, including zero.
pub fn heard_prefix(
    key: PlaybackKey,
    submitted: usize,
    position: Option<PlaybackPosition>,
) -> PlaybackPosition {
    match position {
        Some(pos) if pos.key == key && pos.precision != PlaybackPrecision::Unknown => {
            PlaybackPosition {
                samples: pos.samples.min(submitted),
                ..pos
            }
        }
        _ => PlaybackPosition {
            key,
            samples: 0,
            precision: PlaybackPrecision::Unknown,
        },
    }
}

pub trait AudioBackend: Send + Sync {
    /// Built-in backends share this clock and counters across device reopens.
    fn session(&self) -> Option<&AudioSession> {
        None
    }
    /// Active `(input_id, output_id)` endpoints used to verify `AudioTopologyProfile::Isolated`.
    fn active_devices(&self) -> (Option<String>, Option<String>) {
        (None, None)
    }
    /// Legacy backends cannot reconstruct sample timing at delivery.
    fn capture_timed_16k(&self) -> CaptureStream {
        futures::stream::once(async {
            Err(AudioError::Unavailable(
                "Microphone timing unavailable".into(),
            ))
        })
        .boxed()
    }
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        self.capture_timed_16k()
            .map(|frame| frame.map(|packet| packet.samples))
            .boxed()
    }
    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>>;
    fn play_keyed_24k(&self, _key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.play_24k(pcm)
    }
    fn playback_position(&self) -> Option<PlaybackPosition> {
        None
    }
    /// Capture the cursor before rounding, invalidation or device flush.
    fn snapshot_playback(&self, key: PlaybackKey) -> Option<PlaybackPosition> {
        let raw = self
            .playback_position()
            .filter(|p| p.key == key && p.precision != PlaybackPrecision::Unknown);
        if let Some(session) = self.session() {
            *session.interrupted.lock().unwrap() = raw;
        }
        raw
    }

    /// The caller must match the key against its own response before reporting.
    fn raw_playback_position(&self) -> Option<PlaybackPosition> {
        self.playback_position()
            .or_else(|| *self.session()?.interrupted.lock().unwrap())
            .filter(|p| p.precision != PlaybackPrecision::Unknown)
    }

    /// A provisional onset can attenuate subsequent samples for a short interval.
    fn duck_playback(&self) {
        if let Some(session) = self.session() {
            session.duck_until_ns.store(
                session.clock.now_ns().saturating_add(300_000_000),
                Ordering::Relaxed,
            );
        }
    }

    /// Capability at route binding, before any output has been queued.
    fn playback_precision(&self) -> PlaybackPrecision {
        PlaybackPrecision::Unknown
    }
    /// Called before flushing the device, while its position is still valid.
    fn interrupted(&self, _heard_prefix: PlaybackPosition) {}
    /// Discard both queued and currently playing samples on interruption.
    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>>;
    fn is_playing(&self) -> bool;
    fn voice_device_state(&self) -> VoiceDeviceState {
        VoiceDeviceState::Healthy
    }
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("Audio unavailable: {0}")]
    Unavailable(String),
    #[error("Audio capture failed: {0}")]
    Capture(String),
    #[error("Audio playback failed: {0}")]
    Playback(String),
}

#[cfg(test)]
mod tests;

#[test]
fn prop_mic_conditioner_removes_dc_and_pop_without_clipping() {
    let rms = |s: &[i16]| -> f64 {
        let energy: f64 = s.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
        (energy / s.len() as f64).sqrt()
    };
    let mut cond = MicConditioner {
        prev_x: 0.0,
        prev_y: 0.0,
        warmup_frames: MicConditioner::WARMUP_FRAMES,
        target_gain: 8.0,
        gain: 8.0,
    };
    // Initial hardware power-on pop frames must be muted.
    for _ in 0..MicConditioner::WARMUP_FRAMES {
        let mut pop = vec![-32_768_i16; CAPTURE_SAMPLES];
        cond.process(&mut pop);
        assert!(pop.iter().all(|&s| s == 0));
    }
    // Settle on constant +200 DC bias.
    let mut dc = vec![200_i16; CAPTURE_SAMPLES];
    for _ in 0..40 {
        dc.fill(200);
        cond.process(&mut dc);
    }
    assert!(rms(&dc) < 5.0, "residual DC rms={}", rms(&dc));

    // Quiet speech (amp 150) on top of +200 DC must easily pass VAD floor (3 * 160 = 480).
    let mut quiet_rms = 0.0;
    for block in 0..10 {
        let mut speech: Vec<i16> = (0..CAPTURE_SAMPLES)
            .map(|i| {
                let idx = (block * CAPTURE_SAMPLES + i) as f64;
                (200.0 + 150.0 * (std::f64::consts::TAU * idx * 300.0 / 16_000.0).sin()).round()
                    as i16
            })
            .collect();
        cond.process(&mut speech);
        quiet_rms = rms(&speech);
    }
    assert!(quiet_rms > 600.0, "quiet speech rms={quiet_rms}");

    // Loud speech must be attenuated without clipping.
    let mut loud_peak = 0_i32;
    for block in 0..10 {
        let mut loud: Vec<i16> = (0..CAPTURE_SAMPLES)
            .map(|i| {
                let idx = (block * CAPTURE_SAMPLES + i) as f64;
                (10_000.0 * (std::f64::consts::TAU * idx * 300.0 / 16_000.0).sin()).round() as i16
            })
            .collect();
        cond.process(&mut loud);
        if block >= 4 {
            loud_peak = loud.iter().map(|&s| i32::from(s).abs()).max().unwrap_or(0);
        }
    }
    assert!(loud_peak <= 28_000, "loud peak={loud_peak}");
}
