//! Shared request and session lifecycles.
pub(super) mod bounded;
const CONTINUE_PROMPT: &str = "Continue the current task from the latest evidence. Do not repeat settled actions. Call finish with a short summary as soon as the task is complete or blocked.";
pub(super) mod interactive;
pub(crate) mod relay;
pub mod usage;

#[cfg(test)]
pub(crate) use bounded::tests::reply as http_reply;

use super::{
    ConnectionId, ModelError,
    brain::{PromptEpoch, history::EpochId},
};
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

pub use crate::context::{ContextHandover, HttpProjection, LiveContext};
pub use crate::surface::pacing::{CapturePriority, FramePacer};
use crate::{
    control::{PointingCue, ProposalOrigin, RefusalCode, ResultMsg, StepRef, Update},
    decimal,
    desktop::{
        MonitorInfo, NormPoint, Observation, ObservationRef, ObservationStamp, ObservationViewport,
        PointerState, Rect, ViewId, WindowInfo,
    },
    models::brain::transport::invalid_response,
    surface::{AdmissionStamp, SurfaceBinding, frame::FrameSequence},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Only a sanitized reply with its original admission stamp may be retained.
#[derive(Clone, PartialEq, Eq)]
pub struct ShellSummary {
    pub turn_id: u64,
    pub outcome: crate::control::TaskOutcome,
    pub reply: Option<(AdmissionStamp, Arc<Zeroizing<String>>)>,
}

impl ShellSummary {
    pub(crate) const MAX_REPLY_BYTES: usize = 2048;

    pub(crate) fn bounded_reply(text: &str) -> Arc<Zeroizing<String>> {
        let mut end = text.len().min(Self::MAX_REPLY_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Arc::new(Zeroizing::new(text[..end].to_owned()))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Episode {
    /// The owner's committed turn ID.
    Native(u64),
    Shell(ShellSummary),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum OutputState {
    Draft,
    OutputCommitted,
    Settled,
    Aborted,
}

/// One cell per response attempt. Publication and cancellation race on the same state.
#[derive(Default)]
pub struct AtomicOutputState(AtomicU8);

impl AtomicOutputState {
    pub fn load(&self) -> OutputState {
        use OutputState::*;
        [Draft, OutputCommitted, Settled, Aborted][self.0.load(Ordering::Acquire) as usize]
    }

    #[must_use]
    pub fn transition(&self, from: OutputState, to: OutputState) -> bool {
        use OutputState::*;
        matches!(
            (from, to),
            (Draft, OutputCommitted | Aborted) | (OutputCommitted, Settled | Aborted)
        ) && self
            .0
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "EpochId")]
struct PromptEpochId(#[serde(with = "decimal")] u64);

/// Stream-local counters are independent of the Session's committed Turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExchangeRef {
    pub connection_id: ConnectionId,
    #[serde(with = "PromptEpochId")]
    pub prompt_epoch: EpochId,
    #[serde(with = "decimal")]
    pub stream_turn: u64,
    #[serde(with = "decimal")]
    pub exchange_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameRecipient {
    Inference(ExchangeRef),
    Client(crate::host::ClientId),
    FrameTap(crate::host::ClientId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameView {
    Clean,
    Decorated,
    CleanPostPointing,
}

/// Only the conversational recipient may render this view. The Owner queues
/// the clean source and cue together, without cloning or marking its raster.
pub struct DerivedView<'a> {
    source: &'a Observation,
    cue: PointingCue,
    region: Option<(u32, u32, u32, u32)>,
}

impl PointingCue {
    pub fn derived_view(self, source: &Observation) -> Result<DerivedView<'_>, ModelError> {
        if self.observation_id == 0 || self.observation_id != source.observation_id {
            return Err(invalid_response());
        }
        let region = match (self.point, self.region) {
            (None, None) => None,
            (Some(point), None) => {
                point
                    .to_pixel(source.bounds)
                    .map_err(|_| invalid_response())?;
                None
            }
            (None, Some(region)) => Some(
                crate::frame::frame_roi(source, region)
                    .filter(|&(_, _, w, h)| w >= 2 && h >= 2)
                    .ok_or_else(invalid_response)?,
            ),
            (Some(_), Some(_)) => return Err(invalid_response()),
        };
        Ok(DerivedView {
            source,
            cue: self,
            region,
        })
    }
}

impl<'a> DerivedView<'a> {
    pub(crate) fn into_input(self, epoch: PromptEpoch, scene_revision: u64) -> super::BrainInput {
        super::BrainVisual {
            source: self.source,
            scene_revision,
        }
        .pointing(epoch, self.cue)
    }

    pub fn view(&self) -> FrameView {
        if self.cue.point.is_some() || self.region.is_some() {
            FrameView::Decorated
        } else {
            FrameView::CleanPostPointing
        }
    }

    /// A clear borrows the original raster, including after a region mark.
    pub fn pixels(&self) -> Result<Cow<'a, image::RgbaImage>, ModelError> {
        let mut pixels = Cow::Borrowed(self.source.frame.as_ref());
        if let Some(point) = self.cue.point {
            draw_pointing(pixels.to_mut(), point)?;
        } else if let Some((x, y, w, h)) = self.region {
            let pixels = pixels.to_mut();
            for inset in 0..3.min(w.min(h) / 2) {
                let color = image::Rgba(if inset == 1 {
                    [255; 4]
                } else {
                    [255, 57, 56, 255]
                });
                let (left, right) = (x + inset, x + w - 1 - inset);
                let (top, bottom) = (y + inset, y + h - 1 - inset);
                for col in left..=right {
                    pixels.put_pixel(col, top, color);
                    pixels.put_pixel(col, bottom, color);
                }
                for row in top..=bottom {
                    pixels.put_pixel(left, row, color);
                    pixels.put_pixel(right, row, color);
                }
            }
        }
        Ok(pixels)
    }
}

/// A temporary conversational reference. Keep only the source mapping, never
/// a raster, a crop or a resolved action.
pub struct RegionPointerHint {
    source: ObservationStamp,
    binding: SurfaceBinding,
    region: Rect,
    started: Instant,
}

impl RegionPointerHint {
    pub(crate) fn new(
        source: ObservationStamp,
        binding: SurfaceBinding,
        region: Rect,
        started: Instant,
    ) -> Self {
        Self {
            source,
            binding,
            region,
            started,
        }
    }

    pub(crate) fn cue(&self) -> PointingCue {
        PointingCue::region(self.source.observation.observation_id.get(), self.region)
    }

    pub(crate) fn expires_at(&self) -> Instant {
        self.started + std::time::Duration::from_secs(5)
    }

    /// Before proposing an effect, obtain a new clean capture through the
    /// Owner's visibility checks. Pass only its current authorized stamp.
    /// Re-ground the reference in this crop and discard the result on expiry
    /// or revocation. The rectangle itself cannot identify a control.
    pub fn clean_crop<'a>(
        &self,
        clean: &'a Observation,
        authorized: Option<&ObservationStamp>,
        binding: SurfaceBinding,
        requested_at: Instant,
    ) -> Option<image::SubImage<&'a image::RgbaImage>> {
        let current = authorized?;
        let now = Instant::now();
        if now >= self.expires_at()
            || requested_at < self.started
            || !(requested_at..=now).contains(&clean.captured_at)
            || binding != self.binding
            || current.observation.surface_id != binding.reference.surface_id
            || current.observation.observation_id <= self.source.observation.observation_id
            || clean.observation_id != current.observation.observation_id.get()
            || clean.captured_at != current.acquired_at
            || clean.bounds != current.bounds
            || clean.frame.dimensions() != current.raster
            || current.bounds != self.source.bounds
            || current.raster != self.source.raster
            || current.topology_revision != self.source.topology_revision
            || current.layout_revision != self.source.layout_revision
            || current.source_revision != self.source.source_revision
            || current.scene_revision != self.source.scene_revision
        {
            return None;
        }
        // Coverage uses outward half-open edges, even on a reduced capture.
        let crop = ObservationViewport::new(
            ViewId(clean.observation_id),
            current,
            self.region,
            current.raster,
            vec![],
        )
        .ok()?
        .crop;
        Some(image::imageops::crop_imm(
            clean.frame.as_ref(),
            crop.x as u32,
            crop.y as u32,
            crop.width,
            crop.height,
        ))
    }
}

/// Recipient-specific delivery receipt, distinct from the legacy FrameGate ACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameDelivery {
    pub recipient: FrameRecipient,
    pub frame: FrameSequence,
    pub source: ObservationRef,
    pub view: FrameView,
    pub acknowledged_baseline: Option<FrameSequence>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingVisualContinuation {
    pub step: StepRef,
    pub exchange: ExchangeRef,
    pub expected: ObservationRef,
    pub scene_revision: u64,
    pub deadline: Instant,
}

/// Local correlation only. Never transmit Owner authority in a handover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseBinding {
    pub exchange: ExchangeRef,
    pub origin: ProposalOrigin,
}

/// Read-only, local metadata for one open Brain stream, including warm reuse.
/// Only the role projection may cross a provider handover boundary.
#[derive(Clone)]
pub struct ExchangeSnapshot {
    pub handover: Arc<ContextHandover>,
    pub response: ResponseBinding,
    pub surface: crate::surface::SurfaceBindingRef,
    pub deadline: Option<Instant>,
    pub playback_precision: super::PlaybackPrecision,
    pub playback: Option<super::PlaybackKey>,
    /// Monotonic counter bumped when an interrupted spoken turn replaces committed history.
    pub heard_revision: u64,
    /// The latest settled tool only. Require both its command ID and origin.
    pub tool: Option<(String, StepRef)>,
}

#[derive(Clone)]
pub struct ExchangeContext {
    state: watch::Receiver<ExchangeSnapshot>,
    tool_delta: watch::Sender<u64>,
    correction_reset: mpsc::Sender<oneshot::Sender<()>>,
    position: Arc<dyn Fn() -> Option<crate::audio::PlaybackPosition> + Send + Sync>,
}

tokio::task_local! {
    static OPENING: ExchangeContext;
}

impl ExchangeContext {
    /// Capture synchronously in Brain::open, before constructing the async
    /// producer. Standalone streams have no Owner-issued execution lineage.
    pub fn current() -> Option<Self> {
        OPENING.try_with(Clone::clone).ok()
    }

    pub fn latest(&self) -> Option<ExchangeSnapshot> {
        self.state.has_changed().ok()?;
        Some(self.state.borrow().clone())
    }

    pub fn playback_position(&self) -> Option<crate::audio::PlaybackPosition> {
        (self.position)()
    }

    pub(in crate::models) fn notify_tool_delta(&self) {
        self.tool_delta.send_modify(|n| *n = n.saturating_add(1));
    }

    pub(in crate::models) async fn reset_for_correction(
        &self,
        ctx: &super::Ctx,
    ) -> Result<(), ModelError> {
        tokio::select! {
            biased;
            _ = ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled),
            result = self.correction_ack() => result,
        }
    }

    async fn correction_ack(&self) -> Result<(), ModelError> {
        // The producer runs inside events.next(). Repoll the event queue before
        // making the reset ready, even if the whole batch arrived in one read.
        tokio::task::yield_now().await;
        let (ack, done) = oneshot::channel();
        self.correction_reset
            .send(ack)
            .await
            .map_err(|_| ModelError::Cancelled)?;
        done.await.map_err(|_| ModelError::Cancelled)
    }

    #[cfg(test)]
    pub(crate) fn open<T>(
        initial: ExchangeSnapshot,
        position: impl Fn() -> Option<crate::audio::PlaybackPosition> + Send + Sync + 'static,
        open: impl FnOnce() -> T,
    ) -> (watch::Sender<ExchangeSnapshot>, T) {
        let (tx, _, _, out) = Self::open_with_tool_delta(initial, position, open);
        (tx, out)
    }

    pub(crate) fn open_with_tool_delta<T>(
        initial: ExchangeSnapshot,
        position: impl Fn() -> Option<crate::audio::PlaybackPosition> + Send + Sync + 'static,
        open: impl FnOnce() -> T,
    ) -> (
        watch::Sender<ExchangeSnapshot>,
        watch::Receiver<u64>,
        mpsc::Receiver<oneshot::Sender<()>>,
        T,
    ) {
        let (tx, state) = watch::channel(initial);
        let (tool_delta, tool_delta_rx) = watch::channel(0u64);
        let (correction_reset, correction_rx) = mpsc::channel(1);
        (
            tx,
            tool_delta_rx,
            correction_rx,
            OPENING.sync_scope(
                Self {
                    state,
                    tool_delta,
                    correction_reset,
                    position: Arc::new(position),
                },
                open,
            ),
        )
    }
}

impl ResponseBinding {
    /// Retire the response and its deferred continuation before emitting
    /// Interrupted to Owner. Only then may the caller attempt upstream cancel.
    pub fn retire(
        &self,
        active: &mut Option<Self>,
        pending: &mut Option<PendingVisualContinuation>,
    ) -> bool {
        if active.as_ref() != Some(self) {
            return false;
        }
        *active = None;
        *pending = None;
        true
    }
}

#[derive(Default)]
struct ToolBatch {
    pending: HashMap<String, Update>,
}

/// Tracks pending tool calls across overlapping batches without killing on refusals.
#[derive(Default)]
pub(super) struct ToolBatches {
    queue: VecDeque<ToolBatch>,
}

impl ToolBatches {
    pub(super) fn idle(&self) -> bool {
        self.queue.is_empty()
    }

    pub(super) fn admit(&mut self, pending: HashMap<String, Update>) {
        if !pending.is_empty() {
            self.queue.push_back(ToolBatch { pending });
        }
    }

    /// Removes a settled or withdrawn tool call from its batch.
    pub(super) fn settle(
        &mut self,
        id: &str,
        _result: Option<&ResultMsg>,
    ) -> Result<bool, ModelError> {
        if !self
            .queue
            .iter_mut()
            .any(|batch| batch.pending.remove(id).is_some())
        {
            return Ok(false);
        }
        while self.queue.front().is_some_and(|b| b.pending.is_empty()) {
            let _ = self.queue.pop_front();
        }
        Ok(true)
    }
}

pub(crate) struct CleanSource {
    pub(super) id: u64,
    pub(super) revision: u64,
    bounds: Rect,
    raster: (u32, u32),
    monitors: Vec<MonitorInfo>,
    window: Option<WindowInfo>,
    pointer: Option<PointerState>,
    pixels: std::sync::Weak<image::RgbaImage>,
}

impl CleanSource {
    pub(crate) fn capture(observation: &Observation, revision: u64) -> Self {
        Self {
            id: observation.observation_id,
            revision,
            bounds: observation.bounds,
            raster: observation.frame.dimensions(),
            monitors: observation.monitors.clone(),
            window: observation.active_window.clone(),
            pointer: observation.pointer,
            pixels: Arc::downgrade(&observation.frame),
        }
    }

    fn same_scene(&self, other: &Self) -> bool {
        self.revision == other.revision
            && self.bounds == other.bounds
            && self.raster == other.raster
            && self.monitors == other.monitors
            && self.window == other.window
            && self.pointer == other.pointer
    }

    pub(super) fn same_source(&self, other: &Self) -> bool {
        self.id == other.id && self.same_scene(other) && self.pixels.ptr_eq(&other.pixels)
    }

    pub(crate) fn matches(&self, observation: &Observation, revision: u64) -> bool {
        self.id == observation.observation_id
            && self.revision == revision
            && self.bounds == observation.bounds
            && self.monitors == observation.monitors
            && self.window == observation.active_window
            && self.pointer == observation.pointer
            && self.pixels.ptr_eq(&Arc::downgrade(&observation.frame))
    }
}

pub(super) fn draw_pointing(
    view: &mut image::RgbaImage,
    point: NormPoint,
) -> Result<(), ModelError> {
    let (width, height) = view.dimensions();
    let (cx, cy) = point
        .to_pixel(crate::desktop::Rect {
            x: 0,
            y: 0,
            width,
            height,
        })
        .map_err(|_| invalid_response())?;
    for dy in -12..=12 {
        for dx in -12..=12 {
            let radius = dx * dx + dy * dy;
            let color = match radius {
                0..=4 | 81..=121 => [255, 57, 56, 255],
                64..=80 | 122..=144 => [255; 4],
                _ => continue,
            };
            if let Some(pixel) = view.get_pixel_mut_checked((cx + dx) as u32, (cy + dy) as u32) {
                *pixel = image::Rgba(color);
            }
        }
    }
    Ok(())
}

impl FrameDelivery {
    pub(super) fn inference(
        exchange: ExchangeRef,
        frame: FrameSequence,
        surface_id: u64,
        observation_id: u64,
        view: FrameView,
    ) -> Result<Self, ModelError> {
        Ok(Self {
            recipient: FrameRecipient::Inference(exchange),
            frame,
            source: ObservationRef {
                surface_id,
                observation_id: observation_id.try_into().map_err(|_| invalid_response())?,
            },
            view,
            acknowledged_baseline: None,
        })
    }

    fn is_baseline_for(
        self,
        exchange: ExchangeRef,
        offered: FrameSequence,
        surface_id: u64,
    ) -> bool {
        self.view != FrameView::Decorated
            && self.recipient == FrameRecipient::Inference(exchange)
            && self.source.surface_id == surface_id
            && self.acknowledged_baseline.is_none()
            && self.frame.stream_generation == offered.stream_generation
            && self.frame.sequence < offered.sequence
    }

    /// Convert a successful recipient ACK into the legacy clean FrameGate
    /// receipt. Supply the last clean upload only after checking unchanged
    /// pixels, mapping and scene. A cue clear always requires an actual upload.
    pub fn inference_ack(
        self,
        exchange: ExchangeRef,
        offered: FrameSequence,
        unchanged_base: Option<Self>,
    ) -> Option<crate::frame::FrameDelivery> {
        use crate::frame::FrameDelivery as Ack;
        if self.recipient != FrameRecipient::Inference(exchange)
            || self.frame != offered
            || self.view == FrameView::Decorated
        {
            return None;
        }
        let observation_id = self.source.observation_id.get();
        match self.acknowledged_baseline {
            None => Some(Ack::Sent(observation_id)),
            Some(sequence) => {
                let base = unchanged_base?;
                (self.view == FrameView::Clean
                    && base.frame == sequence
                    && base.is_baseline_for(exchange, offered, self.source.surface_id))
                .then_some(Ack::Unchanged {
                    observation_id,
                    last_sent_observation_id: base.source.observation_id.get(),
                })
            }
        }
    }
}

impl PendingVisualContinuation {
    pub fn new(
        step: StepRef,
        exchange: ExchangeRef,
        expected: ObservationRef,
        scene_revision: u64,
        now: Instant,
        turn_deadline: Instant,
    ) -> Self {
        Self {
            step,
            exchange,
            expected,
            scene_revision,
            deadline: turn_deadline.min(now + std::time::Duration::from_secs(1)),
        }
    }

    /// Poll independently of microphone and socket input. Ignore unrelated or
    /// obsolete ACKs. A retired binding never resumes on a later speech stop.
    pub fn ready(
        &self,
        now: Instant,
        active: &ResponseBinding,
        scene_revision: u64,
        offered: FrameSequence,
        delivery: Option<FrameDelivery>,
        unchanged_base: Option<FrameDelivery>,
    ) -> Result<bool, RefusalCode> {
        if self.exchange != active.exchange
            || self.step.origin != active.origin
            || self.scene_revision != scene_revision
        {
            return Err(RefusalCode::FrameDeliveryUnavailable);
        }
        if now >= self.deadline {
            return Err(RefusalCode::FrameDeliveryTimeout);
        }
        Ok(delivery.is_some_and(|ack| {
            ack.source == self.expected
                && ack
                    .inference_ack(self.exchange, offered, unchanged_base)
                    .is_some()
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleOperation {
    InstallSnapshot,
    Drain,
    FrameDelivery,
    Pointing,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleCapabilities {
    pub install_snapshot: bool,
    pub drain: bool,
    pub frame_delivery: bool,
    pub pointing: bool,
}

impl LifecycleCapabilities {
    pub fn require(self, operation: LifecycleOperation) -> Result<(), ModelError> {
        match operation {
            LifecycleOperation::InstallSnapshot if self.install_snapshot => Ok(()),
            LifecycleOperation::Drain if self.drain => Ok(()),
            LifecycleOperation::FrameDelivery if self.frame_delivery => Ok(()),
            LifecycleOperation::Pointing if self.pointing => Ok(()),
            _ => Err(ModelError::Unsupported(operation)),
        }
    }
}

/// Correlate installation with the projected revision, and retire an old
/// context only on its own drain ACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleAck {
    Installed {
        epoch: PromptEpoch,
        context_revision: u64,
    },
    Drained(PromptEpoch),
    Delivered(FrameDelivery),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control::ExecutionEpoch, host::ClientId};
    use std::time::Duration;

    #[test]
    fn output_commit_is_irreversible_per_attempt() {
        use OutputState::*;
        let state = AtomicOutputState::default();
        assert_eq!(state.load(), Draft);
        assert!(!state.transition(Draft, Settled));
        assert!(state.transition(Draft, OutputCommitted));
        assert!(!state.transition(OutputCommitted, Draft));
        assert!(state.transition(OutputCommitted, Aborted));
        assert!(!state.transition(OutputCommitted, Settled));
        assert_eq!(state.load(), Aborted);
    }

    #[test]
    fn continuation_needs_a_current_clean_ack_and_retires_locally() {
        let now = Instant::now();
        let exchange = ExchangeRef {
            connection_id: ConnectionId(3),
            prompt_epoch: EpochId(4),
            stream_turn: 5,
            exchange_id: 6,
        };
        let active = ResponseBinding {
            exchange,
            origin: ProposalOrigin {
                session_id: "s".into(),
                epoch: ExecutionEpoch(1),
                generation_id: 2,
                turn_id: 8,
            },
        };
        let step = StepRef {
            origin: active.origin.clone(),
            proposal_id: 9,
            step_index: 0,
        };
        let source = ObservationRef {
            surface_id: 1,
            observation_id: 10.try_into().unwrap(),
        };
        let offered = FrameSequence {
            stream_generation: 2,
            sequence: 11,
        };
        let clean = FrameDelivery {
            recipient: FrameRecipient::Inference(exchange),
            frame: offered,
            source,
            view: FrameView::Clean,
            acknowledged_baseline: None,
        };
        let pending = PendingVisualContinuation::new(
            step,
            exchange,
            source,
            12,
            now,
            now + Duration::from_secs(2),
        );
        assert_eq!(pending.deadline, now + Duration::from_secs(1));
        let ready = |ack| pending.ready(now, &active, 12, offered, Some(ack), None);
        assert_eq!(ready(clean), Ok(true));
        assert_eq!(
            ready(FrameDelivery {
                view: FrameView::CleanPostPointing,
                ..clean
            }),
            Ok(true)
        );
        for ack in [
            FrameDelivery {
                view: FrameView::Decorated,
                ..clean
            },
            FrameDelivery {
                recipient: FrameRecipient::FrameTap(ClientId(uuid::Uuid::nil())),
                ..clean
            },
            FrameDelivery {
                frame: FrameSequence {
                    stream_generation: 1,
                    ..offered
                },
                ..clean
            },
            FrameDelivery {
                recipient: FrameRecipient::Inference(ExchangeRef {
                    stream_turn: 4,
                    ..exchange
                }),
                ..clean
            },
        ] {
            assert_eq!(ready(ack), Ok(false));
        }
        let base = FrameDelivery {
            frame: FrameSequence {
                sequence: 10,
                ..offered
            },
            source: ObservationRef {
                observation_id: 9.try_into().unwrap(),
                ..source
            },
            ..clean
        };
        let unchanged = FrameDelivery {
            acknowledged_baseline: Some(base.frame),
            ..clean
        };
        assert_eq!(ready(unchanged), Ok(false));
        assert_eq!(
            pending.ready(now, &active, 12, offered, Some(unchanged), Some(base)),
            Ok(true)
        );
        assert_eq!(
            pending.ready(pending.deadline, &active, 12, offered, Some(clean), None),
            Err(RefusalCode::FrameDeliveryTimeout)
        );
        let mut current = Some(active.clone());
        let mut pending = Some(pending);
        let mut stale = active.clone();
        stale.origin.generation_id -= 1;
        assert!(!stale.retire(&mut current, &mut pending));
        assert!(current.is_some() && pending.is_some());
        assert!(active.retire(&mut current, &mut pending));
        assert!(current.is_none() && pending.is_none());
    }
}
