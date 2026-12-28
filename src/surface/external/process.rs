//! One supervised adapter per external Session. Its stdio carries the same
//! bounded MessagePack records and binary frames as the local stream.
use super::*;
use crate::{
    desktop::{
        Capabilities, CaptureRequest, DesktopBackend, DesktopError, InputEvent, MonitorInfo,
        Observation, Primitive, Receipt, ViewRegion,
    },
    subprocess::{Helper, HelperConfig, HelperError, HelperKind, OsSupervisor, Supervisor},
    surface::{
        SurfaceBinding,
        frame::{
            FrameBudget, FrameChannel, FrameError, FrameSequence, FrameTiming, MAX_METADATA_BYTES,
            MAX_PAYLOAD_BYTES, UNKNOWN_CAPTURE, ValidatedJpeg,
        },
    },
};
use RefusalCode::{AdapterUnavailable, SurfaceRevoked};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use image::{Rgba, RgbaImage};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

enum Request {
    Capture(PendingCapture),
    Ack(FrameAck),
    Act(
        Dispatch,
        Box<dyn FnOnce() -> bool + Send>,
        oneshot::Sender<Result<AdapterSettlement, RefusalCode>>,
    ),
}

enum Priority {
    Release(oneshot::Sender<HeldInputs>),
    Cancel(Option<StepRef>),
}

struct Requests {
    normal: mpsc::Receiver<Request>,
    priority: mpsc::Receiver<(Instant, Priority)>,
}

#[derive(Default)]
struct ReleaseState {
    pending: bool,
    waiters: Vec<oneshot::Sender<HeldInputs>>,
}

impl ReleaseState {
    fn settle(&mut self, held: &HeldInputs) {
        self.pending = !held.clear();
        if !self.pending {
            for tx in self.waiters.drain(..) {
                let _ = tx.send(held.clone());
            }
        }
    }
}

struct Sample {
    id: u64,
    source: u64,
    layout: u64,
    raster: (u32, u32),
    timing: FrameTiming,
}

#[derive(Clone, Copy)]
struct Received {
    at: Instant,
    session_ns: u64,
}

impl Received {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            session_ns: crate::recording::audio::timestamp_ns(),
        }
    }

    fn capture_time(self, metadata: &[u8]) -> Option<Instant> {
        // A named record may supply a timestamp already correlated to this
        // session or a cross-process relative capture age in microseconds.
        // Legacy records and timestamps from a future beat remain unknown.
        #[derive(Deserialize)]
        struct Clock {
            #[serde(default)]
            capture_session_ns: Option<u64>,
            #[serde(default)]
            capture_age_us: Option<u64>,
        }
        let mut reader = rmp_serde::Deserializer::new(std::io::Cursor::new(metadata));
        reader.set_max_depth(16);
        let clock = Clock::deserialize(&mut reader).ok()?;
        if let Some(session_ns) = clock.capture_session_ns {
            let age = self.session_ns.checked_sub(session_ns)?;
            return self.at.checked_sub(std::time::Duration::from_nanos(age));
        }
        if let Some(age_us) = clock.capture_age_us {
            return self
                .at
                .checked_sub(std::time::Duration::from_micros(age_us));
        }
        None
    }
}

struct Capture {
    frames: FrameChannel,
    base: Option<(FrameSequence, Observation)>,
}

// The transport owns the slot through cancellation or frame ACK. A caller
// dropping its receiver cannot leave an already correlated frame unacknowledged.
struct PendingCapture {
    reply: oneshot::Sender<Result<Observation, DesktopError>>,
    cache: tokio::sync::OwnedMutexGuard<Capture>,
    samples: Option<Arc<Mutex<VecDeque<Sample>>>>,
    caps: SurfaceCapabilities,
    requests: mpsc::Sender<Request>,
    priority: mpsc::Sender<(Instant, Priority)>,
    revoked: CancellationToken,
}

impl PendingCapture {
    fn cancel(&self) -> Result<Instant, RefusalCode> {
        let now = Instant::now();
        self.priority
            .try_send((
                now + crate::control::RELEASE_IO_LIMIT,
                Priority::Cancel(None),
            ))
            .map_err(|_| SurfaceRevoked)?;
        Ok(now + crate::subprocess::ADAPTER_STARTUP_TIMEOUT)
    }

    fn complete(mut self, record: Vec<u8>, received: Received, binding: SurfaceBindingRef) {
        let guard = self.revoked.drop_guard();
        let samples = self.samples.as_deref().filter(|_| !self.reply.is_closed());
        let Ok((ack, observation)) = self
            .cache
            .install(record, received, binding, &self.caps, samples)
        else {
            return;
        };
        if self.requests.try_send(Request::Ack(ack)).is_err() {
            return;
        }
        drop(self.cache);
        guard.disarm();
        let _ = self.reply.send(observation);
    }
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            frames: FrameChannel::new(FrameBudget::default()),
            base: None,
        }
    }
}

impl Capture {
    fn retire(&mut self) {
        self.frames.retire();
        self.base = None;
    }

    // Parsing, JPEG validation and conversion all run off the transport loop.
    fn install(
        &mut self,
        mut record: Vec<u8>,
        received: Received,
        binding: SurfaceBindingRef,
        caps: &SurfaceCapabilities,
        samples: Option<&Mutex<VecDeque<Sample>>>,
    ) -> Result<(FrameAck, Result<Observation, DesktopError>), RefusalCode> {
        let len = (record.len() as u32).to_be_bytes();
        record.splice(0..0, len);
        let (meta, format, data, header) =
            FrameChannel::parse_record(&record).map_err(|_| AdapterUnavailable)?;
        if meta.binding != binding {
            return Err(SurfaceRevoked);
        }
        let sequence = meta.frame;
        let captured_at = received.capture_time(header);
        let (frame, jpeg) = match self.frames.receive_capture(meta, format, data) {
            Ok(frame) => frame,
            Err(FrameError::FullFrameRequired) => {
                if samples.is_some() {
                    self.retire();
                }
                return Ok((
                    FrameAck::Skipped(sequence),
                    Err(DesktopError::Preflight(RefusalCode::StaleContext)),
                ));
            }
            _ => return Err(AdapterUnavailable),
        };
        let result = self.install_pixels(frame, jpeg, captured_at, received.at, caps, samples);
        // A passive read consumes pixels locally without advertising them as
        // a delivered base for future foreground Repeat records.
        let ack = if result.is_ok() && samples.is_some() {
            FrameAck::Delivered(sequence)
        } else {
            FrameAck::Skipped(sequence)
        };
        self.frames
            .acknowledge(ack)
            .map_err(|_| AdapterUnavailable)?;
        Ok((ack, result))
    }

