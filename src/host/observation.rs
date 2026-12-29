//! Compare the exact viewport before JPEG quantization, independently of FrameGate.
use image::{DynamicImage, RgbaImage, imageops};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU64, Ordering},
};
use xxhash_rust::xxh3::{xxh3_64, xxh3_128};

use super::{
    ClientId, DeliveredView, ExternalReply, HostCapabilities, HostError, HostObservation,
    LocalHost, ObservationAccess, ObserveToken,
};
use crate::{
    control::{ControlError, ControlHandle, ProtectionState},
    desktop::{
        CaptureRequest, EntryEvidence, EntryPlatform, MonitorInfo, Observation, ObservationRef,
        Rect, TextEntryEvidence, ViewId, WindowIdentity, WindowInfo, matches_app,
        semantic::{self, SemanticCoordinator, SemanticProvider, SemanticSnapshot, SnapshotLimits},
    },
    surface::{AdmissionStamp, SurfaceBindingRef, SurfaceKind},
};

#[cfg(any(all(test, unix), target_os = "macos"))]
use crate::{
    desktop::semantic::ocr,
    host::{ExternalHost, ExternalRequest, ObserveResult},
};
#[cfg(any(all(test, unix), target_os = "macos"))]
use tokio::time::{Instant, timeout_at};

/// A missing identity can only be isolated for the current uninterrupted
/// focus. Known windows retain their own protection across focus changes.
#[derive(Default)]
pub(crate) struct ProtectionLedger {
    pub(crate) targets: Vec<(SurfaceBindingRef, Option<WindowIdentity>, ProtectionState)>,
    pub(crate) foreground: Option<(SurfaceBindingRef, WindowIdentity)>,
    pub(crate) focus_generation: u64,
    pub(crate) revision: u64,
}

// Owner retains just the current client observation. A crop may borrow its
// pixels while resident, but must never extend the lifetime of the raster pool.
#[derive(Debug)]
struct ClientImage {
    client: ClientId,
    source: ObservationRef,
    access: ObservationAccess,
    admission: AdmissionStamp,
    #[cfg(any(all(test, unix), target_os = "macos"))]
    view_id: ViewId,
    captured_at: tokio::time::Instant,
    frame: Weak<RgbaImage>,
    monitors: Vec<MonitorInfo>,
    active_window: Option<WindowInfo>,
    token: ObserveToken,
}

impl ClientImage {
    fn retained(&self, source: ObservationRef, roi: Rect) -> Result<Observation, HostError> {
        if self.source != source {
            return Err(HostError::Invalid("stale_context".into()));
        }
        let bounds = self.token.bounds;
        if !bounds.contains(roi.x, roi.y)
            || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
            || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
        {
            return Err(ControlError::InvalidRoi {
                monitor_id: self.token.monitor_id.clone(),
                bounds,
            }
            .into());
        }
        Ok(Observation {
            observation_id: source.observation_id.get(),
            captured_at: self.captured_at,
            bounds,
            frame: self
                .frame
                .upgrade()
                .ok_or_else(|| HostError::Unavailable("observation_expired".into()))?,
            monitors: self.monitors.clone(),
            active_window: self.active_window.clone(),
            pointer: self.token.pointer,
        })
    }
}

struct SessionProvider {
    visibility_revision: u64,
    session_id: String,
    coordinator: Option<Arc<SemanticCoordinator>>,
}

/// Windows semantic snapshots run in a supervised UIA helper and walk the UIA
/// tree. On real multi-monitor desktops that walk can exceed the 250 ms
/// stateless probe budget (measured 250-300 ms for an 89-node tree), so the
/// read is killed before it can answer. Keep it bounded, but give Windows
/// enough headroom to finish; other platforms keep the 250 ms bound.
#[cfg(windows)]
const SEMANTIC_SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);
#[cfg(not(windows))]
const SEMANTIC_SNAPSHOT_TIMEOUT: std::time::Duration = crate::subprocess::STATELESS_TIMEOUT;

pub(crate) struct SemanticSource {
    pub client: ClientId,
    pub access: ObservationAccess,
    coordinator: Arc<SemanticCoordinator>,
}

pub(crate) fn snapshot_limits() -> SnapshotLimits {
    SnapshotLimits {
        nodes: 256,
        depth: 16,
        string_bytes: 16 * 1024,
        timeout: SEMANTIC_SNAPSHOT_TIMEOUT,
    }
}

impl SemanticSource {
    pub async fn snapshot(&self) -> Result<SemanticSnapshot, crate::desktop::DesktopError> {
        self.coordinator
            .semantic_only(
                false,
                self.access.binding,
                self.access.topology_revision,
                &self.access.excluded_apps,
                snapshot_limits(),
            )
            .await?
            .ok_or_else(|| {
                crate::desktop::DesktopError::Unavailable("semantic_only unavailable".into())
            })
    }
}

