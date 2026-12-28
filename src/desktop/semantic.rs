//! Independent capacity for traversal, focused entry checks and background buttons.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::{sync::Mutex, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{DesktopError, EntryPlatform, Rect, WindowIdentity, effective_visibility, matches_app};
use crate::{
    config::{BoundariesConfig, PrivacyConfig},
    decimal,
    subprocess::STATELESS_TIMEOUT,
    surface::{SurfaceBinding, SurfaceBindingRef, SurfaceKind},
};

#[cfg(all(target_os = "linux", any(feature = "tray", feature = "wayland")))]
pub mod atspi;
#[cfg(target_os = "macos")]
pub mod ax;
#[cfg(any(all(test, unix), target_os = "macos"))]
pub mod ocr;
#[cfg(target_os = "windows")]
pub mod uia;

/// Construct once per Session. Only an available provider may be advertised.
/// Each platform owns its runtime checks and uses the Session's monotonic origin.
pub fn platform(clock_origin: Instant) -> Option<SemanticCoordinator> {
    #[cfg(all(target_os = "linux", any(feature = "tray", feature = "wayland")))]
    use atspi::provider;
    #[cfg(target_os = "macos")]
    use ax::provider;
    #[cfg(target_os = "windows")]
    use uia::provider;
    #[cfg(all(target_os = "linux", not(any(feature = "tray", feature = "wayland"))))]
    fn provider(_: Instant) -> Option<Arc<dyn SemanticProvider>> {
        None
    }
    provider(clock_origin).map(SemanticCoordinator::new)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    Clear,
    Protected,
    UnknownFocus,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntrySource {
    Uia,
    Ax,
    AtSpi,
    SecureInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryReason {
    Unsupported,
    AccessDenied,
    Timeout,
    QueryFailed,
    NoValue,
    FocusChanged,
    Excluded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryEvidence {
    pub window: Option<WindowIdentity>,
    pub sample: crate::control::EntryEvidenceRef,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticNode {
    pub id: u32,
    pub parent: Option<u32>,
    pub role: String,
    /// Required on the helper wire. A protected node is always a nameless leaf.
    pub protected: bool,
    pub name: Option<String>,
    pub bounds: Option<Rect>,
}

impl std::fmt::Debug for SemanticNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SemanticNode")
            .field("protected", &self.protected)
            .finish_non_exhaustive()
    }
}

/// Sampled independently of image capture. Contains no editable value or image ID.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticSnapshot {
    pub binding: SurfaceBindingRef,
    #[serde(with = "decimal")]
    pub sampled_mono_us: u64,
    #[serde(with = "decimal")]
    pub topology_revision: u64,
    pub window: WindowIdentity,
    pub nodes: Vec<SemanticNode>,
    pub truncated: bool,
}

impl std::fmt::Debug for SemanticSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SemanticSnapshot")
            .field("nodes", &self.nodes.len())
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

/// A read-only projection. IDs and the sampling time belong to one traversal.
#[derive(Serialize)]
pub struct SemanticCandidateView<'a> {
    pub view_correlation: Option<uuid::Uuid>,
    #[serde(with = "decimal")]
    pub sampled_mono_us: u64,
    pub truncated: bool,
    pub ambiguous: bool,
    pub candidates: Vec<SemanticCandidate<'a>>,
}

#[derive(Serialize)]
pub struct SemanticCandidate<'a> {
    pub id: u32,
    pub role: &'a str,
    pub name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

impl SemanticSnapshot {
    /// Recheck parent-first ancestry at the disclosure boundary, including
    /// replies from a separate host. A missing or duplicate ID breaks the path.
    pub(crate) fn unprotected_ids(&self) -> HashSet<u32> {
        let mut seen = HashSet::new();
        let mut blocked = HashSet::new();
        for node in &self.nodes {
            if !seen.insert(node.id) || node.protected {
                blocked.insert(node.id);
            }
        }
        seen.clear();
        for node in &self.nodes {
            if !blocked.contains(&node.id) && node.parent.is_none_or(|id| seen.contains(&id)) {
                seen.insert(node.id);
            }
        }
        seen
    }

    pub fn candidate_view(
        &self,
        task_reference: &str,
        view_correlation: Option<uuid::Uuid>,
    ) -> SemanticCandidateView<'_> {
        self.candidate_view_reserving(task_reference, view_correlation, 0)
    }

    pub(crate) fn candidate_view_reserving(
        &self,
        task_reference: &str,
        view_correlation: Option<uuid::Uuid>,
        extra_bytes: usize,
    ) -> SemanticCandidateView<'_> {
        const MAX_ENTRIES: usize = 12;
        const MAX_BYTES: usize = 2048;
        let visible = self.unprotected_ids();
        let reference = task_reference.trim().to_lowercase();
        let matches = self.nodes.iter().filter_map(|node| {
            if !visible.contains(&node.id) || reference.is_empty() {
                return None;
            }
            let name = node.name.as_deref()?;
            name.to_lowercase()
                .contains(&reference)
                .then_some(SemanticCandidate {
                    id: node.id,
                    role: &node.role,
                    name,
                    bounds: node.bounds,
                })
        });
        // Resolve ambiguity before either limit can hide the second match.
        let ambiguous = matches.clone().nth(1).is_some();
        let mut view = SemanticCandidateView {
            view_correlation,
            sampled_mono_us: self.sampled_mono_us,
            truncated: self.truncated,
            ambiguous,
            candidates: Vec::new(),
        };
        // Count the envelope, escaped JSON strings and separators in UTF-8.
        // Changing truncated from false to true can only shrink the envelope.
        let mut bytes = extra_bytes + serde_json::to_vec(&view).expect("candidate header").len();
        for candidate in matches {
            if view.candidates.len() == MAX_ENTRIES {
                view.truncated = true;
                break;
            }
            let size = serde_json::to_vec(&candidate).expect("candidate").len()
                + usize::from(!view.candidates.is_empty());
            if bytes + size > MAX_BYTES {
                view.truncated = true;
                continue;
            }
            bytes += size;
            view.candidates.push(candidate);
        }
        view
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SnapshotLimits {
    pub nodes: usize,
    /// Root depth is zero.
    pub depth: usize,
    /// Total UTF-8 bytes across node roles and names.
    pub string_bytes: usize,
    pub timeout: Duration,
}