    fn install_pixels(
        &mut self,
        frame: LocalFrame,
        jpeg: Option<ValidatedJpeg>,
        captured_at: Option<Instant>,
        received_at: Instant,
        caps: &SurfaceCapabilities,
        samples: Option<&Mutex<VecDeque<Sample>>>,
    ) -> Result<Observation, DesktopError> {
        let meta = &frame.metadata;
        if !caps.frame_formats.contains(&frame.format) {
            return Err(DesktopError::Preflight(AdapterUnavailable));
        }
        ViewRegion::validate_layout(&caps.regions, (meta.width, meta.height))?;
        if frame.format == FrameFormat::Rept {
            return self
                .base
                .as_ref()
                .filter(|(seq, _)| Some(*seq) == meta.repeat_base)
                .map(|(_, obs)| {
                    let mut obs = obs.clone();
                    if samples.is_none() {
                        obs.observation_id = 0;
                    }
                    obs
                })
                .ok_or(DesktopError::Preflight(RefusalCode::StaleContext));
        }
        let pixels = raster(&frame, jpeg)?;
        let timing = FrameTiming {
            captured_at,
            received_at,
            decoded_at: Instant::now(),
        };
        let bounds = meta.bounds;
        let mut obs = Observation {
            observation_id: 0,
            captured_at: captured_at.unwrap_or_else(|| *UNKNOWN_CAPTURE),
            bounds,
            frame: Arc::new(pixels),
            monitors: vec![MonitorInfo {
                id: "external".into(),
                primary: true,
                scale_factor: 1.0,
                bounds,
                work_area: None,
            }],
            active_window: None,
            pointer: None,
        };
        if let Some(samples) = samples {
            let mut samples = samples.lock().unwrap();
            obs.observation_id = samples.back().map_or(1, |s| s.id + 1);
            if samples.len() == crate::desktop::index::INDEX_CAPACITY {
                samples.pop_front();
            }
            samples.push_back(Sample {
                id: obs.observation_id,
                source: meta.source_revision,
                layout: meta.layout_revision,
                raster: obs.frame.dimensions(),
                timing,
            });
            self.base = Some((meta.frame, obs.clone()));
        }
        Ok(obs)
    }
}

pub struct AdapterDesktop {
    surface: ExternalSurface,
    requests: mpsc::Sender<Request>,
    priority: mpsc::Sender<(Instant, Priority)>,
    generation: Arc<AtomicU64>,
    events: Mutex<Option<mpsc::Receiver<AdapterMessage>>>,
    samples: Arc<Mutex<VecDeque<Sample>>>,
    capture: Arc<tokio::sync::Mutex<Capture>>,
    require_full: AtomicBool,
    private_apps: AtomicBool,
}

async fn send(helper: &dyn Helper, msg: RuntimeMessage) -> Result<(), RefusalCode> {
    let data = rmp_serde::to_vec_named(&msg).map_err(|_| AdapterUnavailable)?;
    helper.send(data).await.map_err(|_| AdapterUnavailable)
}

async fn receive(helper: &dyn Helper) -> Result<AdapterMessage, RefusalCode> {
    let body = helper.receive().await.map_err(|_| AdapterUnavailable)?;
    if body.len() > MAX_METADATA_BYTES {
        return Err(AdapterUnavailable);
    }
    let mut reader = rmp_serde::Deserializer::new(std::io::Cursor::new(&body));
    reader.set_max_depth(16);
    let message = AdapterMessage::deserialize(&mut reader).map_err(|_| AdapterUnavailable)?;
    if reader.position() != body.len() as u64 {
        return Err(AdapterUnavailable);
    }
    Ok(message)
}

impl AdapterDesktop {
    pub async fn launch(
        settings: &ExternalSurfaceSettings,
        max_hold_ms: u16,
        target: File,
    ) -> Result<Arc<Self>, DesktopError> {
        let mut config = HelperConfig::new(
            HelperKind::ExternalSurface,
            settings.program.clone().into(),
            MAX_METADATA_BYTES,
            MAX_METADATA_BYTES + MAX_PAYLOAD_BYTES + 6,
        );
        config.args = settings.args.iter().map(Into::into).collect();
        let stopped = CancellationToken::new();
        let helper = OsSupervisor
            .spawn(config, stopped.clone())
            .await
            .map_err(|e| {
                DesktopError::Preflight(if e == HelperError::ContainmentUnavailable {
                    RefusalCode::HelperContainmentUnavailable
                } else {
                    AdapterUnavailable
                })
            })?;
        let (surface_id, binding_generation) = uuid::Uuid::new_v4().as_u64_pair();
        let binding = SurfaceBindingRef {
            surface_id,
            binding_generation,
        };
        send(helper.as_ref(), RuntimeMessage::Describe(binding))
            .await
            .map_err(DesktopError::Preflight)?;
        let AdapterMessage::Description(caps) = receive(helper.as_ref())
            .await
            .map_err(DesktopError::Preflight)?
        else {
            return Err(DesktopError::Preflight(AdapterUnavailable));
        };
        let mut surface = ExternalSurface::attach(target, binding, caps, settings, max_hold_ms)
            .map_err(DesktopError::Preflight)?;
        surface.revoked = stopped;
        let control = surface.capabilities().kind == SurfaceKind::ExternalControl;
        let mut watchdog = ControlWatchdog::new(binding, Instant::now());
        if control {
            tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            let challenge = watchdog
                .poll(Instant::now())
                .map_err(DesktopError::Preflight)?
                .ok_or(DesktopError::Preflight(AdapterUnavailable))?;
            let handshake = async {
                send(helper.as_ref(), RuntimeMessage::HealthChallenge(challenge)).await?;
                receive(helper.as_ref()).await
            };
            let Ok(Ok(AdapterMessage::HealthResponse(reply))) =
                tokio::time::timeout_at(watchdog.deadline(), handshake).await
            else {
                return Err(DesktopError::Preflight(AdapterUnavailable));
            };
            watchdog
                .respond(reply, Instant::now())
                .map_err(DesktopError::Preflight)?;
        }
        Ok(Self::start(surface, helper, watchdog))
    }