#[derive(Default)]
pub(super) struct Observations {
    pub(super) desktop: Option<Arc<dyn crate::desktop::DesktopBackend>>,
    provider: Mutex<Option<SessionProvider>>,
    native: Option<Arc<dyn SemanticProvider>>,
    latest: Mutex<Option<ClientImage>>,
    next_view: AtomicU64,
    // Installed on an opted-in host only. The writer sets the optional OCR
    // field on this very image, never on the retained source or ObserveToken.
    #[cfg(any(all(test, unix), target_os = "macos"))]
    pub(super) native_ocr: Option<fn(&mut HostObservation, ocr::Ocr)>,
    #[cfg(any(all(test, unix), target_os = "macos"))]
    instance: std::sync::OnceLock<uuid::Uuid>,
}

impl std::fmt::Debug for Observations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observations").finish_non_exhaustive()
    }
}

impl Observations {
    pub(super) fn new(native: Option<Arc<dyn SemanticProvider>>, native_ocr: bool) -> Self {
        #[cfg(not(any(all(test, unix), target_os = "macos")))]
        let _ = native_ocr;
        Self {
            native,
            #[cfg(any(all(test, unix), target_os = "macos"))]
            native_ocr: native_ocr.then_some(|frame, rows| frame.ocr = Some(rows)),
            ..Self::default()
        }
    }

    pub(super) fn cropped_source(&self, client: ClientId) -> Option<ObservationRef> {
        let latest = self.latest.lock().unwrap();
        let view = latest.as_ref()?;
        (view.client == client && view.token.roi.is_some_and(|roi| roi != view.token.bounds))
            .then_some(view.source)
    }

    fn provider(&self, access: &ObservationAccess) -> Option<Arc<SemanticCoordinator>> {
        if access.binding.kind != SurfaceKind::Native {
            return None;
        }
        let mut slot = self.provider.lock().unwrap();
        if slot.as_ref().is_none_or(|p| {
            p.session_id != access.session_id || p.visibility_revision != access.visibility_revision
        }) {
            *slot = Some(SessionProvider {
                visibility_revision: access.visibility_revision,
                session_id: access.session_id.clone(),
                coordinator: self
                    .native
                    .clone()
                    .map(SemanticCoordinator::new)
                    .or_else(|| semantic::platform(access.clock_origin))
                    .map(Arc::new),
            });
        }
        slot.as_ref()?.coordinator.clone()
    }

    pub(super) async fn negotiate(&self, control: &ControlHandle, caps: &mut HostCapabilities) {
        if caps.operations.observe
            && let Ok(access) = control.observation_access(caps.client_scope).await
        {
            #[cfg(any(all(test, unix), target_os = "macos"))]
            let _ = self.instance.set(caps.instance_id);
            caps.operations.visibility_revision = Some(access.visibility_revision);
            caps.operations.crop =
                access.binding.kind != SurfaceKind::Native || access.excluded_apps.is_empty();
            caps.operations.semantic_only = self.provider(&access).is_some();
        }
    }

    pub(super) async fn semantic(
        &self,
        control: &ControlHandle,
        client: ClientId,
    ) -> Result<ExternalReply, HostError> {
        let access = control.observation_access(client).await?;
        let unavailable = || HostError::Unavailable("semantic_only unavailable".into());
        let coordinator = self.provider(&access).ok_or_else(unavailable)?;
        let source = SemanticSource {
            client,
            access,
            coordinator,
        };
        let snapshot = source.snapshot().await.map_err(|_| unavailable())?;
        control.publish_semantic(source, snapshot.clone()).await?;
        Ok(ExternalReply::Semantic(snapshot))
    }

    fn admit(
        &self,
        control: &ControlHandle,
        access: &ObservationAccess,
        foreground: Option<&WindowIdentity>,
        entry: Option<&EntryEvidence>,
    ) -> Result<AdmissionStamp, HostError> {
        let trusted = ProtectionLedger::trusted_source(self.desktop.as_deref());
        let stamp = control
            .image_admission(access, foreground, entry, trusted)
            .ok_or_else(|| {
                self.latest.lock().unwrap().take();
                HostError::Unavailable("protected_entry".into())
            })?;
        if foreground.and_then(|w| w.app.as_ref()).is_some_and(|app| {
            access
                .excluded_apps
                .iter()
                .any(|rule| matches_app(EntryPlatform::default(), rule, app))
        }) {
            self.latest.lock().unwrap().take();
            return Err(HostError::Unavailable("policy_denied".into()));
        }
        if *control.handoff_isolation().borrow()
            || self.desktop.as_ref().is_some_and(|d| {
                d.binding() != access.binding
                    || d.visibility_revision() != access.visibility_revision
            })
        {
            return Err(HostError::Unavailable("stale_context".into()));
        }
        Ok(stamp)
    }

