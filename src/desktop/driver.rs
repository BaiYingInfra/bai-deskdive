//! Native drivers speak physical pixels. This module owns observation identity,
//! serialization of primitives, and the lifetime of synthetic inputs.

use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    time::Duration,
};

use super::*;
use crate::{
    config::{BoundariesConfig, DefaultCaptureSource, PrivacyConfig},
    control::{
        ActionPacing,
        policy::{ObservationAllowlist, WindowSurface},
    },
    host::observation::ProtectionLedger,
};

struct Edge {
    target: TargetBinding,
    destination: Option<TargetBinding>,
    deadline: Instant,
    dispatched: Arc<AtomicBool>,
    elevated: Arc<AtomicBool>,
}

// Scope the observer to this action future, including its intermediate glide samples.
tokio::task_local! {
    // Trajectory rows already carry their own deadlines and interpolation.
    static SAMPLED: ();
    static REGIONS: Arc<RegionMap>;
    // Carry the resolved anchor through wrappers without changing legacy Primitive wire shapes.
    static EDGE: Edge;
    // Carry the native identity through DesktopBackend wrappers for one probe.
    static ENTRY_WINDOW: std::cell::RefCell<Option<(TextEntryEvidence, Option<WindowIdentity>)>>;
    static MOTION: Box<dyn Fn((i32, i32)) + Send + Sync>;
}

impl TextEntryEvidence {
    pub(crate) async fn with_probe<T>(probe: impl Future<Output = T>) -> T {
        ENTRY_WINDOW.scope(Default::default(), probe).await
    }

    pub(crate) async fn probe(
        desktop: &dyn DesktopBackend,
        origin: Instant,
    ) -> Option<EntryEvidence> {
        let sampled_mono_us = origin.elapsed().as_micros() as u64;
        Self::with_probe(async {
            let value = tokio::time::timeout(
                crate::subprocess::STATELESS_TIMEOUT,
                desktop.text_entry_evidence(),
            )
            .await
            .ok()?
            .ok()?;
            Some(value.entry(
                ProtectionLedger::trusted_source(Some(desktop)),
                sampled_mono_us,
            ))
        })
        .await
    }

    fn entry(&self, source: EntrySource, sampled_mono_us: u64) -> EntryEvidence {
        let state = match self {
            Self::Clear => EntryState::Clear,
            Self::Protected => EntryState::Protected,
            Self::Unavailable => EntryState::Unavailable,
            Self::UnknownFocus { .. } => EntryState::UnknownFocus,
        };
        EntryEvidence {
            window: self.sampled_window(None),
            sample: crate::control::EntryEvidenceRef {
                source,
                state,
                sampled_mono_us,
                reason: None,
            },
        }
    }

    /// Associate a native entry probe with the foreground it actually sampled.
    pub fn sampled_in(self, window: Option<WindowIdentity>) -> Self {
        let _ = ENTRY_WINDOW.try_with(|slot| slot.replace(Some((self.clone(), window))));
        self
    }

    pub(crate) fn sampled_window(
        &self,
        fallback: Option<WindowIdentity>,
    ) -> Option<WindowIdentity> {
        ENTRY_WINDOW
            .try_with(|slot| {
                slot.borrow()
                    .as_ref()
                    .filter(|(value, _)| value == self)
                    .map(|(_, window)| window.clone())
            })
            .ok()
            .flatten()
            .unwrap_or(fallback)
    }
}

impl TargetBinding {
    pub(crate) fn drag_checkpoints(arrival: Instant) -> [Instant; 3] {
        let start = Instant::now();
        let span = arrival.saturating_duration_since(start);
        [
            start,
            start + span / 2,
            arrival - (span / 4).min(Duration::from_millis(16)),
        ]
    }

    // Race these checks against playback, never against individual samples.
    // A late tick must not erase a checkpoint, nor may a stalled pickup probe
    // prevent the midpoint and approach probes from starting.
    pub(crate) async fn check_drag_destination(
        &self,
        desktop: &dyn DesktopBackend,
        [pickup, midpoint, approach]: [(Instant, Instant); 3],
    ) -> Result<(), ()> {
        let check = |(at, due)| async move {
            if at > Instant::now() {
                tokio::time::sleep_until(at).await;
            }
            if Instant::now() >= due {
                return Err(());
            }
            match tokio::time::timeout_at(due, desktop.preflight(self)).await {
                Ok(CheckResult::Matched) if Instant::now() < due => Ok(()),
                _ => Err(()),
            }
        };
        tokio::try_join!(check(pickup), check(midpoint), check(approach))?;
        Ok(())
    }

    async fn drag_destination_lost(&self, desktop: &dyn DesktopBackend, arrival: Instant) {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut times = Self::drag_checkpoints(arrival).map(|at| (at, arrival));
        #[cfg(windows)]
        {
            // Default Windows timer granularity (~15.6 ms) can wake a 16 ms
            // lead past arrival; give the final approach check enough lead
            // without weakening the pre-arrival deadline.
            let span = arrival.saturating_duration_since(times[0].0);
            let lead = (span / 2).min(Duration::from_millis(40));
            times[2].0 = arrival.checked_sub(lead).unwrap_or(times[0].0);
        }
        let checks = self.check_drag_destination(desktop, times);
        if let Ok(Ok(())) = tokio::time::timeout_at(arrival, checks).await {
            std::future::pending::<()>().await;
        }
    }
}

impl dyn DesktopBackend {
    pub(crate) async fn with_target<T>(
        target: TargetBinding,
        deadline: Instant,
        dispatched: Arc<AtomicBool>,
        action: impl Future<Output = T>,
    ) -> T {
        Self::with_target_detail(
            target,
            None,
            deadline,
            dispatched,
            Arc::new(AtomicBool::new(false)),
            action,
        )
        .await
    }

    pub(crate) async fn with_target_detail<T>(
        target: TargetBinding,
        destination: Option<TargetBinding>,
        deadline: Instant,
        dispatched: Arc<AtomicBool>,
        elevated: Arc<AtomicBool>,
        action: impl Future<Output = T>,
    ) -> T {
        let edge = Edge {
            target,
            destination,
            deadline,
            dispatched,
            elevated,
        };
        EDGE.scope(edge, action).await
    }

    pub(crate) async fn with_regions<T>(
        regions: &Arc<RegionMap>,
        action: impl Future<Output = T>,
    ) -> T {
        if regions.is_empty() {
            return action.await;
        }
        REGIONS.scope(regions.clone(), action).await
    }

    pub(crate) fn sample_timing() -> bool {
        SAMPLED.try_with(|_| ()).is_ok()
    }

    pub(crate) async fn with_sample_timing<T>(playback: impl Future<Output = T>) -> T {
        SAMPLED.scope((), playback).await
    }

    pub(crate) async fn with_motion_feedback<T>(
        send: impl Fn((i32, i32)) + Send + Sync + 'static,
        action: impl Future<Output = T>,
    ) -> T {
        MOTION.scope(Box::new(send), action).await
    }
}

const HISTORY_LEN: usize = 16;
/// Maximum RGBA allocation retained by one backend, excluding caller-owned frames.
pub const FRAME_HISTORY_BYTES: usize = 64 * 1024 * 1024;

struct Slot {
    source_revision: u64,
    meta: ObservationMeta,
    frame: Option<Arc<RgbaImage>>,
    active_window: Option<WindowInfo>,
    identity: Option<WindowIdentity>,
    geometry: Option<WindowGeometry>,
    pointer: Option<PointerState>,
}

#[cfg(any(windows, test))]
pub(super) fn blocking_preflight(
    probe: impl FnOnce() -> CheckResult + Send + 'static,
) -> BoxFuture<'static, CheckResult> {
    Box::pin(async move {
        tokio::task::spawn_blocking(probe)
            .await
            .unwrap_or(CheckResult::Unavailable)
    })
}

pub(super) trait Driver: Clone + Send + Sync + 'static {
    fn core(&self) -> &DesktopCore;
    const NATIVE_SEMANTICS: bool = false;
    /// Opt in only when exact physical strokes can be released after a layout change.
    fn supports_bounded_hold(&self) -> bool {
        false
    }
    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError>;
    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError>;
    fn capture_scaled(&self, bounds: Rect, output: (u32, u32)) -> Result<RgbaImage, DesktopError> {
        let frame = self.capture(bounds)?;
        if frame.dimensions() != (bounds.width, bounds.height) {
            return Err(DesktopError::Backend("capture geometry".into()));
        }
        if frame.dimensions() == output {
            return Ok(frame);
        }
        Ok(image::imageops::resize(
            &frame,
            output.0,
            output.1,
            image::imageops::FilterType::Triangle,
        ))
    }
    #[cfg(target_os = "macos")]
    fn set_stream_idle_timeout(&self, _idle: Duration) {}
    /// Request retirement without blocking. Report completion, including
    /// pending native callbacks, through native_captures_idle.
    fn retire_native_captures(&self) {}
    fn native_captures_idle(&self) -> bool {
        true
    }
    /// Use native window enumeration when available. An unidentified app
    /// alone is not evidence of a visible password manager.
    fn password_manager_visible(&self, _source: Rect) -> bool {
        false
    }
    fn refresh_visibility(&self, state: &mut VisibilityState) {
        if state.refresh() {
            self.retire_native_captures();
            self.core().history.lock().unwrap().clear();
        }
        self.register_visibility(&state.current);
    }
    fn register_visibility(&self, current: &Visibility) {
        if Self::NATIVE_SEMANTICS {
            let mut policies = NATIVE_POLICIES.lock().unwrap();
            let policy = Arc::downgrade(&current.policy);
            policies.retain(|p| p.strong_count() != 0 && !p.ptr_eq(&policy));
            policies.push(policy);
        }
    }
    fn probe_app_exclusion(
        &self,
        _source: Rect,
        _policy: ObservationAllowlist<'_>,
    ) -> VisibilityOutcome {
        VisibilityOutcome::UnverifiedIdentity
    }
    fn window_visibility(
        &self,
        policy: ObservationAllowlist<'_>,
        _id: &str,
        app: Option<&str>,
        alias: Option<&str>,
    ) -> VisibilityOutcome {
        policy.check(app, alias, WindowSurface::Application)
    }
    fn preflight_target<'a>(&'a self, _target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        Box::pin(std::future::ready(CheckResult::Unavailable))
    }
    fn active_window(
        &self,
        apps: &[String],
    ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError>;
    fn hit_test(
        &self,
        _anchor: (i32, i32),
        _foreground: &WindowIdentity,
    ) -> Option<WindowIdentity> {
        None
    }
    /// Optional DWM metadata for the exact window sampled at capture.
    fn visible_frame_bounds(&self, _window: &WindowInfo) -> Option<Rect> {
        None
    }
    fn dispatch_url<'a>(
        &'a self,
        _url: &'a str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<crate::control::DispatchDisposition, DesktopError>> {
        Box::pin(async {
            Err(DesktopError::Unavailable(
                "Native URL dispatch unavailable".into(),
            ))
        })
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError>;
    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError>;
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError>;
    fn button_at(
        &self,
        button: MouseButton,
        pressed: bool,
        _point: (i32, i32),
    ) -> Result<(), DesktopError> {
        self.button(button, pressed)
    }
    fn click_count(&self, _count: u8) {}
    fn wheel(&self, delta: i32) -> Result<(), DesktopError>;
    fn before_key_down(
        &self,
        _key: &str,
        _held: &[String],
        _token: &CancellationToken,
        _interrupted: &CancellationToken,
    ) -> impl Future<Output = Result<(), DesktopError>> + Send {
        async { Ok(()) }
    }
    /// Resolve only on down. Keep `PressedKeys<NativeStroke>` in driver state
    /// shared across clones. Replay saved keycodes and modifier transitions
    /// on up, even if the layout has changed or a previous rollback failed.
    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError>;
    fn paste_chord(&self) -> Vec<String> {
        ctrl_v()
    }
    /// Return PressedKeys::held after a failed down so DesktopCore retains
    /// residual strokes for ReleasePending and unconditional release retries.
    fn key_needs_release(&self, _key: &str) -> bool {
        false
    }
    fn button_needs_release(&self, _button: MouseButton) -> bool {
        false
    }
    /// Cleanup may bypass ordinary input work. An error keeps the edge held.
    fn priority_release(&self, input: &Held) -> Result<(), DesktopError> {
        input.send(self, false)
    }
    /// Inputs are already in reverse press order. Backends with a native
    /// queue can submit the whole batch before awaiting any confirmations.
    fn priority_release_batch(&self, inputs: &[Held]) -> Vec<Result<(), DesktopError>> {
        inputs
            .iter()
            .map(|input| self.priority_release(input))
            .collect()
    }
    fn type_text(
        &self,
        text: &str,
        edge: &Action<'_, Self>,
    ) -> impl Future<Output = Result<(), DesktopError>> + Send;
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>>;
    fn review_scroll_owner(&self, _event: &InputEvent) -> Option<u64> {
        None
    }
    fn text_entry_evidence(
        &self,
    ) -> impl Future<Output = Result<TextEntryEvidence, DesktopError>> + Send {
        async { Ok(TextEntryEvidence::Unavailable) }
    }
    fn caps(&self) -> Capabilities;
    fn capture_backend(&self) -> Option<&'static str> {
        None
    }
    fn list_windows(
        &self,
    ) -> impl Future<Output = Result<Option<Vec<FocusCandidate>>, DesktopError>> + Send {
        async { Ok(None) }
    }
    fn focus_window_by_id(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<bool, DesktopError>> + Send {
        async { Ok(false) }
    }
    fn record(&self, _primitive: Primitive) {}
}

