//! CoreAudio and WASAPI use the device's native format. Conversion keeps the
//! model interface mono, signed, and independent of the hardware clock.

use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use cpal::{
    Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use tokio::sync::watch;

use super::{rate::Converter, *};

#[cfg(target_os = "windows")]
#[path = "wasapi.rs"]
mod wasapi;
#[cfg(target_os = "windows")]
pub(super) use wasapi::capture;

#[derive(Default)]
pub(super) struct CpalAudio {
    microphone: Option<String>,
    output: Mutex<Output>,
    session: Arc<AudioSession>,
    voice_state: Arc<Mutex<VoiceDeviceState>>,
}

impl CpalAudio {
    pub(super) fn new(microphone: Option<String>, tap: Option<Arc<AudioTap>>) -> Self {
        Self {
            microphone,
            output: Mutex::default(),
            session: Arc::new(AudioSession {
                tap,
                ..Default::default()
            }),
            voice_state: Arc::default(),
        }
    }
}

#[derive(Default)]
struct Output {
    generation: u64,
    player: Option<Player>,
    cursor: Option<(PlaybackKey, Arc<AtomicUsize>)>,
}

impl Output {
    // Each prompt/output pair owns its own counter. Queued packets from the
    // previous key can still play without advancing the new prompt's cursor.
    fn counter(&mut self, key: Option<PlaybackKey>) -> Option<Arc<AtomicUsize>> {
        if self.cursor.as_ref().map(|c| c.0) != key {
            self.cursor = key.map(|key| (key, Arc::default()));
        }
        self.cursor.as_ref().map(|c| c.1.clone())
    }
}

struct Packet {
    key: Option<PlaybackKey>,
    source: Pcm,
    rendered: Option<Arc<AtomicUsize>>,
}

struct Player {
    stream: Stream,
    tx: mpsc::Sender<Packet>,
    error: watch::Receiver<Option<String>>,
    progress: Arc<Progress>,
}

#[derive(Default)]
struct Progress {
    packets: AtomicUsize,
    drain_ns: AtomicU64,
}

fn unavailable(error: impl ToString) -> AudioError {
    AudioError::Unavailable(error.to_string())
}

fn describe(device: Device) -> Result<Microphone, cpal::Error> {
    Ok(Microphone {
        id: device.id()?.to_string(),
        name: device.description()?.name().into(),
    })
}

pub(super) async fn list_microphones() -> Result<Vec<Microphone>, AudioError> {
    tokio::task::spawn_blocking(|| {
        cpal::default_host()
            .input_devices()?
            .map(describe)
            .collect::<Result<_, _>>()
    })
    .await
    .map_err(unavailable)?
    .map_err(unavailable)
}

pub(super) async fn default_microphone() -> Result<Microphone, AudioError> {
    timeout(
        PACKET_TIMEOUT,
        tokio::task::spawn_blocking(|| describe(input_device(None)?)),
    )
    .await
    .map_err(unavailable)?
    .map_err(unavailable)?
    .map_err(unavailable)
}

fn input_device(id: Option<&str>) -> Result<Device, cpal::Error> {
    let host = cpal::default_host();
    let Some(id) = id else {
        return host
            .default_input_device()
            .ok_or(cpal::ErrorKind::DeviceNotAvailable.into());
    };
    // Re-resolve the same input ID on every reopen, including WASAPI recovery.
    let mut matches = host.input_devices()?.filter(|device| {
        device
            .id()
            .is_ok_and(|candidate| candidate.to_string() == id)
    });
    let device = matches.next().ok_or_else(|| {
        cpal::Error::with_message(
            cpal::ErrorKind::DeviceNotAvailable,
            "Microphone ID not found",
        )
    })?;
    if matches.next().is_some() {
        return Err(cpal::Error::with_message(
            cpal::ErrorKind::InvalidInput,
            "Microphone ID is ambiguous",
        ));
    }
    Ok(device)
}

// Both directions use the device's advertised sample format and layout.
macro_rules! build_stream {
    ($build:ident, $device:expr, $supported:expr, $($arg:expr),+) => {{
        let supported: cpal::SupportedStreamConfig = $supported;
        let config = supported.config();
        match supported.sample_format() {
            SampleFormat::F32 => $build::<f32>($device, config, $($arg),+),
            SampleFormat::F64 => $build::<f64>($device, config, $($arg),+),
            SampleFormat::I16 => $build::<i16>($device, config, $($arg),+),
            SampleFormat::I24 => $build::<cpal::I24>($device, config, $($arg),+),
            SampleFormat::I32 => $build::<i32>($device, config, $($arg),+),
            SampleFormat::U16 => $build::<u16>($device, config, $($arg),+),
            other => Err(cpal::Error::with_message(cpal::ErrorKind::UnsupportedConfig, other.to_string())),
        }
    }};
}

impl AudioBackend for CpalAudio {
    fn session(&self) -> Option<&AudioSession> {
        Some(&self.session)
    }

    fn active_devices(&self) -> (Option<String>, Option<String>) {
        (self.microphone.clone(), None)
    }

    fn capture_timed_16k(&self) -> CaptureStream {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        tokio::spawn(capture(
            tx,
            self.microphone.clone(),
            self.session.clone(),
            self.voice_state.clone(),
        ));
        self.session.capture_stream(rx)
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(None, pcm)
    }

    fn play_keyed_24k(&self, key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(Some(key), pcm)
    }

    fn playback_precision(&self) -> PlaybackPrecision {
        // CoreAudio and WASAPI share the keyed source counter advanced by
        // the device render callback, independently of enqueue and drain time.
        PlaybackPrecision::Confirmed
    }

    fn playback_position(&self) -> Option<PlaybackPosition> {
        let output = self.output.lock().unwrap();
        let (key, samples) = output.cursor.as_ref()?;
        Some(PlaybackPosition {
            key: *key,
            samples: samples.load(Ordering::Acquire),
            precision: self.playback_precision(),
        })
    }

    fn interrupted(&self, heard_prefix: PlaybackPosition) {
        let mut output = self.output.lock().unwrap();
        if output
            .cursor
            .as_ref()
            .is_some_and(|(key, _)| *key == heard_prefix.key)
        {
            output.cursor = None;
        }
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            let mut output = self.output.lock().unwrap();
            output.generation += 1;
            output.cursor = None;
            // Destroy the stream, including callback-local samples, device
            // buffers and the receiver awaited by any blocked producers.
            output.player = None;
            self.session.echo.interrupted();
            Ok(())
        })
    }

    fn is_playing(&self) -> bool {
        self.output
            .lock()
            .unwrap()
            .player
            .as_ref()
            .is_some_and(|player| {
                player.error.borrow().is_none()
                    && (player.progress.packets.load(Ordering::Acquire) != 0
                        || player.stream.now().as_nanos()
                            < u128::from(player.progress.drain_ns.load(Ordering::Acquire)))
            })
    }

    fn voice_device_state(&self) -> VoiceDeviceState {
        self.voice_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl CpalAudio {
    fn enqueue(&self, key: Option<PlaybackKey>, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        let generation = self.output.lock().unwrap().generation;
        Box::pin(async move {
            let (tx, progress, mut error, rendered) = {
                let mut output = self.output.lock().unwrap();
                if pcm.is_empty() || generation != output.generation {
                    return Ok(());
                }
                if output.player.is_none() {
                    output.player = Some(Player::open(self.session.clone())?);
                }
                let rendered = output.counter(key);
                let player = output.player.as_ref().unwrap();
                (
                    player.tx.clone(),
                    player.progress.clone(),
                    player.error.clone(),
                    rendered,
                )
            };
            for packet in pcm.chunks(480) {
                tokio::select! {
                    biased;
                    failure = error.wait_for(Option::is_some) => {
                        // The error sender and data receiver close together on flush.
                        return match failure {
                            Ok(message) => Err(AudioError::Playback(message.clone().unwrap())),
                            Err(_) => Ok(()),
                        };
                    }
                    slot = tx.reserve() => {
                        let Ok(slot) = slot else { return Ok(()) };
                        let output = self.output.lock().unwrap();
                        if output.generation != generation {
                            return Ok(());
                        }
                        self.session.echo.speaker(packet);
                        progress.packets.fetch_add(1, Ordering::Release);
                        slot.send(Packet {
                            key,
                            source: packet.to_vec(),
                            rendered: rendered.clone(),
                        });
                    }
                }
            }
            Ok(())
        })
    }
}

// One pending packet notification and one slot reserved for a terminal error.
type CaptureEvent = Result<(), cpal::Error>;

#[cfg(target_os = "macos")]
pub(super) async fn capture(
    tx: CaptureTx,
    device: Option<String>,
    session: Arc<AudioSession>,
    state: Arc<Mutex<VoiceDeviceState>>,
) {
    let (notify, events) = mpsc::channel(2);
    let deadline = Instant::now() + PACKET_TIMEOUT;
    let stream = tokio::select! {
        _ = tx.closed() => return,
        result = microphone(tx.clone(), device, notify, session) => result,
    };
    let error = match stream {
        Err(error) => unavailable(error),
        Ok(_stream) => {
            let healthy = || *state.lock().unwrap() = VoiceDeviceState::Healthy;
            let Some((error, _)) = monitor(&tx, events, deadline, healthy).await else {
                return;
            };
            AudioError::Capture(error.to_string())
        }
    };
    *state.lock().unwrap() = VoiceDeviceState::Degraded {
        reason: error.to_string(),
    };
    let _ = tx.send(Err(error)).await;
}

async fn monitor(
    tx: &CaptureTx,
    mut events: mpsc::Receiver<CaptureEvent>,
    mut deadline: Instant,
    on_first: impl FnOnce(),
) -> Option<(cpal::Error, bool)> {
    let mut first = Some(on_first);
    loop {
        tokio::select! {
            biased;
            _ = tx.closed() => return None,
            event = events.recv() => match event {
                Some(Ok(())) => {
                    deadline = Instant::now() + PACKET_TIMEOUT;
                    if let Some(ready) = first.take() {
                        ready();
                    }
                }
                Some(Err(error)) => return Some((error, false)),
                None => return Some((cpal::ErrorKind::StreamInvalidated.into(), false)),
            },
            _ = sleep_until(deadline) => {
                let error = cpal::Error::with_message(
                    cpal::ErrorKind::StreamInvalidated, packet_timeout(first.is_some())
                );
                return Some((error, true));
            }
        }
    }
}

async fn microphone(
    tx: CaptureTx,
    id: Option<String>,
    events: mpsc::Sender<CaptureEvent>,
    session: Arc<AudioSession>,
    #[cfg(target_os = "windows")] stalled: bool,
) -> Result<Stream, cpal::Error> {
    let task = tokio::task::spawn_blocking(move || {
        let device = input_device(id.as_deref())?;
        let open = |supported| {
            let stream = build_stream!(
                input,
                &device,
                supported,
                tx.clone(),
                events.clone(),
                session.clone()
            )?;
            if tx.is_closed() || events.is_closed() {
                return Err(cpal::ErrorKind::DeviceNotAvailable.into());
            }
            stream.play()?;
            Ok(stream)
        };
        #[cfg(target_os = "windows")]
        return wasapi::negotiate(
            device.default_input_config(),
            || device.supported_input_configs(),
            stalled,
            open,
        );
        #[cfg(target_os = "macos")]
        open(device.default_input_config()?)
    });
    timeout(PACKET_TIMEOUT, task)
        .await
        .map_err(|_| cpal::Error::with_message(cpal::ErrorKind::Other, packet_timeout(true)))?
        .map_err(|e| cpal::Error::with_message(cpal::ErrorKind::Other, e.to_string()))?
}

fn input<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    tx: CaptureTx,
    events: mpsc::Sender<CaptureEvent>,
    session: Arc<AudioSession>,
) -> Result<Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    device.build_input_stream(
        config,
        capture_callback::<T>(config, tx, events.clone(), session),
        move |error| report_capture_error(error, &events),
        None,
    )
}