    async fn check_image(
        &self,
        control: &ControlHandle,
        access: &ObservationAccess,
        expected: Option<&WindowIdentity>,
        ocr: bool,
    ) -> Result<AdmissionStamp, HostError> {
        let desktop = self.desktop.as_deref();
        if access.binding.kind != SurfaceKind::Native {
            return self.admit(control, access, expected, None);
        }
        // OCR adds a semantic check. It must never bypass a native positive
        // or clear a latch after a failed native probe on the same capture.
        let native = if let Some(desktop) = desktop {
            TextEntryEvidence::probe(desktop, access.clock_origin).await
        } else {
            None
        };
        let mut expected = expected;
        let entry = if (ocr || desktop.is_none())
            && let Some(provider) = self.provider(access)
        {
            if desktop.is_some() {
                let window = native.as_ref().and_then(|entry| entry.window.as_ref());
                self.admit(control, access, expected.or(window), native.as_ref())?;
                if expected.is_some() && window.is_some() && expected != window {
                    return Err(HostError::Unavailable("stale_context".into()));
                }
                expected = expected.or(window);
            }
            provider.focused_entry().await.ok()
        } else {
            native
        };
        let sampled = entry
            .as_ref()
            .filter(|e| e.sample.source == ProtectionLedger::trusted_source(desktop))
            .and_then(|e| e.window.as_ref());
        // Without a local desktop, WindowInfo lacks process and lifetime.
        // Preserve the full native identity when the visible fields agree.
        let matched = match (expected, sampled) {
            (Some(frame), Some(probe)) if desktop.is_some() => frame == probe,
            (Some(frame), Some(probe)) => frame.id == probe.id && frame.app == probe.app,
            _ => true,
        };
        let foreground = if matched {
            sampled.or(expected)
        } else {
            expected
        };
        let stamp = self.admit(control, access, foreground, entry.as_ref())?;
        if !matched {
            return Err(HostError::Unavailable("stale_context".into()));
        }
        Ok(stamp)
    }