// Native semantic-only providers are opened independently of the capture
// driver. They must respect every live policy on the local desktop. Never
// select a policy by process name or let one session overwrite another.
static NATIVE_POLICIES: Mutex<Vec<std::sync::Weak<EffectiveVisibility>>> = Mutex::new(Vec::new());

pub(super) fn semantic_protected(app: &str) -> bool {
    if !is_password_manager(app) {
        return false;
    }
    let policies = NATIVE_POLICIES.lock().unwrap();
    let mut live = policies.iter().filter_map(std::sync::Weak::upgrade);
    live.next().is_none_or(|p| p.protect_password_managers)
        || live.any(|p| p.protect_password_managers)
}

#[cfg(any(windows, target_os = "macos", feature = "tray", feature = "wayland"))]
pub(super) fn semantic_privacy() -> Option<Arc<PrivacyConfig>> {
    let mut policies = NATIVE_POLICIES.lock().unwrap();
    policies.retain(|p| p.strong_count() != 0);
    let mut live = policies.iter().filter_map(std::sync::Weak::upgrade);
    let policy = live.next().map(|p| p.privacy.clone()).unwrap_or_default();
    live.all(|other| other.privacy == policy)
        .then(|| Arc::new(policy))
}

// Never feed a derived exclusion list back into either configuration source.
#[derive(Default)]
pub(super) struct VisibilityState {
    base: PrivacyConfig,
    boundaries: BoundariesConfig,
    current: Visibility,
    protection: ProtectionLedger,
}

#[derive(Clone)]
pub(super) struct Visibility {
    policy: Arc<EffectiveVisibility>,
    revision: u64,
}

impl Default for Visibility {
    fn default() -> Self {
        Self {
            policy: Arc::new(effective_visibility(
                &Default::default(),
                &Default::default(),
            )),
            revision: 0,
        }
    }
}

impl std::ops::Deref for Visibility {
    type Target = PrivacyConfig;
    fn deref(&self) -> &PrivacyConfig {
        &self.policy.privacy
    }
}

impl Visibility {
    fn protects(&self, app: Option<&str>) -> bool {
        self.policy.protect_password_managers && app.is_some_and(is_password_manager)
    }

    fn excluded(&self, app: Option<&str>) -> bool {
        app.is_some_and(|id| {
            self.excluded_apps
                .iter()
                .any(|rule| matches_app(EntryPlatform::default(), rule, id))
        })
    }
}

impl VisibilityState {
    fn refresh(&mut self) -> bool {
        let next = effective_visibility(&self.base, &self.boundaries);
        if *self.current.policy == next {
            return false;
        }
        self.current = Visibility {
            policy: Arc::new(next),
            revision: self.current.revision + 1,
        };
        true
    }
}

#[derive(Default)]
pub(super) struct DesktopCore {
    history: Mutex<VecDeque<Slot>>,
    capture_workers: tokio::sync::watch::Sender<usize>,
    visibility: Mutex<VisibilityState>,
    probe_origin: std::sync::OnceLock<Instant>,
    default_capture_source: DefaultCaptureSource,
    sequence: AtomicU64,
    actions: tokio::sync::Mutex<()>,
    held: Mutex<InputLedger>,
    scroll: AtomicI32,
}

struct CaptureWorker(tokio::sync::watch::Sender<usize>);

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.0.send_modify(|workers| *workers -= 1);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Held {
    Button(MouseButton),
    Key(String),
}

#[derive(Default)]
struct InputLedger {
    interrupt: CancellationToken,
    generation: u64,
    records: Vec<HeldRecord>,
}

struct HeldRecord {
    generation: u64,
    input: Held,
    phase: InputPhase,
}

#[derive(PartialEq)]
enum InputPhase {
    Pressing,
    Held,
    CancelledDown,
    Releasing,
}

impl InputLedger {
    fn register(&mut self, input: Held, phase: InputPhase) -> u64 {
        self.generation += 1;
        self.records.push(HeldRecord {
            generation: self.generation,
            input,
            phase,
        });
        self.generation
    }
}

enum Release<'a> {
    All,
    Interrupt,
    Chord(&'a [String]),
    Button(MouseButton, Option<(i32, i32)>),
    Compensate(u64),
}

impl Release<'_> {
    fn includes(&self, record: &HeldRecord) -> bool {
        match self {
            Self::All | Self::Interrupt => true,
            Self::Chord(keys) => matches!(&record.input, Held::Key(k) if keys.contains(k)),
            Self::Button(button, _) => record.input == Held::Button(*button),
            Self::Compensate(generation) => record.generation == *generation,
        }
    }
}

impl Held {
    fn send(&self, driver: &impl Driver, down: bool) -> Result<(), DesktopError> {
        match self {
            Self::Button(b) => driver.button(*b, down),
            Self::Key(k) => driver.key(k, down),
        }
    }
}

impl DesktopCore {
    pub(super) fn with_source(default_capture_source: DefaultCaptureSource) -> Arc<Self> {
        Arc::new(Self {
            default_capture_source,
            ..Self::default()
        })
    }

    fn probe_origin(&self) -> Instant {
        *self.probe_origin.get_or_init(Instant::now)
    }

    fn admit_capture(
        &self,
        binding: crate::surface::SurfaceBindingRef,
        window: Option<&WindowIdentity>,
        entry: Option<&EntryEvidence>,
    ) -> Result<(), DesktopError> {
        if let Some(probe) = entry
            && probe.sample.state == EntryState::Clear
            && probe.window.is_some()
            && probe.window.as_ref() != window
        {
            return Err(DesktopError::Cancelled);
        }
        let mut state = self.visibility.lock().unwrap();
        let revision = state.current.revision;
        let trusted = ProtectionLedger::trusted_source(None);
        let stamp = state
            .protection
            .admit(binding, revision, window, entry, trusted);
        if entry.is_some_and(|entry| entry.sample.state == EntryState::Protected) {
            state.current.revision += 1;
            self.history.lock().unwrap().clear();
        }
        stamp.map(drop).ok_or(DesktopError::Preflight(
            crate::control::RefusalCode::ProtectedEntry,
        ))
    }

    pub(super) fn privacy(&self) -> Visibility {
        self.visibility.lock().unwrap().current.clone()
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn refuse_visibility(&self, privacy: &PrivacyConfig) {
        let mut state = self.visibility.lock().unwrap();
        state.base.clone_from(privacy);
        if state.refresh() {
            self.history.lock().unwrap().clear();
        }
    }

    pub(super) fn source_revision(&self, id: u64) -> Option<u64> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .find(|slot| slot.meta.observation_id == id)
            .map(|slot| slot.source_revision)
    }

    pub(super) fn wheel(&self, delta: i32) {
        self.scroll.fetch_add(delta, Ordering::Relaxed);
    }

    pub(super) fn observations(&self) -> Vec<Observation> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .filter_map(|slot| {
                Some(Observation {
                    observation_id: slot.meta.observation_id,
                    captured_at: slot.meta.captured_at,
                    bounds: slot.meta.bounds,
                    frame: slot.frame.clone()?,
                    monitors: slot.meta.monitors.clone(),
                    active_window: slot.active_window.clone(),
                    pointer: slot.pointer,
                })
            })
            .collect()
    }

    pub(super) fn metadata(&self) -> Vec<ObservationMeta> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .map(|slot| slot.meta.clone())
            .collect()
    }

    fn window_identity(&self, id: u64) -> Option<WindowIdentity> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .find(|slot| slot.meta.observation_id == id)?
            .identity
            .clone()
    }

    pub(super) fn held(&self) -> Vec<Held> {
        self.held
            .lock()
            .unwrap()
            .records
            .iter()
            .map(|r| r.input.clone())
            .collect()
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(super) fn retain_key(&self, key: &str) {
        self.held
            .lock()
            .unwrap()
            .register(Held::Key(key.into()), InputPhase::Held);
    }

    fn release(&self, driver: &impl Driver, scope: Release<'_>) -> Result<(), DesktopError> {
        let (generations, inputs): (Vec<_>, Vec<_>) = {
            let mut ledger = self.held.lock().unwrap();
            if matches!(scope, Release::Interrupt) {
                std::mem::take(&mut ledger.interrupt).cancel();
            }
            ledger
                .records
                .iter_mut()
                .rev()
                .filter(|r| scope.includes(r))
                .filter_map(|r| {
                    r.phase = match r.phase {
                        InputPhase::Pressing => InputPhase::CancelledDown,
                        InputPhase::Held => InputPhase::Releasing,
                        InputPhase::CancelledDown | InputPhase::Releasing => return None,
                    };
                    Some((r.generation, r.input.clone()))
                })
                .unzip()
        };

        // Never hold the ledger across native calls (including click state).
        // A normal button UP still needs its endpoint and click validation.
        let receipts = match scope {
            Release::Button(button, point) if !inputs.is_empty() => vec![match point {
                Some(point) => driver.button_at(button, false, point),
                None => driver.button(button, false),
            }],
            _ => driver.priority_release_batch(&inputs),
        };
        if matches!(scope, Release::All | Release::Interrupt) {
            driver.click_count(0);
        }

        let mut ledger = self.held.lock().unwrap();
        let mut error = None;
        let mut receipts = receipts.into_iter();
        for generation in generations {
            let receipt = receipts.next().unwrap_or_else(|| {
                Err(DesktopError::Unavailable("missing release receipt".into()))
            });
            let Some(i) = ledger
                .records
                .iter()
                .position(|r| r.generation == generation)
            else {
                continue;
            };
            // An UP sent during DOWN cannot confirm its eventual disposition.
            // The returning press owns compensation under a fresh generation.
            if ledger.records[i].phase == InputPhase::CancelledDown {
                continue;
            }
            match receipt {
                Ok(()) => {
                    ledger.records.remove(i);
                }
                Err(e) => {
                    ledger.records[i].phase = InputPhase::Held;
                    error = Some(e);
                }
            }
        }
        if ledger.records.iter().any(|r| scope.includes(r)) {
            return Err(
                error.unwrap_or_else(|| DesktopError::Unavailable("release_pending".into()))
            );
        }
        Ok(())
    }

    fn resolve(&self, id: u64, monitors: &[MonitorInfo]) -> Result<(Rect, bool), DesktopError> {
        let mut history = self.history.lock().unwrap();
        let slot = history
            .iter()
            .find(|o| o.meta.observation_id == id)
            .ok_or(DesktopError::StaleObservation(id))?;
        if slot.meta.monitors != monitors {
            history.retain(|o| o.meta.monitors == monitors);
            return Err(DesktopError::StaleObservation(id));
        }
        Ok((slot.meta.bounds, slot.identity.is_some()))
    }
}