    pub(super) fn start(
        surface: ExternalSurface,
        helper: Box<dyn Helper>,
        watchdog: ControlWatchdog,
    ) -> Arc<Self> {
        let binding = surface.binding();
        let control = surface.capabilities().kind == SurfaceKind::ExternalControl;
        let (tx, normal) = mpsc::channel(8);
        let (priority, urgent) = mpsc::channel(8);
        let rx = Requests {
            normal,
            priority: urgent,
        };
        let (events, notices) = mpsc::channel(16);
        let cancel = surface.revoked.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => {},
                _ = run(helper.as_ref(), binding, control, watchdog, rx, events) => {},
            }
            cancel.cancel();
            helper.cancel();
        });
        Arc::new(Self {
            surface,
            requests: tx,
            priority,
            generation: Default::default(),
            events: Mutex::new(Some(notices)),
            samples: Default::default(),
            capture: Default::default(),
            require_full: Default::default(),
            private_apps: Default::default(),
        })
    }

    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> Request,
    ) -> Result<T, RefusalCode> {
        if self.surface.revoked() {
            return Err(SurfaceRevoked);
        }
        let (tx, rx) = oneshot::channel();
        self.requests.try_send(make(tx)).map_err(|e| match e {
            mpsc::error::TrySendError::Closed(_) => SurfaceRevoked,
            mpsc::error::TrySendError::Full(_) => AdapterUnavailable,
        })?;
        tokio::select! {
            biased;
            _ = self.surface.revoked.cancelled() => Err(SurfaceRevoked),
            reply = rx => reply.map_err(|_|SurfaceRevoked),
        }
    }

    fn interrupt(&self, message: Priority) -> Result<(), RefusalCode> {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let deadline = Instant::now() + crate::control::RELEASE_IO_LIMIT;
        self.priority.try_send((deadline, message)).map_err(|_| {
            // A lost interrupt invalidates the adapter's authority.
            self.surface.revoke();
            SurfaceRevoked
        })
    }

    pub fn frame_timing(&self, id: u64) -> Option<FrameTiming> {
        self.samples
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.timing)
    }

    async fn start_capture(&self) -> tokio::sync::OwnedMutexGuard<Capture> {
        let mut cache = self.capture.clone().lock_owned().await;
        if self.require_full.swap(false, Ordering::AcqRel) {
            cache.retire();
        }
        cache
    }

    async fn capture_one(&self, passive: bool) -> Result<Observation, DesktopError> {
        let cache = self.start_capture().await;
        self.request(|reply| {
            Request::Capture(PendingCapture {
                reply,
                cache,
                samples: (!passive).then(|| self.samples.clone()),
                caps: self.surface.capabilities().clone(),
                requests: self.requests.clone(),
                priority: self.priority.clone(),
                revoked: self.surface.revoked.clone(),
            })
        })
        .await
        .map_err(DesktopError::Preflight)?
    }

    async fn observe_frame(
        &self,
        request: CaptureRequest,
        passive: bool,
    ) -> Result<Observation, DesktopError> {
        // Adapter frames carry no proof of application identity or coverage.
        if self.private_apps.load(Ordering::Acquire) {
            return Err(DesktopError::Preflight(RefusalCode::PolicyDenied));
        }
        if request
            .monitor_id
            .as_deref()
            .is_some_and(|id| id != "external")
            || matches!(request.max_size, Some((0, _) | (_, 0)))
        {
            return Err(DesktopError::InvalidInput("external viewport".into()));
        }
        // A real capture timeout still retires the transport.
        let deadline = Instant::now() + crate::subprocess::ADAPTER_STARTUP_TIMEOUT;
        let mut obs = tokio::select! {
            biased;
            _ = self.surface.revoked.cancelled() => return Err(DesktopError::Preflight(SurfaceRevoked)),
            _ = tokio::time::sleep_until(deadline) => {
                self.surface.revoke();
                return Err(DesktopError::Preflight(SurfaceRevoked));
            }
            result = self.capture_one(passive) => result?,
        };
        if let Some((w, h)) = request.max_size
            && (obs.frame.width() > w || obs.frame.height() > h)
        {
            let scale =
                (w as f64 / obs.frame.width() as f64).min(h as f64 / obs.frame.height() as f64);
            let dim = move |n| (n as f64 * scale).round().max(1.) as u32;
            let pixels = obs.frame;
            obs.frame = Arc::new(
                tokio::task::spawn_blocking(move || {
                    image::imageops::resize(
                        &*pixels,
                        dim(pixels.width()),
                        dim(pixels.height()),
                        image::imageops::FilterType::Triangle,
                    )
                })
                .await
                .map_err(|_| DesktopError::Preflight(AdapterUnavailable))?,
            );
        }
        if self.surface.revoked() {
            return Err(DesktopError::Preflight(SurfaceRevoked));
        }
        Ok(obs)
    }
}

impl Drop for AdapterDesktop {
    fn drop(&mut self) {
        self.surface.revoke();
    }
}