    pub(super) async fn image(
        &self,
        host: &LocalHost,
        client: ClientId,
        mut request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<u64>,
        source: Option<ObservationRef>,
    ) -> Result<ExternalReply, HostError> {
        if matches!(request.max_size, Some((0, _) | (_, 0)))
            || request
                .monitor_id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
            || roi.is_some_and(|r| r.width == 0 || r.height == 0)
        {
            return Err(HostError::Invalid("Invalid capture region or size".into()));
        }
        let control = host.control();
        let access = control.observation_access(client).await?;
        #[cfg(any(all(test, unix), target_os = "macos"))]
        let ocr_enabled = self.native_ocr.is_some()
            && access.binding.kind == SurfaceKind::Native
            && access.excluded_apps.is_empty();
        #[cfg(not(any(all(test, unix), target_os = "macos")))]
        let ocr_enabled = false;
        let mut isolation = control.handoff_isolation();
        if *isolation.borrow_and_update() {
            return Err(HostError::Unavailable("stale_context".into()));
        }
        // Probe before touching a retained raster or requesting new pixels.
        let admission = self
            .check_image(control, &access, None, ocr_enabled)
            .await?;
        if control.observation_access(client).await? != access
            || !control.image_admission_current(admission)
            || isolation.has_changed().unwrap_or(true)
        {
            return Err(HostError::Unavailable("stale_context".into()));
        }
        let (retained, since) = {
            let latest = self.latest.lock().unwrap();
            let view = latest
                .as_ref()
                .filter(|v| v.client == client && v.access == access && v.admission == admission);
            if let (Some(source), Some(roi)) = (source, roi) {
                // Only fresh native captures can re-prove app coverage.
                if access.binding.kind == SurfaceKind::Native && !access.excluded_apps.is_empty() {
                    return Err(HostError::Unavailable(
                        "Crop requires a fresh observation".into(),
                    ));
                }
                let view = view.ok_or_else(|| HostError::Invalid("stale_context".into()))?;
                request.monitor_id.clone_from(&view.token.monitor_id);
                (Some(view.retained(source, roi)?), None)
            } else {
                let token = view
                    .filter(|v| Some(v.source.observation_id.get()) == since)
                    .map(|v| v.token.clone());
                (None, token)
            }
        };
        // Forward only the client's explicit full-display maximum. Fresh ROIs,
        // OCR and adapter region seams need the original source until render.
        let size_at_delivery = (access.binding.kind != SurfaceKind::Native || ocr_enabled)
            && roi.is_none()
            && request.max_size.is_some();
        let obs = match retained {
            Some(obs) => obs,
            None => {
                let mut capture = request.clone();
                if size_at_delivery || roi.is_some() {
                    capture.max_size = None;
                }
                host.capture(capture, roi).await?
            }
        };
        let foreground = match &self.desktop {
            Some(desktop) => desktop.window_identity(&obs),
            None => obs.active_window.as_ref().map(WindowIdentity::from),
        };
        // Do not even hash the viewport if protection changed during capture.
        if self
            .check_image(control, &access, foreground.as_ref(), ocr_enabled)
            .await?
            != admission
            || isolation.has_changed().unwrap_or(true)
        {
            return Err(HostError::Unavailable("stale_context".into()));
        }
        let render_roi = if size_at_delivery {
            Some(obs.bounds)
        } else {
            roi
        };
        let (result, token, raster) = host
            .render(
                obs.clone(),
                request,
                render_roi,
                since,
                access.visibility_revision,
            )
            .await?;
        if self
            .check_image(control, &access, foreground.as_ref(), ocr_enabled)
            .await?
            != admission
        {
            return Err(HostError::Unavailable("stale_context".into()));
        }
        let current = control.observation_access(client).await?;
        if current.visibility_revision != access.visibility_revision
            || current.generation_id != access.generation_id
            || current.binding != access.binding
            || current.session_id != access.session_id
            || (source.is_some() && current != access)
            || isolation.has_changed().unwrap_or(true)
        {
            return Err(HostError::Unavailable("stale_context".into()));
        }
        let delivered = DeliveredView {
            visibility_revision: current.visibility_revision,
            view_id: ViewId(self.next_view.fetch_add(1, Ordering::Relaxed) + 1),
            roi: roi.unwrap_or(obs.bounds),
            raster,
        };
        let viewport = control
            .delivered_view(client, obs.observation_id, Some(delivered))
            .await?;
        *self.latest.lock().unwrap() = Some(ClientImage {
            client,
            source: viewport.source,
            access: current.clone(),
            admission,
            #[cfg(any(all(test, unix), target_os = "macos"))]
            view_id: viewport.view_id,
            captured_at: obs.captured_at,
            frame: Arc::downgrade(&obs.frame),
            monitors: obs.monitors,
            active_window: obs.active_window,
            token,
        });
        #[cfg(any(all(test, unix), target_os = "macos"))]
        let mut result = result;
        #[cfg(any(all(test, unix), target_os = "macos"))]
        if ocr_enabled
            && current == access
            && let Some(attach) = self.native_ocr
            && let Some(&instance_id) = self.instance.get()
            && let ObserveResult::Full(frame) = &mut result
            && viewport.delivered_raster == raster
            && viewport.source_raster == obs.frame.dimensions()
        {
            // Cover authorization, recognition and attachment. IPC/MCP hold
            // their own delivery guards through the last byte of the reply.
            let _delivery = control
                .image_responses
                .try_read()
                .map_err(|_| HostError::Unavailable("stale_context".into()))?;
            let image = ocr::Image {
                client,
                instance_id,
                access: &access,
                viewport: &viewport,
                frame,
                roi: delivered.roi,
                crop: crop_bounds(&obs.frame, obs.bounds, delivered.roi),
                captured_at: obs.captured_at,
            };
            let rows = self.recognize(control, &image).await?;
            // Recognition can time out or return no rows. Recheck the image
            // even on those paths before making the JPEG available.
            if self
                .check_image(control, &current, foreground.as_ref(), true)
                .await?
                != admission
            {
                return Err(HostError::Unavailable("stale_context".into()));
            }
            if let Some(rows) = rows {
                attach(frame, rows);
            }
        }
        if control.observation_access(client).await? != current
            || isolation.has_changed().unwrap_or(true)
            || !control.image_admission_current(admission)
        {
            self.latest.lock().unwrap().take();
            return Err(HostError::Unavailable("stale_context".into()));
        }
        Ok(ExternalReply::Image { result, viewport })
    }

    #[cfg(any(all(test, unix), target_os = "macos"))]
    async fn recognize(
        &self,
        control: &ControlHandle,
        image: &ocr::Image<'_>,
    ) -> Result<Option<ocr::Ocr>, HostError> {
        let deadline = Instant::now() + ocr::BUDGET;
        let stale = || HostError::Unavailable("stale_context".into());
        let mut isolation = control.handoff_isolation();
        if *isolation.borrow_and_update() {
            return Err(stale());
        }
        let rows = tokio::select! {
            biased;
            _ = isolation.changed() => return Err(stale()),
            result = timeout_at(deadline, self.vision_rows(control, image, deadline)) => {
                result.ok().flatten()
            }
        };
        // Even timeout/failure must not let an old image escape after a reset
        // or registration retirement. The writer retires the whole image reply.
        if control.observation_access(image.client).await? != *image.access
            || isolation.has_changed().unwrap_or(true)
        {
            return Err(stale());
        }
        Ok(rows.filter(|_| Instant::now() < deadline && self.is_current(image)))
    }