fn capture_callback<T: SizedSample>(
    config: StreamConfig,
    tx: CaptureTx,
    events: mpsc::Sender<CaptureEvent>,
    session: Arc<AudioSession>,
) -> impl FnMut(&[T], &cpal::InputCallbackInfo) + Send + 'static
where
    f32: FromSample<T>,
{
    let mut resample = Converter::new(config.sample_rate, TAP_MIC_RATE_HZ);
    let mut cursor = MicCursor::default();
    let mut conditioner = MicConditioner::from_env();
    let mut packet = Vec::with_capacity(CAPTURE_SAMPLES);
    let channels = usize::from(config.channels);
    move |data: &[T], info| {
        let time = info.timestamp();
        let latency = time.callback.duration_since(time.capture);
        let mut start_ns = session.clock.now_ns().saturating_sub(
            latency.as_nanos() as u64
                + packet.len() as u64 * 1_000_000_000 / u64::from(TAP_MIC_RATE_HZ),
        );
        for frame in data.chunks_exact(channels) {
            let mono = frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() / channels as f32;
            resample.push(mono, |sample| {
                packet.push(i16::from_sample(sample));
                if packet.len() == CAPTURE_SAMPLES {
                    // Never block the hardware callback on a slow consumer.
                    let mut complete =
                        std::mem::replace(&mut packet, Vec::with_capacity(CAPTURE_SAMPLES));
                    if let Some(cond) = &mut conditioner {
                        cond.process(&mut complete);
                    }
                    let interval = cursor.stamp(start_ns, complete.len());
                    start_ns = interval.end_ns;
                    let _ = session.try_capture(&tx, interval, complete);
                    if events.capacity() > 1 {
                        let _ = events.try_send(Ok(()));
                    }
                }
            });
        }
    }
}