fn raster(frame: &LocalFrame, jpeg: Option<ValidatedJpeg>) -> Result<RgbaImage, DesktopError> {
    let (w, h) = (frame.metadata.width, frame.metadata.height);
    let bytes = &frame.payload;
    match frame.format {
        FrameFormat::Jpeg => jpeg
            .map(|validated| validated.image.into_rgba8())
            .ok_or(DesktopError::Preflight(AdapterUnavailable)),
        FrameFormat::Rgb3 => {
            let (pixels, _) = bytes.as_chunks::<3>();
            Ok(RgbaImage::from_fn(w, h, |x, y| {
                let [r, g, b] = pixels[(y * w + x) as usize];
                Rgba([r, g, b, 255])
            }))
        }
        FrameFormat::I420 => {
            let n = (w * h) as usize;
            Ok(RgbaImage::from_fn(w, h, |x, y| {
                let uv = (y / 2 * (w / 2) + x / 2) as usize;
                let c = 298 * (i32::from(bytes[(y * w + x) as usize]) - 16);
                let u = i32::from(bytes[n + uv]) - 128;
                let v = i32::from(bytes[n + n / 4 + uv]) - 128;
                let channel = |offset: i32| ((c + offset + 128) >> 8).clamp(0, 255) as u8;
                Rgba([
                    channel(409 * v),
                    channel(-100 * u - 208 * v),
                    channel(516 * u),
                    255,
                ])
            }))
        }
        FrameFormat::Rept => Err(DesktopError::Preflight(RefusalCode::StaleContext)),
    }
}

// Keep reads alive across select! iterations. Dropping a partially completed
// helper I/O operation retires the entire transport.
async fn run(
    helper: &dyn Helper,
    binding: SurfaceBindingRef,
    control: bool,
    mut watchdog: ControlWatchdog,
    requests: Requests,
    events: mpsc::Sender<AdapterMessage>,
) -> Result<(), RefusalCode> {
    let Requests {
        normal,
        mut priority,
    } = requests;
    let release = Mutex::new(ReleaseState::default());
    // This future stays runnable during a capture write, a metadata read,
    // and the entire binary body. A partial record can only be retired.
    let urgent = async {
        while let Some((deadline, request)) = priority.recv().await {
            let (message, reply) = match request {
                Priority::Cancel(step) => (RuntimeMessage::Cancel { binding, step }, None),
                Priority::Release(tx) => (RuntimeMessage::ReleaseAll(binding), Some(tx)),
            };
            if Instant::now() >= deadline {
                return Err(SurfaceRevoked);
            }
            tokio::time::timeout_at(deadline, send(helper, message))
                .await
                .map_err(|_| SurfaceRevoked)??;
            if let Some(tx) = reply {
                let mut state = release.lock().unwrap();
                if state.pending {
                    state.waiters.retain(|r| !r.is_closed());
                    state.waiters.push(tx);
                } else {
                    let _ = tx.send(HeldInputs::default());
                }
            }
        }
        Ok(())
    };
    let (health, mut replies) = mpsc::channel(4);
    let monitor = async {
        let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
        loop {
            let deadline = watchdog.deadline();
            tokio::select! { biased;
                _ = tokio::time::sleep_until(deadline) => return Err(SurfaceRevoked),
                Some(reply) = replies.recv() => watchdog.respond(reply, Instant::now())?,
                _ = tick.tick() => {
                    if let Some(challenge) = watchdog.poll(Instant::now())? {
                        tokio::time::timeout_at(deadline, send(helper,RuntimeMessage::HealthChallenge(challenge)))
                            .await.map_err(|_|SurfaceRevoked)??;
                    }
                }
            }
        }
    };
    tokio::select! { biased;
        result = urgent => result,
        result = monitor, if control => result,
        result = transport(helper,binding,control,health,normal,events,&release) => result,
    }
}

async fn transport(
    helper: &dyn Helper,
    binding: SurfaceBindingRef,
    control: bool,
    health: mpsc::Sender<Health>,
    mut requests: mpsc::Receiver<Request>,
    events: mpsc::Sender<AdapterMessage>,
    release: &Mutex<ReleaseState>,
) -> Result<(), RefusalCode> {
    let read = || async {
        let message = receive(helper).await?;
        let body = if matches!(message, AdapterMessage::Frame) {
            Some(helper.receive().await.map_err(|_| SurfaceRevoked)?)
        } else {
            None
        };
        Ok::<_, RefusalCode>((message, body))
    };
    let mut incoming = std::pin::pin!(stream::repeat_with(read).then(|read| read));
    let mut capture: Option<PendingCapture> = None;
    let mut cancel_deadline = None;
    let mut active = None;
    let mut dispatch = None;
    loop {
        tokio::select! {biased;
            // Frames have no request ID. Keep the slot until its frame is
            // consumed and acknowledged as Skipped, even on a healthy link.
            _ = async { tokio::time::sleep_until(cancel_deadline.unwrap()).await }, if cancel_deadline.is_some() => {
                return Err(SurfaceRevoked);
            }
            _ = async { capture.as_mut().unwrap().reply.closed().await }, if control && capture.is_some() && cancel_deadline.is_none() => {
                cancel_deadline = Some(capture.as_ref().unwrap().cancel()?);
            }
            request = requests.recv() => match request {
                None => return Ok(()),
                Some(Request::Capture(mut slot)) => {
                    if !slot.reply.is_closed() {
                        let mut write = std::pin::pin!(send(helper, RuntimeMessage::Capture(binding)));
                        tokio::select! { biased;
                            result = &mut write => result?,
                            _ = slot.reply.closed(), if control => {
                                cancel_deadline = Some(slot.cancel()?);
                                // A partial record cannot be abandoned and reused.
                                write.await?;
                            }
                        }
                        capture = Some(slot);
                    }
                }
                Some(Request::Ack(ack)) => send(helper,RuntimeMessage::FrameAck(ack)).await?,
                Some(Request::Act(action, eligible, tx)) => {
                    if control && !tx.is_closed() && !release.lock().unwrap().pending {
                        let step = action.step.clone();
                        let data = rmp_serde::to_vec_named(&RuntimeMessage::Dispatch(action)).map_err(|_| AdapterUnavailable)?;
                        // Reserve before the writer can accept DOWN. Only a withdrawn
                        // write or a correlated settlement can establish clear state.
                        release.lock().unwrap().pending = true;
                        if !helper.send_if(data, eligible).await.map_err(|_| AdapterUnavailable)? {
                            release.lock().unwrap().settle(&HeldInputs::default());
                            let _ = tx.send(Err(RefusalCode::StaleContext));
                            continue;
                        }
                        active = Some(step);
                        dispatch = Some(tx);
                    }
                }
            },
            Some(message) = incoming.next(), if control || capture.is_some() => {
                let (message, body) = message?;
                match message {
                    AdapterMessage::HealthResponse(reply) => {
                        health.try_send(reply).map_err(|_| SurfaceRevoked)?;
                    }
                    AdapterMessage::Frame => {
                        let slot = capture.take().ok_or(SurfaceRevoked)?;
                        cancel_deadline = None;
                        let record = body.ok_or(SurfaceRevoked)?;
                        let received = Received::now();
                        tokio::task::spawn_blocking(move || slot.complete(record, received, binding));
                    }
                    AdapterMessage::Settled(settled) if active.as_ref() == Some(&settled.step) => {
                        release.lock().unwrap().settle(&settled.held_inputs);
                        if let Some(tx) = dispatch.take() {
                            let _ = tx.send(Ok(settled));
                        }
                    }
                    msg @ (AdapterMessage::Invalidated { .. } | AdapterMessage::ExternalOperator { .. } | AdapterMessage::Received(_)) => {
                        events.try_send(msg).map_err(|_| SurfaceRevoked)?;
                    }
                    AdapterMessage::Close => return Err(SurfaceRevoked),
                    _ => {}
                }
            }
        }
    }
}