    #[cfg(any(all(test, unix), target_os = "macos"))]
    fn is_current(&self, image: &ocr::Image<'_>) -> bool {
        self.latest.lock().unwrap().as_ref().is_some_and(|view| {
            view.client == image.client
                && view.source == image.viewport.source
                && view.view_id == image.viewport.view_id
                && view.access == *image.access
        })
    }

    #[cfg(any(all(test, unix), target_os = "macos"))]
    async fn vision_rows(
        &self,
        control: &ControlHandle,
        image: &ocr::Image<'_>,
        deadline: Instant,
    ) -> Option<ocr::Ocr> {
        let provider = self.provider(image.access)?;
        let client = image.client;
        let current = async || {
            let ExternalReply::Registered(caps) = control
                .request(ExternalRequest::Capabilities { client })
                .await
                .ok()?
            else {
                return None;
            };
            let access = control.observation_access(client).await.ok()?;
            (image.matches(&caps, &access) && self.is_current(image)).then_some(())
        };
        current().await?;
        // Neither query publishes semantic authority or captures a frame.
        let entry = provider.focused_entry().await.ok()?;
        self.admit(control, image.access, entry.window.as_ref(), Some(&entry))
            .ok()?;
        let snapshot = provider
            .snapshot(
                image.access.binding.reference,
                image.access.topology_revision,
                &[],
                SnapshotLimits {
                    nodes: 256,
                    depth: 16,
                    string_bytes: 16 * 1024,
                    timeout: SEMANTIC_SNAPSHOT_TIMEOUT
                        .min(deadline.saturating_duration_since(Instant::now())),
                },
            )
            .await
            .ok()?;
        if !image.eligible(&snapshot, &entry) {
            return None;
        }
        current().await?;
        let rows = ocr::recognize(image, deadline, control.image_responses.clone()).await?;
        // A new positive clearance is required after recognition. A failed or
        // protected entry never reaches the helper and is never retried.
        let after = provider.focused_entry().await.ok()?;
        self.admit(control, image.access, Some(&snapshot.window), Some(&after))
            .ok()?;
        current().await?;
        image.clear(&after, &snapshot.window).then_some(rows)
    }
}

impl ObserveToken {
    pub(super) fn from_frame(
        obs: &Observation,
        request: CaptureRequest,
        roi: Option<Rect>,
        viewport: &RgbaImage,
        visibility_revision: u64,
    ) -> Self {
        // Named fields disambiguate optional metadata. Hash the two raster sizes
        // too: identical bytes can represent differently shaped images.
        let topology = rmp_serde::to_vec_named(&(
            &obs.monitors,
            obs.frame.dimensions(),
            viewport.dimensions(),
        ))
        .expect("monitor metadata is serializable");
        Self {
            monitor_id: request.monitor_id,
            bounds: obs.bounds,
            visibility_revision,
            topology_hash: xxh3_64(&topology),
            roi,
            max_size: request.max_size,
            active_window_key: obs.active_window.as_ref().map(|window| {
                let bytes =
                    rmp_serde::to_vec_named(window).expect("window metadata is serializable");
                format!("{:032x}", xxh3_128(&bytes))
            }),
            pointer: obs.pointer,
            raw_digest: xxh3_128(viewport.as_raw()),
        }
    }
}

// IPC v2's full observation has only a JPEG and desktop metadata. A private
// APP15 segment after JFIF keeps it a decodable JPEG and the server stateless.
// Only differential reads emit this segment. Never send it on to the model.
const TAG: &[u8] = b"DeskDive\x01";
const MAX_TOKEN: usize = 1024;

fn after_jfif(jpeg: &[u8]) -> Option<usize> {
    jpeg.starts_with(&[0xff, 0xd8, 0xff, 0xe0]).then_some(())?;
    Some(4 + usize::from(u16::from_be_bytes(jpeg.get(4..6)?.try_into().ok()?)))
}

impl HostObservation {
    pub(super) fn attach_token(&mut self, token: &ObserveToken) -> Result<(), HostError> {
        let bytes =
            rmp_serde::to_vec_named(token).map_err(|e| HostError::Unavailable(e.to_string()))?;
        if bytes.len() > MAX_TOKEN {
            return Ok(());
        }
        let at = after_jfif(&self.image).expect("JPEG encoder writes JFIF");
        let len = (2 + TAG.len() + bytes.len()) as u16;
        let marker = [0xff, 0xef]
            .into_iter()
            .chain(len.to_be_bytes())
            .chain(TAG.iter().copied())
            .chain(bytes);
        self.image.splice(at..at, marker);
        Ok(())
    }