struct Capture {
    privacy: Visibility,
    monitor_id: Option<String>,
    observation: Observation,
    identity: Option<WindowIdentity>,
    geometry: Option<WindowGeometry>,
}

async fn capture<D: Driver>(driver: &D, request: CaptureRequest) -> Result<Capture, DesktopError> {
    // Direct and passive captures do not necessarily pass through LocalHost.
    let probe = async || {
        let entry = TextEntryEvidence::probe(driver, driver.core().probe_origin()).await;
        if entry
            .as_ref()
            .is_some_and(|e| e.sample.state == EntryState::Protected)
        {
            // The native probe already latched the positive result.
            return Err(DesktopError::Preflight(
                crate::control::RefusalCode::ProtectedEntry,
            ));
        }
        Ok(entry)
    };
    let entry = if D::NATIVE_SEMANTICS {
        probe().await?
    } else {
        None
    };
    // Count queued work too. Dropping a JoinHandle cannot stop a running capture.
    let worker = CaptureWorker(driver.core().capture_workers.clone());
    worker.0.send_modify(|workers| *workers += 1);
    let capture_driver = driver.clone();
    let capture = tokio::task::spawn_blocking(move || {
        let _worker = worker;
        capture_frame(&capture_driver, request, entry.as_ref())
    })
    .await
    .map_err(|e| DesktopError::Backend(e.to_string()))??;
    if D::NATIVE_SEMANTICS {
        let entry = probe().await?;
        driver.core().admit_capture(
            driver.binding().reference,
            capture.identity.as_ref(),
            entry.as_ref(),
        )?;
    }
    Ok(capture)
}

fn capture_frame(
    driver: &impl Driver,
    request: CaptureRequest,
    entry: Option<&EntryEvidence>,
) -> Result<Capture, DesktopError> {
    let monitors = driver.monitors()?;
    let mapper = CoordinateMapper::new(monitors.clone())?;
    let core = driver.core();
    let privacy = core.privacy();
    let apps = &privacy.excluded_apps;
    let before = driver.active_window(apps)?;
    core.admit_capture(
        driver.binding().reference,
        before.as_ref().map(|(_, w)| w),
        entry,
    )?;
    let monitor_id = match request.monitor_id {
        None if !request.full_desktop
            && core.default_capture_source == DefaultCaptureSource::ForegroundDisplay =>
        {
            let bounds = before.as_ref().and_then(|(w, _)| w.bounds);
            mapper
                .select_foreground_display(bounds)
                .map(|m| m.id.clone())
        }
        explicit => explicit,
    };
    let bounds = mapper.bounds(monitor_id.as_deref())?;
    let (w, h) = request.max_size.unwrap_or((bounds.width, bounds.height));
    if w == 0 || h == 0 {
        return Err(DesktopError::InvalidInput(format!("max_size {w}x{h}")));
    }

    let coverage = |sample: &Option<(WindowInfo, WindowIdentity)>| {
        if privacy.policy.protect_password_managers
            && (driver.password_manager_visible(bounds)
                || sample.as_ref().is_some_and(|(window, id)| {
                    privacy.protects(id.app.as_deref())
                        && window.bounds.is_none_or(|b| b.overlap_area(bounds) > 0)
                }))
        {
            return VisibilityOutcome::Excluded.require_coverage();
        }
        if sample.as_ref().is_some_and(|(window, id)| {
            privacy.excluded(id.app.as_deref())
                && window.bounds.is_none_or(|b| b.overlap_area(bounds) > 0)
        }) {
            return VisibilityOutcome::Excluded.require_coverage();
        }
        if privacy.is_default() {
            Ok(())
        } else {
            driver
                .probe_app_exclusion(bounds, ObservationAllowlist(&privacy))
                .require_coverage()
        }
    };
    coverage(&before)?;
    let foreground = |sample: Option<(WindowInfo, WindowIdentity)>| {
        let (window, identity) = sample
            .filter(|(w, id)| {
                !id.id.trim().is_empty()
                    && w.id == id.id
                    && w.app == id.app
                    && !privacy.protects(id.app.as_deref())
                    && (privacy.is_default()
                        || (!semantic::app_excluded(apps, || w.app.as_deref())
                            && driver.window_visibility(
                                ObservationAllowlist(&privacy),
                                &id.id,
                                id.app.as_deref(),
                                None,
                            ) == VisibilityOutcome::Allowed))
            })
            .unzip();
        let geometry = window.as_ref().and_then(|w| {
            Some(WindowGeometry {
                outer_bounds: w.bounds?,
                visible_frame_bounds: driver.visible_frame_bounds(w),
            })
        });
        (window, identity, geometry)
    };
    let (_, before, before_geometry) = foreground(before);
    let scale = (f64::from(w) / f64::from(bounds.width))
        .min(f64::from(h) / f64::from(bounds.height))
        .min(1.0);
    let scaled = |n| (f64::from(n) * scale).round().max(1.0) as u32;
    let output = (scaled(bounds.width), scaled(bounds.height));
    let captured_at = Instant::now();
    if core.privacy().revision != privacy.revision {
        return Err(DesktopError::Cancelled);
    }
    let frame = driver.capture_scaled(bounds, output)?;
    let after = driver.active_window(apps)?;
    coverage(&after)?;
    let (active_window, identity, geometry) = foreground(after);
    if before != identity || before_geometry != geometry {
        return Err(DesktopError::Unavailable(super::FOREGROUND_CHANGED.into()));
    }
    if frame.dimensions() != output || monitors != driver.monitors()? {
        return Err(DesktopError::Backend("capture geometry".into()));
    }
    let pointer = driver.pointer()?.and_then(|(x, y, left, right)| {
        Some(PointerState {
            point: NormPoint::from_pixel(bounds, x, y).ok()?,
            left,
            right,
            scroll: driver.core().scroll.load(Ordering::Relaxed),
        })
    });
    Ok(Capture {
        privacy,
        monitor_id,
        observation: Observation {
            observation_id: 0,
            captured_at,
            bounds,
            frame: Arc::new(frame),
            monitors,
            active_window,
            pointer,
        },
        identity,
        geometry,
    })
}

fn publish(core: &DesktopCore, capture: Capture) -> Result<Observation, DesktopError> {
    let Capture {
        privacy,
        monitor_id,
        observation: mut obs,
        identity,
        geometry,
    } = capture;
    let state = core.visibility.lock().unwrap();
    if state.current.revision != privacy.revision {
        return Err(DesktopError::Cancelled);
    }
    let mut history = core.history.lock().unwrap();
    obs.observation_id = core.sequence.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(pointer) = &mut obs.pointer {
        pointer.scroll = core.scroll.swap(0, Ordering::Relaxed);
    }
    // A revision lasts for one uninterrupted run on the same physical source.
    // Returning to an earlier monitor must never revive its old targets.
    let source_revision = match history.back() {
        Some(last)
            if last.meta.monitor_id == monitor_id
                && last.meta.bounds == obs.bounds
                && last.meta.monitors == obs.monitors =>
        {
            last.source_revision
        }
        _ => {
            history.clear();
            // Native bindings start at revision zero. Use the first sequence
            // of each run so an evicted or previously visited source stays stale.
            obs.observation_id - 1
        }
    };
    if history.len() == HISTORY_LEN {
        history.pop_front();
    }
    // Reserve the new allocation first. Count Vec capacity, including any
    // unused space in native buffers, and drop old Arcs before insertion.
    let bytes = obs.frame.as_raw().capacity();
    let cache = bytes <= FRAME_HISTORY_BYTES;
    let mut free = if cache {
        FRAME_HISTORY_BYTES - bytes
    } else {
        FRAME_HISTORY_BYTES
    };
    for slot in history.iter_mut().rev() {
        if let Some(frame) = &slot.frame {
            if let Some(left) = free.checked_sub(frame.as_raw().capacity()) {
                free = left;
            } else {
                slot.frame = None;
                free = 0;
            }
        }
    }
    history.push_back(Slot {
        source_revision,
        meta: ObservationMeta {
            observation_id: obs.observation_id,
            captured_at: obs.captured_at,
            bounds: obs.bounds,
            frame_size: obs.frame.dimensions(),
            monitor_id,
            monitors: obs.monitors.clone(),
        },
        frame: cache.then(|| obs.frame.clone()),
        active_window: obs.active_window.clone(),
        identity,
        geometry,
        pointer: obs.pointer,
    });
    Ok(obs)
}

/// Drop runs on task abort too, including while a drag is asleep between samples.
pub(crate) struct Action<'a, D: Driver> {
    driver: &'a D,
    observation_id: u64,
    token: CancellationToken,
    interrupted: CancellationToken,
    armed: bool,
    pacing: ActionPacing,
}

impl<D: Driver> Drop for Action<'_, D> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.driver.core().release(self.driver, Release::All);
        }
    }
}