impl ExternalActuator for AdapterDesktop {
    fn source_raster(&self, id: u64) -> Option<(u32, u32)> {
        self.samples
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.raster)
    }

    fn dispatch(&self, request: Dispatch) -> BoxFuture<'_, Result<AdapterSettlement, RefusalCode>> {
        self.dispatch_if(request, Box::new(|| true))
    }

    fn dispatch_if(
        &self,
        request: Dispatch,
        eligible: Box<dyn FnOnce() -> bool + Send>,
    ) -> BoxFuture<'_, Result<AdapterSettlement, RefusalCode>> {
        Box::pin(async move {
            self.surface.validate_dispatch(&request)?;
            if self
                .frame_timing(request.observation.observation_id.get())
                .is_none_or(|timing| timing.captured_at.is_none())
            {
                return Err(RefusalCode::ObservationExpired);
            }
            // Do not wait behind a passive capture before submitting a press.
            // Fence both prior pixels and any sample taken during dispatch.
            self.require_full.store(true, Ordering::Release);
            let epoch = self.generation.clone();
            let generation = epoch.load(Ordering::Acquire);
            let eligible =
                Box::new(move || epoch.load(Ordering::Acquire) == generation && eligible());
            let result = self.request(|tx| Request::Act(request, eligible, tx)).await;
            self.require_full.store(true, Ordering::Release);
            result?
        })
    }
    fn cancel(&self, step: &StepRef) {
        let _ = self.interrupt(Priority::Cancel(Some(step.clone())));
    }
    fn release_all(
        &self,
        binding: SurfaceBindingRef,
    ) -> BoxFuture<'_, Result<HeldInputs, RefusalCode>> {
        Box::pin(async move {
            if binding != self.surface.binding() {
                return Err(SurfaceRevoked);
            }
            if self.binding().kind == SurfaceKind::ExternalCapture {
                return Ok(Default::default());
            }
            let (tx, rx) = oneshot::channel();
            self.interrupt(Priority::Release(tx))?;
            tokio::select! { biased;
                _ = self.surface.revoked.cancelled() => Err(SurfaceRevoked),
                reply = timeout(CONTROL_LOSS_TIMEOUT, rx) => {
                    reply.map_err(|_| AdapterUnavailable)?.map_err(|_| SurfaceRevoked)
                }
            }
        })
    }
}