/// Fixed maximums for allowlisted background button discovery.
pub const MAX_DISCOVERY_LABELS: usize = 16;
pub const MAX_DISCOVERY_BYTES: usize = 1024;

#[cfg(windows)]
use uia::BUTTON_TIMEOUT;
#[cfg(not(windows))]
const BUTTON_TIMEOUT: Duration = STATELESS_TIMEOUT;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackgroundActionIntent {
    PressButton { application: String, label: String },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTargetBinding {
    pub application: String,
    pub pid: u32,
    pub label: String,
    pub window_id: Option<String>,
    pub element_token: String,
    pub destructive_or_ambiguous: bool,
    pub webview_interior: bool,
}

impl std::fmt::Debug for BackgroundTargetBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundTargetBinding")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundDiscovery {
    pub application: String,
    pub labels: Vec<String>,
    pub truncated: bool,
}

impl std::fmt::Debug for BackgroundDiscovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundDiscovery")
            .field("count", &self.labels.len())
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

pub(crate) fn valid_button_label(label: &str) -> bool {
    !label.is_empty()
        && label != "?"
        && label.len() <= MAX_DISCOVERY_BYTES
        && label.trim() == label
        && !label.contains(crate::config::policy::prohibited_identity_char)
        && !label.contains(['\u{200b}', '\u{2028}', '\u{2029}', '\u{feff}'])
}

impl BackgroundDiscovery {
    fn new(application: &str) -> Self {
        Self {
            application: application.to_owned(),
            labels: Vec::new(),
            truncated: false,
        }
    }

