//! Compact frame metadata and local verification contracts.

use crate::{
    config::VisualHistoryFormat,
    desktop::{
        CaptureRequest, DesktopBackend, DesktopError, MonitorInfo, Observation, ObservationRef,
        Receipt, Rect, WindowInfo,
    },
    host::SubmitOptions,
    models::FrameView,
    surface::{AdmissionStamp, SurfaceBindingRef, SurfaceKind},
};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::time::Instant;
use zeroize::Zeroize;

pub const GRID_WIDTH: usize = 256;
pub const GRID_HEIGHT: usize = 160;
const TILE_SIZE: usize = 16;
type Tiles<T> = [[T; GRID_WIDTH / TILE_SIZE]; GRID_HEIGHT / TILE_SIZE];
pub type TileMotion = Tiles<f32>;
type TileColors = Tiles<[u16; 3]>;

/// Whether every pixel is black. Alpha is ignored because captures are normally
/// opaque even when nothing was drawn.
pub fn is_blank(frame: &image::RgbaImage) -> bool {
    frame.pixels().all(|p| p[0] | p[1] | p[2] == 0)
}

#[derive(Clone, PartialEq, Eq)]
pub struct FrameSignature {
    /// Row-major luminance, one byte per cell.
    pub luma: Box<[u8; GRID_WIDTH * GRID_HEIGHT]>,
    pub digest: u64,
}

/// Dirty bounds use the same virtual desktop pixels as the source observation.
pub type DirtyRect = Rect;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsDelta {
    pub focus_changed: bool,
    pub title_changed: bool,
    pub geometry_changed: bool,
}