    /// Recover the comparison key, leaving just the original JPEG. Legacy
    /// observations have no key and must be treated as full images.
    pub fn take_observe_token(&mut self) -> Option<ObserveToken> {
        let at = after_jfif(&self.image)?;
        let segment = self.image.get(at..)?.strip_prefix(&[0xff, 0xef])?;
        let len = usize::from(u16::from_be_bytes(segment.get(..2)?.try_into().ok()?));
        let bytes = segment.get(2..len)?.strip_prefix(TAG)?;
        if bytes.len() > MAX_TOKEN {
            return None;
        }
        let token = rmp_serde::from_slice(bytes).ok()?;
        self.image.drain(at..at + 2 + len);
        Some(token)
    }
}

// Source bounds are virtual pixels. Some capture backends return a smaller
// raster, so project the two edges separately and include partial pixels.
fn crop_bounds(frame: &RgbaImage, bounds: Rect, roi: Rect) -> Rect {
    let axis = |offset: u32, extent: u32, source: u32, pixels: u32| {
        let scale = |n| u64::from(n) * u64::from(pixels);
        let start = scale(offset) / u64::from(source);
        let end = scale(offset + extent).div_ceil(u64::from(source));
        (start as u32, (end - start) as u32)
    };
    let (x, width) = axis(
        roi.x.abs_diff(bounds.x),
        roi.width,
        bounds.width,
        frame.width(),
    );
    let (y, height) = axis(
        roi.y.abs_diff(bounds.y),
        roi.height,
        bounds.height,
        frame.height(),
    );
    Rect {
        x: x as i32,
        y: y as i32,
        width,
        height,
    }
}