impl DesktopBackend for AdapterDesktop {
    fn binding(&self) -> SurfaceBinding {
        SurfaceBinding {
            reference: self.surface.binding(),
            kind: self.surface.capabilities().kind,
        }
    }
    fn external(&self) -> Option<(&ExternalSurface, &dyn ExternalActuator)> {
        Some((&self.surface, self))
    }
    fn source_revision(&self, id: u64) -> u64 {
        self.samples
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .map_or(0, |s| s.source)
    }
    fn layout_revision(&self, id: u64) -> Option<u64> {
        self.samples
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.layout)
    }
    fn capabilities(&self) -> Capabilities {
        let live = !self.surface.revoked();
        Capabilities {
            capture: live,
            capture_exclusion: true,
            input_injection: live && self.binding().kind == SurfaceKind::ExternalControl,
            ..Default::default()
        }
    }
    fn external_intervention(&self) -> bool {
        self.capabilities().input_injection
    }
    fn supports_hold(&self) -> bool {
        self.surface.capabilities().gestures.hold
    }
    fn configure_boundaries(&self, settings: &crate::config::BoundariesConfig) {
        self.private_apps
            .store(!settings.private_apps.is_empty(), Ordering::Release);
    }
    fn configure_exclusions(&self, _: &[String]) -> Result<(), DesktopError> {
        Ok(())
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(self.observe_frame(request, false))
    }
    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(self.observe_frame(request, true))
    }
    fn apply(
        &self,
        _: u64,
        _: Primitive,
        _: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        Box::pin(async { Err(DesktopError::Preflight(RefusalCode::InputUnavailable)) })
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        stream::pending().boxed()
    }
    fn adapter_events(&self) -> BoxStream<'static, AdapterMessage> {
        let Some(rx) = self.events.lock().unwrap().take() else {
            return stream::pending().boxed();
        };
        stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|msg| (msg, rx)) },
        )
        .chain(stream::once(async { AdapterMessage::Close }))
        .boxed()
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async {
            let held = self
                .release_all(self.surface.binding())
                .await
                .map_err(DesktopError::Preflight)?;
            if !held.clear() {
                return Err(DesktopError::Unavailable("release_pending".into()));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{dispatch, frame_record, settings, surface};
    use super::*;
    use crate::control::{
        ControlConfig, ControlHandle, DispatchDisposition, HeldGroup, HeldKeys, HoldSpec,
        HoldState, start_control,
    };
    use crate::desktop::Rect;
    use crate::host::{
        ActRequest, ExternalAction, ExternalHost, ExternalReply, ExternalRequest, RequestId,
        RequestState,
    };
    use crate::session_events::{SessionEventStream, SessionFact};
    use crate::surface::frame::FrameMetadata;
    use std::time::Duration;

    struct Stall {
        header: Mutex<Option<Vec<u8>>>,
        writing: bool,
        sent: Mutex<Vec<RuntimeMessage>>,
    }

    impl Helper for Stall {
        fn send(&self, data: Vec<u8>) -> BoxFuture<'_, Result<(), HelperError>> {
            Box::pin(async move {
                self.sent
                    .lock()
                    .unwrap()
                    .push(rmp_serde::from_slice(&data).unwrap());
                if self.writing {
                    std::future::pending().await
                } else {
                    Ok(())
                }
            })
        }
        fn receive(&self) -> BoxFuture<'_, Result<Vec<u8>, HelperError>> {
            Box::pin(async move {
                let header = self.header.lock().unwrap().take();
                match header {
                    Some(bytes) => Ok(bytes),
                    None => std::future::pending().await,
                }
            })
        }
        fn cancel(&self) {}
    }

    #[tokio::test(start_paused = true)]
    async fn control_loss_interrupts_stalled_writes_and_frame_bodies() {
        for writing in [true, false] {
            let helper = Stall {
                header: Mutex::new(Some(
                    rmp_serde::to_vec_named(&AdapterMessage::Frame).unwrap(),
                )),
                writing,
                sent: Mutex::default(),
            };
            let (desktop, rx) = adapter();
            let mut reply = desktop.observe(Default::default());
            assert!(futures::poll!(&mut reply).is_pending());
            let binding = desktop.surface.binding();
            let start = Instant::now();
            let result = run(
                &helper,
                binding,
                true,
                ControlWatchdog::new(binding, start),
                rx,
                mpsc::channel(1).0,
            )
            .await;
            assert_eq!(result, Err(SurfaceRevoked));
            assert_eq!(start.elapsed(), CONTROL_LOSS_TIMEOUT);
            assert!(reply.await.is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn priority_commands_bypass_a_partial_frame_and_bound_a_stalled_writer() {
        for writing in [true, false] {
            let helper = Stall {
                header: Mutex::new(Some(
                    rmp_serde::to_vec_named(&AdapterMessage::Frame).unwrap(),
                )),
                writing,
                sent: Mutex::default(),
            };
            let (desktop, rx) = adapter();
            let mut capture = desktop.observe(Default::default());
            assert!(futures::poll!(&mut capture).is_pending());
            let binding = desktop.surface.binding();
            let start = Instant::now();
            let mut transport = std::pin::pin!(run(
                &helper,
                binding,
                true,
                ControlWatchdog::new(binding, start),
                rx,
                mpsc::channel(1).0
            ));
            assert!(futures::poll!(&mut transport).is_pending());
            if !writing {
                assert!(helper.header.lock().unwrap().is_none());
                let step = dispatch(SurfaceGesture::Text("example".into())).step;
                desktop.cancel(&step);
            }
            let mut release = desktop.release_all(binding);
            assert!(futures::poll!(&mut release).is_pending());
            if writing {
                assert_eq!(transport.await, Err(SurfaceRevoked));
                assert_eq!(start.elapsed(), crate::control::RELEASE_IO_LIMIT);
            } else {
                assert!(futures::poll!(&mut transport).is_pending());
                assert!(release.await.unwrap().clear());
                assert!(matches!(
                    helper.sent.lock().unwrap().as_slice(),
                    [
                        RuntimeMessage::Capture(_),
                        RuntimeMessage::Cancel { step: Some(_), .. },
                        RuntimeMessage::ReleaseAll(_)
                    ]
                ));
                assert!(futures::poll!(&mut capture).is_pending());
            }
        }
    }

    fn adapter() -> (AdapterDesktop, Requests) {
        let (requests, normal) = mpsc::channel(4);
        let (priority, urgent) = mpsc::channel(4);
        let mut surface = surface(true);
        surface.capabilities.frame_formats.push(FrameFormat::Rept);
        (
            AdapterDesktop {
                surface,
                requests,
                priority,
                generation: Default::default(),
                events: Default::default(),
                samples: Default::default(),
                capture: Default::default(),
                require_full: Default::default(),
                private_apps: Default::default(),
            },
            Requests {
                normal,
                priority: urgent,
            },
        )
    }

    #[tokio::test]
    async fn private_apps_refuse_active_and_passive_adapter_capture_before_request() {
        let (desktop, mut requests) = adapter();
        desktop.configure_boundaries(&crate::config::BoundariesConfig {
            private_apps: vec!["editor".into()],
            ..Default::default()
        });
        for capture in [
            desktop.observe(Default::default()),
            desktop.observe_passive(Default::default()),
        ] {
            assert!(matches!(
                capture.await,
                Err(DesktopError::Preflight(RefusalCode::PolicyDenied))
            ));
        }
        assert!(requests.normal.try_recv().is_err());
    }

    // Stop at the same eligibility callback the helper runs after taking its writer lock.
    async fn queued_hold() -> (
        ControlHandle,
        Requests,
        tokio::task::JoinHandle<ExternalReply>,
    ) {
        let (desktop, mut requests) = adapter();
        let binding = desktop.surface.binding();
        let mut cfg = ControlConfig::default();
        cfg.session_events.enabled = true;
        cfg.surface.source = crate::config::SurfaceSource::External;
        cfg.surface.external = Some(ExternalSurfaceSettings {
            allow_control: true,
            ..settings()
        });
        let owner = start_control(
            cfg,
            Arc::new(desktop),
            Arc::new(crate::overlay::FakeOverlay::new()),
            None,
            crate::models::routing::build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let ExternalReply::Registered(caps) = owner
            .request(ExternalRequest::RegisterClient)
            .await
            .unwrap()
        else {
            panic!()
        };
        let client = caps.client_scope;
        assert!(matches!(
            owner
                .request(ExternalRequest::BeginTurn {
                    client,
                    request_id: RequestId(1),
                })
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Begun(_))
        ));
        let (image, ()) = tokio::join!(
            owner.request(ExternalRequest::Observe {
                client,
                include_image: true,
                monitor_id: None,
                roi: None,
                max_size: None,
                since_observation_id: None,
                full_desktop: false,
            }),
            async {
                let Some(Request::Capture(slot)) = requests.normal.recv().await else {
                    panic!()
                };
                slot.complete(
                    frame_record(1, None),
                    Received {
                        at: Instant::now(),
                        session_ns: 0,
                    },
                    binding,
                );
                assert!(matches!(
                    requests.normal.recv().await,
                    Some(Request::Ack(FrameAck::Delivered(_)))
                ));
            }
        );
        let ExternalReply::Image { viewport, .. } = image.unwrap() else {
            panic!()
        };
        tokio::time::advance(Duration::from_millis(240)).await;
        let handle = owner.clone();
        let task = tokio::spawn(async move {
            handle
                .request(ExternalRequest::Act {
                    client,
                    request_id: RequestId(2),
                    action: ActRequest {
                        observation: viewport.source,
                        coordinates: Default::default(),
                        options: Default::default(),
                        action: ExternalAction::Hold(HoldSpec {
                            duration_ms: 250.try_into().unwrap(),
                            inputs: HeldGroup::Keys {
                                keys: HeldKeys::One(["f2".into()]),
                                modifier: None,
                            },
                        }),
                    },
                })
                .await
                .unwrap()
        });
        (owner, requests, task)
    }

    async fn confirm_release(requests: &mut Requests) {
        let Some((_, Priority::Release(tx))) = requests.priority.recv().await else {
            panic!("expected release")
        };
        tx.send(HeldInputs::default()).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn queued_hold_evidence_expires_at_the_writer() {
        let (owner, mut requests, task) = queued_hold().await;
        let Some(Request::Act(_, eligible, tx)) = requests.normal.recv().await else {
            panic!()
        };
        tokio::time::advance(Duration::from_millis(15)).await;
        assert!(!eligible());
        tx.send(Err(RefusalCode::StaleContext)).unwrap();
        confirm_release(&mut requests).await;
        assert_eq!(
            task.await.unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::ObservationExpired))
        );
        assert_eq!(
            owner.status().await.unwrap().supervision.unwrap().hold,
            HoldState::Free
        );
    }

    #[tokio::test(start_paused = true)]
    async fn queued_hold_cancel_before_write_keeps_zero_dispatch_receipt() {
        let (owner, mut requests, task) = queued_hold().await;
        let Some(Request::Act(_, eligible, tx)) = requests.normal.recv().await else {
            panic!()
        };
        owner.release_all().await.unwrap();
        assert!(!eligible());
        let _ = tx.send(Err(RefusalCode::StaleContext));
        confirm_release(&mut requests).await;
        assert_eq!(
            task.await.unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::StaleContext))
        );
        let events = owner.session_events().await.unwrap().read_after(0);
        assert!(events.iter().any(|e| {
            matches!(&e.fact, SessionFact::ActuationSettled {
                dispatch: DispatchDisposition::NotDispatched,
                evidence,
                application: None,
                reason: Some(RefusalCode::StaleContext),
                ..
            } if evidence.dispatched_against.is_none())
        }));
        assert_eq!(
            owner.status().await.unwrap().supervision.unwrap().hold,
            HoldState::Free
        );
    }

    #[tokio::test(start_paused = true)]
    async fn queued_hold_cancel_after_write_reconciles_the_late_reply() {
        let (owner, mut requests, task) = queued_hold().await;
        let Some(Request::Act(action, eligible, tx)) = requests.normal.recv().await else {
            panic!()
        };
        tokio::time::advance(Duration::from_millis(10)).await;
        assert!(eligible());
        owner.release_all().await.unwrap();
        assert!(
            matches!(requests.priority.recv().await, Some((_, Priority::Cancel(Some(step)))) if step == action.step)
        );
        confirm_release(&mut requests).await;
        assert!(matches!(
            task.await.unwrap(),
            ExternalReply::Result(RequestState::Submitted(_))
        ));
        let events = owner.session_events().await.unwrap().read_after(0);
        assert!(events.iter().any(|e| {
            matches!(&e.fact, SessionFact::ActuationSettled {
                dispatch: DispatchDisposition::Uncertain,
                evidence,
                application: Some(ApplicationDisposition::Unknown),
                ..
            } if evidence.dispatched_against == Some(action.observation))
        }));
        assert_eq!(
            owner.status().await.unwrap().supervision.unwrap().hold,
            HoldState::ReleasePending
        );
        tx.send(Err(RefusalCode::StaleContext)).unwrap();
        confirm_release(&mut requests).await;
        tokio::task::yield_now().await;
        assert_eq!(
            owner.status().await.unwrap().supervision.unwrap().hold,
            HoldState::Free
        );
    }

    #[tokio::test(start_paused = true)]
    async fn jpeg_publication_preserves_capture_receipt_and_decode_times() {
        use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
        let (adapter, _) = adapter();
        let binding = adapter.surface.binding();
        let mut caps = adapter.surface.capabilities().clone();
        caps.frame_formats.push(FrameFormat::Jpeg);
        let mut record = frame_record(1, None);
        record.truncate(record.len() - 16);
        record.extend(b"JPEG");
        JpegEncoder::new(&mut record)
            .encode(&[0; 12], 2, 2, ExtendedColorType::Rgb8)
            .unwrap();
        let start = Instant::now();
        tokio::time::advance(Duration::from_millis(100)).await;
        let received = Received {
            at: Instant::now(),
            session_ns: 100_000_000,
        };
        tokio::time::advance(Duration::from_millis(10)).await;
        let mut cache = adapter.start_capture().await;
        let (_, result) = cache
            .install(record, received, binding, &caps, Some(&adapter.samples))
            .unwrap();
        let frame = result.unwrap();
        let timing = adapter.frame_timing(frame.observation_id).unwrap();
        assert_eq!(frame.captured_at, start);
        assert_eq!(timing.received_at, received.at);
        assert_eq!(timing.decoded_at, Instant::now());
        assert_eq!(
            timing.capture_age(Instant::now()),
            Some(Duration::from_millis(110))
        );
        assert_eq!(frame.frame.get_pixel(0, 0).0, [0, 0, 0, 255]);
        assert!(Arc::ptr_eq(
            &cache.base.as_ref().unwrap().1.frame,
            &frame.frame
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn capture_timeout_cannot_rebind_late_pixels() {
        let (adapter, mut requests) = adapter();
        let mut future = adapter.observe(Default::default());
        assert!(futures::poll!(&mut future).is_pending());
        let Request::Capture(slot) = requests.normal.recv().await.unwrap() else {
            panic!()
        };
        assert!(matches!(
            future.await,
            Err(DesktopError::Preflight(SurfaceRevoked))
        ));
        assert!(slot.reply.is_closed());
        assert!(!adapter.capabilities().capture);
        assert!(adapter.observe(Default::default()).await.is_err());
        assert!(requests.normal.try_recv().is_err());
    }

    #[tokio::test]
    async fn repeat_requires_the_installed_sequence_and_cannot_cross_dispatch() {
        let (adapter, mut requests) = adapter();
        let seq = |sequence| FrameSequence {
            stream_generation: 1,
            sequence,
        };
        let samples = &adapter.samples;
        let binding = adapter.surface.binding();
        let mut caps = adapter.surface.capabilities().clone();
        let mut sender = FrameChannel::new(FrameBudget::default());
        let mut send = |cache: &mut Capture, n, base: Option<u64>, caps: &SurfaceCapabilities| {
            let frame = LocalFrame {
                metadata: FrameMetadata {
                    binding,
                    frame: seq(n),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 2,
                    },
                    width: 2,
                    height: 2,
                    layout_revision: 1,
                    source_revision: 1,
                    repeat_base: base.map(seq),
                },
                format: if base.is_some() {
                    FrameFormat::Rept
                } else {
                    FrameFormat::Rgb3
                },
                payload: if base.is_some() {
                    Arc::from([])
                } else {
                    Arc::from([n as u8; 12])
                },
            };
            let encoded = sender.encode(&frame).unwrap();
            sender.enqueue(frame).unwrap();
            sender.take_next().unwrap();
            sender.acknowledge(FrameAck::Delivered(seq(n))).unwrap();
            cache
                .install(
                    encoded.as_ref()[4..].to_vec(),
                    Received::now(),
                    binding,
                    caps,
                    Some(samples),
                )
                .unwrap()
        };
        let mut cache = adapter.start_capture().await;
        assert_eq!(
            send(&mut cache, 1, None, &caps).0,
            FrameAck::Delivered(seq(1))
        );
        let timing = adapter.frame_timing(1).unwrap();
        assert_eq!(timing.capture_age(Instant::now()), None);
        let mut action = dispatch(SurfaceGesture::Text("test".into()));
        action.observation.observation_id = 1.try_into().unwrap();
        assert_eq!(
            adapter.dispatch(action).await,
            Err(RefusalCode::ObservationExpired)
        );
        assert!(requests.normal.try_recv().is_err());
        caps.frame_formats = vec![FrameFormat::Rept];
        let (ack, result) = send(&mut cache, 2, None, &caps);
        assert!(result.is_err());
        assert_eq!(ack, FrameAck::Skipped(seq(2)));
        assert_eq!(
            send(&mut cache, 3, Some(2), &caps).0,
            FrameAck::Skipped(seq(3))
        );
        caps.frame_formats.push(FrameFormat::Rgb3);
        assert_eq!(
            send(&mut cache, 4, None, &caps).0,
            FrameAck::Delivered(seq(4))
        );
        // Dispatch cannot queue behind a passive capture and outlive
        // the caller's deadline while waiting to invalidate that capture.
        let (_, result) = cache
            .install(
                frame_record(5, None),
                Received::now(),
                binding,
                &caps,
                Some(samples),
            )
            .unwrap();
        let mut request = dispatch(SurfaceGesture::Text("test".into()));
        request.observation.observation_id = result.unwrap().observation_id.try_into().unwrap();
        let mut action = adapter.dispatch(request);
        assert!(futures::poll!(&mut action).is_pending());
        assert!(matches!(requests.normal.try_recv(), Ok(Request::Act(..))));
        drop(action);
        drop(cache);
        let mut cache = adapter.start_capture().await;
        assert_eq!(
            cache
                .install(
                    frame_record(6, Some(5)),
                    Received::now(),
                    binding,
                    &caps,
                    Some(samples)
                )
                .unwrap()
                .0,
            FrameAck::Skipped(seq(6))
        );
    }
}