fn report_capture_error(error: cpal::Error, events: &mpsc::Sender<CaptureEvent>) {
    if error.kind() != cpal::ErrorKind::Xrun {
        let _ = events.try_send(Err(error));
    }
}

impl Player {
    fn open(session: Arc<AudioSession>) -> Result<Self, AudioError> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| unavailable(std::io::ErrorKind::NotFound))?;
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let (failed, error) = watch::channel(None);
        let progress = Arc::new(Progress::default());
        let stream = build_stream!(
            output,
            &device,
            device.default_output_config().map_err(unavailable)?,
            rx,
            failed,
            progress.clone(),
            session
        )
        .map_err(unavailable)?;
        stream.play().map_err(unavailable)?;
        Ok(Self {
            stream,
            tx,
            error,
            progress,
        })
    }
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    rx: mpsc::Receiver<Packet>,
    failed: watch::Sender<Option<String>>,
    progress: Arc<Progress>,
    session: Arc<AudioSession>,
) -> Result<Stream, cpal::Error> {
    device.build_output_stream(
        config,
        renderer::<T>(config, rx, progress, session),
        move |error| {
            let _ = failed.send(Some(error.to_string()));
        },
        None,
    )
}

fn renderer<T: SizedSample + FromSample<f32>>(
    config: StreamConfig,
    mut rx: mpsc::Receiver<Packet>,
    progress: Arc<Progress>,
    session: Arc<AudioSession>,
) -> impl FnMut(&mut [T], &cpal::OutputCallbackInfo) + Send + 'static {
    let mut resample = Converter::new(TAP_PLAYBACK_RATE_HZ, config.sample_rate);
    let mut samples =
        VecDeque::with_capacity(config.sample_rate.div_ceil(TAP_PLAYBACK_RATE_HZ) as usize);
    let mut current: Option<Packet> = None;
    let mut offset = 0;
    let mut cursor = PlaybackCursor::default();
    move |data, info| {
        let ducked = session.ducked();
        let mut played = 0;
        let mut completed = 0;
        let time = info.timestamp();
        let mut start_ns =
            session.clock.now_ns() + time.playback.duration_since(time.callback).as_nanos() as u64;
        let mut first = offset;
        let mut publish = |packet: &Packet, end: usize| {
            let source = &packet.source[first..end];
            if source.is_empty() {
                return;
            }
            let interval = cursor.stamp(start_ns, source.len());
            session.playback(packet.key, interval, PlaybackPrecision::Confirmed, source);
            start_ns = interval.end_ns;
            first = 0;
        };
        // Consume just enough 24 kHz input for this output buffer. A partial
        // packet stays in the callback until the next device request.
        'frames: for frame in data.chunks_exact_mut(usize::from(config.channels)) {
            while samples.is_empty() {
                if current.is_none() {
                    current = rx.try_recv().ok();
                }
                let Some(packet) = current.as_mut() else {
                    break 'frames;
                };
                if ducked {
                    packet.source[offset] /= 4;
                }
                let sample = packet.source[offset];
                offset += 1;
                resample.push(f32::from_sample(sample), |s| samples.push_back(s));
                if let Some(rendered) = &packet.rendered {
                    rendered.fetch_add(1, Ordering::Release);
                }
                if offset == packet.source.len() {
                    publish(packet, offset);
                    offset = 0;
                    current = None;
                    if samples.is_empty() {
                        completed += 1;
                    }
                }
            }
            frame.fill(T::from_sample(samples.pop_front().unwrap()));
            played += 1;
            if samples.is_empty() && current.is_none() {
                completed += 1;
            }
        }
        if let Some(packet) = &current {
            publish(packet, offset);
        }
        if played > 0 {
            let duration =
                Duration::from_secs_f64(f64::from(played) / f64::from(config.sample_rate));
            let end = info.timestamp().playback + duration;
            progress
                .drain_ns
                .store(end.as_nanos() as u64, Ordering::Release);
        }
        if completed > 0 {
            progress.packets.fetch_sub(completed, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_channel_capture_downmixes_split_buffers_into_one_mono_packet() {
        let (tx, mut packets) = mpsc::channel(1);
        let tap = AudioTap::new();
        let frames = tap.subscribe(1);
        let (notify, mut events) = mpsc::channel(2);
        let config = StreamConfig {
            channels: 4,
            sample_rate: 48_000,
            buffer_size: cpal::BufferSize::Default,
        };
        let info = cpal::InputCallbackInfo::new(cpal::InputStreamTimestamp {
            capture: cpal::StreamInstant::ZERO,
            callback: cpal::StreamInstant::ZERO,
        });
        let session = Arc::new(AudioSession {
            tap: Some(tap),
            ..Default::default()
        });
        let mut input = capture_callback(config, tx, notify.clone(), session.clone());
        let samples = [1_000i16, 2_000, 3_000, 4_000].repeat(960);
        let (first, last) = samples.split_at(191 * usize::from(config.channels));
        input(first, &info);
        assert!(events.try_recv().is_err());
        input(last, &info);
        assert_eq!(events.try_recv(), Ok(Ok(())));
        let packet = packets.try_recv().unwrap().unwrap();
        assert_eq!(packet.samples, [2_500; 320]);
        assert_eq!(
            packet.interval.end_ns - packet.interval.start_ns,
            20_000_000
        );
        assert_eq!(frames.try_recv().unwrap().samples, packet.samples);
        input(&[0; 4 * 960], &info);
        input(&[0; 4 * 960], &info);
        input(&[0; 4 * 960], &info);
        assert_eq!(
            session.drops().counters(),
            AudioDropCounters {
                capture: 2,
                forward: 0
            }
        );
        report_capture_error(cpal::ErrorKind::DeviceNotAvailable.into(), &notify);
        assert_eq!(packets.try_recv().unwrap().unwrap().samples, [0; 320]);
        assert_eq!(events.try_recv(), Ok(Ok(())));
        assert!(events.try_recv().unwrap().is_err());
    }

    #[test]
    fn cursor_counts_consumed_source_samples_and_isolates_prompt_epochs() {
        use crate::models::{OutputId, brain::history::EpochId};

        let tap = AudioTap::new();
        let frames = tap.subscribe(4);
        let audio = CpalAudio::new(None, Some(tap.clone()));
        assert_eq!(audio.playback_precision(), PlaybackPrecision::Confirmed);
        assert!(audio.playback_position().is_none());
        let key = PlaybackKey {
            epoch: EpochId(1),
            output_id: OutputId(7),
        };
        let progress = Arc::new(Progress::default());
        progress.packets.store(1, Ordering::Release);
        let (tx, rx) = mpsc::channel(1);
        let mut timing = audio.session.subscribe_playback();
        tx.try_send(Packet {
            key: Some(key),
            source: vec![1, 2, 3, 4],
            rendered: audio.output.lock().unwrap().counter(Some(key)),
        })
        .unwrap();
        let mut render = renderer::<i16>(
            StreamConfig {
                channels: 2,
                sample_rate: 48_000,
                buffer_size: cpal::BufferSize::Default,
            },
            rx,
            progress.clone(),
            audio.session.clone(),
        );
        let info = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
            callback: cpal::StreamInstant::ZERO,
            playback: cpal::StreamInstant::ZERO,
        });
        assert_eq!(audio.playback_position().unwrap().samples, 0);
        render(&mut [0; 8], &info);
        let heard = audio.playback_position().unwrap();
        assert_eq!(
            heard,
            PlaybackPosition {
                key,
                samples: 2,
                precision: PlaybackPrecision::Confirmed
            }
        );
        assert_eq!(frames.try_recv().unwrap().samples, [1, 2]);
        let rendered = timing.try_recv().unwrap();
        assert_eq!(rendered.key, Some(key));
        assert_eq!(rendered.confirmed_interval(), Some(rendered.interval));
        assert_eq!(
            rendered.interval.end_ns - rendered.interval.start_ns,
            83_333
        );
        let next = PlaybackKey {
            epoch: EpochId(2),
            ..key
        };
        audio.output.lock().unwrap().counter(Some(next));
        audio.interrupted(heard);
        render(&mut [0; 8], &info);
        assert_eq!(frames.try_recv().unwrap().samples, [3, 4]);
        assert_eq!(progress.packets.load(Ordering::Acquire), 0);
        let current = audio.playback_position().unwrap();
        assert_eq!((current.key, current.samples), (next, 0));
        audio.interrupted(current);
        assert!(audio.playback_position().is_none());
    }

    #[test]
    fn capture_ignores_xruns_and_reports_device_loss() {
        let (failed, mut errors) = mpsc::channel(1);

        report_capture_error(cpal::ErrorKind::Xrun.into(), &failed);
        assert_eq!(
            errors.try_recv().unwrap_err(),
            mpsc::error::TryRecvError::Empty
        );

        let error = cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable);
        report_capture_error(error.clone(), &failed);
        assert_eq!(errors.try_recv(), Ok(Err(error)));
    }
}