pub(super) fn crop(
    frame: &RgbaImage,
    bounds: Rect,
    roi: Rect,
    max_size: Option<(u32, u32)>,
) -> RgbaImage {
    let Rect {
        x,
        y,
        width,
        height,
    } = crop_bounds(frame, bounds, roi);
    let cropped = imageops::crop_imm(frame, x as u32, y as u32, width, height).to_image();
    if let Some((w, h)) = max_size
        && (width > w || height > h)
    {
        return DynamicImage::ImageRgba8(cropped)
            .resize(w, h, imageops::FilterType::Triangle)
            .into_rgba8();
    }
    cropped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{
            DesktopError, EntryEvidence, EntryState, SemanticSnapshot, WindowIdentity,
            semantic::SemanticProvider,
        },
        host::{ExternalHost, ExternalRequest, local::test_host},
        surface::{SurfaceBinding, SurfaceBindingRef, SurfaceKind},
    };
    use futures::future::BoxFuture;
    use tokio::sync::Notify;

    struct EntryProbe(Mutex<std::collections::VecDeque<EntryEvidence>>);

    impl SemanticProvider for EntryProbe {
        fn snapshot<'a>(
            &'a self,
            _: SurfaceBindingRef,
            _: u64,
            _: &'a [String],
            _: SnapshotLimits,
        ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
            panic!("image protection must not request a tree")
        }

        fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
            let entry = self.0.lock().unwrap().pop_front().unwrap();
            Box::pin(async move { Ok(entry) })
        }
    }

    fn entry(state: EntryState, sampled_mono_us: u64) -> EntryEvidence {
        EntryEvidence {
            window: Some(WindowIdentity {
                id: "fake".into(),
                app: Some("Fake".into()),
                process_id: None,
                lifetime: None,
            }),
            sample: crate::control::EntryEvidenceRef {
                source: ProtectionLedger::trusted_source(None),
                state,
                reason: None,
                sampled_mono_us,
            },
        }
    }

    #[tokio::test]
    async fn image_accepts_a_trusted_process_id_missing_from_the_captured_window() {
        let (host, desktop) = test_host().await;
        let mut clear = entry(EntryState::Clear, 10);
        clear.window.as_mut().unwrap().process_id = Some(42);
        let probe = Arc::new(EntryProbe(Mutex::new(vec![clear; 3].into())));
        let host = host.with_semantic_provider(probe.clone());
        let ExternalReply::Registered(caps) =
            host.request(ExternalRequest::RegisterClient).await.unwrap()
        else {
            panic!("registration")
        };
        let reply = host
            .request(ExternalRequest::Observe {
                client: caps.client_scope,
                include_image: true,
                monitor_id: None,
                roi: None,
                max_size: None,
                since_observation_id: None,
                full_desktop: false,
            })
            .await
            .unwrap();
        assert!(matches!(reply, ExternalReply::Image { .. }));
        assert!(probe.0.lock().unwrap().is_empty());
        assert_eq!(desktop.observation_metadata().len(), 1);
        assert_eq!(host.jpeg_encodes(), 1);
        host.control().stop().await.unwrap();
    }

    #[tokio::test]
    async fn protection_denies_before_capture_and_before_delivery_even_after_timeout() {
        let (host, desktop) = test_host().await;
        let control = host.control();
        let ExternalReply::Registered(caps) = control
            .request(ExternalRequest::RegisterClient)
            .await
            .unwrap()
        else {
            panic!("registration")
        };
        let probe = Arc::new(EntryProbe(Mutex::new(
            [
                entry(EntryState::Protected, 10),
                entry(EntryState::Unavailable, 11),
                entry(EntryState::Clear, 10),
                entry(EntryState::Clear, 12),
                entry(EntryState::Protected, 13),
                entry(EntryState::Clear, 14),
                entry(EntryState::Clear, 15),
                entry(EntryState::Protected, 16),
                entry(EntryState::Unavailable, 17),
            ]
            .into(),
        )));
        let state = Observations::new(Some(probe), false);
        let read = || {
            state.image(
                &host,
                caps.client_scope,
                Default::default(),
                None,
                None,
                None,
            )
        };
        for _ in 0..3 {
            assert!(read().await.is_err());
            assert!(desktop.observation_metadata().is_empty());
        }
        assert!(read().await.is_err());
        assert_eq!(desktop.observation_metadata().len(), 1);
        assert_eq!(host.jpeg_encodes(), 0);
        assert!(read().await.is_err());
        assert!(read().await.is_err());
        assert_eq!(desktop.observation_metadata().len(), 2);
        assert_eq!(host.jpeg_encodes(), 1);
        assert!(state.latest.lock().unwrap().is_none());
        #[cfg(unix)]
        {
            // Losing native focus cannot let an OCR clear lift the prior latch.
            desktop.set_active_window(None);
            let clear = Arc::new(EntryProbe(Mutex::new(
                [entry(EntryState::Clear, 18)].into(),
            )));
            let mut ocr = Observations::new(Some(clear.clone()), true);
            ocr.desktop = Some(desktop.clone());
            assert!(
                ocr.image(
                    &host,
                    caps.client_scope,
                    Default::default(),
                    None,
                    None,
                    None
                )
                .await
                .is_err()
            );
            assert_eq!(clear.0.lock().unwrap().len(), 1);
            assert_eq!(desktop.observation_metadata().len(), 2);
            assert_eq!(host.jpeg_encodes(), 1);
        }
        control.stop().await.unwrap();
    }

    #[derive(Default)]
    struct Provider {
        started: Notify,
        finish: Notify,
    }

    impl SemanticProvider for Provider {
        fn snapshot<'a>(
            &'a self,
            binding: SurfaceBindingRef,
            topology_revision: u64,
            _: &'a [String],
            _: SnapshotLimits,
        ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
            Box::pin(async move {
                self.started.notify_one();
                self.finish.notified().await;
                Ok(SemanticSnapshot {
                    binding,
                    sampled_mono_us: 42,
                    topology_revision,
                    window: WindowIdentity {
                        id: "w".into(),
                        app: Some("editor".into()),
                        process_id: None,
                        lifetime: None,
                    },
                    nodes: vec![],
                    truncated: false,
                })
            })
        }

        fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
            panic!("snapshot must not consume the entry slot")
        }
    }

    #[tokio::test]
    async fn snapshot_rechecks_registration_and_never_delivers_a_frame() {
        let (host, desktop) = test_host().await;
        let control = host.control();
        let ExternalReply::Registered(mut caps) = control
            .request(ExternalRequest::RegisterClient)
            .await
            .unwrap()
        else {
            panic!()
        };
        let client = caps.client_scope;
        let provider = Arc::new(Provider::default());
        let state = Observations::default();
        *state.provider.lock().unwrap() = Some(SessionProvider {
            visibility_revision: control
                .observation_access(client)
                .await
                .unwrap()
                .visibility_revision,
            session_id: control.status().await.unwrap().session_id,
            coordinator: Some(Arc::new(SemanticCoordinator::new(provider.clone()))),
        });
        state.negotiate(control, &mut caps).await;
        assert!(caps.operations.semantic_only);
        provider.finish.notify_one();
        let value = serde_json::to_value(state.semantic(control, client).await.unwrap()).unwrap();
        assert_eq!(value["semantic"]["sampled_mono_us"], "42");
        for key in ["clock_origin", "excluded_apps", "observation_id", "image"] {
            assert!(!value.to_string().contains(key));
        }
        provider.started.notified().await;
        let (reply, ()) = tokio::join!(state.semantic(control, client), async {
            provider.started.notified().await;
            control
                .request(ExternalRequest::RetireClient { client })
                .await
                .unwrap();
            provider.finish.notify_one();
        });
        assert!(reply.is_err());
        assert!(desktop.observations().is_empty());
        assert_eq!(host.jpeg_encodes(), 0);
        control.stop().await.unwrap();
    }

    struct TimeoutProvider(Mutex<Option<std::time::Duration>>);

    #[cfg(unix)]
    #[tokio::test]
    async fn opt_in_ocr_does_not_recapture_or_publish_on_retirement() {
        use crate::desktop::{EntrySource, EntryState};
        use std::time::Duration;
        struct Probe(Notify);
        impl SemanticProvider for Probe {
            fn snapshot<'a>(
                &'a self,
                _: SurfaceBindingRef,
                _: u64,
                _: &'a [String],
                _: SnapshotLimits,
            ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
                Box::pin(async {
                    self.0.notify_one();
                    std::future::pending().await
                })
            }

            fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
                Box::pin(async {
                    Ok(EntryEvidence {
                        window: None,
                        sample: crate::control::EntryEvidenceRef {
                            source: EntrySource::Ax,
                            state: EntryState::Unavailable,
                            sampled_mono_us: 0,
                            reason: None,
                        },
                    })
                })
            }
        }
        let (host, desktop) = test_host().await;
        let control = host.control();
        let ExternalReply::Registered(mut caps) = control
            .request(ExternalRequest::RegisterClient)
            .await
            .unwrap()
        else {
            panic!("registration")
        };
        let probe = Arc::new(Probe(Notify::new()));
        let mut state = Observations::new(Some(probe.clone()), true);
        state.native_ocr = Some(|_, _| panic!("no late attachment"));
        state.negotiate(control, &mut caps).await;
        let client = caps.client_scope;
        let read = || {
            state.image(
                &host,
                client,
                CaptureRequest {
                    monitor_id: None,
                    max_size: Some((40, 30)),
                    full_desktop: false,
                },
                None,
                None,
                None,
            )
        };
        let (result, ()) = tokio::join!(read(), async {
            tokio::time::timeout(Duration::from_secs(2), probe.0.notified())
                .await
                .unwrap();
            assert!(control.image_responses.try_write().is_err());
            control
                .request(ExternalRequest::RetireClient { client })
                .await
                .unwrap();
        });
        assert!(result.is_err());
        assert!(control.image_responses.try_write().is_ok());
        let history = desktop.observation_metadata();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].frame_size, (80, 60));
        assert_eq!(host.jpeg_encodes(), 1);
        control.stop().await.unwrap();
    }

    impl SemanticProvider for TimeoutProvider {
        fn snapshot<'a>(
            &'a self,
            binding: SurfaceBindingRef,
            topology_revision: u64,
            _: &'a [String],
            limits: SnapshotLimits,
        ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
            *self.0.lock().unwrap() = Some(limits.timeout);
            Box::pin(async move {
                Ok(SemanticSnapshot {
                    binding,
                    sampled_mono_us: 42,
                    topology_revision,
                    window: WindowIdentity {
                        id: "w".into(),
                        app: Some("editor".into()),
                        process_id: None,
                        lifetime: None,
                    },
                    nodes: vec![],
                    truncated: false,
                })
            })
        }

        fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
            panic!("snapshot must not consume the entry slot")
        }
    }

    #[tokio::test]
    async fn snapshot_budget_covers_a_slow_windows_uia_walk() {
        let provider = Arc::new(TimeoutProvider(Mutex::new(None)));
        let source = SemanticSource {
            client: ClientId(uuid::Uuid::nil()),
            access: ObservationAccess {
                session_id: "session".into(),
                binding: SurfaceBinding {
                    reference: SurfaceBindingRef {
                        surface_id: 7,
                        binding_generation: 3,
                    },
                    kind: SurfaceKind::Native,
                },
                clock_origin: tokio::time::Instant::now(),
                generation_id: 1,
                topology_revision: 0,
                visibility_revision: 0,
                excluded_apps: Vec::new(),
            },
            coordinator: Arc::new(SemanticCoordinator::new(provider.clone())),
        };
        source.snapshot().await.unwrap();
        let timeout = provider.0.lock().unwrap().unwrap();
        assert_eq!(timeout, SEMANTIC_SNAPSHOT_TIMEOUT);
        #[cfg(windows)]
        assert!(timeout >= std::time::Duration::from_millis(1500));
        #[cfg(not(windows))]
        assert_eq!(timeout, crate::subprocess::STATELESS_TIMEOUT);
    }
}