    fn add(&mut self, label: &str) {
        // Keep whole selectable names. Removing characters could change the target.
        if self.labels.len() >= MAX_DISCOVERY_LABELS || !valid_button_label(label) {
            self.truncated = true;
            return;
        }
        if !self.labels.iter().any(|s| s == label) {
            self.labels.push(label.to_owned());
            if serde_json::to_vec(self).expect("string labels").len() > MAX_DISCOVERY_BYTES {
                self.labels.pop();
                self.truncated = true;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackgroundPressOutcome {
    AppliedUnverified,
    NotDispatched,
    Uncertain,
}

fn stale_button() -> DesktopError {
    DesktopError::Preflight(crate::control::RefusalCode::StaleTarget)
}

fn web_content() -> DesktopError {
    DesktopError::Unavailable("WebView and Electron page buttons are unsupported".into())
}

impl BackgroundTargetBinding {
    fn check(&self, excluded_apps: &[String]) -> Result<(), DesktopError> {
        check_application(&self.application, excluded_apps)?;
        if self.webview_interior {
            return Err(web_content());
        }
        if self.pid == 0 || self.element_token.is_empty() || !valid_button_label(&self.label) {
            return Err(stale_button());
        }
        Ok(())
    }
}

/// Serializes the final cancellation check with native entry. Never hold
/// this lock across a platform call, including a potentially stalled press.
#[derive(Clone)]
pub struct PressFence {
    cancel: CancellationToken,
    deadline: Instant,
    state: Arc<std::sync::Mutex<PressState>>,
}

#[derive(Default)]
struct PressState {
    entered: bool,
    #[cfg(windows)]
    permit: Option<(Arc<uia::InvokePermit>, BoxFuture<'static, ()>)>,
}

struct PendingPress(PressFence);

impl Drop for PendingPress {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl PressFence {
    fn new(cancel: CancellationToken, deadline: Instant) -> Self {
        Self {
            cancel,
            deadline,
            state: Arc::default(),
        }
    }

    pub fn enter(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.entered || self.cancel.is_cancelled() || Instant::now() >= self.deadline {
            return false;
        }
        state.entered = true;
        true
    }

    fn close(&self) -> BackgroundPressOutcome {
        let state = &mut *self.state.lock().unwrap();
        #[cfg(windows)]
        if let Some((permit, _cancelled)) = state.permit.take() {
            state.entered = !permit.revoke();
        }
        self.cancel.cancel();
        if state.entered {
            BackgroundPressOutcome::Uncertain
        } else {
            BackgroundPressOutcome::NotDispatched
        }
    }
}

pub(crate) fn check_application(
    application: &str,
    excluded_apps: &[String],
) -> Result<(), DesktopError> {
    if application.trim().is_empty()
        || application.len() > 256
        || application.trim() != application
        || application.contains(['/', '*', '?'])
        || application.contains(crate::config::policy::prohibited_identity_char)
        || app_excluded(excluded_apps, || Some(application))
    {
        return Err(DesktopError::Unavailable(
            "Background application unavailable".into(),
        ));
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos", feature = "tray", feature = "wayland"))]
mod buttons {
    use super::*;

    pub(super) const MAX_NODES: usize = 512;

    pub(super) fn protected() -> DesktopError {
        DesktopError::Preflight(crate::control::RefusalCode::ProtectedEntry)
    }

    pub(super) fn multiple() -> DesktopError {
        DesktopError::Unavailable(
            "Multiple matches. Choose a unique application and button label".into(),
        )
    }

    pub(super) fn incomplete() -> DesktopError {
        DesktopError::Unavailable("Incomplete button traversal".into())
    }

    /// An exact match is usable only after a complete pass over the eligible
    /// controls. A truncated search can hide a second match.
    pub(super) struct Buttons<T> {
        discovery: BackgroundDiscovery,
        label: Option<String>,
        selected: Option<T>,
        pub(super) web: bool,
    }

    impl<T> Buttons<T> {
        pub(super) fn new(application: &str, label: Option<&str>) -> Self {
            Self {
                discovery: BackgroundDiscovery::new(application),
                label: label.map(str::to_owned),
                selected: None,
                web: false,
            }
        }

        pub(super) fn consider(&mut self, name: &str, control: T) -> Result<(), DesktopError> {
            if let Some(wanted) = &self.label {
                if wanted == name && self.selected.replace(control).is_some() {
                    return Err(multiple());
                }
            } else {
                self.discovery.add(name);
            }
            Ok(())
        }

        pub(super) fn selected(self) -> Result<T, DesktopError> {
            self.selected.ok_or_else(|| {
                if self.web {
                    web_content()
                } else {
                    DesktopError::Unavailable("No matching native button".into())
                }
            })
        }

        pub(super) fn discovery(self) -> Result<BackgroundDiscovery, DesktopError> {
            if self.web && self.discovery.labels.is_empty() {
                return Err(web_content());
            }
            Ok(self.discovery)
        }
    }
}

/// Adapters must yield during native calls, use independent workers for the
/// three operations and apply protection before returning flat snapshot nodes.
/// Check application identity before traversal. Determine protection before
/// reading a name and descend only when SnapshotBuilder::push permits it.
pub trait SemanticProvider: Send + Sync {
    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>>;
    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>>;
    fn discover_buttons<'a>(
        &'a self,
        _application: &'a str,
        _excluded_apps: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundDiscovery, DesktopError>> {
        Box::pin(async {
            Err(DesktopError::Unavailable(
                "Button discovery unavailable".into(),
            ))
        })
    }
    fn resolve_press<'a>(
        &'a self,
        _application: &'a str,
        _label: &'a str,
        _excluded_apps: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundTargetBinding, DesktopError>> {
        Box::pin(async {
            Err(DesktopError::Unavailable(
                "Background semantic action unavailable".into(),
            ))
        })
    }
    fn recheck_press<'a>(
        &'a self,
        _binding: &'a BackgroundTargetBinding,
        _excluded_apps: &'a [String],
    ) -> BoxFuture<'a, Result<(), DesktopError>> {
        Box::pin(async {
            Err(DesktopError::Unavailable(
                "Background semantic action unavailable".into(),
            ))
        })
    }
    fn press<'a>(
        &'a self,
        _binding: &'a BackgroundTargetBinding,
        _excluded_apps: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        Box::pin(async {
            Err(DesktopError::Unavailable(
                "Background semantic action unavailable".into(),
            ))
        })
    }
    /// Adapters doing any preparation inside the worker must move the
    /// fence to the last instruction before the one native invocation.
    fn press_fenced<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded_apps: &'a [String],
        fence: PressFence,
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        Box::pin(async move {
            if !fence.enter() {
                return Ok(BackgroundPressOutcome::NotDispatched);
            }
            self.press(binding, excluded_apps).await
        })
    }
}

/// Use the native application identifier, never the window title or a substring.
/// The probe is lazy so the default policy adds no platform calls.
pub fn app_excluded<S: AsRef<str>>(
    excluded_apps: &[String],
    identify: impl FnOnce() -> Option<S>,
) -> bool {
    if excluded_apps.is_empty() {
        return false;
    }
    let Some(app) = identify() else {
        return true;
    };
    excluded_identity(EntryPlatform::default(), excluded_apps, app.as_ref())
}

/// A platform-specific capture probe can also run on a different test host.
pub fn excluded_identity(platform: EntryPlatform, excluded_apps: &[String], id: &str) -> bool {
    let id = id.trim();
    id.is_empty()
        || id.contains(crate::config::policy::prohibited_identity_char)
        || excluded_apps.iter().any(|rule| {
            let rule = rule.trim();
            matches_app(platform, rule, id)
                // Existing privacy exclusions also cover differently cased
                // aliases (e.g. AT-SPI names). Never use aliases for a grant.
                || (platform != EntryPlatform::Windows && rule.eq_ignore_ascii_case(id))
        })
}

// A helper may be opened independently of the capture driver. Apply both
// the desktop's policy and any stricter exclusions supplied by its caller.
fn snapshot_privacy(excluded: &[String]) -> Result<Arc<PrivacyConfig>, DesktopError> {
    #[cfg(any(windows, target_os = "macos", feature = "tray", feature = "wayland"))]
    let privacy = super::driver::semantic_privacy()
        .ok_or_else(|| DesktopError::Unavailable("Ambiguous observation policy".into()))?;
    #[cfg(not(any(windows, target_os = "macos", feature = "tray", feature = "wayland")))]
    let privacy = Arc::new(PrivacyConfig::default());
    if excluded.is_empty() || excluded == privacy.excluded_apps {
        return Ok(privacy);
    }
    let restrictions = BoundariesConfig {
        private_apps: excluded.to_vec(),
        ..Default::default()
    };
    Ok(Arc::new(
        effective_visibility(&privacy, &restrictions).privacy,
    ))
}

/// Parent-first traversal. Only non-protected nodes can become parents.
/// Adapters should check the budget before each native call and never request
/// an editable value, even when a provider offers one as a name fallback.
pub struct SnapshotBuilder {
    snapshot: SemanticSnapshot,
    limits: SnapshotLimits,
    started: Instant,
    depths: HashMap<u32, Option<usize>>,
}

impl SnapshotBuilder {
    /// Sample independently of visual capture using a local monotonic origin.
    pub fn new(
        binding: SurfaceBindingRef,
        topology_revision: u64,
        window: WindowIdentity,
        excluded_apps: &[String],
        limits: SnapshotLimits,
        clock_origin: Instant,
    ) -> Result<Self, DesktopError> {
        let started = Instant::now();
        let sample = SemanticSnapshot {
            binding,
            topology_revision,
            sampled_mono_us: started.duration_since(clock_origin).as_micros() as u64,
            window,
            nodes: Vec::new(),
            truncated: false,
        };
        Self::begin(sample, excluded_apps, limits, started)
    }

    fn begin(
        snapshot: SemanticSnapshot,
        excluded_apps: &[String],
        limits: SnapshotLimits,
        started: Instant,
    ) -> Result<Self, DesktopError> {
        if snapshot
            .window
            .app
            .as_deref()
            .is_some_and(super::driver::semantic_protected)
            || app_excluded(excluded_apps, || snapshot.window.app.as_deref())
        {
            return Err(DesktopError::Unavailable("Application excluded".into()));
        }
        Ok(Self {
            snapshot,
            limits,
            started,
            depths: HashMap::new(),
        })
    }

    pub fn can_continue(&mut self) -> bool {
        if self.started.elapsed() >= self.limits.timeout
            || self.snapshot.nodes.len() >= self.limits.nodes
            || self.limits.string_bytes == 0
        {
            self.snapshot.truncated = true;
            return false;
        }
        true
    }

    /// Returns whether the adapter may descend into this node. A protected
    /// control keeps only its structural metadata, even if a name was supplied.
    pub fn push(&mut self, mut node: SemanticNode, state: EntryState) -> bool {
        node.protected |= state == EntryState::Protected;
        self.push_flat(node)
    }

    fn push_flat(&mut self, mut node: SemanticNode) -> bool {
        if !self.can_continue() || self.depths.contains_key(&node.id) {
            return false;
        }
        let depth = match node.parent {
            None => 0,
            Some(id) => match self.depths.get(&id) {
                Some(Some(depth)) => depth + 1,
                _ => return false,
            },
        };
        if depth > self.limits.depth {
            self.snapshot.truncated = true;
            return false;
        }
        let protected = node.protected;
        if protected {
            node.name = None;
        }
        for text in std::iter::once(&mut node.role).chain(&mut node.name) {
            if text.len() > self.limits.string_bytes {
                let mut end = self.limits.string_bytes;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                // Do not retain the oversized provider allocation.
                *text = text[..end].to_owned();
                self.snapshot.truncated = true;
            }
            self.limits.string_bytes -= text.len();
        }
        self.depths.insert(node.id, (!protected).then_some(depth));
        self.snapshot.nodes.push(node);
        if !protected && depth == self.limits.depth {
            self.snapshot.truncated = true;
            return false;
        }
        self.can_continue() && !protected
    }

    pub fn finish(mut self) -> SemanticSnapshot {
        self.snapshot.truncated |= self.started.elapsed() >= self.limits.timeout;
        self.snapshot
    }
}

/// A crash or hang disables just the affected operation. A successful probe
/// resets the delay. No provider state, credentials or request data are kept.
#[derive(Default)]
pub struct RestartBackoff {
    retry_at: Option<Instant>,
    failures: u32,
}

impl RestartBackoff {
    pub fn ready(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|retry| now >= retry)
    }

    pub fn failed(&mut self, now: Instant) {
        // From one stateless deadline up to four seconds.
        self.retry_at = Some(now + STATELESS_TIMEOUT * (1 << self.failures));
        self.failures = (self.failures + 1).min(4);
    }

    pub fn healthy(&mut self) {
        *self = Self::default();
    }
}

/// A separate slot and restart schedule per operation. Never queue an entry
/// check behind a traversal or hold an Owner lock while the adapter runs.
#[derive(Default)]
struct Capacity(Arc<Mutex<RestartBackoff>>);

impl Capacity {
    fn reserve(&self) -> Result<tokio::sync::OwnedMutexGuard<RestartBackoff>, DesktopError> {
        let slot = self
            .0
            .clone()
            .try_lock_owned()
            .map_err(|_| DesktopError::Unavailable("Semantic helper busy".into()))?;
        if !slot.ready(Instant::now()) {
            return Err(DesktopError::Unavailable(
                "Semantic helper restarting".into(),
            ));
        }
        Ok(slot)
    }

    async fn run<'a, T>(
        &self,
        timeout: Duration,
        query: impl FnOnce() -> BoxFuture<'a, Result<T, DesktopError>>,
    ) -> Result<T, DesktopError> {
        let mut health = self.reserve()?;
        match tokio::time::timeout(timeout, query()).await {
            Ok(Ok(result)) => {
                health.healthy();
                Ok(result)
            }
            Ok(Err(error)) => {
                if matches!(error, DesktopError::Backend(_)) {
                    health.failed(Instant::now());
                }
                Err(error)
            }
            Err(_) => {
                health.failed(Instant::now());
                Err(DesktopError::Unavailable(
                    "Semantic helper timed out".into(),
                ))
            }
        }
    }
}

pub struct SemanticCoordinator {
    provider: Arc<dyn SemanticProvider>,
    traversal: Capacity,
    entry: Capacity,
    action: Capacity,
}

impl SemanticCoordinator {
    pub fn new(provider: Arc<dyn SemanticProvider>) -> Self {
        Self {
            provider,
            traversal: Capacity::default(),
            entry: Capacity::default(),
            action: Capacity::default(),
        }
    }

    fn press_worker(
        &self,
        binding: &BackgroundTargetBinding,
        excluded_apps: &[String],
        fence: PressFence,
    ) -> Result<
        impl Future<Output = Result<BackgroundPressOutcome, DesktopError>> + Send + 'static + use<>,
        DesktopError,
    > {
        binding.check(excluded_apps)?;
        let mut slot = self.action.reserve()?;
        let provider = self.provider.clone();
        let binding = binding.clone();
        let excluded = excluded_apps.to_vec();
        Ok(async move {
            let result = provider.press_fenced(&binding, &excluded, fence).await;
            if matches!(result, Err(DesktopError::Backend(_))) {
                slot.failed(Instant::now());
            } else {
                slot.healthy();
            }
            result
        })
    }

    pub(crate) async fn press_cancellable(
        &self,
        binding: &BackgroundTargetBinding,
        excluded_apps: &[String],
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Result<BackgroundPressOutcome, DesktopError> {
        use BackgroundPressOutcome::{NotDispatched, Uncertain};
        let deadline = deadline.min(Instant::now() + BUTTON_TIMEOUT);
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Ok(NotDispatched);
        }
        let fence = PressFence::new(cancel.child_token(), deadline);
        let _on_drop = PendingPress(fence.clone());
        // Cancellation detaches the worker. Only its exit frees the slot.
        let job = tokio::spawn(self.press_worker(binding, excluded_apps, fence.clone())?);
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(fence.close()),
            _ = tokio::time::sleep_until(deadline) => return Ok(fence.close()),
            result = job => result,
        };
        let interrupted = fence.close();
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Ok(interrupted);
        }
        match result {
            Ok(Err(DesktopError::Backend(_) | DesktopError::Cancelled))
                if interrupted == Uncertain =>
            {
                Ok(Uncertain)
            }
            Ok(result) => result,
            Err(_) => Ok(interrupted),
        }
    }