impl OsDelta {
    pub(crate) fn between(
        before: Option<&WindowInfo>,
        after: Option<&WindowInfo>,
        geometry_changed: bool,
    ) -> Self {
        Self {
            focus_changed: before.map(|w| (&w.id, &w.app)) != after.map(|w| (&w.id, &w.app)),
            title_changed: before.map(|w| &w.title) != after.map(|w| &w.title),
            geometry_changed: geometry_changed
                || before.and_then(|w| w.bounds) != after.and_then(|w| w.bounds),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoiComparison {
    MeaningfulChange,
    CursorFlickerOnly,
    Unchanged,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDecision {
    pub reason: FrameReason,
    pub send_frame: bool,
    pub dirty_rect: Option<DirtyRect>,
    pub os_delta: OsDelta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameReason {
    Initial,
    Uncompared,
    ContentChanged,
    GeometryChanged,
    MonitorChanged,
    FocusChanged,
    Unchanged,
}

/// Local adapter acknowledgement, never a tool argument. Only an unchanged
/// capture can reuse an earlier upload. Failed uploads do not qualify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameDelivery {
    Sent(u64),
    Unchanged {
        observation_id: u64,
        last_sent_observation_id: u64,
    },
}

/// A stream may alias its latest offered frame to the last successful upload.
/// Review captures and MCP observations are never offered through this path.
#[derive(Default)]
pub(crate) struct TransmittedObservations {
    tracking: bool,
    offered: Option<(u64, Rect, u64)>,
    sent: Option<(u64, Rect, u64)>,
    unchanged: Option<u64>,
}

impl TransmittedObservations {
    /// A new socket needs a fresh upload acknowledgement, but may resend the
    /// frame already offered to this stream without another desktop capture.
    pub fn begin_epoch(&mut self, latest: Option<&Observation>, scene_revision: u64) {
        if self.offered.is_none()
            && let Some(frame) = latest
        {
            self.offer(frame, scene_revision);
        }
        self.tracking = true;
        self.sent = None;
        self.unchanged = None;
    }

    pub fn offer(&mut self, frame: &Observation, scene_revision: u64) {
        let next = (frame.observation_id, frame.bounds, scene_revision);
        if self.offered != Some(next) {
            self.offered = Some(next);
            self.unchanged = None;
        }
    }

    pub fn acknowledge(&mut self, delivery: FrameDelivery) {
        let Some((id, bounds, revision)) = self.offered else {
            return;
        };
        match delivery {
            FrameDelivery::Sent(sent) if sent == id => {
                self.tracking = true;
                self.sent = self.offered;
                self.unchanged = None;
            }
            FrameDelivery::Unchanged {
                observation_id,
                last_sent_observation_id,
            } if observation_id == id
                && self.sent == Some((last_sent_observation_id, bounds, revision)) =>
            {
                self.unchanged = Some(id);
            }
            _ => {}
        }
    }

    pub fn visible_id(&self, current: u64, revision: u64) -> Option<u64> {
        // Existing adapters without delivery acknowledgements send every frame.
        if !self.tracking {
            return Some(current);
        }
        let (id, _, sent_revision) = self.sent?;
        ((id == current || self.unchanged == Some(current)) && revision == sent_revision)
            .then_some(id)
    }
}

fn bin(i: usize, count: usize, size: u32) -> std::ops::Range<u32> {
    let edge = |n: usize| (n as u64 * u64::from(size) / count as u64) as u32;
    let start = edge(i);
    start..edge(i + 1).max(start + 1)
}

// Average each source bin once. Repeat source pixels for tiny captures.
fn sample_grid(frame: &image::RgbaImage, mut sample: impl FnMut(usize, [u64; 3], u64)) {
    let (width, height) = frame.dimensions();
    if width == 0 || height == 0 {
        return;
    }
    let raw = frame.as_raw();
    let stride = width as usize * 4;
    let x_bins: [(usize, usize); GRID_WIDTH] = std::array::from_fn(|gx| {
        let xs = bin(gx, GRID_WIDTH, width);
        (xs.start as usize, xs.end as usize)
    });
    for gy in 0..GRID_HEIGHT {
        let ys = bin(gy, GRID_HEIGHT, height);
        let y_count = ys.len() as u64;
        let mut sums = [[0u64; 3]; GRID_WIDTH];
        for y in ys {
            let row_start = y as usize * stride;
            let row = &raw[row_start..row_start + stride];
            for (sum, &(x0, x1)) in sums.iter_mut().zip(&x_bins) {
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for px in row[x0 * 4..x1 * 4].as_chunks::<4>().0 {
                    r += u32::from(px[0]);
                    g += u32::from(px[1]);
                    b += u32::from(px[2]);
                }
                sum[0] += u64::from(r);
                sum[1] += u64::from(g);
                sum[2] += u64::from(b);
            }
        }
        for (gx, (&sum, &(x0, x1))) in sums.iter().zip(&x_bins).enumerate() {
            sample(gy * GRID_WIDTH + gx, sum, (x1 - x0) as u64 * y_count);
        }
    }
}

fn bin_luma([r, g, b]: [u64; 3], count: u64) -> u8 {
    ((77 * r + 150 * g + 29 * b + 128 * count) / (256 * count)) as u8
}

/// A reference for clarification only. Every effect still requires grounding
/// on a fresh clean Observation and independent admission by Owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisualCandidate {
    pub observation: ObservationRef,
    pub captured_at: Instant,
    /// Supplied at acquisition. A binding alone cannot prove a privacy revision.
    pub admission: Option<AdmissionStamp>,
}

/// Capture before starting asynchronous reference resolution.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct VisualLookup(u64);

impl VisualLookup {
    fn next() -> Self {
        // Replacing the entire history must also invalidate outstanding work.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

struct VisualSummary {
    candidate: VisualCandidate,
    pixels: Box<[u8]>,
}

impl Drop for VisualSummary {
    fn drop(&mut self) {
        // Includes expiry, capacity eviction, explicit revocation and teardown.
        self.pixels.zeroize();
    }
}

/// One Owner-local format. Only the low-detail planes and source identity
/// survive capture. No raster handle, delivery receipt or handover projection.
pub struct EphemeralVisualHistory {
    generation: VisualLookup,
    binding: Option<SurfaceBindingRef>,
    frames: VecDeque<VisualSummary>,
    fps: usize,
    frame_bytes: usize,
}

impl EphemeralVisualHistory {
    pub const MAX_BYTES: usize = 4 * 1024 * 1024;
    pub const TTL: Duration = Duration::from_secs(5);
    const Y_SIZE: usize = GRID_WIDTH * GRID_HEIGHT;

    pub fn new(format: VisualHistoryFormat) -> Self {
        let (fps, frame_bytes) = match format {
            VisualHistoryFormat::Off => (0, 0),
            VisualHistoryFormat::Luma => (15, Self::Y_SIZE),
            VisualHistoryFormat::I420 => (12, Self::Y_SIZE * 3 / 2),
        };
        let frames = VecDeque::with_capacity(fps * Self::TTL.as_secs() as usize);
        assert!(
            size_of::<Self>() + frames.capacity() * (size_of::<VisualSummary>() + frame_bytes)
                <= Self::MAX_BYTES
        );
        Self {
            generation: VisualLookup::next(),
            binding: None,
            frames,
            fps,
            frame_bytes,
        }
    }

    /// Includes the deque's unused metadata slots and all owned plane bytes.
    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + self.frames.capacity() * size_of::<VisualSummary>()
            + self.frames.len() * self.frame_bytes
    }

    pub fn revoke_and_zeroize(&mut self) {
        self.generation = VisualLookup::next();
        self.binding = None;
        self.frames.clear();
    }

    /// Also call at the returned deadline when capture is idle.
    pub fn expire(&mut self) -> Option<Instant> {
        let now = Instant::now();
        while let Some(frame) = self.frames.front() {
            let deadline = frame.candidate.captured_at + Self::TTL;
            if deadline > now {
                return Some(deadline);
            }
            self.frames.pop_front();
        }
        None
    }

    /// Owner supplies only privacy-eligible acquisitions after publication.
    pub fn record(
        &mut self,
        binding: SurfaceBindingRef,
        view: FrameView,
        frame: &Observation,
    ) -> bool {
        self.record_frame(binding, None, view, frame)
    }

    pub fn record_admitted(
        &mut self,
        admission: AdmissionStamp,
        view: FrameView,
        frame: &Observation,
    ) -> bool {
        self.record_frame(admission.binding, Some(admission), view, frame)
    }

    fn record_frame(
        &mut self,
        binding: SurfaceBindingRef,
        admission: Option<AdmissionStamp>,
        view: FrameView,
        frame: &Observation,
    ) -> bool {
        if self.fps == 0 {
            return false;
        }
        if self.binding.is_some_and(|current| current != binding)
            || self
                .frames
                .back()
                .is_some_and(|last| last.candidate.admission != admission)
        {
            self.revoke_and_zeroize();
        }
        self.expire();
        let captured_at = frame.captured_at;
        let now = Instant::now();
        if !matches!(view, FrameView::Clean | FrameView::CleanPostPointing)
            || frame.frame.is_empty()
            || frame.bounds.width == 0
            || frame.bounds.height == 0
            || captured_at > now
            || now - captured_at >= Self::TTL
            || self.frames.back().is_some_and(|last| {
                frame.observation_id <= last.candidate.observation.observation_id.get()
                    || captured_at
                        < last.candidate.captured_at + Duration::from_secs(1) / self.fps as u32
            })
        {
            return false;
        }
        let Ok(observation_id) = frame.observation_id.try_into() else {
            return false;
        };
        self.binding = Some(binding);
        if self.frames.len() == self.fps * Self::TTL.as_secs() as usize {
            self.frames.pop_front();
        }
        let candidate = VisualCandidate {
            observation: ObservationRef {
                surface_id: binding.surface_id,
                observation_id,
            },
            captured_at,
            admission,
        };
        let mut pixels = vec![0; self.frame_bytes].into_boxed_slice();
        let (y, chroma) = pixels.split_at_mut(Self::Y_SIZE);
        let (u, v) = chroma.split_at_mut(chroma.len() / 2);
        // Full-range Y, followed for I420 by planar U and V. Average chroma
        // across each 2×2 block before rounding to a single byte.
        let mut sums = [[0i32; 2]; GRID_WIDTH / 2];
        sample_grid(&frame.frame, |i, rgb, count| {
            y[i] = bin_luma(rgb, count);
            if u.is_empty() {
                return;
            }
            let [r, g, b] = rgb.map(|c| ((c + count / 2) / count) as i32);
            let (row, col) = (i / GRID_WIDTH, i % GRID_WIDTH);
            let sum = &mut sums[col / 2];
            sum[0] += -43 * r - 85 * g + 128 * b;
            sum[1] += 128 * r - 107 * g - 21 * b;
            if row % 2 == 1 && col % 2 == 1 {
                let offset = row / 2 * (GRID_WIDTH / 2) + col / 2;
                [u[offset], v[offset]] = sum.map(|s| (128 + ((s + 512) >> 10)).clamp(0, 255) as u8);
                *sum = [0; 2];
            }
        });
        self.frames.push_back(VisualSummary { candidate, pixels });
        true
    }

    pub fn begin_lookup(&self) -> VisualLookup {
        self.generation
    }

    /// Resolve on return to Owner. If the scene changed during the timing
    /// uncertainty interval, ask for new evidence instead of choosing a frame.
    pub fn lookup(
        &mut self,
        token: VisualLookup,
        interval: std::ops::RangeInclusive<Instant>,
    ) -> Option<VisualCandidate> {
        self.expire();
        if token != self.generation || interval.is_empty() || *interval.end() > Instant::now() {
            return None;
        }
        let mut frames = self.frames.iter().rev();
        let latest = frames.find(|s| s.candidate.captured_at <= *interval.end())?;
        let mut first = latest;
        while first.candidate.captured_at > *interval.start() {
            first = frames.next()?;
            if first.pixels != latest.pixels {
                return None;
            }
        }
        Some(latest.candidate)
    }
}

impl FrameSignature {
    pub fn new(frame: &image::RgbaImage) -> Self {
        Self::sample(frame, None)
    }

    fn sample(frame: &image::RgbaImage, mut colors: Option<&mut TileColors>) -> Self {
        let mut luma = Box::new([0; GRID_WIDTH * GRID_HEIGHT]);
        sample_grid(frame, |i, rgb, count| {
            luma[i] = bin_luma(rgb, count);
            if let Some(tiles) = &mut colors {
                let tile = &mut tiles[i / GRID_WIDTH / TILE_SIZE][i % GRID_WIDTH / TILE_SIZE];
                for (sum, channel) in tile.iter_mut().zip(rgb) {
                    *sum += ((channel + count / 2) / count) as u16;
                }
            }
        });
        Self {
            digest: xxhash_rust::xxh3::xxh3_64(luma.as_slice()),
            luma,
        }
    }

    fn dirty(&self, other: &Self, bounds: Rect, raster: (u32, u32)) -> Option<Rect> {
        if self.digest == other.digest && self.luma == other.luma {
            return None;
        }
        let (mut left, mut top, mut right, mut bottom) = (GRID_WIDTH, GRID_HEIGHT, 0, 0);
        for (i, (a, b)) in self.luma.iter().zip(other.luma.iter()).enumerate() {
            if a != b {
                let (x, y) = (i % GRID_WIDTH, i / GRID_WIDTH);
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
        // Map the actual source bins, including rounding at fractional scales.
        let axis = |lo: usize, hi: usize, size: u32, cells: usize, pixels: u32| {
            let scale = |n: u32| u64::from(n) * u64::from(size);
            let first = scale(bin(lo, cells, pixels).start) / u64::from(pixels);
            let end = scale(bin(hi - 1, cells, pixels).end).div_ceil(u64::from(pixels));
            (first as u32, (end - first) as u32)
        };
        let (dx, width) = axis(left, right, bounds.width, GRID_WIDTH, raster.0);
        let (dy, height) = axis(top, bottom, bounds.height, GRID_HEIGHT, raster.1);
        Some(Rect {
            x: bounds.x.saturating_add_unsigned(dx),
            y: bounds.y.saturating_add_unsigned(dy),
            width,
            height,
        })
    }
}

struct Scene {
    id: u64,
    bounds: Rect,
    size: (u32, u32),
    monitors: Vec<MonitorInfo>,
    window: Option<WindowInfo>,
    signature: FrameSignature,
    colors: Option<Box<TileColors>>,
}

impl Drop for Scene {
    fn drop(&mut self) {
        self.signature.digest.zeroize();
        self.signature.luma.as_mut_slice().zeroize();
        if let Some(colors) = self.colors.as_deref_mut() {
            colors.zeroize();
        }
    }
}

#[derive(Default)]
pub struct FrameGate {
    color_change_detection: bool,
    admission: Option<AdmissionStamp>,
    last_sent: Option<u64>,
    committed: Option<Scene>,
    pending: Option<Scene>,
}

impl FrameGate {
    /// Discard both the upload in flight and its acknowledged baseline.
    pub fn revoke_and_zeroize(&mut self) {
        *self = Self::with_color_change_detection(self.color_change_detection);
    }

    pub fn with_color_change_detection(color_change_detection: bool) -> Self {
        Self {
            color_change_detection,
            ..Self::default()
        }
    }

    /// Only the matching upload can promote a candidate to the comparison baseline.
    pub fn mark_sent(&mut self, observation_id: u64) {
        if self.admission.is_none() {
            self.commit_upload(observation_id);
        }
    }

    /// Observation IDs can repeat across bindings. Keep the upload's original stamp.
    pub fn mark_sent_admitted(&mut self, observation_id: u64, admission: AdmissionStamp) {
        if self.admission == Some(admission)
            && self
                .pending
                .as_ref()
                .is_some_and(|s| s.id == observation_id)
        {
            self.commit_upload(observation_id);
        }
    }

    fn commit_upload(&mut self, observation_id: u64) {
        self.last_sent = Some(observation_id);
        if self
            .pending
            .as_ref()
            .is_some_and(|s| s.id == observation_id)
        {
            self.committed = self.pending.take();
        } else if self
            .committed
            .as_ref()
            .is_some_and(|s| s.id != observation_id)
        {
            self.committed = None;
        }
    }

    pub fn last_sent_observation_id(&self) -> Option<u64> {
        self.last_sent
    }

    fn comparable_scenes(&self) -> Option<(&Scene, &Scene)> {
        let before = self.committed.as_ref()?;
        let after = self.pending.as_ref()?;
        if before.bounds != after.bounds
            || before.size != after.size
            || before.monitors != after.monitors
            || before.size.0 == 0
            || before.size.1 == 0
            || before.bounds.width == 0
            || before.bounds.height == 0
        {
            return None;
        }

        Some((before, after))
    }

    /// Changes in mean tile color are advisory even when luma is identical.
    pub fn tile_color_changes(&self) -> Option<Tiles<bool>> {
        let (before, after) = self.comparable_scenes()?;
        let (a, b) = (before.colors.as_ref()?, after.colors.as_ref()?);
        Some(std::array::from_fn(|y| {
            std::array::from_fn(|x| a[y][x] != b[y][x])
        }))
    }

    /// Advisory mean absolute luma change in [0, 1] for each 16×16 signature
    /// tile, indexed by [row][column]. Read after observe and before mark_sent.
    pub fn tile_luma_motion(&self) -> Option<TileMotion> {
        let (before, after) = self.comparable_scenes()?;
        let mut tiles = TileMotion::default();
        for (i, (&a, &b)) in before
            .signature
            .luma
            .iter()
            .zip(after.signature.luma.iter())
            .enumerate()
        {
            tiles[i / GRID_WIDTH / TILE_SIZE][i % GRID_WIDTH / TILE_SIZE] +=
                f32::from(a.abs_diff(b));
        }
        for intensity in tiles.iter_mut().flatten() {
            *intensity /= (TILE_SIZE * TILE_SIZE * 255) as f32;
        }
        Some(tiles)
    }

    pub fn observe(&mut self, observation: &Observation) -> FrameDecision {
        self.observe_frame(observation, None)
    }

    /// Even identical pixels need a fresh upload after admission changes.
    pub fn observe_admitted(
        &mut self,
        observation: &Observation,
        admission: AdmissionStamp,
    ) -> FrameDecision {
        self.observe_frame(observation, Some(admission))
    }

    fn observe_frame(
        &mut self,
        observation: &Observation,
        admission: Option<AdmissionStamp>,
    ) -> FrameDecision {
        if self.admission != admission {
            self.revoke_and_zeroize();
            self.admission = admission;
        }
        let mut colors = self.color_change_detection.then(Box::<TileColors>::default);
        let next = self.pending.insert(Scene {
            id: observation.observation_id,
            bounds: observation.bounds,
            size: observation.frame.dimensions(),
            monitors: observation.monitors.clone(),
            window: observation.active_window.clone(),
            signature: FrameSignature::sample(&observation.frame, colors.as_deref_mut()),
            colors,
        });
        let Some(prev) = &self.committed else {
            return FrameDecision {
                reason: FrameReason::Initial,
                send_frame: true,
                dirty_rect: Some(next.bounds),
                os_delta: OsDelta::default(),
            };
        };
        let geometry = prev.bounds != next.bounds || prev.size != next.size;
        let monitors = prev.monitors != next.monitors;
        let os_delta = OsDelta::between(prev.window.as_ref(), next.window.as_ref(), geometry);
        let dirty_rect = if geometry || monitors {
            Some(next.bounds)
        } else {
            prev.signature
                .dirty(&next.signature, next.bounds, next.size)
        };
        let reason = if monitors {
            FrameReason::MonitorChanged
        } else if os_delta.geometry_changed {
            FrameReason::GeometryChanged
        } else if os_delta.focus_changed || os_delta.title_changed {
            FrameReason::FocusChanged
        } else if dirty_rect.is_some() {
            FrameReason::ContentChanged
        } else {
            FrameReason::Unchanged
        };
        FrameDecision {
            reason,
            send_frame: reason != FrameReason::Unchanged,
            dirty_rect,
            os_delta,
        }
    }

    pub fn compare_roi(
        &self,
        before: &Observation,
        after: &Observation,
        roi: Rect,
    ) -> RoiComparison {
        compare_roi(before, after, roi, CaretContext::Public)
    }
}

/// A receipt samples only the target rows of a passive capture. No image or
/// observation ID escapes to the Owner, the visual history or a verifier.
/// None means the caller still needs its normal post-action observation.
pub async fn receipt_change(
    desktop: &dyn DesktopBackend,
    request: &CaptureRequest,
    before: &Observation,
    receipt: Receipt,
    target_roi: Option<Rect>,
    options: SubmitOptions,
    checkpoints: &[u8],
) -> Result<Option<RoiComparison>, DesktopError> {
    let receipt_only = !options.return_observation && checkpoints.is_empty();
    let (true, Some(roi)) = (receipt_only, target_roi) else {
        return Ok(None);
    };
    let binding = desktop.binding();
    if binding.kind != SurfaceKind::Native
        || before.observation_id == 0
        || before.observation_id != receipt.observation_id
        || frame_roi(before, roi).is_none()
    {
        return Ok(None);
    }
    let revision = desktop.visibility_revision();
    let source = desktop.source_revision(before.observation_id);
    // Keep native protection and coverage checks on the entire source.
    // compare_roi borrows the crop, including on reduced captures.
    let after = desktop.observe_passive(request.clone()).await?;
    if desktop.binding() != binding
        || desktop.visibility_revision() != revision
        || desktop.source_revision(before.observation_id) != source
    {
        return Err(DesktopError::Cancelled);
    }
    let delta = OsDelta::between(
        before.active_window.as_ref(),
        after.active_window.as_ref(),
        false,
    );
    if after.captured_at < receipt.completed_at
        || after.observation_id != 0
        || delta.focus_changed
        || delta.geometry_changed
    {
        return Ok(Some(RoiComparison::Inconclusive));
    }
    Ok(Some(compare_roi(before, &after, roi, CaretContext::Public)))
}

pub(crate) enum CaretContext {
    Public,
    Progress,
    Review {
        plain_enter: bool,
        text_action: bool,
        outside_checked_spatial_pins: bool,
    },
}

pub(crate) fn display_scale(frame: &Observation, roi: Rect) -> Option<f64> {
    let right = roi.x.checked_add_unsigned(roi.width.checked_sub(1)?)?;
    let bottom = roi.y.checked_add_unsigned(roi.height.checked_sub(1)?)?;
    let mut displays = frame
        .monitors
        .iter()
        .filter(|m| m.bounds.contains(roi.x, roi.y) && m.bounds.contains(right, bottom));
    let scale = displays.next()?.scale_factor;
    (displays.next().is_none() && scale.is_finite() && scale > 0.).then_some(scale)
}

impl CaretContext {
    fn limits(
        self,
        frame: &Observation,
        left: u32,
        top: u32,
        width: u32,
        height: u32,
    ) -> (u32, u32) {
        let bounds = frame.bounds;
        let (w, h) = frame.frame.dimensions();
        let ratio =
            |pixels: u32, source: u32| f64::from(pixels - 1) / f64::from((source - 1).max(1));
        let (rx, ry) = (ratio(w, bounds.width), ratio(h, bounds.height));
        let narrow = (2. * rx).ceil().clamp(1., 2.) as u32;
        let (plain_enter, text_action, spatial) = match self {
            Self::Public => return (4, 48),
            Self::Progress => return (narrow, (48. * ry.min(1.)).ceil() as u32),
            Self::Review {
                plain_enter,
                text_action,
                outside_checked_spatial_pins,
            } => (plain_enter, text_action, outside_checked_spatial_pins),
        };
        // Project the stroke endpoints, including the ROI offset, back to the source.
        let axis = |origin: i32, start: u32, size: u32, r: f64| {
            let offset = |p: u32| {
                if r == 0. {
                    0
                } else {
                    (f64::from(p) / r).round() as u32
                }
            };
            let first = offset(start);
            Some((
                origin.checked_add_unsigned(first)?,
                offset(start + size - 1) - first + 1,
            ))
        };
        let scale = axis(bounds.x, left, width, rx)
            .zip(axis(bounds.y, top, height, ry))
            .and_then(|((x, width), (y, height))| {
                display_scale(
                    frame,
                    Rect {
                        x,
                        y,
                        width,
                        height,
                    },
                )
            });
        let wide = (w, h) == (bounds.width, bounds.height)
            && scale.is_some_and(|s| s >= 2.)
            && (plain_enter || spatial);
        let source_height = match scale {
            Some(s) if width == 1 && (plain_enter || text_action) => (50. * s).ceil().min(64.),
            _ => 48.,
        };
        (
            if wide { 4 } else { narrow },
            (source_height * ry).ceil().min(64.) as u32,
        )
    }
}

pub(crate) fn compare_roi(
    before: &Observation,
    after: &Observation,
    roi: Rect,
    context: CaretContext,
) -> RoiComparison {
    use RoiComparison::*;
    if before.bounds != after.bounds
        || before.frame.dimensions() != after.frame.dimensions()
        || before.monitors != after.monitors
    {
        return Inconclusive;
    }
    let Some((x, y, w, h)) = frame_roi(before, roi) else {
        return Inconclusive;
    };
    if std::sync::Arc::ptr_eq(&before.frame, &after.frame) {
        return Unchanged;
    }
    let stride = before.frame.width() as usize * 4;
    let (mut left, mut top, mut right, mut bottom) = (x + w, y + h, 0, 0);
    let mut previous = None;
    let mut shortest = w;
    let mut changed = 0;
    for row in y..y + h {
        let start = row as usize * stride + x as usize * 4;
        let end = start + w as usize * 4;
        let a = &before.frame.as_raw()[start..end];
        let b = &after.frame.as_raw()[start..end];
        if a == b {
            continue;
        }
        let (mut first, mut last) = (x + w, 0);
        for (i, (a, b)) in a
            .as_chunks::<4>()
            .0
            .iter()
            .zip(b.as_chunks::<4>().0)
            .enumerate()
        {
            if (0..3).all(|c| a[c].abs_diff(b[c]) <= 3) {
                continue;
            }
            let col = x + i as u32;
            if last != 0 && col != last {
                return MeaningfulChange;
            }
            first = first.min(col);
            last = col + 1;
            if last - first > 4 {
                return MeaningfulChange;
            }
        }
        if last == 0 {
            continue;
        }
        // Overlapping, contiguous runs also rule out empty columns. Keep the
        // original row number so a skipped blank row still splits the stroke.
        if let Some((prev_first, prev_last)) = previous
            && (row != bottom || first >= prev_last || last <= prev_first)
        {
            return MeaningfulChange;
        }
        previous = Some((first, last));
        top = top.min(row);
        bottom = row + 1;
        left = left.min(first);
        right = right.max(last);
        if right - left > 4 || bottom - top > 64 {
            return MeaningfulChange;
        }
        shortest = shortest.min(last - first);
        changed += last - first;
    }
    if changed == 0 {
        return Unchanged;
    }
    let (width, height) = (right - left, bottom - top);
    let (max_width, max_height) = context.limits(before, left, top, width, height);
    if width <= max_width
        && (8..=max_height).contains(&height)
        && height >= width * 4
        && shortest >= width.div_ceil(2)
        && changed * 4 >= width * height * 3
    {
        CursorFlickerOnly
    } else {
        MeaningfulChange
    }
}

/// Map inclusive source pixel endpoints into a possibly reduced capture.
pub(crate) fn frame_roi(obs: &Observation, roi: Rect) -> Option<(u32, u32, u32, u32)> {
    fn axis(origin: i32, length: u32, start: i32, size: u32, pixels: u32) -> Option<(u32, u32)> {
        let first = u32::try_from(origin.checked_sub(start)?).ok()?;
        let last = first.checked_add(length.checked_sub(1)?)?;
        if last >= size || pixels == 0 {
            return None;
        }
        let scale = f64::from(pixels - 1) / f64::from((size - 1).max(1));
        let first = (f64::from(first) * scale).round() as u32;
        let last = (f64::from(last) * scale).round() as u32;
        Some((first, last - first + 1))
    }
    let bounds = obs.bounds;
    let (x, w) = axis(roi.x, roi.width, bounds.x, bounds.width, obs.frame.width())?;
    let (y, h) = axis(
        roi.y,
        roi.height,
        bounds.y,
        bounds.height,
        obs.frame.height(),
    )?;
    Some((x, y, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use std::sync::Arc;

    const ROI: Rect = Rect {
        x: 10,
        y: 10,
        width: 160,
        height: 120,
    };

    fn observation(id: u64, paint: &[(u32, u32, u32, u32)]) -> Observation {
        // paint entries are (x, y, width, height) blocks of white in frame pixels.
        let mut frame = RgbaImage::new(200, 200);
        for &(x, y, w, h) in paint {
            for row in y..y + h {
                for col in x..x + w {
                    frame.put_pixel(col, row, Rgba([255; 4]));
                }
            }
        }
        Observation {
            observation_id: id,
            captured_at: tokio::time::Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 200,
                height: 200,
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    fn compare(before: &Observation, after: &Observation) -> RoiComparison {
        FrameGate::default().compare_roi(before, after, ROI)
    }

    const BINDING: SurfaceBindingRef = SurfaceBindingRef {
        surface_id: 8,
        binding_generation: 1,
    };

    #[tokio::test(start_paused = true)]
    async fn admission_changes_revoke_history_and_force_a_new_upload() {
        let mut history = EphemeralVisualHistory::new(VisualHistoryFormat::Luma);
        let mut gate = FrameGate::default();
        let mut frame = observation(1, &[]);
        let mut admission = AdmissionStamp {
            binding: BINDING,
            visibility_revision: 1,
            protection_revision: 2,
            focus_generation: 3,
        };
        for change in 0..=3 {
            let previous = admission;
            match change {
                1 => admission.visibility_revision += 1,
                2 => admission.protection_revision += 1,
                3 => admission.focus_generation += 1,
                _ => {}
            }
            let before = history.begin_lookup();
            assert!(history.record_admitted(admission, FrameView::Clean, &frame));
            let at = frame.captured_at;
            if frame.observation_id > 1 {
                assert!(history.lookup(before, at..=at).is_none());
            }
            let candidate = history.lookup(history.begin_lookup(), at..=at).unwrap();
            assert_eq!(candidate.admission, Some(admission));
            assert_eq!(
                gate.observe_admitted(&frame, admission).reason,
                FrameReason::Initial
            );
            gate.mark_sent(frame.observation_id);
            if previous != admission {
                gate.mark_sent_admitted(frame.observation_id, previous);
            }
            assert_eq!(gate.last_sent_observation_id(), None);
            gate.mark_sent_admitted(frame.observation_id, admission);
            assert_eq!(
                gate.observe_admitted(&frame, admission).reason,
                FrameReason::Unchanged
            );
            frame.observation_id += 1;
        }
        gate.revoke_and_zeroize();
        gate.mark_sent_admitted(frame.observation_id - 1, admission);
        assert!(gate.pending.is_none() && gate.committed.is_none());
        assert_eq!(gate.last_sent_observation_id(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn visual_history_format_comparison() {
        use std::hint::black_box;
        for (format, fps, bytes) in [
            (VisualHistoryFormat::Luma, 15, 256 * 160),
            (VisualHistoryFormat::I420, 12, 256 * 160 * 3 / 2),
        ] {
            let mut history = EphemeralVisualHistory::new(format);
            let mut frame = observation(1, &[(50, 20, 30, 100)]);
            let source = Arc::downgrade(&frame.frame);
            let period = Duration::from_secs(1) / fps;
            for id in 1..=6 * fps {
                tokio::time::advance(period).await;
                frame.captured_at = Instant::now();
                frame.observation_id = id.into();
                assert!(history.record(BINDING, FrameView::Clean, &frame));
                assert!(history.frames.len() <= 5 * fps as usize);
                assert!(history.retained_bytes() <= 4 * 1024 * 1024);
            }
            drop(frame);
            assert!(source.upgrade().is_none());
            let count = 5 * fps as usize;
            assert_eq!(history.frames.len(), count);
            assert!(history.frames.iter().all(|s| s.pixels.len() == bytes));
            assert_eq!(
                history.retained_bytes(),
                size_of_val(&history) + count * (size_of::<VisualSummary>() + bytes)
            );

            // Include the comparison of two adjacent summaries in the timed lookup.
            let mid = count / 2;
            let expected = history.frames[mid].candidate;
            let interval = history.frames[mid - 1].candidate.captured_at..=expected.captured_at;
            let token = history.begin_lookup();
            assert_eq!(history.lookup(token, interval.clone()), Some(expected));
            let start = std::time::Instant::now();
            const RUNS: u32 = 4096;
            for _ in 0..RUNS {
                black_box(history.lookup(black_box(token), black_box(interval.clone())));
            }
            let elapsed = start.elapsed();
            eprintln!(
                "{format:?}: {count} frames, {} B including metadata, {:.1} ns/lookup ({RUNS} runs)",
                history.retained_bytes(),
                elapsed.as_nanos() as f64 / f64::from(RUNS),
            );
            tokio::time::advance(EphemeralVisualHistory::TTL).await;
            assert_eq!(history.lookup(token, interval), None);
            assert!(history.frames.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn visual_history_rejects_ineligible_frames_and_late_lookups() {
        let mut frame = observation(1, &[(0, 0, 40, 40)]);
        let mut off = EphemeralVisualHistory::new(VisualHistoryFormat::Off);
        assert!(!off.record(BINDING, FrameView::Clean, &frame));
        assert_eq!(off.retained_bytes(), size_of_val(&off));
        let mut history = EphemeralVisualHistory::new(VisualHistoryFormat::Luma);
        let empty = history.retained_bytes();
        assert!(!history.record(BINDING, FrameView::Decorated, &frame));
        assert!(history.record(BINDING, FrameView::Clean, &frame));
        let token = history.begin_lookup();
        let at = frame.captured_at;
        frame.observation_id = 2;
        tokio::time::advance(Duration::from_millis(10)).await;
        frame.captured_at = Instant::now();
        assert!(!history.record(BINDING, FrameView::Clean, &frame));
        assert_eq!(history.expire(), Some(at + Duration::from_secs(5)));
        assert_eq!(
            history
                .lookup(token, at..=at)
                .unwrap()
                .observation
                .observation_id
                .get(),
            1
        );
        history.revoke_and_zeroize();
        assert_eq!(history.retained_bytes(), empty);
        assert!(history.record(BINDING, FrameView::Clean, &frame));
        let now = frame.captured_at;
        assert!(history.lookup(token, now..=now).is_none());
        let resumed = history.begin_lookup();
        let rebound = SurfaceBindingRef {
            binding_generation: 2,
            ..BINDING
        };
        assert!(history.record(rebound, FrameView::Clean, &frame));
        assert!(history.lookup(resumed, now..=now).is_none());
        assert!(history.lookup(history.begin_lookup(), now..=now).is_some());
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(history.expire(), None);
        assert!(!history.record(rebound, FrameView::Clean, &frame));
    }

    #[tokio::test(start_paused = true)]
    async fn i420_planes_distinguish_equal_luma_during_uncertain_timing() {
        let mut history = EphemeralVisualHistory::new(VisualHistoryFormat::I420);
        let mut frame = observation(1, &[]);
        frame.frame = Arc::new(RgbaImage::from_pixel(200, 200, Rgba([150, 0, 0, 255])));
        let start = frame.captured_at;
        assert!(history.record(BINDING, FrameView::Clean, &frame));
        tokio::time::advance(Duration::from_millis(84)).await;
        frame.observation_id += 1;
        frame.captured_at = Instant::now();
        frame.frame = Arc::new(RgbaImage::from_pixel(200, 200, Rgba([0, 77, 0, 255])));
        assert!(history.record(BINDING, FrameView::Clean, &frame));
        let size = GRID_WIDTH * GRID_HEIGHT;
        let first = &history.frames[0].pixels;
        assert!(first[..size].iter().all(|&c| c == 45));
        assert!(first[size..size + size / 4].iter().all(|&c| c == 103));
        assert!(first[size + size / 4..].iter().all(|&c| c == 203));
        assert_eq!(&first[..size], &history.frames[1].pixels[..size]);
        let token = history.begin_lookup();
        assert_eq!(history.lookup(token, start..=frame.captured_at), None);
    }

    #[test]
    fn optional_color_change_flags_only_the_equal_luma_tile() {
        let mut before = observation(1, &[]);
        before.bounds.width = GRID_WIDTH as u32;
        before.bounds.height = GRID_HEIGHT as u32;
        before.frame = Arc::new(RgbaImage::from_pixel(
            before.bounds.width,
            before.bounds.height,
            Rgba([150, 0, 0, 255]),
        ));
        let mut after = before.clone();
        after.observation_id = 2;
        let pixels = Arc::make_mut(&mut after.frame);
        for y in 16..32 {
            for x in 32..48 {
                pixels.put_pixel(x, y, Rgba([0, 77, 0, 255]));
            }
        }
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
        for enabled in [false, true] {
            let mut gate = FrameGate::with_color_change_detection(enabled);
            gate.observe(&before);
            gate.mark_sent(1);
            assert_eq!(gate.observe(&after).reason, FrameReason::Unchanged);
            assert_eq!(gate.tile_luma_motion(), Some(TileMotion::default()));
            let mut changed = Tiles::<bool>::default();
            changed[1][2] = true;
            assert_eq!(gate.tile_color_changes(), enabled.then_some(changed));
            let mut moved = after.clone();
            moved.bounds.x += 1;
            gate.observe(&moved);
            assert!(gate.tile_color_changes().is_none());
        }
    }

    #[test]
    fn tile_luma_motion_localizes_a_small_change_without_altering_frame_decisions() {
        let mut gate = FrameGate::default();
        gate.observe(&observation(1, &[]));
        assert!(gate.tile_luma_motion().is_none());
        gate.mark_sent(1);
        let after = observation(2, &[(103, 105, 3, 4)]);
        let decision = gate.observe(&after);
        let tiles = gate.tile_luma_motion().unwrap();
        assert!(tiles[5][8] > 0.0);
        assert_eq!(tiles.iter().flatten().filter(|&&v| v > 0.0).count(), 1);
        assert!(tiles.iter().flatten().sum::<f32>() / 160.0 < 0.001);
        assert_eq!(gate.observe(&after), decision);
        gate.mark_sent(2);
        gate.observe(&after);
        assert!(
            gate.tile_luma_motion()
                .unwrap()
                .iter()
                .flatten()
                .all(|&v| v == 0.0)
        );
    }

    #[test]
    fn tile_luma_motion_rejects_changed_geometry() {
        let mut gate = FrameGate::default();
        gate.observe(&observation(1, &[]));
        gate.mark_sent(1);
        let mut after = observation(2, &[]);
        after.bounds.x += 1;
        gate.observe(&after);
        assert!(gate.tile_luma_motion().is_none());
        after.bounds.x -= 1;
        after.frame = Arc::new(RgbaImage::new(201, 200));
        gate.observe(&after);
        assert!(gate.tile_luma_motion().is_none());
    }

    #[test]
    fn identical_frames_are_unchanged() {
        let before = observation(1, &[]);
        let after = observation(2, &[]);
        assert_eq!(compare(&before, &after), RoiComparison::Unchanged);
    }

    #[test]
    fn a_caret_blink_is_flicker_only() {
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 2, 16)]);
        assert_eq!(compare(&before, &after), RoiComparison::CursorFlickerOnly);
    }

    #[test]
    fn a_scaled_caret_blink_is_flicker_only() {
        // A caret on a 2x display is about 4 frame pixels wide; it must not
        // read as a meaningful change just for being rendered larger.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 4, 32)]);
        assert_eq!(compare(&before, &after), RoiComparison::CursorFlickerOnly);
    }

    /// A 4x32 stroke whose edge columns only clear the noise floor on half
    /// their rows: the left edge on the top half, the right edge on the
    /// bottom half. The measured box stays 4 wide on both sides, and exactly
    /// 96 of its 128 pixels changed, the 75% density boundary. Dropping one
    /// more pixel leaves every other caret property intact (box, aspect,
    /// contiguity), so only the density rule can reject it.
    fn antialiased_caret(drop_one: bool) -> Observation {
        let mut after = observation(2, &[(51, 40, 2, 32), (50, 40, 1, 16), (53, 56, 1, 16)]);
        if drop_one {
            Arc::make_mut(&mut after.frame).put_pixel(51, 40, Rgba([0, 0, 0, 255]));
        }
        after
    }

    #[test]
    fn a_caret_with_antialiased_edges_is_flicker_only() {
        // 96/128 changed pixels is exactly the density boundary.
        let before = observation(1, &[]);
        assert_eq!(
            compare(&before, &antialiased_caret(false)),
            RoiComparison::CursorFlickerOnly
        );
    }

    #[test]
    fn a_stroke_below_the_density_boundary_is_a_meaningful_change() {
        // 95/128 changed pixels, same 4x32 box: just under the boundary.
        let before = observation(1, &[]);
        assert_eq!(
            compare(&before, &antialiased_caret(true)),
            RoiComparison::MeaningfulChange
        );
    }

    #[test]
    fn a_dot_is_a_meaningful_change() {
        // A solid 4x4 status dot or bullet is 100% dense, but it is not a
        // vertical stroke: too short, and no taller than it is wide.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 4, 4)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_short_thick_bar_is_a_meaningful_change() {
        // 4x12 is solid and contiguous, but only 3x taller than wide; a caret
        // rendered 4px wide by scaling is proportionally taller than this.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 4, 12)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_disconnected_glyph_is_a_meaningful_change() {
        // An i (dot over stem) and an exclamation mark (stem over dot) are
        // each dense inside their box, but the blank gap rows break the
        // stroke, so neither is a caret blink.
        let before = observation(1, &[]);
        let dotted_i = observation(2, &[(50, 40, 2, 2), (50, 44, 2, 10)]);
        assert_eq!(compare(&before, &dotted_i), RoiComparison::MeaningfulChange);
        let exclamation = observation(2, &[(50, 40, 2, 10), (50, 52, 2, 2)]);
        assert_eq!(
            compare(&before, &exclamation),
            RoiComparison::MeaningfulChange
        );
    }

    #[test]
    fn separated_bars_are_a_meaningful_change() {
        // Two solid 4x18 bars with 12 blank rows between them fill exactly
        // 75% of their 4x48 box; the blank rows are what give them away.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 20, 4, 18), (50, 50, 4, 18)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_split_row_or_disconnected_adjacent_rows_break_a_stroke() {
        let before = observation(1, &[]);
        for blocks in [
            [(50, 40, 4, 15), (50, 55, 1, 1), (52, 55, 2, 1)],
            [(50, 40, 4, 14), (50, 54, 2, 1), (52, 55, 2, 1)],
        ] {
            assert_eq!(
                compare(&before, &observation(2, &blocks)),
                RoiComparison::MeaningfulChange
            );
        }
    }

    #[test]
    fn side_by_side_marks_are_a_meaningful_change() {
        // Marks filling 75% of a 4x16 box but leaving a blank column inside
        // it are not one caret; only the blank column rejects this shape.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 2, 16), (53, 40, 1, 16)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_filled_region_is_a_meaningful_change() {
        let before = observation(1, &[]);
        let after = observation(2, &[(40, 30, 60, 40)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_horizontal_rule_is_a_meaningful_change() {
        let before = observation(1, &[]);
        let after = observation(2, &[(30, 60, 30, 3)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn mismatched_geometry_is_inconclusive() {
        let before = observation(1, &[]);
        let mut after = observation(2, &[]);
        after.bounds.width = 320;
        assert_eq!(compare(&before, &after), RoiComparison::Inconclusive);
    }

    #[test]
    fn progress_uses_inclusive_raster_scale_and_handles_singleton_axes() {
        for (width, height, expected) in [
            (1, 24, RoiComparison::CursorFlickerOnly),
            (1, 25, RoiComparison::MeaningfulChange),
            (2, 16, RoiComparison::MeaningfulChange),
        ] {
            let mut before = observation(1, &[]);
            before.bounds.width = 399;
            before.bounds.height = 399;
            let mut after = observation(2, &[(60, 10, width, height)]);
            after.bounds = before.bounds;
            assert_eq!(
                compare_roi(&before, &after, before.bounds, CaretContext::Progress),
                expected
            );
            assert_eq!(compare(&before, &after), RoiComparison::CursorFlickerOnly);
        }
        for (w, h) in [(1, 1), (1, 20), (20, 1)] {
            let mut before = observation(1, &[]);
            before.bounds.width = w;
            before.bounds.height = h;
            before.frame = Arc::new(RgbaImage::new(w, h));
            let mut after = before.clone();
            Arc::make_mut(&mut after.frame).put_pixel(0, 0, Rgba([4, 0, 0, 0]));
            assert_eq!(
                compare_roi(&before, &after, before.bounds, CaretContext::Progress),
                RoiComparison::MeaningfulChange
            );
        }
    }

    #[test]
    fn row_major_signature_matches_pixel_by_pixel_reference() {
        fn reference(frame: &image::RgbaImage) -> FrameSignature {
            let mut luma = Box::new([0; GRID_WIDTH * GRID_HEIGHT]);
            let (width, height) = frame.dimensions();
            if width != 0 && height != 0 {
                for (i, cell) in luma.iter_mut().enumerate() {
                    let xs = bin(i % GRID_WIDTH, GRID_WIDTH, width);
                    let ys = bin(i / GRID_WIDTH, GRID_HEIGHT, height);
                    let count = xs.len() as u64 * ys.len() as u64;
                    let mut sum = 0u64;
                    for y in ys {
                        for x in xs.clone() {
                            let [r, g, b, _] = frame.get_pixel(x, y).0;
                            sum += 77 * u64::from(r) + 150 * u64::from(g) + 29 * u64::from(b);
                        }
                    }
                    *cell = ((sum + 128 * count) / (256 * count)) as u8;
                }
            }
            FrameSignature {
                digest: xxhash_rust::xxh3::xxh3_64(luma.as_slice()),
                luma,
            }
        }

        for (w, h) in [
            (0, 0),
            (1, 1),
            (7, 5),
            (255, 159),
            (256, 160),
            (257, 161),
            (1366, 768),
            (1920, 1080),
        ] {
            let img = image::RgbaImage::from_fn(w, h, |x, y| {
                image::Rgba([
                    ((x.wrapping_mul(31) ^ y.wrapping_mul(17)) & 0xff) as u8,
                    ((x.wrapping_mul(7) + y.wrapping_mul(53)) & 0xff) as u8,
                    ((x.wrapping_add(y).wrapping_mul(13)) & 0xff) as u8,
                    255,
                ])
            });
            let actual = FrameSignature::new(&img);
            let expected = reference(&img);
            assert_eq!(
                actual.digest, expected.digest,
                "digest mismatch for {w}x{h}"
            );
            assert_eq!(actual.luma, expected.luma, "luma mismatch for {w}x{h}");
        }
    }
}