impl<D: Driver> Action<'_, D> {
    pub(crate) fn check(&self) -> Result<(), DesktopError> {
        if self.token.is_cancelled()
            || self.interrupted.is_cancelled()
            || EDGE
                .try_with(|edge| Instant::now() >= edge.deadline)
                .unwrap_or(false)
        {
            Err(DesktopError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub(crate) fn target(&self) -> Option<TargetBinding> {
        EDGE.try_with(|edge| edge.target.clone()).ok()
    }

    // Direct DesktopBackend callers have no Owner pin. They still type into
    // the window captured in the named observation, never a newly focused one.
    pub(super) fn text_window(&self) -> Result<WindowIdentity, DesktopError> {
        match self.target() {
            Some(pin) => pin.evidence.foreground,
            None => self.driver.core().window_identity(self.observation_id),
        }
        .ok_or(DesktopError::Preflight(
            crate::control::RefusalCode::PreflightUnavailable,
        ))
    }

    pub(crate) async fn preflight(&self) -> Result<(), DesktopError> {
        let Some(pin) = self.target() else {
            return self.check();
        };
        self.preflight_for(&pin).await
    }

    async fn preflight_for(&self, pin: &TargetBinding) -> Result<(), DesktopError> {
        self.check()?;
        let check = self.driver.preflight(pin).await;
        self.check()?;
        match check {
            CheckResult::Matched => Ok(()),
            CheckResult::Changed => Err(DesktopError::Preflight(
                crate::control::RefusalCode::StaleTarget,
            )),
            CheckResult::Unavailable => Err(DesktopError::Preflight(
                crate::control::RefusalCode::PreflightUnavailable,
            )),
            CheckResult::Elevated => {
                let _ = EDGE.try_with(|edge| edge.elevated.store(true, Ordering::Relaxed));
                Err(DesktopError::Preflight(
                    crate::control::RefusalCode::InputUnavailable,
                ))
            }
        }
    }

    pub(crate) fn dispatched(&self) {
        let _ = EDGE.try_with(|edge| edge.dispatched.store(true, Ordering::Relaxed));
    }

    fn release_button(
        &self,
        button: MouseButton,
        point: Option<(i32, i32)>,
    ) -> Result<(), DesktopError> {
        self.driver
            .core()
            .release(self.driver, Release::Button(button, point))
    }

    fn press(&self, input: Held, point: Option<(i32, i32)>) -> Result<(), DesktopError> {
        let core = self.driver.core();
        let generation = {
            let mut ledger = core.held.lock().unwrap();
            self.check()?;
            if ledger.records.iter().any(|r| r.input == input) {
                return Err(DesktopError::InvalidInput(format!("duplicate {input:?}")));
            }
            ledger.register(input.clone(), InputPhase::Pressing)
        };
        let result = match (&input, point) {
            (Held::Button(button), Some(point)) => self.driver.button_at(*button, true, point),
            _ => input.send(self.driver, true),
        };
        let needs_release = result.is_ok()
            || match &input {
                Held::Key(key) => self.driver.key_needs_release(key),
                Held::Button(button) => self.driver.button_needs_release(*button),
            };
        let mut ledger = core.held.lock().unwrap();
        let i = ledger
            .records
            .iter()
            .position(|r| r.generation == generation)
            .expect("a pending DOWN owns its reservation");
        if !needs_release {
            ledger.records.remove(i);
            return result;
        }
        self.dispatched();
        if ledger.records[i].phase == InputPhase::CancelledDown || self.check().is_err() {
            ledger.records.remove(i);
            let late = ledger.register(input, InputPhase::Held);
            drop(ledger);
            let _ = core.release(self.driver, Release::Compensate(late));
            return result.and(Err(DesktopError::Cancelled));
        }
        ledger.records[i].phase = InputPhase::Held;
        result
    }

    fn check_path(
        monitors: &[MonitorInfo],
        from: (i32, i32),
        to: (i32, i32),
    ) -> Result<(), DesktopError> {
        REGIONS
            .try_with(|map| map.check(monitors, from, to))
            .unwrap_or(Ok(()))
            .map_err(|reason| DesktopError::Preflight(reason.refusal_code()))
    }

    fn check_pointer(&self, target: (i32, i32)) -> Result<(), DesktopError> {
        if REGIONS.try_with(|_| ()).is_ok() {
            let (x, y, ..) = self.driver.pointer()?.ok_or(DesktopError::Preflight(
                crate::control::RefusalCode::BoundaryUnresolved,
            ))?;
            Self::check_path(&self.driver.monitors()?, (x, y), target)?;
        }
        Ok(())
    }

    fn resolve_current(&self, id: u64) -> Result<(), DesktopError> {
        self.driver.core().resolve(id, &self.driver.monitors()?)?;
        Ok(())
    }

    fn motion(&self, point: (i32, i32)) -> Result<(), DesktopError> {
        self.check()?;
        self.driver.move_to(point.0, point.1)?;
        crate::models::motor::telemetry::record_first_motion();
        let _ = MOTION.try_with(|send| send(point));
        Ok(())
    }

    async fn wait_until(&self, deadline: Instant) -> Result<(), DesktopError> {
        tokio::select! {
            biased;
            _ = self.token.cancelled() => Err(DesktopError::Cancelled),
            _ = self.interrupted.cancelled() => Err(DesktopError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Ok(()),
        }
    }

    async fn glide_to(
        &self,
        id: u64,
        target: (i32, i32),
        monitors: &[MonitorInfo],
    ) -> Result<(), DesktopError> {
        let Some((x, y, ..)) = self.driver.pointer()? else {
            if REGIONS.try_with(|_| ()).is_ok() {
                return Err(DesktopError::Preflight(
                    crate::control::RefusalCode::BoundaryUnresolved,
                ));
            }
            return self.motion(target);
        };
        Self::check_path(monitors, (x, y), target)?;
        if (x, y) == target {
            return Ok(());
        }
        let dx = f64::from(target.0) - f64::from(x);
        let dy = f64::from(target.1) - f64::from(y);
        if dx.hypot(dy) <= 3.0 {
            return self.motion(target);
        }
        self.travel(id, (x, y), target, monitors, None).await
    }

    async fn travel(
        &self,
        id: u64,
        from: (i32, i32),
        to: (i32, i32),
        monitors: &[MonitorInfo],
        destination: Option<&TargetBinding>,
    ) -> Result<(), DesktopError> {
        if from == to {
            return Ok(());
        }
        let dx = f64::from(to.0) - f64::from(from.0);
        let dy = f64::from(to.1) - f64::from(from.1);
        let duration_ms = (90.0 + 0.20 * dx.hypot(dy)).clamp(90.0, 220.0).round() as u64;
        let duration_ms = match self.pacing {
            ActionPacing::Calm => duration_ms * 3 / 2,
            ActionPacing::Standard => duration_ms,
            ActionPacing::Fast => duration_ms / 3,
        };
        let duration = Duration::from_millis(duration_ms);
        let ticks = (duration_ms * 60).div_ceil(1000) as u32;
        let started = Instant::now();
        // Reserve the last interval for hover-induced changes at the drop point.
        let steps = ticks - u32::from(destination.is_some());
        let arrival = started + duration * steps / ticks;
        let release = started + duration;
        let stale = DesktopError::Preflight(crate::control::RefusalCode::StaleTarget);
        // Keep a single monitor alive across ticks, including skipped samples.
        let mut lost = std::pin::pin!(async {
            if let Some(pin) = destination {
                pin.drag_destination_lost(self.driver, arrival).await;
            }
        });
        let mut last = from;
        for i in 1..=steps {
            // Anchor every sample to the start so a slow backend never accumulates delay.
            let deadline = started + duration * i / ticks;
            if i < steps && Instant::now() > deadline {
                continue;
            }
            tokio::select! {
                biased;
                _ = &mut lost, if destination.is_some() => return Err(stale),
                result = self.wait_until(deadline) => result?,
            }
            if i == steps {
                break;
            }

            let t = f64::from(i) / f64::from(steps);
            let eased = match self.pacing {
                ActionPacing::Calm => t * t * (3.0 - 2.0 * t),
                ActionPacing::Standard | ActionPacing::Fast => 1.0 - (1.0 - t).powi(2),
            };
            let point = (
                (f64::from(from.0) + dx * eased).round() as i32,
                (f64::from(from.1) + dy * eased).round() as i32,
            );
            if point == last || point == to {
                continue;
            }
            if !monitors.is_empty() && !monitors.iter().any(|m| m.bounds.contains(point.0, point.1))
            {
                continue;
            }
            Self::check_path(monitors, last, point)?;
            self.motion(point)?;
            last = point;
        }
        // The display layout may have changed while this action was asleep.
        Self::check_path(monitors, last, to)?;
        self.resolve_current(id)?;
        self.motion(to)?;
        let Some(pin) = destination else {
            return Ok(());
        };
        // Moving onto the target can itself reveal a new window. Consume
        // the result only within the original schedule, then always lift.
        tokio::select! {
            biased;
            result = self.preflight_for(pin) => {
                result?;
                self.wait_until(release).await
            }
            result = self.wait_until(release) => {
                result?;
                Err(stale)
            }
        }
    }

    async fn run(&self, p: &Primitive) -> Result<(), DesktopError> {
        if let Primitive::Release { button } = p {
            return self.release_button(*button, None);
        }
        self.check()?;
        let id = self.observation_id;
        let sampled = <dyn DesktopBackend>::sample_timing();
        let monitors = if sampled && matches!(p, Primitive::Move { .. }) {
            // Capture validates the layout twice. Publishing a different layout
            // evicts every affected observation before another tick can use it.
            let history = self.driver.core().history.lock().unwrap();
            let slot = history
                .iter()
                .find(|o| o.meta.observation_id == id)
                .ok_or(DesktopError::StaleObservation(id))?;
            slot.meta.monitors.clone()
        } else {
            self.driver.monitors()?
        };
        if !sampled && let Ok(Some(point)) = EDGE.try_with(|edge| edge.target.anchor) {
            Self::check_path(&monitors, point, point)?;
        }
        let (bounds, identified) = self.driver.core().resolve(id, &monitors)?;
        if !identified {
            return Err(DesktopError::Unavailable(
                "Foreground window unavailable".into(),
            ));
        }
        let target_pixel = |point: NormPoint| {
            let (x, y) = point.to_pixel(bounds)?;
            if !monitors.iter().any(|monitor| monitor.bounds.contains(x, y)) {
                return Err(DesktopError::InvalidInput(
                    "Target outside active displays".into(),
                ));
            }
            Ok((x, y))
        };
        match p {
            Primitive::Move { point } => {
                let target = target_pixel(*point)?;
                if sampled {
                    self.check_pointer(target)?;
                    self.motion(target)?;
                } else {
                    self.glide_to(id, target, &monitors).await?;
                }
            }
            Primitive::Press { button } => {
                self.preflight().await?;
                if let Some(anchor) = self.target().and_then(|pin| pin.anchor) {
                    self.check_pointer(anchor)?;
                }
                self.press(Held::Button(*button), None)?;
            }
            Primitive::Release { .. } => unreachable!(),
            Primitive::Click {
                point,
                button,
                count,
            } => {
                if *count == 0 {
                    return Err(DesktopError::InvalidInput("count=0".into()));
                }
                let target = target_pixel(*point)?;
                self.glide_to(id, target, &monitors).await?;
                tokio::task::yield_now().await;
                let (hover, hold) = match self.pacing {
                    ActionPacing::Calm => (300, 32),
                    ActionPacing::Standard => (24, 16),
                    ActionPacing::Fast => (4, 4),
                };
                let mut next_press = Instant::now() + Duration::from_millis(hover);
                for i in 1..=*count {
                    self.wait_until(next_press).await?;
                    self.resolve_current(id)?;
                    if self.pacing == ActionPacing::Calm
                        && !self.driver.pointer()?.is_some_and(|(x, y, ..)| {
                            f64::from(x.abs_diff(target.0)).hypot(f64::from(y.abs_diff(target.1)))
                                < 3.0
                        })
                    {
                        return Err(DesktopError::Cancelled);
                    }
                    self.preflight().await?;
                    self.check_pointer(target)?;
                    self.driver.click_count(i);
                    self.press(Held::Button(*button), None)?;
                    let pressed = Instant::now();
                    next_press = pressed + Duration::from_millis(50);
                    self.wait_until(pressed + Duration::from_millis(hold))
                        .await?;
                    self.release_button(*button, None)?;
                }
                self.driver.click_count(0);
            }
            Primitive::Drag { from, to, button } => {
                let from = target_pixel(*from)?;
                let to = target_pixel(*to)?;
                Self::check_path(&monitors, from, to)?;
                let destination = EDGE
                    .try_with(|edge| edge.destination.clone())
                    .ok()
                    .flatten();
                self.glide_to(id, from, &monitors).await?;
                if let Some(pin) = &destination {
                    if pin.anchor != Some(to) {
                        return Err(DesktopError::Preflight(
                            crate::control::RefusalCode::StaleTarget,
                        ));
                    }
                    self.preflight_for(pin).await?;
                }
                self.preflight().await?;
                self.check_pointer(from)?;
                self.press(Held::Button(*button), Some(from))?;
                if let Err(error) = self
                    .travel(id, from, to, &monitors, destination.as_ref())
                    .await
                {
                    // Release at the current cursor, never at a stale destination.
                    let _ = self.release_button(*button, None);
                    return Err(match error {
                        DesktopError::Preflight(_) => {
                            DesktopError::Preflight(crate::control::RefusalCode::StaleTarget)
                        }
                        other => other,
                    });
                }
                self.release_button(*button, Some(to))?;
            }
            Primitive::Draw { strokes, button } => {
                use crate::control::stroke::{MAX_TOTAL_DRAW_SAMPLES, resample_stroke};
                if strokes.is_empty() {
                    return Err(DesktopError::InvalidInput("empty draw strokes".into()));
                }
                let per_stroke = (MAX_TOTAL_DRAW_SAMPLES / strokes.len()).max(2);
                for raw in strokes {
                    let pts = resample_stroke(raw, per_stroke);
                    if pts.len() < 2 {
                        continue;
                    }
                    let start = target_pixel(pts[0])?;
                    self.glide_to(id, start, &monitors).await?;
                    self.preflight().await?;
                    self.check_pointer(start)?;
                    self.press(Held::Button(*button), Some(start))?;
                    let mut failed = None;
                    for pt in &pts[1..] {
                        if let Err(err) = self.check() {
                            failed = Some(err);
                            break;
                        }
                        match target_pixel(*pt) {
                            Ok(px) => {
                                if let Err(err) = self.motion(px) {
                                    failed = Some(err);
                                    break;
                                }
                                let _ = self
                                    .wait_until(Instant::now() + Duration::from_millis(6))
                                    .await;
                            }
                            Err(err) => {
                                failed = Some(err);
                                break;
                            }
                        }
                    }
                    let end = pts.last().and_then(|p| target_pixel(*p).ok());
                    let _ = self.release_button(*button, if failed.is_none() { end } else { None });
                    if let Some(err) = failed {
                        return Err(err);
                    }
                    let _ = self
                        .wait_until(Instant::now() + Duration::from_millis(24))
                        .await;
                }
            }
            Primitive::Scroll { target, delta } => {
                let target = target_pixel(*target)?;
                if !sampled {
                    self.glide_to(id, target, &monitors).await?;
                }
                tokio::task::yield_now().await;
                self.check()?;
                self.resolve_current(id)?;
                for i in 0..delta.unsigned_abs() {
                    if i > 0 {
                        self.wait_until(Instant::now() + Duration::from_millis(12))
                            .await?;
                        self.resolve_current(id)?;
                    }
                    self.preflight().await?;
                    self.check_pointer(target)?;
                    self.driver.wheel(delta.signum())?;
                    self.dispatched();
                    self.driver.core().wheel(delta.signum());
                }
            }
            Primitive::Key { chord } => {
                if chord.is_empty() || chord.iter().any(String::is_empty) {
                    return Err(DesktopError::InvalidInput("chord".into()));
                }
                for (index, key) in chord.iter().enumerate() {
                    // Earlier keys can move focus. Probe outside the held-input lock.
                    self.driver
                        .before_key_down(key, &chord[..index], &self.token, &self.interrupted)
                        .await?;
                    self.preflight().await?;
                    self.press(Held::Key(key.clone()), None)?;
                    tokio::task::yield_now().await;
                }
                self.driver
                    .core()
                    .release(self.driver, Release::Chord(chord))?;
            }
            Primitive::Text(text) => {
                self.preflight().await?;
                tokio::select! {
                    biased;
                    _ = self.token.cancelled() => return Err(DesktopError::Cancelled),
                    _ = self.interrupted.cancelled() => return Err(DesktopError::Cancelled),
                    result = self.driver.type_text(text, self) => result?,
                }
            }
        }
        self.check()
    }
}

impl VisibilityOutcome {
    pub(super) fn require_coverage(self) -> Result<(), DesktopError> {
        match self {
            Self::Allowed => Ok(()),
            Self::IncompleteCoverage { platform } => Err(DesktopError::Unavailable(format!(
                "Incomplete observation coverage on {platform}"
            ))),
            other => Err(DesktopError::Unavailable(format!(
                "App exclusion coverage failed: {other:?}"
            ))),
        }
    }
}

impl<D: Driver> DesktopBackend for D {
    fn visibility_revision(&self) -> u64 {
        self.core().visibility.lock().unwrap().current.revision
    }

    fn configure_boundaries(&self, settings: &BoundariesConfig) {
        let mut state = self.core().visibility.lock().unwrap();
        state
            .boundaries
            .private_apps
            .clone_from(&settings.private_apps);
        state.boundaries.protect_password_managers = settings.protect_password_managers;
        self.refresh_visibility(&mut state);
    }

    fn source_revision(&self, observation_id: u64) -> u64 {
        self.core()
            .source_revision(observation_id)
            .unwrap_or_default()
    }

    fn supports_hold(&self) -> bool {
        let caps = self.caps();
        self.supports_bounded_hold()
            && caps.input_injection
            && caps.physical_input_monitoring
            && caps
                .intervention
                .is_some_and(|proof| proof.relinquishment_bound <= crate::control::STOP_DEADLINE)
    }

    fn press_group(
        &self,
        inputs: crate::control::HeldGroup,
        target: TargetBinding,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DesktopError>> {
        if !self.supports_hold() {
            return Box::pin(async { Err(DesktopError::Unavailable("Hold unavailable".into())) });
        }
        let driver = self.clone();
        let interrupted = self.core().held.lock().unwrap().interrupt.clone();
        Box::pin(async move {
            let _serial = self.core().actions.lock().await;
            let mut action = Action {
                driver: &driver,
                observation_id: target.observation.observation_id.get(),
                token,
                interrupted,
                armed: true,
                pacing: ActionPacing::Standard,
            };
            for edge in inputs.edges() {
                action.check()?;
                let key = match &edge {
                    crate::control::HeldInput::Key(k) => Some(k.clone()),
                    crate::control::HeldInput::Modifier(m) => Some(m.name().into()),
                    _ => None,
                };
                let input = if let Some(key) = key {
                    let held = driver
                        .core()
                        .held()
                        .into_iter()
                        .filter_map(|item| match item {
                            Held::Key(k) => Some(k),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    driver
                        .before_key_down(&key, &held, &action.token, &action.interrupted)
                        .await?;
                    Held::Key(key)
                } else if let crate::control::HeldInput::Button(button) = edge {
                    Held::Button(button)
                } else {
                    unreachable!()
                };
                action.preflight_for(&target).await?;
                if matches!(input, Held::Button(_)) {
                    let (x, y) = target.anchor.ok_or(DesktopError::StaleObservation(0))?;
                    action.check_pointer((x, y))?;
                    driver.move_to(x, y)?;
                    action.preflight_for(&target).await?;
                    action.check_pointer((x, y))?;
                }
                action.press(input, target.anchor)?;
            }
            action.check()?;
            action.armed = false;
            Ok(())
        })
    }

    fn held_inputs(&self) -> Option<crate::control::HeldInputs> {
        use crate::control::{HeldInput, HeldInputState, HeldInputs};
        let mut result = HeldInputs::default();
        for item in self.core().held() {
            result.state = HeldInputState::ReleasePending;
            result.unresolved.push(match item {
                Held::Key(k) => HeldInput::Key(k),
                Held::Button(b) => HeldInput::Button(b),
            });
        }
        Some(result)
    }

    #[cfg(target_os = "macos")]
    fn configure_macos_stream(&self, idle_secs: u64) {
        self.set_stream_idle_timeout(Duration::from_secs(idle_secs));
    }

    fn configure_exclusions(&self, apps: &[String]) -> Result<(), DesktopError> {
        if apps.is_empty() || self.core().visibility.lock().unwrap().base.excluded_apps == apps {
            return Ok(());
        }
        self.configure_visibility(&PrivacyConfig {
            excluded_apps: apps.to_vec(),
            ..Default::default()
        })
    }

    fn configure_visibility(&self, privacy: &PrivacyConfig) -> Result<(), DesktopError> {
        let mut state = self.core().visibility.lock().unwrap();
        let base = &state.base;
        if base != privacy {
            // Some entry points bind exclusions before Owner supplies the complete policy.
            if base.has_allowlist()
                || (!base.excluded_apps.is_empty() && base.excluded_apps != privacy.excluded_apps)
            {
                return Err(DesktopError::Unavailable(
                    "Desktop already bound to another privacy policy".into(),
                ));
            }
            state.base.clone_from(privacy);
        }
        self.refresh_visibility(&mut state);
        Ok(())
    }

    fn app_coverage(&self, source: Rect, excluded_apps: &[String]) -> AppCoverage {
        let current = self.core().privacy();
        if current.policy.protect_password_managers && self.password_manager_visible(source) {
            return AppCoverage::Excluded;
        }
        let mut privacy = std::borrow::Cow::Borrowed(&*current);
        if !excluded_apps.is_empty() && excluded_apps != privacy.excluded_apps {
            privacy
                .to_mut()
                .excluded_apps
                .extend_from_slice(excluded_apps);
        }
        let coverage = if privacy.is_default() {
            AppCoverage::Covered
        } else {
            self.probe_app_exclusion(source, ObservationAllowlist(&privacy))
                .into()
        };
        if current.revision == self.visibility_revision() {
            coverage
        } else {
            AppCoverage::Uncertain
        }
    }

    fn window_identity(&self, frame: &Observation) -> Option<WindowIdentity> {
        self.core().window_identity(frame.observation_id)
    }

    fn hit_window(
        &self,
        anchor: (i32, i32),
        foreground: &WindowIdentity,
    ) -> Option<WindowIdentity> {
        let privacy = self.core().privacy();
        let hit = self.hit_test(anchor, foreground)?;
        if privacy.protects(hit.app.as_deref()) || privacy.excluded(hit.app.as_deref()) {
            return None;
        }
        (privacy.is_default()
            || self.window_visibility(
                ObservationAllowlist(&privacy),
                &hit.id,
                hit.app.as_deref(),
                None,
            ) == VisibilityOutcome::Allowed)
            .then_some(hit)
            .filter(|_| self.visibility_revision() == privacy.revision)
    }

    fn window_geometry(&self, observation_id: u64) -> Option<WindowGeometry> {
        self.core()
            .history
            .lock()
            .unwrap()
            .iter()
            .find(|slot| slot.meta.observation_id == observation_id)?
            .geometry
    }

    fn open_url<'a>(
        &'a self,
        url: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<crate::control::DispatchDisposition, DesktopError>> {
        self.dispatch_url(url, cancel)
    }

    fn preflight<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        let id = target.observation.observation_id.get();
        Box::pin(async move {
            let current =
                || self.core().source_revision(id) == Some(target.evidence.source_revision);
            if !current() {
                return CheckResult::Changed;
            }
            let result = self.preflight_target(target).await;
            if result == CheckResult::Matched && !current() {
                return CheckResult::Changed;
            }
            result
        })
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            // Only a live caller can publish pixels or consume the scroll delta.
            publish(self.core(), capture(self, request).await?)
        })
    }

    fn capture_bounds(
        &self,
        request: &CaptureRequest,
    ) -> BoxFuture<'_, Option<CaptureBoundsResult>> {
        let driver = self.clone();
        let monitor_id = request.monitor_id.clone();
        let full_desktop = request.full_desktop;
        Box::pin(async move {
            let result = tokio::task::spawn_blocking(
                move || -> Result<(Option<String>, Rect), DesktopError> {
                    let monitors = driver.monitors()?;
                    let mapper = CoordinateMapper::new(monitors)?;
                    let core = driver.core();
                    let privacy = core.privacy();
                    let monitor_id = match monitor_id {
                        None if !full_desktop
                            && core.default_capture_source
                                == DefaultCaptureSource::ForegroundDisplay =>
                        {
                            let bounds = driver
                                .active_window(&privacy.excluded_apps)?
                                .and_then(|(w, _)| w.bounds);
                            mapper
                                .select_foreground_display(bounds)
                                .map(|m| m.id.clone())
                        }
                        explicit => explicit,
                    };
                    let bounds = mapper.bounds(monitor_id.as_deref())?;
                    if core.privacy().revision != privacy.revision {
                        return Err(DesktopError::Cancelled);
                    }
                    Ok((monitor_id, bounds))
                },
            )
            .await
            .map_err(|e| DesktopError::Backend(e.to_string()))
            .and_then(|res| res);
            Some(result)
        })
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            let sample = capture(self, request).await?;
            if self.visibility_revision() != sample.privacy.revision {
                return Err(DesktopError::Cancelled);
            }
            Ok(sample.observation)
        })
    }

    fn wait_passive_captures_idle(&self) -> BoxFuture<'_, ()> {
        let mut workers = self.core().capture_workers.subscribe();
        Box::pin(async move {
            // A queued capture can still start a resident producer.
            let _ = workers.wait_for(|count| *count == 0).await;
            self.retire_native_captures();
            while !self.native_captures_idle() {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let _ = workers.wait_for(|count| *count == 0).await;
            }
        })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.apply_paced(observation_id, primitive, ActionPacing::Standard, token)
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let core = self.core();
        let interrupted = core.held.lock().unwrap().interrupt.clone();
        Box::pin(async move {
            let _serial = core.actions.lock().await;
            let started_at = Instant::now();
            let mut action = Action {
                driver: self,
                observation_id,
                token,
                interrupted,
                armed: true,
                pacing,
            };
            // Keep cleanup armed on error. Failed releases stay in the ledger
            // for retry without replacing the original action error.
            action.run(&primitive).await?;
            action.armed = false;
            self.record(primitive);
            Ok(Receipt {
                observation_id,
                started_at,
                completed_at: Instant::now(),
            })
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.input_events()
    }

    fn review_scroll_owner(&self, event: &InputEvent) -> Option<u64> {
        Driver::review_scroll_owner(self, event)
    }

    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        Box::pin(async move {
            let sampled_mono_us = self.core().probe_origin().elapsed().as_micros() as u64;
            let value = Driver::text_entry_evidence(self).await?;
            if D::NATIVE_SEMANTICS && value == TextEntryEvidence::Protected {
                // A positive input check also fences direct and passive captures,
                // even when the next probe times out after local Resume.
                let entry = value.entry(
                    ProtectionLedger::trusted_source(Some(self)),
                    sampled_mono_us,
                );
                let _ = self.core().admit_capture(
                    self.binding().reference,
                    entry.window.as_ref(),
                    Some(&entry),
                );
                self.retire_native_captures();
            }
            Ok(value)
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async move { self.core().release(self, Release::Interrupt) })
    }

    fn capabilities(&self) -> Capabilities {
        self.caps()
    }

    fn paste_chord(&self) -> Vec<String> {
        Driver::paste_chord(self)
    }

    fn capture_backend(&self) -> Option<&'static str> {
        Driver::capture_backend(self)
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        Box::pin(async move {
            let privacy = self.core().privacy();
            let mut windows = Driver::list_windows(self).await?;
            if let Some(list) = &mut windows {
                list.retain(|w| {
                    !w.id.trim().is_empty()
                        && !privacy.protects(w.app.as_deref())
                        && !privacy.excluded(w.app.as_deref())
                        && !privacy.excluded(w.class.as_deref())
                        && (privacy.is_default()
                            || (!w.excluded(&privacy.excluded_apps)
                                && self.window_visibility(
                                    ObservationAllowlist(&privacy),
                                    &w.id,
                                    w.app.as_deref(),
                                    w.class.as_deref(),
                                ) == VisibilityOutcome::Allowed))
                });
            }
            if self.visibility_revision() != privacy.revision {
                return Err(DesktopError::Cancelled);
            }
            Ok(windows)
        })
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        let id = id.to_owned();
        Box::pin(async move { Driver::focus_window_by_id(self, &id).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn live_glide_uses_current_cursor_and_release_needs_no_display() {
        let desktop = FakeDesktop::new();
        let frame = desktop.observe(Default::default()).await.unwrap();
        let regions = Arc::new(RegionMap::new(&[crate::config::BlockedRegion {
            display: "primary".into(),
            x: 600,
            y: 0,
            width: 15,
            height: 720,
        }]));
        regions.bind(&frame.monitors);
        let button = MouseButton::Left;
        let apply = |id, primitive| desktop.apply(id, primitive, CancellationToken::new());
        // A user moved the pointer after the admission sample.
        desktop.inject_physical(InputKind::Motion { dx: 800., dy: 0. });
        let point = NormPoint { x: 0.1, y: 0.2 };
        let movement = apply(frame.observation_id, Primitive::Move { point });
        let result = <dyn DesktopBackend>::with_sample_timing(<dyn DesktopBackend>::with_regions(
            &regions, movement,
        ))
        .await;
        assert!(matches!(
            result,
            Err(DesktopError::Preflight(
                crate::control::RefusalCode::PolicyDenied
            ))
        ));
        let click = Primitive::Click {
            point,
            button,
            count: 1,
        };
        let result =
            <dyn DesktopBackend>::with_regions(&regions, apply(frame.observation_id, click)).await;
        assert!(matches!(
            result,
            Err(DesktopError::Preflight(
                crate::control::RefusalCode::PolicyDenied
            ))
        ));
        assert_eq!(desktop.pointer().unwrap().unwrap().0, 800);
        assert!(desktop.recorded().is_empty());
        apply(frame.observation_id, Primitive::Press { button })
            .await
            .unwrap();
        assert_eq!(desktop.held_buttons(), [button]);
        let mut monitors = frame.monitors;
        monitors[0].bounds.height -= 1;
        desktop.set_monitors(monitors).unwrap();
        <dyn DesktopBackend>::with_regions(&regions, apply(0, Primitive::Release { button }))
            .await
            .unwrap();
        assert!(desktop.held_buttons().is_empty());
    }

    #[test]
    fn only_physical_non_repeat_f8_edges_change_the_latch() {
        use InputSource::*;
        let mut f8 = PhysicalF8::default();
        assert_eq!(f8.edge(Synthetic, true, false), None);
        assert_eq!(f8.edge(Physical, true, true), None);
        for pressed in [true, false] {
            assert_eq!(
                f8.edge(Physical, pressed, false),
                Some(InputKind::Key {
                    key: "F8".into(),
                    pressed
                })
            );
            assert_eq!(f8.edge(Physical, pressed, false), None);
            assert_eq!(f8.edge(ExternalInjected, !pressed, false), None);
            assert_eq!(f8.edge(Physical, !pressed, true), None);
        }
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    #[test]
    fn wayland_requires_independent_native_proofs() {
        let mut proof = WaylandEvidence {
            compositor_authorized: true,
            pointer_verified: true,
            release_verified: true,
            live_takeover: Some(InterventionCapability {
                source: InterventionSource::XInput2,
                relinquishment_bound: Duration::from_millis(100),
            }),
            ..Default::default()
        };
        assert!(!proof.capabilities(true).input_injection);
        proof.live_takeover.as_mut().unwrap().source = InterventionSource::Evdev;
        assert!(!proof.capabilities(false).input_injection);
        assert!(proof.capabilities(true).input_injection);
        assert!(!proof.supports_hold(true));
        assert!(!proof.supports_confirmation(true));
    }

    #[test]
    fn empty_exclusion_skips_probe_and_unknown_coverage_fails_closed() {
        let driver = FakeDesktop::new();
        let source = driver.monitors().unwrap()[0].bounds;
        assert_eq!(
            driver.check_app_exclusion(source, &[]),
            CheckResult::Matched
        );
        assert_eq!(
            driver.check_app_exclusion(source, &["private".into()]),
            CheckResult::Unavailable
        );
    }

    #[derive(Clone, Default)]
    struct PartialPress {
        desktop: FakeDesktop,
        modifier_down: Arc<AtomicBool>,
        can_release: Arc<AtomicBool>,
    }

    impl Driver for PartialPress {
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.desktop.monitors()
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.desktop.capture(bounds)
        }
        fn active_window(
            &self,
            apps: &[String],
        ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
            self.desktop.active_window(apps)
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            Ok(None)
        }
        fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn button(&self, _: MouseButton, _: bool) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn wheel(&self, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
            assert_eq!(key, "!");
            if pressed {
                // Shift succeeded, then the symbol and the rollback both failed.
                self.modifier_down.store(true, Ordering::Relaxed);
            } else if self.can_release.load(Ordering::Relaxed) {
                assert!(
                    self.modifier_down.swap(false, Ordering::Relaxed),
                    "released twice"
                );
                return Ok(());
            }
            Err(DesktopError::Backend("partial chord".into()))
        }
        fn key_needs_release(&self, _: &str) -> bool {
            self.modifier_down.load(Ordering::Relaxed)
        }
        async fn type_text(&self, _: &str, _edge: &Action<'_, Self>) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            unreachable!()
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test]
    async fn release_all_retries_residual_strokes_after_a_failed_press_and_rollback() {
        let driver = PartialPress::default();
        assert!(!driver.supports_hold());
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let chord = Primitive::Key {
            chord: vec!["!".into()],
        };
        assert!(
            driver
                .apply(frame.observation_id, chord, CancellationToken::new())
                .await
                .is_err()
        );
        assert!(driver.modifier_down.load(Ordering::Relaxed));
        assert_eq!(
            driver.held_inputs().unwrap().state,
            crate::control::HeldInputState::ReleasePending
        );
        assert!(driver.release_all_inputs().await.is_err());
        driver.can_release.store(true, Ordering::Relaxed);
        driver.release_all_inputs().await.unwrap();
        assert!(!driver.modifier_down.load(Ordering::Relaxed));
        assert!(driver.held_inputs().unwrap().clear());
        driver.release_all_inputs().await.unwrap();
    }

    type ButtonEvent = (&'static str, MouseButton, bool, Option<(i32, i32)>);
    type CaptureHook = Arc<dyn Fn(&FakeDesktop) + Send + Sync>;

    #[derive(Clone, Default)]
    struct RecordedDriver {
        desktop: FakeDesktop,
        events: Arc<Mutex<Vec<ButtonEvent>>>,
        destination_check: Arc<Mutex<Option<CheckResult>>>,
        destination_probes: Arc<AtomicU64>,
        monitor_queries: Arc<AtomicU64>,
        stall_after_pickup: bool,
        drift_on_move: bool,
        blocked_probe: Option<Arc<Mutex<std::sync::mpsc::Receiver<()>>>>,
        moves: Arc<AtomicU64>,
        fail_release: bool,
        interrupt_down: bool,
        key_events: Arc<Mutex<Vec<(String, bool)>>>,
        capture_start: Arc<std::sync::OnceLock<Instant>>,
        during_capture: Option<CaptureHook>,
        native_pending: Arc<AtomicBool>,
        retirements: Arc<AtomicU64>,
    }

    impl Driver for RecordedDriver {
        fn supports_bounded_hold(&self) -> bool {
            true
        }
        fn core(&self) -> &DesktopCore {
            self.desktop.core()
        }
        fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
            self.monitor_queries.fetch_add(1, Ordering::Relaxed);
            self.desktop.monitors()
        }
        fn retire_native_captures(&self) {
            self.retirements.fetch_add(1, Ordering::Relaxed);
        }
        fn native_captures_idle(&self) -> bool {
            !self.native_pending.load(Ordering::Acquire)
        }
        fn probe_app_exclusion(
            &self,
            source: Rect,
            policy: ObservationAllowlist<'_>,
        ) -> VisibilityOutcome {
            self.desktop.probe_app_exclusion(source, policy)
        }
        fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
            self.capture_start.get_or_init(Instant::now);
            let frame = self.desktop.capture(bounds)?;
            if let Some(change) = &self.during_capture {
                change(&self.desktop);
            }
            Ok(frame)
        }
        fn preflight_target<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
            Box::pin(async move {
                if target
                    .evidence
                    .hit
                    .as_ref()
                    .is_some_and(|w| w.id == "files")
                {
                    if self.destination_probes.fetch_add(1, Ordering::Relaxed) == 1 {
                        if self.stall_after_pickup {
                            std::future::pending::<()>().await;
                        }
                        if let Some(blocked) = self.blocked_probe.clone() {
                            return blocking_preflight(move || {
                                let _ =
                                    blocked.lock().unwrap().recv_timeout(Duration::from_secs(2));
                                CheckResult::Matched
                            })
                            .await;
                        }
                    }
                    self.destination_check
                        .lock()
                        .unwrap()
                        .unwrap_or(CheckResult::Matched)
                } else {
                    CheckResult::Matched
                }
            })
        }
        fn active_window(
            &self,
            apps: &[String],
        ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
            self.desktop.active_window(apps)
        }
        fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
            Ok(None)
        }
        fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
            self.moves.fetch_add(1, Ordering::Relaxed);
            if self.drift_on_move {
                *self.destination_check.lock().unwrap() = Some(CheckResult::Changed);
            }
            Ok(())
        }
        fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
            if self.interrupt_down {
                assert_eq!(self.core().held(), [Held::Button(button)]);
                if pressed {
                    assert!(self.core().release(self, Release::Interrupt).is_err());
                    assert!(!self.held_inputs().unwrap().clear());
                }
            }
            if !pressed && self.fail_release {
                return Err(DesktopError::Backend("button up failed".into()));
            }
            self.events
                .lock()
                .unwrap()
                .push(("button", button, pressed, None));
            Ok(())
        }
        fn button_at(
            &self,
            button: MouseButton,
            pressed: bool,
            point: (i32, i32),
        ) -> Result<(), DesktopError> {
            self.events
                .lock()
                .unwrap()
                .push(("button_at", button, pressed, Some(point)));
            Ok(())
        }
        fn wheel(&self, _: i32) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn key(&self, key: &str, down: bool) -> Result<(), DesktopError> {
            assert!(self.core().held().contains(&Held::Key(key.to_owned())));
            if self.interrupt_down && down {
                assert!(self.core().release(self, Release::Interrupt).is_err());
                assert!(!self.held_inputs().unwrap().clear());
            }
            self.key_events.lock().unwrap().push((key.to_owned(), down));
            if !down && key == "b" && self.fail_release {
                return Err(DesktopError::Backend("key up failed".into()));
            }
            Ok(())
        }
        async fn type_text(&self, _: &str, _edge: &Action<'_, Self>) -> Result<(), DesktopError> {
            unreachable!()
        }
        fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.desktop.input_events()
        }
        async fn text_entry_evidence(&self) -> Result<TextEntryEvidence, DesktopError> {
            Ok(TextEntryEvidence::Protected)
        }
        fn caps(&self) -> Capabilities {
            self.desktop.caps()
        }
    }

    #[tokio::test]
    async fn latched_native_focus_blocks_direct_and_passive_pixels_until_newer_clear() {
        let driver = RecordedDriver::default();
        let binding = driver.binding().reference;
        let window = driver.active_window(&[]).unwrap().unwrap().1;
        let mut entry = EntryEvidence {
            window: Some(window.clone()),
            sample: crate::control::EntryEvidenceRef {
                source: ProtectionLedger::trusted_source(None),
                state: EntryState::Protected,
                reason: None,
                sampled_mono_us: 4,
            },
        };
        let check = |entry: &EntryEvidence| {
            driver
                .core()
                .admit_capture(binding, Some(&window), Some(entry))
        };
        assert!(check(&entry).is_err());
        assert!(driver.observe(Default::default()).await.is_err());
        assert!(driver.observe_passive(Default::default()).await.is_err());
        assert!(driver.capture_start.get().is_none());
        entry.sample.state = EntryState::Clear;
        entry.sample.sampled_mono_us = 5;
        check(&entry).unwrap();
        driver.observe(Default::default()).await.unwrap();
    }

    #[tokio::test]
    async fn release_during_down_keeps_reservation_and_compensates_before_return() {
        let driver = RecordedDriver {
            interrupt_down: true,
            ..Default::default()
        };
        let frame = driver.observe(Default::default()).await.unwrap();
        let button = MouseButton::Left;
        let result = driver
            .apply(
                frame.observation_id,
                Primitive::Press { button },
                Default::default(),
            )
            .await;
        assert!(matches!(result, Err(DesktopError::Cancelled)));
        assert_eq!(
            *driver.events.lock().unwrap(),
            [
                ("button", button, false, None),
                ("button", button, true, None),
                ("button", button, false, None),
            ]
        );
        assert!(driver.held_inputs().unwrap().clear());
    }

    #[tokio::test]
    async fn chord_and_rollback_keep_only_failed_edges_in_reverse_order() {
        let mut driver = RecordedDriver {
            fail_release: true,
            ..Default::default()
        };
        let frame = driver.observe(Default::default()).await.unwrap();
        let chord = vec!["a".into(), "b".into(), "c".into()];
        assert!(
            driver
                .apply(
                    frame.observation_id,
                    Primitive::Key { chord },
                    Default::default()
                )
                .await
                .is_err()
        );
        assert_eq!(driver.core().held(), [Held::Key("b".into())]);
        assert_eq!(
            *driver.key_events.lock().unwrap(),
            [
                ("a".into(), true),
                ("b".into(), true),
                ("c".into(), true),
                ("c".into(), false),
                ("b".into(), false),
                ("a".into(), false),
                ("b".into(), false),
            ]
        );
        driver.fail_release = false;
        driver.release_all_inputs().await.unwrap();
        assert!(driver.held_inputs().unwrap().clear());
    }

    #[test]
    fn effective_visibility_is_independent_of_binding_order_and_idempotent() {
        let privacy = PrivacyConfig {
            excluded_apps: vec!["excluded".into()],
            allowed_apps: vec!["editor".into()],
            ..Default::default()
        };
        let boundaries = BoundariesConfig {
            private_apps: vec!["private".into()],
            protect_password_managers: false,
            ..Default::default()
        };
        for boundaries_first in [true, false] {
            let desktop = FakeDesktop::new();
            if boundaries_first {
                desktop.configure_boundaries(&boundaries);
            }
            desktop.configure_visibility(&privacy).unwrap();
            desktop.configure_boundaries(&boundaries);
            let snapshot = desktop.core().privacy();
            assert_eq!(
                *snapshot.policy,
                effective_visibility(&privacy, &boundaries)
            );
            desktop.configure_visibility(&privacy).unwrap();
            desktop.configure_boundaries(&boundaries);
            assert_eq!(snapshot.revision, desktop.visibility_revision());
            desktop.configure_boundaries(&BoundariesConfig::default());
            assert_eq!(*desktop.core().privacy(), privacy);
            assert_eq!(desktop.visibility_revision(), snapshot.revision + 1);
        }
    }

    #[tokio::test]
    async fn sampled_move_and_release_reuse_only_current_observation_monitors() {
        let driver = RecordedDriver::default();
        let old = driver.observe(Default::default()).await.unwrap();
        let mut layout = old.monitors.clone();
        layout[0].scale_factor += 1.0;
        driver.desktop.set_monitors(layout).unwrap();
        let current = driver.observe(Default::default()).await.unwrap();
        let button = MouseButton::Left;
        driver
            .apply(
                current.observation_id,
                Primitive::Press { button },
                Default::default(),
            )
            .await
            .unwrap();
        let queries = driver.monitor_queries.load(Ordering::Relaxed);
        let movement = Primitive::Move {
            point: NormPoint { x: 0.5, y: 0.5 },
        };
        <dyn DesktopBackend>::with_sample_timing(async {
            for action in [movement.clone(), Primitive::Release { button }] {
                driver
                    .apply(current.observation_id, action, Default::default())
                    .await
                    .unwrap();
            }
            assert!(matches!(
                driver
                    .apply(old.observation_id, movement, Default::default())
                    .await,
                Err(DesktopError::StaleObservation(_))
            ));
        })
        .await;
        assert_eq!(driver.monitor_queries.load(Ordering::Relaxed), queries);
        assert!(driver.held_inputs().unwrap().clear());
    }

    #[tokio::test]
    async fn policy_binding_and_background_changes_discard_inflight_pixels() {
        for bind in [false, true] {
            let privacy = PrivacyConfig {
                allowed_apps: vec!["Fake".into()],
                ..Default::default()
            };
            let mut driver = RecordedDriver::default();
            driver.desktop.set_windows(Some(vec![]));
            if !bind {
                driver.configure_visibility(&privacy).unwrap();
            }
            driver.during_capture = Some(Arc::new(move |desktop| {
                if bind {
                    desktop.configure_visibility(&privacy).unwrap();
                } else {
                    desktop.set_windows(Some(vec![FocusCandidate {
                        id: "2".into(),
                        app: Some("Other".into()),
                        class: None,
                        title: String::new(),
                    }]));
                }
            }));
            assert!(driver.observe(Default::default()).await.is_err());
            assert!(driver.core().metadata().is_empty());
            driver.during_capture = None;
            driver.desktop.set_windows(Some(vec![]));
            assert_eq!(
                driver
                    .observe(Default::default())
                    .await
                    .unwrap()
                    .observation_id,
                1
            );
        }
    }

    #[tokio::test]
    async fn capture_rejects_drift_before_allocating_an_id() {
        let changes: [fn(&FakeDesktop); 4] = [
            |d| d.set_active_window(None),
            |d| {
                let (mut w, _) = d.active_window(&[]).unwrap().unwrap();
                w.id = "other".into();
                d.set_active_window(Some(w));
            },
            |d| {
                let (mut w, _) = d.active_window(&[]).unwrap().unwrap();
                w.bounds = Some(d.monitors().unwrap()[0].bounds);
                d.set_active_window(Some(w));
            },
            |d| {
                let mut monitors = d.monitors().unwrap();
                monitors[0].scale_factor = 2.0;
                d.set_monitors(monitors).unwrap();
            },
        ];
        for change in changes {
            let mut d = RecordedDriver {
                during_capture: Some(Arc::new(change)),
                ..Default::default()
            };
            assert!(d.observe(Default::default()).await.is_err());
            assert!(d.core().metadata().is_empty());
            d.during_capture = None;
            assert_eq!(
                d.observe(Default::default()).await.unwrap().observation_id,
                1
            );
        }
    }

    #[tokio::test]
    async fn capture_dates_pixels_from_the_start_and_ignores_title_updates() {
        let d = RecordedDriver {
            during_capture: Some(Arc::new(|d| {
                let (mut w, _) = d.active_window(&[]).unwrap().unwrap();
                w.title = "updated".into();
                d.set_active_window(Some(w));
            })),
            ..Default::default()
        };
        let frame = d.observe(Default::default()).await.unwrap();
        assert!(frame.captured_at <= *d.capture_start.get().unwrap());
        assert_eq!(d.core().metadata()[0].captured_at, frame.captured_at);
        assert_eq!(frame.active_window.unwrap().title, "updated");
    }

    #[tokio::test]
    async fn late_protected_probe_uses_its_own_window_after_a_clear_key_down() {
        let driver = FakeDesktop::new();
        let first = driver.active_window(&[]).unwrap().unwrap().1;
        let second = WindowIdentity {
            id: "second".into(),
            ..first.clone()
        };
        TextEntryEvidence::with_probe(async {
            TextEntryEvidence::Clear.sampled_in(Some(first.clone()));
            TextEntryEvidence::Protected.sampled_in(Some(second.clone()));
            assert_eq!(
                TextEntryEvidence::Protected.sampled_window(Some(first)),
                Some(second)
            );
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn handoff_ready_waits_for_native_callbacks_after_worker_exit() {
        use crate::control::{Action, Envelope, Update, start_control};
        let driver = Arc::new(RecordedDriver::default());
        let control = start_control(
            Default::default(),
            driver.clone(),
            Arc::new(crate::overlay::FakeOverlay::new()),
            None,
            crate::models::routing::build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        driver.native_pending.store(true, Ordering::Release);
        let status = control.status().await.unwrap();
        control
            .submit(
                Envelope {
                    session_id: status.session_id,
                    generation_id: status.generation_id,
                    scene_revision: status.scene_revision,
                    observation_id: None,
                    seq: status.next_seq,
                    command_id: "entry".into(),
                },
                Update::Ready(Action::Text("private".into())),
            )
            .await
            .unwrap();
        let ready = || async {
            control
                .status()
                .await
                .unwrap()
                .supervision
                .unwrap()
                .handoff
                .unwrap()
                .handoff_ready
        };
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(ready().await, Some(false));
        driver.native_pending.store(false, Ordering::Release);
        tokio::time::advance(Duration::from_millis(20)).await;
        assert_eq!(ready().await, Some(true));
    }

    #[tokio::test]
    async fn native_capture_retires_on_policy_binding_and_idle_drain() {
        let driver = RecordedDriver::default();
        driver.configure_exclusions(&[]).unwrap();
        assert_eq!(driver.retirements.load(Ordering::Relaxed), 0);
        for _ in 0..2 {
            driver.configure_exclusions(&["private".into()]).unwrap();
        }
        assert_eq!(driver.retirements.load(Ordering::Relaxed), 1);
        driver.wait_passive_captures_idle().await;
        assert_eq!(driver.retirements.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn capture_idle_waits_for_cancelled_foreground_and_passive_workers() {
        for passive in [false, true] {
            let (release, blocked) = std::sync::mpsc::channel();
            let blocked = Mutex::new(blocked);
            let started = Arc::new(tokio::sync::Notify::new());
            let driver = RecordedDriver {
                during_capture: Some(Arc::new({
                    let started = started.clone();
                    move |_| {
                        started.notify_one();
                        let _ = blocked.lock().unwrap().recv();
                    }
                })),
                ..Default::default()
            };
            let mut capture = if passive {
                driver.observe_passive(Default::default())
            } else {
                driver.observe(Default::default())
            };
            assert!(futures::poll!(&mut capture).is_pending());
            started.notified().await;
            drop(capture);
            let mut idle = driver.wait_passive_captures_idle();
            assert!(futures::poll!(&mut idle).is_pending());
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(2), idle)
                .await
                .unwrap();
            assert!(driver.core().metadata().is_empty());
        }
    }

    #[tokio::test]
    async fn missing_foreground_is_read_only_even_if_focus_returns() {
        let d = FakeDesktop::new();
        let (window, _) = d.active_window(&[]).unwrap().unwrap();
        d.set_active_window(None);
        let frame = d.observe(Default::default()).await.unwrap();
        assert!(d.window_identity(&frame).is_none());
        d.set_active_window(Some(window));
        assert!(
            d.apply(
                frame.observation_id,
                Primitive::Text("x".into()),
                Default::default()
            )
            .await
            .is_err()
        );
        assert!(d.recorded().is_empty());
    }

    #[tokio::test]
    async fn drag_posts_button_down_and_up_at_the_resolved_endpoints() {
        let driver = RecordedDriver::default();
        let frame = driver.observe(CaptureRequest::default()).await.unwrap();
        let from = (120, 80);
        let to = (420, 260);
        let drag = Primitive::Drag {
            from: NormPoint {
                x: from.0 as f64 / frame.bounds.width as f64,
                y: from.1 as f64 / frame.bounds.height as f64,
            },
            to: NormPoint {
                x: to.0 as f64 / frame.bounds.width as f64,
                y: to.1 as f64 / frame.bounds.height as f64,
            },
            button: MouseButton::Left,
        };
        driver
            .apply(frame.observation_id, drag, CancellationToken::new())
            .await
            .unwrap();
        let events = driver.events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                ("button_at", MouseButton::Left, true, Some(from)),
                ("button_at", MouseButton::Left, false, Some(to)),
            ]
        );
    }

    fn drag_pins(
        driver: &RecordedDriver,
        frame: &Observation,
    ) -> (TargetBinding, TargetBinding, Primitive) {
        let from = (120, 80);
        let to = (420, 260);
        let button = MouseButton::Left;
        let binding = driver.binding().reference;
        let foreground = driver.window_identity(frame).unwrap();
        let source = TargetBinding {
            observation: ObservationRef {
                surface_id: binding.surface_id,
                observation_id: frame.observation_id.try_into().unwrap(),
            },
            evidence: SurfaceEvidence {
                binding,
                topology_revision: 1,
                layout_revision: 1,
                source_revision: driver.source_revision(frame.observation_id),
                foreground: Some(foreground.clone()),
                geometry: driver.window_geometry(frame.observation_id),
                hit: Some(foreground.clone()),
            },
            anchor: Some(from),
        };
        let mut destination = source.clone();
        destination.anchor = Some(to);
        destination.evidence.hit = Some(WindowIdentity {
            id: "files".into(),
            ..foreground
        });
        let drag = Primitive::Drag {
            from: NormPoint::from_pixel(frame.bounds, from.0, from.1).unwrap(),
            to: NormPoint::from_pixel(frame.bounds, to.0, to.1).unwrap(),
            button,
        };
        (source, destination, drag)
    }

    #[tokio::test]
    async fn interrupted_hold_compensates_late_key_down_before_the_next_edge() {
        use crate::control::{HeldGroup, HeldKeys};
        let driver = RecordedDriver {
            interrupt_down: true,
            ..Default::default()
        };
        let frame = driver.observe(Default::default()).await.unwrap();
        let (mut target, _, _) = drag_pins(&driver, &frame);
        target.anchor = None;
        target.evidence.hit = None;
        let result = driver
            .press_group(
                HeldGroup::Keys {
                    keys: HeldKeys::Two(["a".into(), "b".into()]),
                    modifier: None,
                },
                target,
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(result, Err(DesktopError::Cancelled)));
        assert_eq!(
            *driver.key_events.lock().unwrap(),
            [("a".into(), false), ("a".into(), true), ("a".into(), false)]
        );
        assert!(driver.held_inputs().unwrap().clear());
    }

    #[tokio::test]
    async fn button_hold_rechecks_after_moving_before_down() {
        let driver = RecordedDriver {
            drift_on_move: true,
            ..Default::default()
        };
        let frame = driver.observe(Default::default()).await.unwrap();
        let (_, target, Primitive::Drag { to, button, .. }) = drag_pins(&driver, &frame) else {
            unreachable!()
        };
        let result = driver
            .press_group(
                crate::control::HeldGroup::Button { button, anchor: to },
                target,
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(
            result,
            Err(DesktopError::Preflight(
                crate::control::RefusalCode::StaleTarget
            ))
        ));
        assert_eq!(driver.moves.load(Ordering::Relaxed), 1);
        assert!(driver.events.lock().unwrap().is_empty());
        assert!(driver.held_inputs().unwrap().clear());
    }

    async fn monitored_drag(
        driver: &RecordedDriver,
        frame: &Observation,
    ) -> Result<Receipt, DesktopError> {
        let (source, destination, drag) = drag_pins(driver, frame);
        <dyn DesktopBackend>::with_target_detail(
            source,
            Some(destination),
            Instant::now() + Duration::from_secs(1),
            Arc::default(),
            Arc::default(),
            driver.apply(frame.observation_id, drag, Default::default()),
        )
        .await
    }

    #[tokio::test]
    async fn blocking_destination_probe_does_not_delay_button_up() {
        let (release, blocked) = std::sync::mpsc::channel();
        let driver = RecordedDriver {
            blocked_probe: Some(Arc::new(Mutex::new(blocked))),
            ..Default::default()
        };
        let frame = driver.observe(Default::default()).await.unwrap();
        let start = Instant::now();
        let result = monitored_drag(&driver, &frame).await;
        let _ = release.send(());
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            result,
            Err(DesktopError::Preflight(
                crate::control::RefusalCode::StaleTarget
            ))
        ));
        assert!(driver.moves.load(Ordering::Relaxed) > 2);
        assert_eq!(
            driver.events.lock().unwrap().last(),
            Some(&("button", MouseButton::Left, false, None))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_destination_probe_never_stalls_motion_or_release() {
        let driver = RecordedDriver {
            stall_after_pickup: true,
            ..Default::default()
        };
        let frame = driver.observe(Default::default()).await.unwrap();
        let result =
            tokio::time::timeout(Duration::from_millis(250), monitored_drag(&driver, &frame))
                .await
                .unwrap();
        assert!(matches!(
            result,
            Err(DesktopError::Preflight(
                crate::control::RefusalCode::StaleTarget
            ))
        ));
        assert!(driver.moves.load(Ordering::Relaxed) > 2);
        assert_eq!(
            driver.events.lock().unwrap().last(),
            Some(&("button", MouseButton::Left, false, None))
        );
        assert!(driver.held_inputs().unwrap().clear());
    }

    #[tokio::test(start_paused = true)]
    async fn expired_interpolation_ticks_do_not_skip_the_destination_midpoint() {
        let driver = RecordedDriver::default();
        let frame = driver.observe(Default::default()).await.unwrap();
        let mut drag = std::pin::pin!(monitored_drag(&driver, &frame));
        assert!(futures::poll!(&mut drag).is_pending());
        tokio::time::advance(Duration::from_millis(20)).await;
        assert!(futures::poll!(&mut drag).is_pending());
        let pickup = driver.destination_probes.load(Ordering::Relaxed);
        tokio::time::advance(Duration::from_millis(85)).await;
        assert!(futures::poll!(&mut drag).is_pending());
        assert!(driver.destination_probes.load(Ordering::Relaxed) > pickup);
        drag.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn drag_releases_in_place_on_destination_drift_during_travel_or_before_drop() {
        use crate::control::RefusalCode;
        let from = (120, 80);
        let to = (420, 260);
        let button = MouseButton::Left;
        for (on_arrival, failure) in [
            (false, CheckResult::Changed),
            (true, CheckResult::Changed),
            (false, CheckResult::Unavailable),
            (true, CheckResult::Elevated),
        ] {
            let driver = RecordedDriver::default();
            let frame = driver.observe(Default::default()).await.unwrap();
            let (source, destination, drag) = drag_pins(&driver, &frame);
            let drift = driver.destination_check.clone();
            let sent = Arc::new(AtomicBool::new(false));
            let result = <dyn DesktopBackend>::with_target_detail(
                source,
                Some(destination),
                Instant::now() + Duration::from_secs(1),
                sent.clone(),
                Arc::default(),
                <dyn DesktopBackend>::with_motion_feedback(
                    move |point| {
                        if !on_arrival {
                            assert_ne!(point, to, "moved onto an invalid destination");
                        }
                        if point != from && (point == to || !on_arrival) {
                            *drift.lock().unwrap() = Some(failure);
                        }
                    },
                    driver.apply(frame.observation_id, drag, Default::default()),
                ),
            )
            .await;
            assert!(
                matches!(
                    result,
                    Err(DesktopError::Preflight(RefusalCode::StaleTarget))
                ),
                "{result:?}"
            );
            assert!(sent.load(Ordering::Relaxed));
            assert_eq!(
                *driver.events.lock().unwrap(),
                [
                    ("button_at", button, true, Some(from)),
                    ("button", button, false, None),
                ]
            );
            assert!(driver.held_inputs().unwrap().clear());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_drag_releases_in_place_and_keeps_failed_up_for_retry() {
        for fail_release in [false, true] {
            let mut driver = RecordedDriver {
                fail_release,
                ..Default::default()
            };
            let frame = driver.observe(Default::default()).await.unwrap();
            let from = (120, 80);
            let to = (420, 260);
            let button = MouseButton::Left;
            let drag = Primitive::Drag {
                from: NormPoint::from_pixel(frame.bounds, from.0, from.1).unwrap(),
                to: NormPoint::from_pixel(frame.bounds, to.0, to.1).unwrap(),
                button,
            };
            let cancel = CancellationToken::new();
            let action = driver.apply(frame.observation_id, drag, cancel.clone());
            let result = <dyn DesktopBackend>::with_motion_feedback(
                move |point| {
                    if point != from {
                        assert_ne!(point, to);
                        assert!(
                            !cancel.is_cancelled(),
                            "motion continued after cancellation"
                        );
                        cancel.cancel();
                    }
                },
                action,
            )
            .await;
            assert!(matches!(result, Err(DesktopError::Cancelled)), "{result:?}");
            if fail_release {
                assert_eq!(driver.core().held(), [Held::Button(button)]);
                driver.fail_release = false;
                driver.release_all_inputs().await.unwrap();
            }
            assert_eq!(
                *driver.events.lock().unwrap(),
                [
                    ("button_at", button, true, Some(from)),
                    ("button", button, false, None),
                ]
            );
            assert!(driver.held_inputs().unwrap().clear());
        }
    }
}