    /// Only image requests return None to continue on the visual path.
    /// A semantic-only failure is terminal. No image, ID or ACK is produced.
    pub async fn semantic_only(
        &self,
        include_image: bool,
        binding: SurfaceBinding,
        topology_revision: u64,
        excluded_apps: &[String],
        limits: SnapshotLimits,
    ) -> Result<Option<SemanticSnapshot>, DesktopError> {
        if include_image {
            return Ok(None);
        }
        if binding.kind != SurfaceKind::Native {
            return Err(DesktopError::Unavailable(
                "Native semantics unavailable".into(),
            ));
        }
        self.snapshot(binding.reference, topology_revision, excluded_apps, limits)
            .await
            .map(Some)
    }
}

impl SemanticProvider for SemanticCoordinator {
    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        Box::pin(async move {
            let started = Instant::now();
            let privacy = snapshot_privacy(excluded_apps)?;
            let mut sample = self
                .traversal
                .run(limits.timeout, || {
                    self.provider.snapshot(
                        binding,
                        topology_revision,
                        &privacy.excluded_apps,
                        limits,
                    )
                })
                .await?;
            if sample.binding != binding
                || sample.topology_revision != topology_revision
                || snapshot_privacy(excluded_apps)? != privacy
            {
                return Err(DesktopError::Unavailable("Semantic binding changed".into()));
            }
            // Recheck the returned identity and limits at the helper boundary.
            // Keep the native sampling time, never stamp completion as sampling.
            let nodes = std::mem::take(&mut sample.nodes);
            let mut builder =
                SnapshotBuilder::begin(sample, &privacy.excluded_apps, limits, started)?;
            for node in nodes {
                if !builder.can_continue() {
                    break;
                }
                // A flattened helper reply can still contain a forbidden name
                // or descendants. Never downgrade a marker during revalidation.
                builder.push_flat(node);
            }
            Ok(builder.finish())
        })
    }

    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        Box::pin(
            self.entry
                .run(STATELESS_TIMEOUT, || self.provider.focused_entry()),
        )
    }

    fn discover_buttons<'a>(
        &'a self,
        application: &'a str,
        excluded_apps: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundDiscovery, DesktopError>> {
        Box::pin(async move {
            check_application(application, excluded_apps)?;
            let reply = self
                .action
                .run(BUTTON_TIMEOUT, || {
                    self.provider.discover_buttons(application, excluded_apps)
                })
                .await?;
            if !matches_app(EntryPlatform::default(), application, &reply.application) {
                return Err(stale_button());
            }
            let mut discovery = BackgroundDiscovery::new(application);
            discovery.truncated = reply.truncated;
            for label in reply.labels {
                if discovery.labels.len() == MAX_DISCOVERY_LABELS {
                    discovery.truncated = true;
                    break;
                }
                discovery.add(&label);
            }
            Ok(discovery)
        })
    }

    fn resolve_press<'a>(
        &'a self,
        application: &'a str,
        label: &'a str,
        excluded_apps: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundTargetBinding, DesktopError>> {
        Box::pin(async move {
            check_application(application, excluded_apps)?;
            if !valid_button_label(label) {
                return Err(DesktopError::InvalidInput("Invalid button label".into()));
            }
            let binding = self
                .action
                .run(BUTTON_TIMEOUT, || {
                    self.provider
                        .resolve_press(application, label, excluded_apps)
                })
                .await?;
            binding.check(excluded_apps)?;
            if !matches_app(EntryPlatform::default(), application, &binding.application)
                || binding.label != label
            {
                return Err(stale_button());
            }
            Ok(binding)
        })
    }

    fn recheck_press<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded_apps: &'a [String],
    ) -> BoxFuture<'a, Result<(), DesktopError>> {
        Box::pin(async move {
            binding.check(excluded_apps)?;
            self.action
                .run(BUTTON_TIMEOUT, || {
                    self.provider.recheck_press(binding, excluded_apps)
                })
                .await
        })
    }

    fn press<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded_apps: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        Box::pin(self.press_cancellable(
            binding,
            excluded_apps,
            CancellationToken::new(),
            Instant::now() + BUTTON_TIMEOUT,
        ))
    }

    fn press_fenced<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded_apps: &'a [String],
        fence: PressFence,
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        // Wrapping a platform coordinator must preserve the caller's fence.
        Box::pin(async move { self.press_worker(binding, excluded_apps, fence)?.await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::EntryEvidenceRef;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BINDING: SurfaceBindingRef = SurfaceBindingRef {
        surface_id: 7,
        binding_generation: 3,
    };
    const LIMITS: SnapshotLimits = SnapshotLimits {
        nodes: 8,
        depth: 4,
        string_bytes: 128,
        timeout: STATELESS_TIMEOUT,
    };

    fn window(app: Option<&str>) -> WindowIdentity {
        WindowIdentity {
            id: "42".into(),
            app: app.map(str::to_owned),
            process_id: Some(1),
            lifetime: None,
        }
    }

    fn builder(limits: SnapshotLimits) -> SnapshotBuilder {
        SnapshotBuilder::new(
            BINDING,
            8,
            window(Some("editor")),
            &[],
            limits,
            Instant::now() - Duration::from_millis(5),
        )
        .unwrap()
    }

    fn node(id: u32, parent: Option<u32>, name: &str) -> SemanticNode {
        SemanticNode {
            id,
            parent,
            role: "text".into(),
            protected: false,
            name: Some(name.into()),
            bounds: None,
        }
    }

    #[test]
    fn candidate_view_filters_before_matching_and_preserves_traversal_ids() {
        let mut sample = builder(LIMITS).finish();
        sample.nodes = vec![
            SemanticNode {
                protected: true,
                ..node(2, None, "save password")
            },
            node(3, Some(2), "save value"),
            node(4, Some(3), "save child"),
            node(5, Some(77), "save orphan"),
            node(9, None, "Tasks"),
            node(15, Some(9), "Save as"),
            node(16, Some(9), "Cancel"),
        ];
        let hint = uuid::Uuid::new_v4();
        let view = sample.candidate_view(" SAVE ", Some(hint));
        assert_eq!(
            serde_json::to_value(&view).unwrap(),
            serde_json::json!({
                "view_correlation": hint, "sampled_mono_us": sample.sampled_mono_us.to_string(),
                "truncated": false, "ambiguous": false,
                "candidates":[{"id":15,"role":"text","name":"Save as"}]
            })
        );
        sample.truncated = true;
        let empty = sample.candidate_view("missing", None);
        assert!(empty.truncated && !empty.ambiguous && empty.candidates.is_empty());
    }

    #[test]
    fn candidate_view_counts_the_envelope_escaped_bytes_and_hidden_matches() {
        let mut sample = builder(LIMITS).finish();
        let hint = Some(uuid::Uuid::new_v4());
        let label = "保存\"\\\n".repeat(100);
        sample.nodes = vec![node(33, None, &label), node(47, None, &label)];
        let view = sample.candidate_view("保存", hint);
        assert!(view.truncated && view.ambiguous);
        assert_eq!(view.candidates.len(), 1);
        assert_eq!(view.candidates[0].name, label);
        assert!(serde_json::to_vec(&view).unwrap().len() <= 2048);

        sample.nodes = (10..23).map(|id| node(id, None, "保存")).collect();
        let view = sample.candidate_view("保存", hint);
        assert!(view.truncated && view.ambiguous);
        assert_eq!(view.candidates.len(), 12);
        assert_eq!(view.candidates[11].id, 21);
        sample.nodes.truncate(1);
        let size = serde_json::to_vec(&sample.candidate_view("保存", hint))
            .unwrap()
            .len();
        sample.nodes[0]
            .name
            .as_mut()
            .unwrap()
            .push_str(&"x".repeat(2048 - size));
        assert_eq!(
            serde_json::to_vec(&sample.candidate_view("保存", hint))
                .unwrap()
                .len(),
            2048
        );
        sample.nodes[0].name.as_mut().unwrap().push('x');
        let view = sample.candidate_view("保存", hint);
        assert!(view.truncated && view.candidates.is_empty());
    }

    #[test]
    fn bounds_nodes_depth_and_utf8_across_the_tree() {
        let mut tree = builder(SnapshotLimits { nodes: 1, ..LIMITS });
        tree.push(node(1, None, "first"), EntryState::Clear);
        assert!(!tree.push(node(2, None, "second"), EntryState::Clear));
        let snapshot = tree.finish();
        assert!(snapshot.truncated);
        assert_eq!(snapshot.nodes.len(), 1);

        let mut tree = builder(SnapshotLimits { depth: 1, ..LIMITS });
        assert!(tree.push(node(1, None, "root"), EntryState::Clear));
        assert!(!tree.push(node(2, Some(1), "child"), EntryState::Clear));
        assert!(!tree.push(node(3, Some(2), "hidden"), EntryState::Clear));
        let snapshot = tree.finish();
        assert!(snapshot.truncated);
        assert_eq!(snapshot.nodes.len(), 2);

        let mut tree = builder(SnapshotLimits {
            string_bytes: 13,
            ..LIMITS
        });
        tree.push(node(1, None, "a"), EntryState::Clear);
        tree.push(node(2, Some(1), "中文"), EntryState::Clear);
        let snapshot = tree.finish();
        assert!(snapshot.truncated);
        assert_eq!(snapshot.nodes[1].name.as_deref(), Some("中"));
    }

    #[tokio::test(start_paused = true)]
    async fn time_budget_returns_only_earlier_nodes() {
        let mut tree = builder(LIMITS);
        tree.push(node(1, None, "first"), EntryState::Clear);
        tokio::time::advance(LIMITS.timeout).await;
        assert!(!tree.push(node(2, None, "late"), EntryState::Clear));
        let snapshot = tree.finish();
        assert_eq!(snapshot.sampled_mono_us, 5000);
        assert!(snapshot.truncated);
        assert_eq!(snapshot.nodes.len(), 1);
    }

    #[test]
    fn protected_subtree_is_suppressed_even_if_traversal_continues() {
        let mut tree = builder(LIMITS);
        tree.push(node(1, None, "form"), EntryState::Clear);
        assert!(!tree.push(node(2, Some(1), "protected name"), EntryState::Protected));
        assert!(!tree.push(node(3, Some(2), "editable value"), EntryState::Clear));
        assert!(!tree.push(node(4, Some(3), "descendant"), EntryState::Clear));
        tree.push(node(5, Some(1), "submit"), EntryState::Clear);
        let snapshot = tree.finish();
        assert_eq!(snapshot.nodes.len(), 3);
        assert!(snapshot.nodes[1].protected);
        assert_eq!(snapshot.nodes[1].name, None);
        assert_eq!(snapshot.nodes[2].name.as_deref(), Some("submit"));
        let wire = serde_json::to_string(&snapshot).unwrap();
        for forbidden in [
            "protected name",
            "editable value",
            "descendant",
            "\"value\"",
        ] {
            assert!(!wire.contains(forbidden));
        }
    }

    #[test]
    fn app_filter_is_lazy_exact_and_fails_closed() {
        assert!(!app_excluded::<String>(&[], || panic!("unnecessary probe")));
        let excluded = [" Com.Example.Editor ".into()];
        for app in [None, Some("  "), Some("com.example.EDITOR")] {
            assert!(app_excluded(&excluded, || app));
            assert!(matches!(
                SnapshotBuilder::new(BINDING, 8, window(app), &excluded, LIMITS, Instant::now()),
                Err(DesktopError::Unavailable(_))
            ));
        }
        assert!(!app_excluded(&excluded, || Some("com.example.editor.pro")));
    }

    #[test]
    fn windows_private_apps_cover_the_same_semantic_and_capture_identities() {
        use super::super::{AppCoverage, win32_plan::window_coverage};
        let source = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        for (rule, app, excluded) in [
            ("Editor", "Editor.exe", true),
            ("EDITOR.EXE", "editor", true),
            ("Editor", r#""C:\Apps\EDITOR.ExE""#, true),
            ("Editor", "OtherEditor.exe", false),
            ("Editor", "Editor.exe.exe", false),
            (
                "Editor",
                r"{12345678-1234-1234-1234-123456789abc}\Editor.exe",
                false,
            ),
        ] {
            let policy = effective_visibility(
                &PrivacyConfig::default(),
                &BoundariesConfig {
                    private_apps: vec![rule.into()],
                    ..Default::default()
                },
            );
            let apps = &policy.privacy.excluded_apps;
            assert_eq!(
                excluded_identity(EntryPlatform::Windows, apps, app),
                excluded
            );
            assert_eq!(
                window_coverage(source, Some(source), apps, || Some(app.into())),
                if excluded {
                    AppCoverage::Excluded
                } else {
                    AppCoverage::Covered
                }
            );
        }
        for platform in [EntryPlatform::MacOs, EntryPlatform::Linux] {
            assert!(!excluded_identity(
                platform,
                &["Editor".into()],
                "Editor.exe"
            ));
        }
    }

    #[derive(Default)]
    struct Provider {
        sample: Option<SemanticSnapshot>,
        calls: AtomicUsize,
        ready: tokio::sync::Notify,
        proceed: tokio::sync::Notify,
        entered: tokio::sync::Notify,
        finish: tokio::sync::Notify,
        presses: AtomicUsize,
    }

    impl SemanticProvider for Provider {
        fn press_fenced<'a>(
            &'a self,
            _: &'a BackgroundTargetBinding,
            _: &'a [String],
            fence: PressFence,
        ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
            Box::pin(async move {
                self.ready.notify_one();
                self.proceed.notified().await;
                if !fence.enter() {
                    return Ok(BackgroundPressOutcome::NotDispatched);
                }
                self.presses.fetch_add(1, Ordering::Relaxed);
                self.entered.notify_one();
                self.finish.notified().await;
                Ok(BackgroundPressOutcome::AppliedUnverified)
            })
        }

        fn snapshot<'a>(
            &'a self,
            _: SurfaceBindingRef,
            _: u64,
            _: &'a [String],
            _: SnapshotLimits,
        ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                match &self.sample {
                    Some(snapshot) => Ok(snapshot.clone()),
                    None => std::future::pending().await,
                }
            })
        }

        fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
            Box::pin(async {
                Ok(EntryEvidence {
                    window: Some(window(Some("editor"))),
                    sample: EntryEvidenceRef {
                        sampled_mono_us: 7,
                        source: EntrySource::AtSpi,
                        state: EntryState::Protected,
                        reason: None,
                    },
                })
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn helper_boundary_rechecks_marked_nodes_and_descendants() {
        let mut sample = builder(LIMITS).finish();
        let mut protected = node(1, None, "secret");
        protected.protected = true;
        sample.nodes = vec![protected, node(2, Some(1), "child")];
        let bytes = rmp_serde::to_vec(&sample).unwrap();
        let coordinator = SemanticCoordinator::new(Arc::new(Provider {
            sample: Some(rmp_serde::from_slice(&bytes).unwrap()),
            ..Default::default()
        }));
        let sample = coordinator.snapshot(BINDING, 8, &[], LIMITS).await.unwrap();
        assert_eq!(sample.nodes.len(), 1);
        assert!(sample.nodes[0].protected);
        assert!(sample.nodes[0].name.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn traversal_cannot_block_entry_or_queue_restarts() {
        let provider = Arc::new(Provider::default());
        let coordinator = SemanticCoordinator::new(provider.clone());
        let mut stalled = coordinator.snapshot(BINDING, 8, &[], LIMITS);
        assert!(futures::poll!(&mut stalled).is_pending());
        assert!(coordinator.snapshot(BINDING, 8, &[], LIMITS).await.is_err());
        assert_eq!(
            coordinator.focused_entry().await.unwrap().sample.state,
            EntryState::Protected
        );
        assert!(matches!(stalled.await, Err(DesktopError::Unavailable(_))));
        assert!(coordinator.snapshot(BINDING, 8, &[], LIMITS).await.is_err());
        assert_eq!(provider.calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            coordinator.focused_entry().await.unwrap().sample.state,
            EntryState::Protected
        );
        tokio::time::advance(STATELESS_TIMEOUT).await;
        assert!(coordinator.snapshot(BINDING, 8, &[], LIMITS).await.is_err());
        assert_eq!(provider.calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn semantic_only_preserves_sampling_and_refuses_unusable_results() {
        let mut tree = builder(LIMITS);
        tree.push(node(1, None, "first"), EntryState::Clear);
        tree.push(node(2, None, "second"), EntryState::Clear);
        let provider = Arc::new(Provider {
            sample: Some(tree.finish()),
            ..Provider::default()
        });
        let coordinator = SemanticCoordinator::new(provider.clone());
        let native = SurfaceBinding {
            reference: BINDING,
            kind: SurfaceKind::Native,
        };
        let external = SurfaceBinding {
            kind: SurfaceKind::ExternalCapture,
            ..native
        };
        assert!(
            coordinator
                .semantic_only(true, native, 8, &[], LIMITS)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            coordinator
                .semantic_only(false, external, 8, &[], LIMITS)
                .await
                .is_err()
        );
        assert_eq!(provider.calls.load(Ordering::Relaxed), 0);
        let sample = coordinator
            .semantic_only(false, native, 8, &[], SnapshotLimits { nodes: 1, ..LIMITS })
            .await
            .unwrap()
            .unwrap();
        assert!(sample.truncated);
        assert_eq!(sample.nodes.len(), 1);
        assert_eq!(sample.binding, BINDING);
        assert_eq!(sample.topology_revision, 8);
        assert_eq!(sample.sampled_mono_us, 5000);
        let wire = serde_json::to_string(&sample).unwrap();
        assert!(
            !wire.contains("image") && !wire.contains("observation_id") && !wire.contains("pixels")
        );
        assert!(
            coordinator
                .semantic_only(false, native, 8, &["Editor".into()], LIMITS)
                .await
                .is_err()
        );
        let changed = SurfaceBindingRef {
            binding_generation: 4,
            ..BINDING
        };
        assert!(coordinator.snapshot(changed, 8, &[], LIMITS).await.is_err());
    }

    #[test]
    fn discovery_omits_unsafe_and_oversized_labels_without_exposing_them_in_debug() {
        let mut discovery = BackgroundDiscovery::new("player");
        for label in ["", " ", "?", "fake\nconfirm", "\u{202e}hidden", "Pause"] {
            discovery.add(label);
        }
        assert_eq!(discovery.labels, ["Pause"]);
        for i in 0..50 {
            discovery.add(&format!("{i}{}", "界".repeat(48)));
        }
        assert!(discovery.truncated);
        assert!(discovery.labels.len() > 1);
        assert!(discovery.labels.iter().map(String::len).sum::<usize>() <= MAX_DISCOVERY_BYTES);
        assert!(!format!("{discovery:?}").contains("Pause"));
        let mut discovery = BackgroundDiscovery::new("player");
        for i in 0..50 {
            discovery.add(&format!("Track {i}"));
        }
        assert_eq!(discovery.labels.len(), MAX_DISCOVERY_LABELS);
        assert!(discovery.truncated);
    }

    fn button() -> BackgroundTargetBinding {
        BackgroundTargetBinding {
            application: "player".into(),
            pid: 5,
            label: "Pause".into(),
            window_id: Some("42".into()),
            element_token: "button:1".into(),
            destructive_or_ambiguous: false,
            webview_interior: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn press_cancellation_fences_native_entry_without_blocking_other_slots() {
        use BackgroundPressOutcome::*;
        for (after_entry, expected) in [(false, NotDispatched), (true, Uncertain)] {
            let provider = Arc::new(Provider {
                sample: Some(builder(LIMITS).finish()),
                ..Default::default()
            });
            let coordinator = SemanticCoordinator::new(provider.clone());
            let cancel = CancellationToken::new();
            let binding = button();
            let operation = coordinator.press_cancellable(
                &binding,
                &[],
                cancel.clone(),
                Instant::now() + STATELESS_TIMEOUT,
            );
            tokio::pin!(operation);
            assert!(futures::poll!(&mut operation).is_pending());
            provider.ready.notified().await;
            if after_entry {
                provider.proceed.notify_one();
                provider.entered.notified().await;
            }
            let at = Instant::now();
            cancel.cancel();
            assert_eq!(operation.await.unwrap(), expected);
            assert!(coordinator.press(&binding, &[]).await.is_err());
            assert!(coordinator.snapshot(BINDING, 8, &[], LIMITS).await.is_ok());
            assert_eq!(
                coordinator.focused_entry().await.unwrap().sample.state,
                EntryState::Protected
            );
            assert!(at.elapsed() <= Duration::from_millis(100));
            if after_entry {
                provider.finish.notify_one();
            } else {
                provider.proceed.notify_one();
            }
            tokio::task::yield_now().await;
            assert_eq!(
                provider.presses.load(Ordering::Relaxed),
                usize::from(after_entry)
            );
            provider.proceed.notify_one();
            provider.finish.notify_one();
            assert_eq!(
                coordinator.press(&binding, &[]).await.unwrap(),
                AppliedUnverified
            );
        }
    }

    #[test]
    fn a_closed_fence_refuses_late_and_duplicate_entries() {
        let token = CancellationToken::new();
        let fence = PressFence::new(token.clone(), Instant::now() + STATELESS_TIMEOUT);
        assert!(fence.enter());
        assert!(!fence.enter());
        assert_eq!(fence.close(), BackgroundPressOutcome::Uncertain);
        let cancelled = PressFence::new(token, Instant::now() + STATELESS_TIMEOUT);
        assert_eq!(cancelled.close(), BackgroundPressOutcome::NotDispatched);
        assert!(!cancelled.enter());
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_press_retains_capacity_and_shares_the_native_fence_with_wrapped_providers() {
        for started in [false, true] {
            let provider = Arc::new(Provider::default());
            let inner = Arc::new(SemanticCoordinator::new(provider.clone()));
            let outer = SemanticCoordinator::new(inner.clone());
            let binding = button();
            if started {
                provider.proceed.notify_one();
            }
            let outcome = outer.press(&binding, &[]).await.unwrap();
            assert_eq!(
                outcome,
                if started {
                    BackgroundPressOutcome::Uncertain
                } else {
                    BackgroundPressOutcome::NotDispatched
                }
            );
            assert!(outer.press(&binding, &[]).await.is_err());
            assert!(inner.press(&binding, &[]).await.is_err());
            provider.proceed.notify_one();
            provider.finish.notify_one();
            tokio::task::yield_now().await;
            assert_eq!(
                provider.presses.load(Ordering::Relaxed),
                usize::from(started)
            );
        }
    }

    #[test]
    fn restart_delay_grows_caps_and_resets_after_success() {
        let mut health = RestartBackoff::default();
        let mut now = Instant::now();
        for ms in [250, 500, 1000, 2000, 4000, 4000] {
            assert!(health.ready(now));
            health.failed(now);
            now += Duration::from_millis(ms);
            assert!(!health.ready(now - Duration::from_millis(1)));
        }
        health.healthy();
        health.failed(now);
        assert!(health.ready(now + STATELESS_TIMEOUT));
    }
}
