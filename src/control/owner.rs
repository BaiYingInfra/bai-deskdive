//! The only writer of session state. Slow work is polled alongside input and
//! HUD events. A second operation cannot start until the first one has drained.
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::desktop::{InputEvent, InputKind, InputSource, TextEntryEvidence, WindowIdentity};
use crate::models::{BrainEvent, BrainInput, BudgetGuard, Ctx, Output, Pcm, SpeechEvent};
use crate::overlay::{HudContext, HudCue, HudCueKind, HudPhase, OverlayEvent, PillState, Scene};

use super::{work::Work, *};
use SessionState::*;
use gate::effect;

pub(super) mod admission;
pub(super) mod authority;
mod dialogue;
mod office;
mod preview;
mod symbol;
use dialogue::{Destination, Dialogue, Microphone, ToolCall, TurnWork, next_work};
pub(super) mod external;
mod feedback;
mod intervention;
mod ledger;
use super::execution::{Attempt, Policy};
use crate::session_events::{LocalSessionEvents, SessionFact};
use intervention::InputUse;
pub(super) mod session;
mod shell;
use feedback::ActionFeedback;
use session::Step;

const KEY_DELIVERED: &str = "No confirmed target change";
const MAX_AUDIO_CHUNKS: usize = 512;
const MAX_AUDIO_SAMPLES: usize = 24_000 * 60;

fn describe_step(update: &Update) -> Option<String> {
    match update {
        Update::Ready(Action::Click { count, .. }) => Some(
            if *count >= 2 {
                "正在双击目标位置…"
            } else {
                "正在点击目标位置…"
            }
            .into(),
        ),
        Update::Ready(Action::Move { .. }) => Some("正在移动光标…".into()),
        Update::Ready(Action::Drag { .. }) => Some("正在拖拽目标…".into()),
        Update::Ready(Action::Draw { .. }) => Some("正在绘制图形…".into()),
        Update::Ready(Action::Scroll { delta, .. }) => Some(
            if *delta > 0 {
                "正在向上滚动…"
            } else {
                "正在向下滚动…"
            }
            .into(),
        ),
        Update::Ready(Action::Text(_)) => Some("正在输入文字…".into()),
        Update::Ready(Action::Key { chord }) if !chord.is_empty() => {
            Some(format!("正在按下 {}…", chord.join("+")))
        }
        Update::Ready(Action::Wait(_)) => Some("正在等待界面响应…".into()),
        Update::Ready(Action::Inspect { .. }) => Some("正在观察屏幕变化…".into()),
        Update::Ready(Action::Clear) => Some("正在清除屏幕标注…".into()),
        Update::SemanticAction { intent, .. } => Some(
            match intent.to_ascii_lowercase().as_str() {
                "focus_window" => "正在切换窗口…",
                "launch_app" => "正在启动应用…",
                "open_url" => "正在打开网页…",
                "clipboard_paste" => "正在粘贴内容…",
                _ => "正在执行系统操作…",
            }
            .into(),
        ),
        Update::Block(_) => Some("正在执行连续步骤…".into()),
        _ => None,
    }
}

impl block::WorkflowScope {
    fn check_frame(
        &self,
        desktop: &dyn DesktopBackend,
        frame: &Observation,
    ) -> Result<(), DesktopError> {
        if desktop.binding().reference != self.binding {
            return Err(DesktopError::Preflight(RefusalCode::SurfaceRevoked));
        }
        let window = desktop.window_identity(frame);
        let outer = execution::window_geometry(desktop, frame).map(|g| g.outer_bounds);
        if frame.bounds != self.bounds
            || frame.monitors != self.monitors
            || desktop
                .layout_revision(frame.observation_id)
                .unwrap_or(self.topology)
                != self.layout
            || outer.is_none()
            || !window.as_ref().is_some_and(|current| {
                (current == &self.window && outer == Some(self.outer)) || self.owns_popup(current)
            })
        {
            return Err(DesktopError::Preflight(RefusalCode::StaleTarget));
        }
        Ok(())
    }

    async fn check(&self, work: &Work, wait: bool) -> Result<(), ControlError> {
        use crate::desktop::CheckResult;
        let frame = work
            .last
            .as_ref()
            .ok_or(DesktopError::Preflight(RefusalCode::StaleContext))?;
        self.check_frame(work.desktop.as_ref(), frame)?;
        // Only Owner can rebind after the previous dispatch has settled.
        if !wait && work.desktop.window_identity(frame).as_ref() != Some(&self.window) {
            return Err(DesktopError::Preflight(RefusalCode::StaleTarget).into());
        }
        if work.topology != self.topology || Instant::now() >= self.deadline {
            return Err(DesktopError::Preflight(RefusalCode::StaleContext).into());
        }
        if !self.excluded_apps.is_empty() {
            let desktop = work.desktop.clone();
            let bounds = self.bounds;
            let apps = self.excluded_apps.clone();
            let check =
                tokio::task::spawn_blocking(move || desktop.check_app_exclusion(bounds, &apps));
            work.wait(async {
                if matches!(check.await, Ok(CheckResult::Matched)) {
                    Ok(())
                } else {
                    Err(DesktopError::Preflight(RefusalCode::PolicyDenied))
                }
            })
            .await?;
        }
        // Wait has no primitive, so no native dispatch edge to probe for us.
        if wait {
            let target = work.target(frame, None).await?;
            if target.same_window() != CheckResult::Matched {
                return Err(DesktopError::Preflight(RefusalCode::StaleTarget).into());
            }
            work.wait(async {
                match work.desktop.preflight(&target).await {
                    CheckResult::Matched => Ok(()),
                    CheckResult::Changed => Err(DesktopError::Preflight(RefusalCode::StaleTarget)),
                    _ => Err(DesktopError::Preflight(RefusalCode::PreflightUnavailable)),
                }
            })
            .await?;
        }
        Ok(())
    }
}

impl Attempt {
    fn interrupted_input(&self, started_at: Instant) -> Option<ResultMsg> {
        let p = self.progress.lock().unwrap();
        if !matches!(
            p.dispatch,
            DispatchDisposition::Partial | DispatchDisposition::Uncertain
        ) {
            return None;
        }
        // A failed native write has no backend Receipt. Bound the attempt
        // with the Owner's clock and keep its original dispatch observation.
        let source = p.evidence.dispatched_against?;
        let reason = p
            .refusal
            .map_or("Input delivery uncertain", |code| self.refusal_detail(code));
        Some(ResultMsg::AppliedUnverified {
            receipt: Receipt {
                observation_id: source.observation_id.get(),
                started_at,
                completed_at: Instant::now(),
            },
            reason: reason.into(),
        })
    }

    fn keyboard_progress(
        &self,
        desktop: &dyn DesktopBackend,
        before: &Observation,
        after: &Observation,
        receipt: Receipt,
    ) -> bool {
        use crate::frame::{CaretContext, RoiComparison, compare_roi};
        let Some(bound) = self.bound.get() else {
            return false;
        };
        let request = bound.request();
        let policy::PolicyAction::Native(step) = &request.action else {
            return false;
        };
        {
            let p = self.progress.lock().unwrap();
            if p.dispatch != DispatchDisposition::Dispatched
                || p.refusal.is_some()
                || p.held.as_ref().is_some_and(|held| !held.clear())
            {
                return false;
            }
        }
        let (Some(target), Some(current)) = (&before.active_window, &after.active_window) else {
            return false;
        };
        if before.observation_id != receipt.observation_id
            || after.observation_id == before.observation_id
            || after.captured_at < receipt.completed_at
            || desktop.held_inputs().is_some_and(|held| !held.clear())
            || request.target.evidence.foreground.is_none()
            || request.target.evidence.foreground != desktop.window_identity(after)
            || before.bounds != after.bounds
            || before.monitors != after.monitors
            || before.frame.dimensions() != after.frame.dimensions()
            || target.bounds != current.bounds
        {
            return false;
        }
        let roi = match gate::visible_bounds(desktop, before, after) {
            gate::VisibleBounds::Inconsistent => return false,
            gate::VisibleBounds::Matched(bounds) => bounds,
            gate::VisibleBounds::Absent => target.bounds.unwrap_or(before.bounds),
        };
        let context = CaretContext::Review {
            plain_enter: matches!(step, ResolvedStep::Key { chord }
                if matches!(chord.as_slice(), [key] if matches!(key.to_ascii_lowercase().as_str(), "enter" | "return" | "kp_enter"))),
            text_action: matches!(step, ResolvedStep::Text(_)),
            outside_checked_spatial_pins: false,
        };
        compare_roi(before, after, roi, context) == RoiComparison::MeaningfulChange
            && !moved_caret(before, after, roi)
    }
}

// A moved caret erases one stroke and draws the same stroke elsewhere.
// Two new strokes, or any additional edit, are still meaningful changes.
fn moved_caret(before: &Observation, after: &Observation, roi: Rect) -> bool {
    let Some((x, y, width, height)) = crate::frame::frame_roi(before, roi) else {
        return false;
    };
    #[derive(Default)]
    struct Stroke {
        left: u32,
        right: u32,
        top: u32,
        bottom: u32,
        last_run: std::ops::Range<u32>,
        shortest: u32,
        pixels: u32,
        brightness: i32,
    }
    impl Stroke {
        fn dimensions(&self) -> Option<(u32, u32)> {
            let w = self.right - self.left;
            let h = self.bottom - self.top;
            (h >= 8.max(4 * w) && self.shortest >= w.div_ceil(2) && self.pixels * 4 >= w * h * 3)
                .then_some((w, h))
        }
    }

    let mut bars = [Stroke::default(), Stroke::default()];
    for row in y..y + height {
        let start = (row as usize * before.frame.width() as usize + x as usize) * 4;
        let end = start + width as usize * 4;
        let a = &before.frame.as_raw()[start..end];
        let b = &after.frame.as_raw()[start..end];
        if a == b {
            continue;
        }
        let mut changed = a
            .as_chunks::<4>()
            .0
            .iter()
            .zip(b.as_chunks::<4>().0)
            .enumerate()
            .filter_map(|(col, (a, b))| {
                if (0..3).all(|i| a[i].abs_diff(b[i]) <= 3) {
                    return None;
                }
                let delta = (0..3)
                    .map(|i| i32::from(b[i]) - i32::from(a[i]))
                    .sum::<i32>();
                Some((col as u32, delta))
            })
            .peekable();
        while let Some((left, mut delta)) = changed.next() {
            let mut right = left + 1;
            while let Some((_, brightness)) = changed.next_if(|&(col, _)| col == right) {
                right += 1;
                if right - left > 4 {
                    return false;
                }
                delta += brightness;
            }
            // A tapered edge may widen on either side. Only overlapping
            // runs in consecutive rows belong to the same stroke.
            let Some(bar) = bars.iter_mut().find(|bar| {
                bar.pixels == 0
                    || (bar.bottom == row && left < bar.last_run.end && right > bar.last_run.start)
            }) else {
                return false;
            };
            if bar.pixels == 0 {
                bar.left = left;
                bar.top = row;
                bar.shortest = right - left;
            }
            bar.last_run = left..right;
            bar.left = bar.left.min(left);
            bar.right = bar.right.max(right);
            bar.bottom = row + 1;
            if bar.right - bar.left > 4 || bar.bottom - bar.top > 64 {
                return false;
            }
            bar.shortest = bar.shortest.min(right - left);
            bar.pixels += right - left;
            bar.brightness += delta;
        }
    }
    let [first, second] = bars;
    first.brightness.signum() * second.brightness.signum() == -1
        && first
            .dimensions()
            .is_some_and(|size| second.dimensions() == Some(size))
}

type Job = BoxFuture<'static, (Work, Completion)>;

async fn capture_probe(
    work: &Work,
) -> Result<(TextEntryEvidence, Option<WindowIdentity>), ControlError> {
    TextEntryEvidence::with_probe(async {
        let entry = work.wait(work.desktop.text_entry_evidence()).await?;
        let window = entry.sampled_window(None);
        Ok((entry, window))
    })
    .await
}

fn capture_denied(
    entry: &TextEntryEvidence,
    window: Option<&WindowIdentity>,
    protected: &[WindowIdentity],
    unidentified: bool,
) -> bool {
    matches!(entry, TextEntryEvidence::Protected)
        || (unidentified && !matches!(entry, TextEntryEvidence::Clear))
        || (!protected.is_empty()
            && window.is_none_or(|window| {
                protected.contains(window) && !matches!(entry, TextEntryEvidence::Clear)
            }))
}

struct Sampling {
    cancel: CancellationToken,
    capture: BoxFuture<'static, (ExchangeRef, Result<Observation, ControlError>)>,
}

impl Sampling {
    async fn drain(pending: Option<Self>) {
        if let Some(sample) = pending {
            sample.cancel.cancel();
            // Work pairs every hidden capture with a restore, even on cancellation.
            let _ = sample.capture.await;
        }
    }
}
type ShortcutCheck = BoxFuture<
    'static,
    (
        CommandOrigin,
        String,
        Option<CommandReply>,
        Result<Update, ControlError>,
    ),
>;
type MemoryReloadTask = (
    Reply<()>,
    tokio::task::JoinHandle<Result<crate::config::MemorySnapshot, ControlError>>,
);

#[derive(Default)]
pub(super) struct PromptExtras {
    pub(super) a11y: Option<String>,
    pub(super) app_hint: Option<String>,
    pub(super) cdp_dom: Option<String>,
    pub(super) handover_goal: Option<(String, String)>,
}

enum Completion {
    Office(
        ProposalOrigin,
        Option<Reply<()>>,
        Result<(office::Plan, Update), ControlError>,
    ),
    Prompt(
        ProposalOrigin,
        Option<Reply<()>>,
        Result<BrainInput, ControlError>,
        Option<Update>,
        PromptExtras,
    ),
    Admitted(Destination, Update, Result<AdmissionDecision, ControlError>),
    Protected(Destination, WindowIdentity),
    Submitted(
        Destination,
        Option<gate::ActionProgress>,
        Result<ResultMsg, ControlError>,
    ),
    Observed(
        Reply<Observation>,
        Result<Observation, ControlError>,
        Option<WindowIdentity>,
    ),
    FrameDemanded(ExchangeRef, Result<Observation, ControlError>),
    Annotated(
        Destination,
        Result<Option<Arc<AnnotationLayer>>, ControlError>,
        Option<ResultMsg>,
    ),
}

impl Completion {
    fn protected(&self) -> bool {
        let error = match self {
            Self::Office(_, _, Err(error))
            | Self::Prompt(_, _, Err(error), _, _)
            | Self::Admitted(_, _, Err(error))
            | Self::Submitted(_, _, Err(error))
            | Self::Observed(_, Err(error), _)
            | Self::FrameDemanded(_, Err(error))
            | Self::Annotated(_, Err(error), _) => error,
            _ => return false,
        };
        matches!(
            error,
            ControlError::Desktop(DesktopError::Preflight(RefusalCode::ProtectedEntry))
        )
    }
}

#[derive(PartialEq)]
enum MonitorState {
    Healthy,
    Failed,
}

type Pricing = Arc<dyn Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync>;

// Bind the selected route only during construction. Concurrent control owners
// may use different providers and must never share a process-wide price.
tokio::task_local! { static ROUTE_PRICING: Pricing; }

impl ControlHandle {
    /// Start with a quote for cumulative Brain usage in micro-USD. Return
    /// None when the active route cannot be priced, including partial usage.
    pub async fn start_with_pricing(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        quote: impl Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync + 'static,
    ) -> Result<Self, ControlError> {
        ROUTE_PRICING
            .scope(
                Arc::new(quote),
                start_control(config, desktop, overlay, audio, models),
            )
            .await
    }
}

pub(super) struct Owner {
    pub(super) shell: shell::ShellSession,
    late_protection: (
        mpsc::UnboundedSender<LateProtected>,
        mpsc::UnboundedReceiver<LateProtected>,
    ),
    pub(super) handoff_isolation: tokio::sync::watch::Sender<bool>,
    pub(super) active_tap: tokio::sync::watch::Sender<Option<u64>>,
    pub(super) handoff_managed: Arc<AtomicBool>,
    pub(super) image_responses: Arc<tokio::sync::RwLock<()>>,
    pub(super) handoff_updates: tokio::sync::watch::Sender<(HandoffStatus, bool)>,
    resume_gate: ResumeGate,
    handoff_stop_failed: bool,
    handoff_idle: Option<BoxFuture<'static, ()>>,
    budget: Option<BudgetGuard>,
    monitor: MonitorState,
    input_use: InputUse,
    input_window: Arc<Mutex<feedback::InputWindow>>,
    clock: crate::recording::audio::SessionClock,
    hint_repaint: Option<BoxFuture<'static, Result<(), OverlayError>>>,
    f8_down: bool,
    status: ControlStatus,
    events: broadcast::Sender<SessionEvent>,
    job: Option<Job>,
    cancelled_job: Option<ControlError>,
    media_drain: Option<BoxFuture<'static, Result<(), AudioError>>>,
    shortcut_check: Option<ShortcutCheck>,
    last: Option<Observation>,
    client_observation: Option<Observation>,
    client_monitor_id: Option<String>,
    client_max_size: Option<(u32, u32)>,
    capture_request: CaptureRequest,
    token: CancellationToken,
    config: ControlConfig,
    brain_timeout: Duration,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    audio: Option<Arc<dyn AudioBackend>>,
    models: ModelBundle,
    annotations: Option<Arc<AnnotationLayer>>,
    last_escape: Option<InputEvent>,
    last_scroll: Option<(Instant, i32)>,
    pending_followup: Option<String>,
    pending_handover_goal: Option<(String, String)>,
    pending_finish_summary: Option<String>,
    semantic_replay: replay::SemanticReplayStore,
    active_replay_key: Option<(String, String)>,
    pending_replay_step: Option<(String, String, replay::ReplayStep)>,
    last_objective: Option<String>,
    motion: intervention::MotionWindow,
    passive: Option<Sampling>,
    deferred_capture: Option<gate::DeferredCapture>,
    decider_calls_saved: u64,
    bytes_avoided: u64,
    block: Option<block::BlockRun>,
    still_notice: Option<(StillExportNotice, Instant)>,
    active_command: Option<ToolCall>,
    hud_command: Option<Arc<str>>,
    hud_seq: Arc<AtomicU64>,
    has_partial: bool,
    voice_revision: u64,
    voice_active: bool,
    foreground: (
        mpsc::Sender<crate::config::PromptTarget>,
        mpsc::Receiver<crate::config::PromptTarget>,
    ),
    instant_turn: bool,
    preview_provider:
        std::sync::OnceLock<Option<Arc<crate::desktop::semantic::SemanticCoordinator>>>,
    command_origin: Option<CommandOrigin>,
    command_acted: bool,
    report: CommandReport,
    terminal: Option<Reply<CommandReport>>,
    session_tag: String,
    protected_input: bool,
    admission: AdmissionStamp,
    retire_provider: bool,
    protected_windows: Arc<Vec<WindowIdentity>>,
    audio_queue: VecDeque<(u64, Pcm)>,
    playing_turn: Option<u64>,
    dialogue: Option<Dialogue>,
    speech: Option<Microphone>,
    playback: Option<BoxFuture<'static, Result<(), AudioError>>>,
    stream_speech: Option<crate::models::voice_output::SentenceSpeech>,
    stream_speech_closed: bool,
    heard_revision: u64,
    runtime: ControlRuntime,
    muted: bool,
    authority: authority::Authority,
    voice_grant: Option<GrantLease>,
    memory_reload_task: Option<MemoryReloadTask>,
    remote: external::Remote,
    context: crate::context::SessionContext,
    replacement_summary: Option<String>,
    next_exchange: u64,
    redirect_deadlines: Option<TaskDeadlines>,
    binding: SurfaceBinding,
    index: Box<crate::desktop::ObservationIndex>,
    started: Instant,
    topology: u64,
    monitors: Vec<crate::desktop::MonitorInfo>,
    stream: LocalSessionEvents,
    next_pause: u64,
    pause: Option<PauseId>,
    intervention: Option<InterventionOrigin>,
    takeover: Option<intervention::Takeover>,
    next_proposal: u64,
    attempt: Option<Arc<Attempt>>,
    unresolved: Vec<ledger::PendingReceipt>,
    reconcile_after: Option<Instant>,
    policy: Arc<Policy>,
    holding: Option<Arc<Attempt>>,
    release_retry_finished: bool,
    held: HeldInputs,
    held_step: Option<StepRef>,
    local_locale: crate::i18n::Locale,
    local_skin: crate::config::SkinId,
    local_anchor: crate::config::HudAnchor,
    local_style: crate::config::HudStyle,
    turn: Option<session::Task>,
    turn_id: u64,
    dry_run_steps: Vec<Step>,
    last_usage: crate::models::brain::Usage,
    active_step: Option<Step>,
    visual_history: crate::frame::EphemeralVisualHistory,
}

impl Owner {
    // Recheck the actual capture before motion comparisons, history or delivery.
    // Focus can switch between the native probe and acquisition.
    fn frame_refusal(&self, frame: &Observation) -> Option<RefusalCode> {
        if self.binding.kind != SurfaceKind::Native {
            return None;
        }
        let window = self.desktop.window_identity(frame)?;
        if self.protected_windows.contains(&window) {
            return Some(RefusalCode::ProtectedEntry);
        }
        let app = window.app.as_deref()?;
        let platform = if self.policy.win32() {
            crate::desktop::EntryPlatform::Windows
        } else {
            crate::desktop::EntryPlatform::default()
        };
        (policy::ObservationAllowlist(&self.config.privacy).excludes(platform, app)
            || (self.config.boundaries.protect_password_managers
                && crate::desktop::is_password_manager(app)))
        .then_some(RefusalCode::PolicyDenied)
    }

    fn publication_refusal(&mut self, work: &Work, completion: &Completion) -> Option<RefusalCode> {
        if completion.protected() || matches!(work.entry, Some(TextEntryEvidence::Protected)) {
            return Some(RefusalCode::ProtectedEntry);
        }
        if self.visibility_changed() || self.desktop.binding() != work.binding {
            return Some(RefusalCode::StaleContext);
        }
        if work.capture_failed.load(Ordering::Relaxed)
            || matches!(completion, Completion::Observed(_, Err(_), _))
        {
            return None;
        }
        let frame = work.last.as_ref()?;
        if (self.protected_input || !self.protected_windows.is_empty())
            && matches!(work.entry, Some(TextEntryEvidence::Clear))
            && let Some(focus) = self.desktop.window_identity(frame)
        {
            // A Clear must identify the same foreground and pass any action recheck.
            let clear = match completion {
                Completion::Observed(_, Ok(_), Some(window)) => window == &focus,
                Completion::Admitted(_, _, Ok(AdmissionDecision::Allow)) => self
                    .attempt
                    .as_ref()
                    .and_then(|a| a.bound.get())
                    .is_some_and(|bound| {
                        let request = bound.request();
                        bound.decision() == BoundaryDecision::Allow
                            && request.target.evidence.foreground.as_ref() == Some(&focus)
                            && request.entry.as_ref().is_some_and(|entry| {
                                entry.sample.state == crate::desktop::EntryState::Clear
                                    && entry.window.as_ref() == Some(&focus)
                            })
                    }),
                _ => false,
            };
            if clear {
                self.clear_protection(&focus);
            }
        }
        self.frame_refusal(frame)
    }

    async fn reject_publication(&mut self, work: &Work, completion: Completion, code: RefusalCode) {
        // A repeated unavailable sample withholds the frame without reopening
        // a handoff the operator already resumed.
        let handoff = code == RefusalCode::ProtectedEntry
            && !(matches!(completion, Completion::Observed(..))
                && matches!(
                    work.entry,
                    Some(TextEntryEvidence::Unavailable | TextEntryEvidence::UnknownFocus { .. })
                ));
        if handoff {
            if matches!(completion, Completion::Protected(..)) {
                self.complete(completion).await;
                return;
            }
            if let Completion::Observed(_, _, window) = &completion {
                self.handoff_for(window.clone());
            } else {
                self.begin_handoff();
            }
            if matches!(
                completion,
                Completion::Admitted(..) | Completion::Submitted(..)
            ) {
                self.complete(completion).await;
                return;
            }
        } else {
            self.revoke_observations();
        }
        if let Completion::Admitted(reply, _, Ok(AdmissionDecision::Block(reason))) = completion {
            self.finish_step(reply, Ok(ResultMsg::Failed(reason)));
        } else {
            self.settle_cancelled(work, completion, DesktopError::Preflight(code).into());
        }
        if handoff || self.turn.is_some() {
            let _ = self.interrupt(Paused).await;
        }
    }

    pub(super) fn emit_timeline(&self, event: ControlTimelineEvent) {
        if let Some(sink) = &self.runtime.timeline {
            sink(event);
        }
    }

    pub(super) fn revoke_visual_history(&mut self) {
        self.visual_history.revoke_and_zeroize();
    }

    pub(super) fn new(
        mut config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        runtime: ControlRuntime,
    ) -> Self {
        let events = broadcast::channel(256).0;
        // A bound session meter checks each route at dispatch, including its FreeLocal exemption.
        let brain_limit = config
            .max_session_micro_usd
            .filter(|_| runtime.session_meter.is_none());
        let budget = brain_limit.map(|limit| {
            let pricing = runtime
                .pricing
                .clone()
                .or_else(|| ROUTE_PRICING.try_with(Arc::clone).ok());
            let brain = models.brain.clone();
            let events = events.clone();
            let spent = Mutex::new((0_u64, 0_u64));
            let warned = AtomicBool::new(false);
            BudgetGuard::new(move || {
                let (retired_base, current_meter) = &mut *spent.lock().unwrap();
                if let Some(total) = pricing.as_ref().and_then(|price| price(brain.usage())) {
                    // A lower cumulative quote starts a new meter after retirement.
                    if total < *current_meter {
                        *retired_base = retired_base.saturating_add(*current_meter);
                    }
                    *current_meter = total;
                } else if limit != 0 && !warned.swap(true, Ordering::Relaxed) {
                    let _ = events.send(SessionEvent::Error(
                        "Brain pricing unavailable. The session spending limit cannot be verified."
                            .into(),
                    ));
                }
                retired_base.saturating_add(*current_meter) >= limit
            })
        });
        let session_id = Uuid::new_v4().to_string();
        let instance_id = Uuid::new_v4();
        // Policy binds the boundaries to the desktop. Snapshot visibility only
        // afterwards so the first registration and capture share its revision.
        config.privacy =
            crate::config::effective_visibility(&config.privacy, &config.boundaries).privacy;
        let policy = Arc::new(Policy::new(&config, desktop.as_ref()));
        let binding = desktop.binding();
        let visibility_revision = desktop.visibility_revision();
        let mut authority = Authority::new();
        authority.bind(binding.reference);
        let mut context = crate::context::SessionContext::default();
        let admission = AdmissionStamp {
            binding: binding.reference,
            visibility_revision,
            protection_revision: 0,
            focus_generation: 0,
        };
        context.update_admission(admission, crate::desktop::ProtectionState::Ordinary, 0);
        context.configure_brain(
            Default::default(),
            runtime
                .voice_output
                .as_ref()
                .is_some_and(|voice| voice.stream_sentences()),
            desktop.supports_hold().then_some(Update::Hold),
        );
        context
            .reload_memory(config.memory.snapshot.clone())
            .expect("validated memory");
        if let Some(audio) = audio.as_ref()
            && let Some(session) = audio.session()
        {
            let (active_in, active_out) = audio.active_devices();
            session.set_topology(
                &config.audio_topology,
                active_in.as_deref(),
                active_out.as_deref(),
            );
        }
        let visual_history = crate::frame::EphemeralVisualHistory::new(config.visual_history);
        Self {
            shell: Default::default(),
            remote: external::Remote::new(
                &session_id,
                instance_id,
                &config,
                desktop.as_ref(),
                overlay.as_ref(),
            ),
            index: Box::new(crate::desktop::ObservationIndex::new(
                crate::desktop::index::ObservationScope {
                    instance_id,
                    session_id: &session_id,
                    binding: binding.reference,
                },
            )),
            stream: LocalSessionEvents::new(
                &config.session_events,
                instance_id,
                session_id.clone(),
            ),
            binding,
            context,
            replacement_summary: None,
            next_exchange: 0,
            redirect_deadlines: None,
            started: Instant::now(),
            topology: 1,
            monitors: Vec::new(),
            next_pause: 0,
            pause: None,
            intervention: None,
            takeover: None,
            next_proposal: 0,
            attempt: None,
            unresolved: Vec::new(),
            reconcile_after: None,
            holding: None,
            release_retry_finished: false,
            held: HeldInputs::default(),
            held_step: None,
            policy,
            late_protection: mpsc::unbounded_channel(),
            handoff_isolation: tokio::sync::watch::channel(false).0,
            active_tap: tokio::sync::watch::channel(None).0,
            handoff_managed: Arc::default(),
            image_responses: Arc::default(),
            handoff_updates: tokio::sync::watch::channel((
                HandoffStatus::from_config(&config, ResumeGate::Ordinary),
                false,
            ))
            .0,
            resume_gate: ResumeGate::Ordinary,
            handoff_stop_failed: false,
            handoff_idle: None,
            budget,
            monitor: MonitorState::Healthy,
            input_use: InputUse::Free,
            input_window: Default::default(),
            clock: Default::default(),
            hint_repaint: None,
            f8_down: false,
            events,
            status: ControlStatus {
                supervision: None,
                session_id,
                generation_id: 1,
                scene_revision: 0,
                observation_id: None,
                next_seq: 1,
                state: Ready,
                review_id: None,
                execution_epoch: ExecutionEpoch(1),
                grant_owner: None,
                pause_cause: None,
                error_pause: false,
            },
            token: CancellationToken::new(),
            job: None,
            cancelled_job: None,
            media_drain: None,
            shortcut_check: None,
            last: None,
            client_observation: None,
            client_monitor_id: None,
            client_max_size: None,
            capture_request: config.capture.clone(),
            brain_timeout: models.brain.turn_timeout().unwrap_or(config.model_timeout),
            config,
            desktop,
            overlay,
            audio,
            models,
            annotations: None,
            last_escape: None,
            last_scroll: None,
            pending_followup: None,
            pending_handover_goal: None,
            pending_finish_summary: None,
            semantic_replay: Default::default(),
            active_replay_key: None,
            pending_replay_step: None,
            last_objective: None,
            motion: Default::default(),
            passive: None,
            deferred_capture: None,
            decider_calls_saved: 0,
            bytes_avoided: 0,
            block: None,
            still_notice: None,
            active_command: None,
            hud_command: None,
            hud_seq: Arc::default(),
            has_partial: false,
            voice_revision: 0,
            voice_active: false,
            foreground: mpsc::channel(1),
            instant_turn: false,
            preview_provider: Default::default(),
            command_origin: None,
            command_acted: false,
            report: CommandReport::new(CommandOutcome::Incomplete),
            session_tag: crate::logging::session_tag(),
            protected_input: false,
            admission,
            retire_provider: false,
            protected_windows: Arc::default(),
            terminal: None,
            audio_queue: VecDeque::new(),
            playing_turn: None,
            dialogue: None,
            speech: None,
            playback: None,
            stream_speech: None,
            stream_speech_closed: false,
            heard_revision: 0,
            runtime,
            muted: false,
            authority,
            voice_grant: None,
            memory_reload_task: None,

            local_locale: crate::i18n::Locale::default(),
            local_skin: crate::config::SkinId::default(),
            local_anchor: crate::config::HudAnchor::default(),
            local_style: crate::config::HudStyle::default(),
            turn: None,
            turn_id: 0,
            dry_run_steps: Vec::new(),
            last_usage: crate::models::brain::Usage::default(),
            active_step: None,
            visual_history,
        }
    }

    fn handoff_status(&self) -> HandoffStatus {
        HandoffStatus::from_config(&self.config, self.resume_gate)
    }

    fn spending_limit_reached(&self) -> bool {
        self.budget.as_ref().is_some_and(BudgetGuard::exceeded)
    }

    fn set_monitor(&mut self, state: MonitorState) {
        self.motion.clear();
        self.monitor = state;
    }

    pub(super) async fn run(
        mut self,
        mut controls: mpsc::Receiver<Control>,
        mut requests: mpsc::Receiver<Request>,
        mut inputs: BoxStream<'static, Result<InputEvent, DesktopError>>,
        hud: BoxStream<'static, Result<OverlayEvent, OverlayError>>,
    ) {
        let mut hud = hud.fuse();
        let mut adapter = self.desktop.adapter_events().fuse();
        let mut panel = self.overlay.panel_actions().fuse();
        let mut tray_actions = self
            .runtime
            .tray
            .as_ref()
            .map(|tray| tray.actions())
            .unwrap_or_else(|| Box::pin(futures::stream::pending()))
            .fuse();
        let mut tray_avail = match self.runtime.tray.as_ref() {
            Some(tray) => {
                let mut rx = tray.availability();
                self.overlay.set_tray_availability(*rx.borrow_and_update());
                rx
            }
            None => tokio::sync::watch::channel(crate::tray::TrayAvailability::Unavailable).1,
        };
        let mut watch_tray = self.runtime.tray.is_some();
        self.overlay.set_motion_trail(self.config.motion_trail);
        let mut state = self.status.state;
        let mut previous_handoff = (self.handoff_status(), self.handoff_stop_failed);
        loop {
            self.refresh_privacy().await;
            // Arm before testing idle so the last read cannot fall between
            // the idle check and registration of the receiver wakeup.
            let feedback_wakeup = self.dialogue.as_ref().and_then(Dialogue::feedback_wakeup);
            let draining_audio = self.settle_turn().await;
            if let Some(brain) = &self.dialogue {
                brain.refresh_projection(&self.context, self.config.task_kind, self.heard_revision);
            }
            let presented = self.presented_state();
            let handoff = (self.handoff_status(), self.handoff_stop_failed);
            let changed = handoff != previous_handoff;
            if changed {
                previous_handoff = handoff;
                self.handoff_updates.send_replace(handoff);
                self.refresh_capabilities();
            }
            if state != presented || changed {
                state = presented;
                let _ = self.events.send(SessionEvent::State(state));
                self.refresh_local_panel();
            }
            let deadline = self.turn.as_ref().and_then(|task| {
                task.deadlines
                    .response_end
                    .into_iter()
                    .chain(task.deadline)
                    .min()
            });
            // A workflow's absolute bound also covers preparation and encoding.
            let workflow_deadline = self
                .block
                .as_ref()
                .and_then(|run| run.workflow.as_ref())
                .map(|scope| scope.deadline);
            let recognition_deadline = self
                .dialogue
                .as_ref()
                .filter(|brain| brain.committed.turn_id == 0)
                .and_then(|brain| brain.deadline);
            let deadline = deadline
                .into_iter()
                .chain(workflow_deadline)
                .chain(recognition_deadline)
                .min()
                .filter(|_| self.cancelled_job.is_none());
            let backlogged = self.dialogue.as_ref().and_then(Dialogue::backlogged);
            // A retry can already have published Released and a notification.
            let cleanup = self.holding.clone().filter(|_| self.attempt.is_none());
            let expiry = self.remote.registry.next_expiry(REGISTRATION_TIMEOUT);
            let history_expiry = self.visual_history.expire();
            let hint_deadline = self.remote.hint.as_ref().map(|(_, until, _)| *until);
            let can_request = self.job.is_none() && self.shortcut_check.is_none();
            let can_sample = self.dialogue.is_some()
                && self.authority.is_active()
                && self.status.state == Running
                && self.input_use == InputUse::Free
                && !self.protected_input
                && self.passive.is_none()
                && !self.active_automated_control(Instant::now())
                && (self.job.is_none() || self.observing());
            let has_work = self.has_work();
            tokio::select! {
                biased;
                _ = async { tokio::time::sleep_until(expiry.unwrap()).await }, if expiry.is_some() => {
                    let working = self.remote.active();
                    let expired = self.remote.registry.expire_inactive(Instant::now(), REGISTRATION_TIMEOUT);
                    for &client in &expired {
                        self.forget_client(client);
                    }
                    for connection in &self.remote.connections {
                        if expired.contains(&connection.binding().registration_id) {
                            connection.revoke();
                        }
                    }
                    if expired.iter().any(|client| self.shell.owns(*client)) {
                        self.shell_disconnected().await;
                    } else if (working && !self.remote.active()) || self.remote.inflight.as_ref().is_some_and(|m|expired.contains(&m.client)) {
                        let _ = self.end_task().await;
                    }
                }
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                    if recognition_deadline.is_some_and(|end| Instant::now() >= end) {
                        self.dialogue = None;
                        self.report_error(ModelError::DeadlineExceeded);
                    } else if self.shell.running()
                        && self
                            .turn
                            .as_ref()
                            .and_then(|t| t.deadline)
                            .is_some_and(|end| Instant::now() >= end)
                    {
                        self.cancel_shell(crate::shell::ShellFailure::ShellTimeout).await;
                    } else if workflow_deadline.is_some_and(|until| Instant::now() >= until) {
                        self.fail_control(ModelError::DeadlineExceeded).await;
                    } else {
                        self.fail_task(ModelError::DeadlineExceeded, FailureDetail::new(FailureStage::Brain, FailureKind::Deadline)).await;
                    }
                }
                Some(message) = adapter.next() => {
                    if matches!(message, crate::surface::AdapterMessage::Close) {
                        if self.status.state == Terminated { continue; }
                        self.set_monitor(MonitorState::Failed);
                        let _ = self.pause_for(PauseCause::MonitorLost).await;
                    } else {
                        let _ = self.adapter(message).await;
                    }
                }
                input = inputs.next(), if self.monitor != MonitorState::Failed => match input {
                    Some(Ok(event)) => {
                        self.input(event).await;
                    }
                    failure => {
                        self.set_monitor(MonitorState::Failed);
                        let caps = self.desktop.capabilities();
                        if caps.capture && !caps.input_injection && self.attempt.is_none()
                            && self.holding.is_none() && self.held.clear() && self.block.is_none()
                            && !self.active_automated_control(Instant::now())
                            && self.desktop.held_inputs().is_none_or(|held| held.clear()) {
                            // The optional monitor cannot revoke read-only observation.
                            continue;
                        }
                        self.status.pause_cause = Some(PauseCause::MonitorLost);
                        let reason = failure.and_then(Result::err).map_or_else(|| "disconnected".into(), |e| e.to_string());
                        self.fail_control(format!("Physical input monitor unavailable: {reason}")).await;
                    }
                },
                event = self.shell.next() => {
                    self.shell_event(event).await;
                    if self.status.state == Running && self.job.is_none() {
                        let _ = self.present().await;
                    }
                }
                Some(target) = self.foreground.1.recv() => {
                    use crate::config::PromptTarget;
                    let profile = match target {
                        PromptTarget::LocalBrain => String::new(),
                        PromptTarget::AgentShell => {
                            let Some(profile) = self.config.shell.selected.clone()
                                .or_else(|| match self.config.shells.len() {
                                    1 => self.config.shells.keys().next().cloned(),
                                    _ => None,
                                }) else { continue };
                            profile
                        }
                    };
                    let _ = self.shell_request(crate::daemon::ShellRequest::Select { profile }).await;
                }
                Some(LateProtected { step, binding, external }) = self.late_protection.1.recv() => {
                    if step.origin.session_id != self.status.session_id || binding != self.desktop.binding() {
                        continue;
                    }
                    if let Some((client, id)) = external {
                        self.remote.registry.forget_protected(client, id);
                    }
                    if self.status.state == Terminated {
                        self.revoke_observations();
                        continue;
                    }
                    self.begin_handoff();
                    if self.status.state == Paused {
                        self.schedule_handoff();
                        self.hint_repaint = Some(self.paint_pointing());
                    } else {
                        let _ = self.interrupt(Paused).await;
                    }
                }
                _ = async { cleanup.as_ref().unwrap().reconciled.notified().await }, if cleanup.is_some() => {
                    if self.hold_state() != HoldState::Released {
                        // Transport loss ends retries without clearing the held inputs.
                        self.release_retry_finished = true;
                        continue;
                    }
                    self.holding = None;
                    self.input_state(HeldInputs::default());
                    let step = &cleanup.as_ref().unwrap().step;
                    if !self.protected_input && step.origin.session_id == self.status.session_id {
                        tracing::debug!(target: "deskdive::control",
                            session_tag = self.session_tag.as_str(), epoch = step.origin.epoch.0,
                            proposal = step.proposal_id, step = step.step_index,
                            pause = self.pause.map(|id| id.0), release_state = "known",
                            held_after = self.held.known_count(), "release_reconciled");
                    }
                }
                result = async { self.media_drain.as_mut().unwrap().await }, if self.media_drain.is_some() => {
                    self.media_drain = None;
                    if let Err(error) = result {
                        self.report_error(error);
                    }
                }
                _ = async { self.handoff_idle.as_mut().unwrap().await },
                    if self.handoff_idle.is_some()
                        && self.cancelled_job.is_none()
                        && self.media_drain.is_none()
                        && self.holding.is_none()
                        && self.held.clear()
                        && self.desktop.held_inputs().is_none_or(|held| held.clear()) => {
                    self.handoff_idle = None;
                    self.resume_gate = ResumeGate::HandoffReady;
                    self.hint_repaint = Some(self.paint_pointing());
                }
                result = async { self.hint_repaint.as_mut().unwrap().await }, if self.hint_repaint.is_some() && self.media_drain.is_none() => {
                    self.hint_repaint = None;
                    if let Err(error) = result {
                        self.report_error(error);
                    }
                }
                _ = async { tokio::time::sleep_until(history_expiry.unwrap()).await }, if history_expiry.is_some() => {}
                _ = async { tokio::time::sleep_until(hint_deadline.unwrap()).await }, if hint_deadline.is_some() => {
                    self.retire_pointing();
                    let _ = self.paint_pointing().await;
                }
                Some(event) = hud.next() => match event {
                    Ok(event) => self.overlay_event(event, &mut inputs).await,
                    Err(_) => { let _ = self.interrupt(Terminated).await; }
                },
                control = controls.recv() => match control {
                    Some(control) => self.control(control, &mut inputs).await,
                    None => break,
                },
                (origin, text, reply, shortcut) = async { self.shortcut_check.as_mut().unwrap().await }, if self.shortcut_check.is_some() => {
                    self.shortcut_check = None;
                    match shortcut {
                        Ok(update) => self.admit_command(origin, text, reply, Some(update)).await,
                        Err(error) => self.reject_command(reply, error),
                    }
                }
                Some(action) = panel.next(), if self.runtime.handle_panel_locally => {
                    self.handle_panel_action(action).await;
                }
                Some(action) = tray_actions.next(), if self.runtime.handle_panel_locally => {
                    self.handle_panel_action(action).await;
                }
                res = tray_avail.changed(), if watch_tray && self.runtime.handle_panel_locally => match res {
                    Ok(()) => self.overlay.set_tray_availability(*tray_avail.borrow_and_update()),
                    Err(_) => watch_tray = false,
                },
                (exchange, result) = async { (&mut self.passive.as_mut().unwrap().capture).await }, if self.passive.is_some() => {
                    self.passive = None;
                    self.refresh_privacy().await;
                    self.complete(Completion::FrameDemanded(exchange, result)).await;
                }
                // A microphone wake can precede the next sink poll. Retire the
                // completed response before reading PCM for the next one.
                _ = futures::future::poll_fn(|_| {
                    if self.audio.as_ref().is_some_and(|a| a.is_playing()) {
                        std::task::Poll::Pending
                    } else {
                        std::task::Poll::Ready(())
                    }
                }), if draining_audio => {}
                work = crate::models::exchange::ExchangeContext::with_frame_demand(
                    can_sample,
                    next_work(
                        &mut self.dialogue,
                        &mut self.playback,
                        &mut self.job,
                        &mut self.speech,
                        &self.status,
                    ),
                ), if has_work => match work {
                    Err(exchange) => self.request_demanded_frame(exchange),
                    Ok(work) => match work {
                    TurnWork::Dialogue(event) => {
                        if self.visibility_changed() {
                            self.refresh_privacy().await;
                        } else {
                            self.brain_event(event).await;
                        }
                    }
                    TurnWork::Playback(Ok(())) => {
                        // The sink can still hold samples after submission completes.
                        self.playback = None;
                        self.start_playback();
                    }
                    TurnWork::Playback(Err(error)) => {
                        self.clear_playback();
                        self.fail_task(error, FailureDetail::new(FailureStage::Audio, FailureKind::Failed)).await;
                    }
                    TurnWork::Job(work, completion) => {
                        let work = *work;
                        self.job = None;
                        self.active_command = None;
                        if let Some(cause) = self.cancelled_job.take() {
                            self.settle_cancelled(&work, completion, cause);
                            self.finish_interruption(false);
                            continue;
                        }
                        if let Some(code) = self.publication_refusal(&work, &completion) {
                            self.reject_publication(&work, completion, code).await;
                            continue;
                        }
                        if work.capture_failed.load(Ordering::Relaxed) {
                            self.context.clear_screen();
                        }
                        // Invalid crops cannot replace the client's previous view.
                        if let Completion::Observed(reply, Err(error), _) = completion {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                        self.record_work(&work);
                        if self.resume_gate == ResumeGate::HandoffPending {
                            drop(work);
                            self.complete(completion).await;
                            continue;
                        }
                        if let (Some(pending), Some(frame)) = (&self.deferred_capture, &work.last)
                            && pending.accepts(frame)
                        {
                            self.deferred_capture = None;
                        }
                        if work.client_frame {
                            self.client_monitor_id = work.capture_request.monitor_id;
                            self.client_max_size = work.capture_request.max_size;
                            self.client_observation = work.last;
                            if self.dialogue.is_none() {
                                self.status.observation_id = self.client_id();
                            }
                        } else {
                            self.last = work.last;
                            self.capture_request = work.capture_request;
                            self.status.observation_id = self.last.as_ref().map(|o| o.observation_id);
                            self.client_observation = None;
                        }
                        match (work.marker, completion) {
                            (Some(marker), Completion::Submitted(reply, None, Ok(receipt))) => {
                                // Motor-generated annotations did not pass through submit.
                                match ControlValidation::shape(&marker) {
                                    Ok(()) => self.annotate(reply, vec![marker], Some(receipt)),
                                    Err(error) => self.finish_step(reply, Err(error)),
                                }
                            }
                            (_, completion) => self.complete(completion).await,
                        }
                    }
                    TurnWork::Speech(speech) => self.speech_event(speech).await,
                    },
                },
                _ = async { feedback_wakeup.unwrap().await }, if feedback_wakeup.is_some() => {}
                permit = async { backlogged.as_ref().unwrap().reserve().await }, if backlogged.is_some() => {
                    // Release the reservation before the sole producer drains feedback first.
                    drop(permit);
                    self.dialogue.as_mut().unwrap().flush_input();
                }
                request = requests.recv(), if can_request => match request {
                    Some(Request::Submit(queued_at, owner, envelope, update, options, reply)) => {
                        self.refresh_privacy().await;
                        if owner.is_some() && !effect(&update).requires_execution_authority()
                            && let Some(holder) = self.authority.current_owner()
                        {
                            let _ = reply.send(Err(ControlError::Busy(holder)));
                            continue;
                        }
                        let grant = match owner.filter(|_| effect(&update).requires_execution_authority() && self.authority.is_active()) {
                            Some(owner) => {
                                match self.authority.acquire(owner, None, Instant::now().into()) {
                                    Ok(lease) => Some(lease),
                                    Err(holder) => {
                                        let _ = reply.send(Err(ControlError::Busy(holder)));
                                        continue;
                                    }
                                }
                            }
                            None => None,
                        };
                        let reply = Destination {
                            queued: queued_at.elapsed(),
                            options,
                            grant,
                            caller: Some(reply),
                            ..Destination::new(self.proposal_origin())
                        };
                        self.submit(envelope, update, reply).await;
                    }
                    Some(Request::Observe(mut request, roi, reply)) => {
                        self.refresh_privacy().await;
                        if blocked(self.status.state) {
                            let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                            continue;
                        }
                        if roi.is_some() && request.monitor_id.is_none() {
                            request.full_desktop = true;
                        }
                        let mut work = self.client_work();
                        let protected = self.protected_windows.clone();
                        let unidentified = self.protected_input && protected.is_empty();
                        self.job = Some(Box::pin(async move {
                            let mut window = None;
                            let result = async {
                                let invalid_roi = |roi: Rect, bounds: Rect| {
                                    roi.width == 0
                                        || roi.height == 0
                                        || !bounds.contains(roi.x, roi.y)
                                        || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                                        || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
                                };
                                if let Some(roi) = roi
                                    && let Some(resolved) = work.capture_bounds(&request).await
                                {
                                    let (resolved_monitor_id, bounds) = resolved?;
                                    if invalid_roi(roi, bounds) {
                                        return Err(ControlError::InvalidRoi {
                                            monitor_id: request
                                                .monitor_id
                                                .clone()
                                                .or(resolved_monitor_id),
                                            bounds,
                                        });
                                    }
                                }
                                if work.binding.kind == SurfaceKind::Native {
                                    let (entry, sampled) = capture_probe(&work).await?;
                                    window = sampled;
                                    let denied = capture_denied(&entry, window.as_ref(), &protected, unidentified);
                                    work.entry = Some(entry);
                                    if denied {
                                        return Err(DesktopError::Preflight(RefusalCode::ProtectedEntry).into());
                                    }
                                }
                                let frame = work.capture(request).await?;
                                let bounds = frame.bounds;
                                if let Some(roi) = roi
                                    && invalid_roi(roi, bounds)
                                {
                                    return Err(ControlError::InvalidRoi {
                                        monitor_id: work.capture_request.monitor_id.take(),
                                        bounds,
                                    });
                                }
                                Ok(frame)
                            }
                            .await;
                            (work, Completion::Observed(reply, result, window))
                        }));
                    }
                    None => break,
                },
                reloaded = async { (&mut self.memory_reload_task.as_mut().unwrap().1).await }, if self.memory_reload_task.is_some() => {
                    let (reply, _) = self.memory_reload_task.take().unwrap();
                    let result = match reloaded {
                        Ok(Ok(snapshot)) => self.apply_memory_snapshot(snapshot),
                        Ok(Err(error)) => Err(error),
                        Err(_) => Err(ControlError::InvalidRequest("Memory loader unavailable".into())),
                    };
                    let _ = reply.send(result);
                }
                _ = tokio::time::sleep(Duration::from_millis(50)), if draining_audio => {}
            }
        }
        let _ = self.interrupt(Terminated).await;
        self.reconcile_shutdown().await;
        self.shell.reap().await;
    }

    async fn reconcile_shutdown(&mut self) {
        let Some(attempt) = self.holding.clone() else {
            return;
        };
        let mut reconciled = std::pin::pin!(attempt.reconciled.notified());
        reconciled.as_mut().enable();
        if self.hold_state() == HoldState::ReleasePending && !self.release_retry_finished {
            self.release_retry_finished =
                tokio::time::timeout(Duration::from_millis(250), reconciled)
                    .await
                    .is_ok();
        }
        // Only the retry task knows whether an in-flight press has settled.
        if self.hold_state() == HoldState::Released {
            self.holding = None;
            self.input_state(HeldInputs::default());
        }
    }

    async fn control(
        &mut self,
        control: Control,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        if !matches!(
            control,
            Control::Stop(_) | Control::StopBound(..) | Control::ReleaseAll(_)
        ) {
            self.refresh_privacy().await;
        }
        match control {
            Control::Connect(scope, reply) => {
                let _ = reply.send(self.connect_local(scope));
            }
            Control::TapSharing(id, reply) => {
                let result = if self.remote.connections.iter().any(|c| {
                    c.binding().connection_id == id
                        && c.binding().scope == crate::surface::ConnectionScope::FrameTap
                        && c.accepts(c.binding())
                }) {
                    self.remote.tap = crate::overlay::FrameTapState::Sharing;
                    Ok(())
                } else {
                    Err(ControlError::Unavailable)
                };
                let _ = reply.send(result);
            }
            Control::Disconnect(id) => {
                // Retire the binding and release input on loss of its controller.
                if let Some(client) = self.disconnect_local(id) {
                    let active = self.remote.inflight.as_ref().is_some_and(|m| {
                        m.client == client
                            && (m.hold.is_some()
                                || matches!(m.id, crate::host::RequestKey::Explicit(_)))
                    });
                    if self.shell.owns(client) {
                        self.shell_disconnected().await;
                    } else if active && self.holding.is_some() {
                        // A lost controller cannot resolve a pending button or key release.
                        let _ = self.pause_for(PauseCause::ExternalInput).await;
                    } else if active {
                        let _ = self.end_task().await;
                    }
                }
                // The transport acknowledges only after dropping the stream
                // and revoking the sharing indicator, even on Owner cancellation.
                if *self.active_tap.borrow() == Some(id) {
                    self.active_tap.send_replace(None);
                }
            }
            Control::Status(reply) => {
                let status = self.status_snapshot();
                let _ = reply.send(Ok(status));
            }
            Control::ClientStatus(reply) => {
                let mut status = self.status_snapshot();
                if self.dialogue.is_some() || self.client_observation.is_some() {
                    status.observation_id = self.client_id();
                }
                let notice = self.still_notice.and_then(|(notice, since)| {
                    (matches!(
                        notice,
                        StillExportNotice::Reviewing | StillExportNotice::Saving
                    ) || since.elapsed() < Duration::from_secs(3))
                    .then_some(notice)
                });
                let _ = reply.send(Ok((status, notice, self.shell_status())));
            }
            Control::Shell(request, reply) => {
                let _ = reply.send(Ok(self.shell_request(request).await));
            }
            Control::StopBound(client, reply) => {
                let result =
                    if self.shell.owns(client) && self.shell.allows(client) && self.remote.active()
                    {
                        self.interrupt(Terminated).await
                    } else {
                        Err(ControlError::Unavailable)
                    };
                let _ = reply.send(result);
            }
            Control::AcquireGrant(owner, ttl, reply) => {
                let result = if !self.authority.is_active() || self.shell.running() {
                    Err(ControlError::Blocked(self.status.state))
                } else {
                    self.require_monitor()
                        .map(|()| self.authority.acquire(owner, ttl, Instant::now().into()))
                };
                let _ = reply.send(result);
            }
            Control::ReleaseGrant(id, reply) => {
                self.authority.release(id);
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
            }
            Control::External(request, reply) => self.external_request(*request, reply).await,
            Control::ObservationAccess(client, reply) => {
                let _ = reply.send(self.observation_access(client));
            }
            Control::Semantic(source, sample, reply) => {
                let _ = reply.send(self.publish_semantic(*source, *sample));
            }
            Control::Delivered(client, id, view, reply) => {
                let _ = reply.send(self.delivered(client, id, view));
            }
            Control::Adapter(message, reply) => {
                let _ = reply.send(self.adapter(*message).await);
            }
            Control::ReleaseAll(reply) => {
                let _ = reply.send(self.priority_release().await);
            }
            Control::Events(reply) => {
                let _ = reply.send(Ok(self.stream.reader()));
            }
            Control::Subscribe(reply) => {
                let _ = reply.send(Ok(self.events.subscribe()));
            }
            Control::Stop(reply) => {
                let result = self.interrupt(Terminated).await;
                let _ = reply.send(result);
            }
            Control::BeginEdit(reply) => {
                let _ = reply.send(self.begin_edit().await);
            }
            Control::ReconnectMonitor(reply) => {
                self.reconnect_monitor(inputs).await;
                let _ = reply.send(self.require_monitor());
            }
            Control::Resume(origin, reply) => {
                let _ = reply.send(self.resume(origin).await);
            }
            Control::SetHandoffReady(ready, reply) => {
                if self.resume_gate == ResumeGate::HandoffPending {
                    self.handoff_stop_failed |= !ready;
                    if !self.handoff_stop_failed {
                        self.wait_for_capture_idle();
                    } else {
                        self.handoff_idle = None;
                        let _ = self.present().await;
                    }
                }
                let _ = reply.send(Ok(()));
            }
            Control::Interrupt(envelope, update, reply) => {
                let destination = Destination {
                    caller: Some(reply),
                    ..Destination::new(self.proposal_origin())
                };
                self.submit(envelope, update, destination).await;
            }
            Control::Command(origin, text, reply) => self.command(origin, text, Some(reply)).await,
            Control::ResetSession(reason, reply) => {
                let _ = reply.send(self.reset_session(reason).await);
            }
            Control::Pause(cause, reply) => {
                let result = if self.status.state == Terminated {
                    Err(ControlError::Blocked(Terminated))
                } else if self.status.state == Paused {
                    Ok(())
                } else {
                    self.pause_for(cause).await
                };
                let _ = reply.send(result);
            }
            Control::SetTaskKind(mode, reply) => {
                let result = self.apply_task_kind(mode).await;
                self.refresh_local_panel();
                let _ = reply.send(result);
            }
            Control::SetPacing(pacing, reply) => {
                self.config.pacing = pacing;
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::SetMotionTrail(enabled, reply) => {
                self.config.motion_trail = enabled;
                self.overlay.set_motion_trail(enabled);
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::SetMuted(muted, reply) => {
                self.set_muted(muted).await;
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::RetrySpeech(reply) => {
                let ok = !self.muted && self.models.speech.retry_last_failed();
                let _ = reply.send(Ok(ok));
            }
            Control::ReloadMemory(reply) => {
                if !self.config.memory.enabled {
                    let _ = reply.send(Ok(()));
                } else if self.memory_reload_task.is_some() {
                    let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                } else {
                    let profile = self.config.memory.profile.clone();
                    let handle = tokio::task::spawn_blocking(move || {
                        let root = crate::config::default_config_dir().ok_or_else(|| {
                            ControlError::InvalidRequest("Home directory unavailable".into())
                        })?;
                        crate::config::MemoryStore::new(root, &profile)
                            .map_err(|e| ControlError::InvalidRequest(e.to_string()))?
                            .load()
                            .map_err(|e| ControlError::InvalidRequest(e.to_string()))
                    });
                    self.memory_reload_task = Some((reply, handle));
                }
            }
        }
    }

    async fn reconnect_monitor(
        &mut self,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        if self.monitor == MonitorState::Failed && self.intervention_available() {
            use futures::FutureExt;
            let mut replacement = self.desktop.events();
            match replacement.next().now_or_never() {
                Some(None | Some(Err(_))) => {}
                first => {
                    *inputs = replacement;
                    self.set_monitor(MonitorState::Healthy);
                    if let Some(Some(Ok(event))) = first {
                        self.input(event).await;
                    }
                }
            }
        }
    }

    async fn overlay_event(
        &mut self,
        event: OverlayEvent,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        match event {
            OverlayEvent::StopClicked => {
                let _ = self.interrupt(Terminated).await;
            }
            OverlayEvent::BeginEdit => {
                let _ = self.begin_edit().await;
            }
            OverlayEvent::CancelEdit => {
                if self.status.state == Editing {
                    let _ = self.resume(ResumeOrigin::Ipc).await;
                }
            }
            OverlayEvent::ResumeClicked { verified_origin } => {
                self.reconnect_monitor(inputs).await;
                if matches!(self.status.state, Paused | Editing) {
                    let origin = if verified_origin {
                        ResumeOrigin::LocalTrusted
                    } else {
                        ResumeOrigin::Ipc
                    };
                    let _ = self.resume(origin).await;
                }
            }
            OverlayEvent::ConfirmClicked(_) | OverlayEvent::CancelClicked(_) => {}
            OverlayEvent::SubmitCommand(text) => {
                // Only an explicit commit from the local editor can resume editing.
                if self.status.state == Editing {
                    if let Err(error) = self.resume(ResumeOrigin::Ipc).await {
                        self.report_error(error);
                    } else if !matches!(
                        self.remote.edit_destination,
                        crate::host::CommandDestination::External(_)
                    ) {
                        self.command(CommandOrigin::LocalText, text, None).await;
                    } else if !text.trim().is_empty()
                        && let Err(error) = self
                            .remote
                            .registry
                            .handoff(self.remote.edit_destination, text)
                    {
                        self.report_error(error);
                    }
                }
            }
        }
    }

    pub(super) fn refresh_local_panel(&self) {
        if !self.runtime.handle_panel_locally {
            return;
        }
        let settings = crate::daemon::RuntimeSettings {
            revision: 0,
            mode: self.config.task_kind,
            pacing: self.config.pacing,
            motion_trail: self.config.motion_trail,
            skin: self.local_skin.clone(),
            locale: self.local_locale,
            hud_anchor: self.local_anchor,
            hud_style: self.local_style,
            muted: self.muted,
        };
        let panel = crate::overlay::panel::QuickPanel {
            session_state: Some(self.status.state),
            handoff: Some(self.handoff_status()),
            handoff_stop_failed: self.handoff_stop_failed,
            settings,
            ..Default::default()
        };
        if let Some(tray) = &self.runtime.tray {
            let _ = tray.update(panel.clone());
        }
        self.overlay.set_quick_panel(panel);
    }

    async fn handle_panel_action(&mut self, action: crate::overlay::panel::PanelAction) {
        use crate::overlay::panel::PanelAction::*;
        match action {
            TogglePanel => {
                self.overlay.toggle_quick_panel();
                return;
            }
            Pause => {
                if self.status.state != Terminated {
                    let _ = self.pause_for(PauseCause::Operator).await;
                }
            }
            StartRecording | StopRecording => return,
            Resume => {
                let _ = self.resume(ResumeOrigin::Ipc).await;
            }
            Stop | Quit => {
                let _ = self.interrupt(Terminated).await;
            }
            ToggleMute => {
                self.set_muted(!self.muted).await;
            }
            SetMode(mode) => {
                let _ = self.apply_task_kind(mode).await;
            }
            SetPacing(pacing) => {
                self.config.pacing = pacing;
            }
            SetLocale(locale) => {
                self.local_locale = locale;
                self.overlay.set_locale(locale);
            }
            SetHudAnchor(anchor) => {
                self.local_anchor = anchor;
                self.overlay.set_hud_anchor(anchor);
            }
            SetHudStyle(style) => {
                self.local_style = style;
                self.overlay.set_hud_style(style);
            }
            SelectSkin(skin) => {
                self.local_skin = skin.clone();
                self.overlay.set_skin(skin);
            }
            ResetSession => {
                let _ = self.reset_session(SessionResetReason::UserRequested).await;
            }
            ReplayHistory { .. } | OpenConsole => return,
        }
        self.refresh_local_panel();
    }

    pub(super) fn present(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.overlay.present_hud(self.scene(), self.hud_context())
    }

    fn hud_context(&self) -> HudContext {
        HudContext {
            foreground: self.shell_status().map(|status| {
                crate::overlay::Foreground::new(
                    &status,
                    self.foreground.0.clone(),
                    self.shell.hud_reply(),
                )
            }),
            handoff: Some(self.handoff_status()),
            handoff_stop_failed: self.handoff_stop_failed,
            annotations: self.annotations.clone(),
            generation_id: self.status.generation_id,
            command: self.hud_command.clone(),
            pause_cause: self.status.pause_cause,
            error_pause: self.status.error_pause,
            pointer_hint: self
                .remote
                .hint
                .as_ref()
                .filter(|(_, until, hint)| {
                    *until > Instant::now() && hint.topology_revision == self.topology
                })
                .map(|(_, _, hint)| hint.clone()),
            pointing_cue: match self.input_use {
                InputUse::Pointing(cue) if self.remote.hint.is_none() => cue.point,
                _ => None,
            },
            notice: matches!(self.input_use, InputUse::Pointing(_))
                .then_some(crate::i18n::MsgKey::PointingActive)
                .or_else(|| self.supervision().operational_messages().next()),
            ..Default::default()
        }
    }

    fn scene(&self) -> Scene {
        let pill = match self.status.state {
            Ready => PillState::Ready,
            Listening => PillState::Listening,
            Running => PillState::Running,
            Paused => PillState::Paused,
            Editing => PillState::Editing,
            Reviewing => PillState::Running,
            Terminated => PillState::Terminated,
        };
        // The reference rectangle is only used by canvas shapes after a capture.
        let bounds = self
            .annotations
            .as_ref()
            .map(|a| a.source_bounds)
            .or_else(|| {
                self.last
                    .as_ref()
                    .or(self.client_observation.as_ref())
                    .map(|o| o.bounds)
            })
            .unwrap_or(Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            });
        Scene {
            revision: self.status.scene_revision,
            bounds,
            shapes: self
                .annotations
                .as_ref()
                .map(|a| a.shapes.clone())
                .unwrap_or_default(),
            pill,
        }
    }

    async fn complete(&mut self, completion: Completion) {
        match completion {
            Completion::Protected(reply, window) => {
                self.handoff_for(Some(window));
                self.status.state = Paused;
                self.finish_step(
                    reply,
                    Ok(ResultMsg::Failed(
                        RefusalCode::ProtectedEntry.label().into(),
                    )),
                );
                let _ = self.interrupt(Paused).await;
            }
            Completion::FrameDemanded(
                _,
                Err(ControlError::Desktop(DesktopError::Preflight(RefusalCode::ProtectedEntry))),
            ) => {
                self.begin_handoff();
                let _ = self.interrupt(Paused).await;
            }
            Completion::Admitted(reply, _, _) if self.resume_gate == ResumeGate::HandoffPending => {
                self.status.state = Paused;
                self.finish_step(
                    reply,
                    Ok(ResultMsg::Failed(
                        RefusalCode::ProtectedEntry.label().into(),
                    )),
                );
                let _ = self.interrupt(Paused).await;
            }
            Completion::Submitted(reply, _, result)
                if self.resume_gate == ResumeGate::HandoffPending =>
            {
                // Settle any landed prefix before interruption closes the request.
                self.status.state = Paused;
                let result = result.unwrap_or_else(|_| {
                    ResultMsg::Failed(RefusalCode::ProtectedEntry.label().into())
                });
                self.finish_step(reply, Ok(result));
                let _ = self.interrupt(Paused).await;
            }
            Completion::Office(origin, reply, result) => {
                if !self.permits(&origin) || self.turn.is_none() {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(ModelError::Cancelled.into()));
                    }
                    return;
                }
                match result {
                    Ok((plan, update)) => {
                        self.turn.as_mut().unwrap().office = Some(plan);
                        self.submit_instant(update, reply).await;
                    }
                    Err(error) => {
                        self.fail_task(&error, FailureDetail::from_control(&error))
                            .await;
                        if let Some(reply) = reply {
                            let _ = reply.send(Err(error));
                        }
                    }
                }
            }
            Completion::Prompt(origin, reply, result, button, extras) => {
                if !self.permits(&origin) {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(ModelError::Cancelled.into()));
                    }
                    return;
                }
                if let Ok(BrainInput::Text(text)) = &result {
                    let caps = self.desktop.capabilities();
                    let active = self.last.as_ref().and_then(|o| o.active_window.as_ref());
                    if caps.capture
                        && caps.input_injection
                        && let Some(update) = button
                            .or_else(|| instant::parse_browser(text, active))
                            .or_else(|| {
                                active
                                    .filter(|w| {
                                        instant::is_whiteboard_window(&w.title, w.app.as_deref())
                                    })
                                    .and_then(|_| instant::parse_whiteboard(text))
                            })
                    {
                        if let Some((lead, goal)) = extras.handover_goal {
                            self.pending_handover_goal = Some((lead, goal));
                            if let Some(emit) = &self.runtime.transcript {
                                emit(TranscriptEntry::Step(
                                    "先本地执行前半步，随后交由视觉模型继续…",
                                ));
                            }
                        } else if !self.config.single_click_per_turn
                            && let Some(pair) = instant::two_buttons(text)
                            && let Some(window) = self
                                .last
                                .as_ref()
                                .and_then(|f| self.desktop.window_identity(f))
                            && let Some(task) = &mut self.turn
                        {
                            task.next_button = Some((
                                session::ButtonWindow::Original(window),
                                format!("点击{}按钮", pair.second),
                            ));
                        } else if !self.config.single_click_per_turn
                            && let Update::SemanticAction { intent, target, .. } = &update
                            && intent == "focus_window"
                            && let Some((title, label)) = instant::focus_then_button(text)
                            && let Some(task) = &mut self.turn
                        {
                            task.next_button = Some((
                                session::ButtonWindow::Focused {
                                    id: target.clone(),
                                    title,
                                },
                                format!("点击{label}按钮"),
                            ));
                        }
                        self.submit_instant(update, reply).await;
                        return;
                    }
                }
                if result.is_ok()
                    && let Some(frame) = self.last.as_ref()
                {
                    if let Some(controls) = extras.a11y {
                        self.context
                            .set_screen_a11y_controls(frame.observation_id, Some(controls));
                    }
                    if let Some(hint) = extras.app_hint {
                        self.context
                            .set_screen_app_hint(frame.observation_id, Some(hint));
                    }
                    if let Some(dom) = extras.cdp_dom {
                        self.context
                            .set_screen_cdp_dom(frame.observation_id, Some(dom));
                    }
                }
                if let Err(error) = &result {
                    self.fail_task(error, FailureDetail::from_control(error))
                        .await;
                }
                let result = if result.is_ok() && self.spending_limit_reached() {
                    let error =
                        ControlError::InvalidRequest("Session spending limit reached".into());
                    self.fail_control(&error).await;
                    Err(error)
                } else {
                    result.map(|input| self.start_turn(input))
                };
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
            Completion::Admitted(reply, update, result) => match result {
                Ok(AdmissionDecision::Allow) => self.execute(update, reply),
                Ok(AdmissionDecision::PlanButton { observation_id }) => {
                    self.finish_step(
                        reply,
                        Ok(ResultMsg::Planned {
                            observation_id,
                            preview: None,
                        }),
                    );
                }
                Ok(AdmissionDecision::Plan(action)) => {
                    self.attempt = None;
                    let work = self.work_for(&reply);
                    let frame = work.last.as_ref().expect("plan needs a source frame");
                    let mut step = Step::new(&update, false).expect("admitted desktop action");
                    let mut preview = action.preview();
                    if let Some(preview) = &preview {
                        let (from, to) = match preview.geometry {
                            crate::overlay::PreviewGeometry::Target(target) => (None, target.point),
                            crate::overlay::PreviewGeometry::Drag { from, to } => (Some(from), to),
                        };
                        match session::Location::new(frame, from, to) {
                            Ok(location) => step.location = Some(location),
                            Err(error) => {
                                self.finish_step(reply, Err(error.into()));
                                return;
                            }
                        }
                    }
                    self.dry_run_steps.push(step);
                    let previews = if let Some(run) = &mut self.block {
                        run.preview(preview.take(), &frame.monitors);
                        if let Some(next) = run.next() {
                            self.admit(next, reply);
                            return;
                        }
                        run.take_previews()
                    } else {
                        if let Some(step) = &mut preview {
                            step.step_index = std::num::NonZeroUsize::new(1);
                        }
                        preview.clone().into_iter().collect()
                    };
                    let mut scene = self.scene();
                    if scene.shapes.is_empty() {
                        scene.bounds = frame.bounds;
                    }
                    let context = self.hud_context();
                    self.active_command = reply.active_tool();
                    self.job = Some(Box::pin(async move {
                        let result = work
                            .wait(work.overlay.present_dry_run(scene, context, previews))
                            .await
                            .map(|()| ResultMsg::Planned {
                                observation_id: action.observation_id,
                                preview,
                            });
                        (work, Completion::Submitted(reply, None, result))
                    }));
                }
                Ok(AdmissionDecision::Block(reason)) => {
                    self.finish_step(reply, Ok(ResultMsg::Failed(reason)));
                }
                Err(error) => self.finish_step(reply, Err(error)),
            },
            Completion::Submitted(reply, None, result) if reply.discovery => {
                if matches!(
                    result,
                    Err(ControlError::Desktop(DesktopError::Preflight(
                        RefusalCode::ProtectedEntry
                    )))
                ) {
                    self.context.clear_screen();
                }
                self.respond(reply, result);
            }
            Completion::Submitted(reply, progress, result) => {
                if reply.still {
                    let notice = if matches!(result, Ok(ResultMsg::StillExported { .. })) {
                        StillExportNotice::Saved
                    } else {
                        StillExportNotice::Failed
                    };
                    self.notify_still(notice);
                }
                let verified = matches!(
                    result,
                    Ok(ResultMsg::Verified(Evidence {
                        verdict: Verdict::Confirmed { .. },
                        ..
                    }))
                );
                if let Some(gate::ActionProgress::AwaitingCapture { before_id }) = progress {
                    self.deferred_capture = Some(gate::DeferredCapture::new(before_id));
                }
                if (verified
                    || matches!(progress, Some(gate::ActionProgress::Compared(true)))
                    || matches!(result, Ok(ResultMsg::StillExported { .. })))
                    && let Some(task) = &mut self.turn
                {
                    task.verified_progress();
                }
                if (result.is_err() || self.incomplete_dispatch()) && self.holding.is_none() {
                    let cleanup = hold::release(&self.desktop).await;
                    self.released(cleanup.is_ok());
                    if let Err(error) = cleanup {
                        self.status.state = Paused;
                        self.finish_step(reply, result);
                        self.fail_control(error).await;
                        return;
                    }
                }
                if matches!(result, Err(ControlError::Desktop(DesktopError::Cancelled))) {
                    self.status.state = Ready;
                    if let Some(run) = &mut self.block {
                        run.discard_tail();
                    }
                    self.finish_step(reply, result);
                    self.fail_control("Desktop action cancelled").await;
                    return;
                }
                let refusal = self.attempt.as_ref().and_then(|a| {
                    let p = a.progress.lock().unwrap();
                    p.refusal.map(|code| (code, a.refusal_detail(code)))
                });
                let result = match (result, refusal) {
                    (Err(_), Some((_, detail))) => Ok(ResultMsg::Failed(detail.into())),
                    (Err(ControlError::Desktop(DesktopError::StaleObservation(_))), _) => {
                        Ok(self.nack("Stale observation"))
                    }
                    (result, _) => result,
                };
                self.finish_step(reply, result);
            }
            Completion::Observed(reply, result, _) => {
                let _ = reply.send(result);
            }
            Completion::FrameDemanded(exchange, Ok(frame)) => {
                if let Some(code) = self.frame_refusal(&frame) {
                    if code == RefusalCode::ProtectedEntry {
                        self.begin_handoff();
                    } else {
                        self.revoke_observations();
                    }
                    let _ = self.interrupt(Paused).await;
                    return;
                }
                let revision = self.status.scene_revision;
                if self.authority.is_active()
                    && self.status.state == Running
                    && !self.protected_input
                    && !blocked(self.status.state)
                    && let Some(brain) = self
                        .dialogue
                        .as_mut()
                        .filter(|b| !b.dormant && b.connected() && b.exchange == exchange)
                {
                    if self
                        .last
                        .as_ref()
                        .is_some_and(|latest| latest.captured_at > frame.captured_at)
                    {
                        return;
                    }
                    if brain.moving(&frame)
                        && let Some(task) = &mut self.turn
                    {
                        task.response.observing = true;
                    }
                    let visual = crate::models::BrainVisual {
                        source: &frame,
                        scene_revision: revision,
                    };
                    brain.offer(&frame, revision);
                    brain.enqueue(visual.observation(), None, revision);
                    self.publish_observation(&frame, false);
                    self.status.observation_id = Some(frame.observation_id);
                    self.last = Some(frame);
                }
            }
            Completion::FrameDemanded(_, Err(error)) => {
                tracing::debug!(target: "deskdive::control", %error, "demanded frame capture failed");
            }
            Completion::Annotated(reply, result, receipt) => {
                let result = result.map(|annotations| {
                    self.annotations = annotations;
                    self.status.scene_revision += 1;
                    self.context.clear_screen();
                    receipt.unwrap_or_else(|| self.ack())
                });
                self.finish_step(reply, result);
            }
        }
    }

    fn workflow(&self) -> Option<Arc<block::WorkflowScope>> {
        self.block.as_ref()?.workflow.clone()
    }

    fn context(&self, cancellation_token: CancellationToken) -> Ctx {
        let mut deadline = self.shell.cap(Instant::now() + self.config.model_timeout);
        if let Some(task) = &self.turn {
            if let Some(end) = task.deadline {
                deadline = deadline.min(end);
            }
            if let Some(end) = task.deadlines.action_end {
                deadline = deadline.min(end);
            }
        }
        Ctx {
            budget: self.budget.clone(),
            memory: crate::config::MemoryConfig {
                snapshot: self.context.memory.clone(),
                ..self.config.memory.clone()
            },
            task_kind: self.config.task_kind,
            command_origin: None,
            session_id: self.status.session_id.clone(),
            generation_id: self.status.generation_id,
            deadline: self
                .workflow()
                .map_or(deadline, |scope| deadline.min(scope.deadline)),
            cancellation_token,
        }
    }

    fn client_id(&self) -> Option<u64> {
        self.client_observation
            .as_ref()
            .map(|frame| frame.observation_id)
    }

    fn local_observation_id(&self) -> Option<u64> {
        self.client_id().or(self.status.observation_id)
    }

    fn client_work(&self) -> Work {
        Work {
            client_frame: true,
            last: self.client_observation.clone(),
            ..self.work()
        }
    }

    fn work_for(&self, reply: &Destination) -> Work {
        if let Some(frame) = &reply.source {
            return Work {
                last: Some((**frame).clone()),
                ..self.work()
            };
        }
        if reply.local()
            && (self.client_observation.is_some()
                || self.deferred_capture.is_some()
                || self
                    .last
                    .as_ref()
                    .is_some_and(|frame| Some(frame.observation_id) != self.status.observation_id))
        {
            let mut capture_request = self.target_capture(reply);
            // Explicit post views and workflow checkpoints inherit the client's
            // scaling. Other verification and review captures keep their own resolution.
            if self.binding.kind == SurfaceKind::Native
                && (reply.options.return_observation || self.workflow().is_some())
                && self.client_observation.is_some()
                && let Some(size) = self.client_max_size
            {
                capture_request.max_size = Some(size);
            }
            Work {
                capture_request,
                ..self.client_work()
            }
        } else {
            self.work()
        }
    }

    fn observing(&self) -> bool {
        self.turn
            .as_ref()
            .and_then(|task| task.deadlines.wait_end)
            .is_some_and(|end| Instant::now() < end)
            || self.active_step.as_ref().is_some_and(Step::observing)
    }

    fn request_demanded_frame(&mut self, exchange: ExchangeRef) {
        if self.passive.is_some()
            || (self.job.is_some() && !self.observing())
            || !self.authority.is_active()
            || self.status.state != Running
            || self.input_use != InputUse::Free
            || self.protected_input
            || !self.desktop.capabilities().capture
            || !self
                .dialogue
                .as_ref()
                .is_some_and(|b| !b.dormant && b.connected() && b.exchange == exchange)
        {
            return;
        }
        let work = self.work();
        let request = self.capture_request.clone();
        let protected = self.protected_windows.clone();
        // Passive observations have no source ID. A model-bound frame must be
        // registered with the desktop so the eventual ACK can pin a proposal.
        self.passive = Some(Sampling {
            cancel: work.ctx.cancellation_token.clone(),
            capture: Box::pin(async move {
                let result = async {
                    if work.binding.kind == SurfaceKind::Native {
                        let (entry, window) = capture_probe(&work).await?;
                        if capture_denied(&entry, window.as_ref(), &protected, false) {
                            return Err(DesktopError::Preflight(RefusalCode::ProtectedEntry).into());
                        }
                    }
                    work.capture_raw(request, None).await
                }
                .await;
                (exchange, result)
            }),
        });
    }

    fn work(&self) -> Work {
        Work {
            ctx: self.context(self.token.child_token()),
            attempt: self.attempt.clone(),
            binding: self.binding,
            topology: self.topology,
            semantic: match &self.attempt {
                Some(attempt) => attempt.semantic.clone(),
                None => self.remote.semantic.clone(),
            },
            policy: self.policy.clone(),
            pacing: self.config.pacing,
            options: SubmitOptions::default(),
            entry: None,
            verify: self.models.verify.clone(),
            motor: self.models.motor.clone(),
            decider: self.models.decider.clone(),
            decider_calls_saved: 0,
            continuous: self.models.capabilities.continuous_motor,
            marker: None,
            location: None,
            desktop: self.desktop.clone(),
            overlay: self.overlay.clone(),
            capture_request: self.capture_request.clone(),
            office_target: self
                .turn
                .as_ref()
                .and_then(|t| t.office.as_ref())
                .and_then(|plan| plan.target.clone()),
            capture_failed: Default::default(),
            client_frame: false,
            last: self.last.clone(),
        }
    }

    fn ack(&self) -> ResultMsg {
        let now = Instant::now();
        work::executed(
            Receipt {
                observation_id: self.status.observation_id.unwrap_or_default(),
                started_at: now,
                completed_at: now,
            },
            None,
        )
    }

    fn nack(&self, reason: &str) -> ResultMsg {
        ResultMsg::Nack {
            reason: reason.into(),
            current_generation: self.status.generation_id,
            current_revision: self.status.scene_revision,
        }
    }

    fn reject(
        &self,
        envelope: &Envelope,
        update: &Update,
        from_brain: bool,
    ) -> Option<Result<ResultMsg, ControlError>> {
        let status = &self.status;
        if envelope.session_id != status.session_id
            || envelope.generation_id != status.generation_id
        {
            return Some(Ok(self.nack("Stale session or generation")));
        }
        if envelope.scene_revision != status.scene_revision
            || matches!(update, Update::SceneDelta { base_revision, .. } if *base_revision != status.scene_revision)
        {
            return Some(Ok(self.nack("Stale scene revision")));
        }
        // Cancellation of an active block can reference its starting frame.
        let cancels_block = matches!(update, Update::Cancelled(_))
            && self
                .active_command
                .as_ref()
                .is_some_and(|tool| tool.command_id == envelope.command_id)
            && self
                .block
                .as_ref()
                .is_some_and(|block| block.observation_id() == envelope.observation_id);
        let expected = if from_brain && let Some(dialogue) = &self.dialogue {
            self.last.as_ref().and_then(|frame| {
                dialogue
                    .model_frame(frame, status.scene_revision)
                    .map(|(_, id)| id)
            })
        } else {
            self.local_observation_id()
        };
        let stale = match envelope.observation_id {
            Some(id) => Some(id) != expected && !cancels_block,
            None => from_brain && admission::uses_frame_coordinates(update),
        };
        // Without an eligible image the Brain can recover by requesting a
        // fresh frame. Never extend this to a target or a client submission.
        let recovering = from_brain
            && expected.is_none()
            && matches!(
                update,
                Update::Ready(Action::Inspect { target: None } | Action::Wait(_))
            );
        if stale && !recovering {
            if !self.protected_input
                && !gate::protected_entry(update)
                && update.node_ids().next().is_none()
            {
                tracing::debug!(target: "deskdive::control", stage = "owner_reject", kind = "stale_observation",
                    from_brain, supplied_id = envelope.observation_id.is_some(), eligible_id = expected.is_some(),
                    captured = self.last.is_some(), generation = status.generation_id, "observation_rejected");
            }
            return Some(Ok(self.nack("Stale observation")));
        }
        if blocked(status.state) && !matches!(update, Update::Ready(Action::Stop)) {
            return Some(Err(ControlError::Blocked(status.state)));
        }
        None
    }

    fn input_error(&self, update: &Update, can_recapture: bool) -> Option<ControlError> {
        if self.config.task_kind != TaskKind::Run {
            return None;
        }
        if !effect(update).is_actuation() {
            return None;
        }
        let caps = self.desktop.capabilities();
        if self.desktop.binding() != self.binding
            || self.holding.is_some()
            || !self.held.clear()
            || (self.reconcile_after.is_some() && !can_recapture)
            || self.binding.kind == SurfaceKind::ExternalCapture
            || (self.binding.kind != SurfaceKind::Native
                && matches!(update, Update::Ready(Action::Text(_)))
                && !self
                    .config
                    .surface
                    .external
                    .as_ref()
                    .is_some_and(|s| s.allow_text))
            || (self.binding.kind != SurfaceKind::Native
                && matches!(update, Update::SemanticAction { .. }))
        {
            return Some(DesktopError::Unavailable("input_unavailable".into()).into());
        }
        if !caps.input_injection {
            return Some(
                DesktopError::Unavailable(
                    "Input control is not available on this desktop. It can be observed only"
                        .into(),
                )
                .into(),
            );
        }
        self.require_monitor().err()
    }

    fn still_enabled(&self) -> bool {
        self.binding.kind == SurfaceKind::Native
            && !matches!(
                self.command_origin,
                Some(
                    CommandOrigin::Mcp
                        | CommandOrigin::Companion
                        | CommandOrigin::ProvisionalSpeech
                        | CommandOrigin::Model
                )
            )
            && self
                .config
                .screenshots
                .dir
                .as_ref()
                .is_some_and(|d| !d.as_os_str().is_empty())
            && self.desktop.capabilities().capture
            && self.config.task_kind == TaskKind::Run
    }

    fn notify_still(&mut self, notice: StillExportNotice) {
        use futures::FutureExt;

        self.still_notice = Some((notice, Instant::now()));
        if self.overlay.is_visible_surface() {
            let mut scene = self.scene();
            scene.shapes.clear();
            let mut context = self.hud_context();
            context.notice = Some(notice.message_key());
            // Queue the notice without waiting for the HUD to acknowledge it.
            let _ = self.overlay.present_hud(scene, context).now_or_never();
        }
    }

    async fn submit(&mut self, envelope: Envelope, update: Update, mut reply: Destination) {
        reply.still = ControlValidation::still_request(&update);
        let from_brain = !reply.local() && !self.instant_turn && self.dialogue.is_some();
        if !reply.external
            && ((self.remote.active() && effect(&update).requires_execution_authority())
                || (self.shell.running()
                    && !matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_))))
        {
            self.respond(reply, Err(ControlError::Busy(GrantOwner::Mcp)));
            return;
        }
        if let Some(rejected) = self.reject(&envelope, &update, from_brain) {
            self.respond(reply, rejected);
            return;
        }
        if effect(&update).is_actuation() {
            Sampling::drain(self.passive.take()).await;
        }
        if from_brain
            && envelope.observation_id.is_some()
            && let (Some(brain), Some(latest)) = (&self.dialogue, &self.last)
            && let Some((frame, id)) = brain.model_frame(latest, self.status.scene_revision)
            && Some(id) == envelope.observation_id
        {
            // Pin admission and dispatch to the clean source accepted above.
            reply.source = Some(Box::new(frame.clone()));
        }
        let still = matches!(update, Update::StillExport)
            && from_brain
            && reply.tool.is_some()
            && self
                .dialogue
                .as_ref()
                .is_some_and(|brain| brain.connected() && !brain.dormant && brain.still_enabled)
            && self.turn.as_ref().is_some_and(|turn| !turn.still_requested)
            && self.still_enabled()
            && self.permits(&reply.origin);
        if !still && let Err(error) = ControlValidation::update(&update) {
            if from_brain && matches!(update, Update::StillExport) && reply.tool.is_some() {
                self.still_notice = Some((StillExportNotice::Unavailable, Instant::now()));
            }
            let result = match error {
                ControlError::InvalidRequest(reason) if reply.tool.is_some() => {
                    Ok(ResultMsg::Failed(reason))
                }
                other => Err(other),
            };
            self.respond(reply, result);
            return;
        }
        if from_brain
            && reply.tool.is_some()
            && let Some(task) = &mut self.turn
        {
            // Only a validated batch reaches this point. Policy refusals are
            // execution evidence, independent of malformed model arguments.
            task.schema_streak = 0;
        }
        let local_keys = self.instant_turn
            && !reply.external
            && reply.tool.is_none()
            && matches!(&update, Update::Block(b) if b.steps().iter().all(|step|
                matches!(step, ActionBlockStep::PressKey { .. })));
        if matches!(update, Update::Block(_))
            && (self.config.task_kind == TaskKind::Guide
                || (self.config.single_click_per_turn && !local_keys))
        {
            self.respond(
                reply,
                Ok(ResultMsg::Failed("Action blocks are disabled".into())),
            );
            return;
        }
        if let Some((application, _)) = ControlValidation::background_target(&update) {
            if let Err(error) = self.policy.buttons(application) {
                self.respond(reply, Err(error));
                return;
            }
            if self.protected_input
                || self.binding.kind != SurfaceKind::Native
                || self.desktop.binding() != self.binding
            {
                self.respond(
                    reply,
                    Err(DesktopError::Unavailable("Background actions unavailable".into()).into()),
                );
                return;
            }
        }
        if !self.desktop.capabilities().capture
            && !matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_))
        {
            self.respond(
                reply,
                Err(DesktopError::Unavailable("No display connected".into()).into()),
            );
            return;
        }
        // A capture-only desktop can be watched but not driven. This runs before
        // anything is proposed for review or handed to a motor or the launcher,
        // so no route to the desktop is left open, semantic actions included.
        let can_recapture = !reply.local() && !admission::uses_frame_coordinates(&update);
        // A denied observation cannot reconcile a partial Hold. Keep the
        // reconciliation barrier and report the more specific refusal.
        if self.protected_input
            && self.reconcile_after.is_some()
            && !can_recapture
            && gate::protected_entry(&update)
        {
            self.respond(
                reply,
                Ok(ResultMsg::Failed(
                    RefusalCode::ProtectedEntry.label().into(),
                )),
            );
            return;
        }
        if let Some(error) = self.input_error(&update, can_recapture) {
            self.respond(reply, Err(error));
            return;
        }
        if reply.local()
            && reply.grant.is_none()
            && effect(&update).requires_execution_authority()
            && let Some(holder) = self.authority.current_owner()
        {
            self.respond(reply, Err(ControlError::Busy(holder)));
            return;
        }
        if matches!(self.input_use, InputUse::Pointing(_)) {
            self.retire_pointing();
            if !matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_))
                && let Err(error) = self.paint_pointing().await
            {
                self.respond(reply, Err(error.into()));
                return;
            }
        }
        self.status.next_seq += 1;
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            let result = if matches!(update, Update::Cancelled(_)) {
                self.end_task().await
            } else {
                self.interrupt(Terminated).await
            }
            .map(|_| self.ack());
            self.respond(reply, result);
            return;
        }
        if reply.local() && !matches!(update, Update::Begin(_) | Update::Delta(_)) {
            self.begin_turn();
            reply.origin = self.proposal_origin();
        }
        if let Some((application, "")) = ControlValidation::background_target(&update) {
            let app = application.to_owned();
            reply.discovery = true;
            let work = self.work_for(&reply);
            let current_generation = self.status.generation_id;
            let current_revision = self.status.scene_revision;
            self.active_command = reply.active_tool();
            self.job = Some(Box::pin(async move {
                // No press was proposed. Return the choices only to this caller,
                // without recording a step or claiming a verified effect.
                let result = work
                    .discover_buttons(&app)
                    .await
                    .map(|reason| ResultMsg::Nack {
                        reason,
                        current_generation,
                        current_revision,
                    });
                (work, Completion::Submitted(reply, None, result))
            }));
            return;
        }
        if !effect(&update).requires_execution_authority() {
            self.execute(update, reply);
            return;
        }
        let update = if let Update::Block(block) = update {
            let block_obs = envelope
                .observation_id
                .or_else(|| self.local_observation_id());
            self.next_proposal += 1;
            let (run, first) = block::BlockRun::start(
                block,
                block_obs,
                self.next_proposal,
                self.config.task_kind == TaskKind::Plan,
            );
            self.block = Some(run);
            first
        } else {
            update
        };
        self.admit(update, reply);
    }

    fn incomplete_dispatch(&self) -> bool {
        self.attempt.as_ref().is_some_and(|a| {
            matches!(
                a.progress.lock().unwrap().dispatch,
                DispatchDisposition::Partial | DispatchDisposition::Uncertain
            )
        })
    }

    fn finish_step(&mut self, mut reply: Destination, mut result: Result<ResultMsg, ControlError>) {
        let incomplete = self.incomplete_dispatch();
        let wait = self.attempt.is_none();
        if let Some(task) = &mut self.turn {
            task.deadlines.action_end = None;
            task.deadlines.wait_end = None;
        }
        if let (Some(brain), Some(command), Some(attempt)) =
            (&self.dialogue, &reply.tool, &self.attempt)
            && brain.projection.receiver_count() > 0
        {
            brain.projection.send_if_modified(|state| {
                if reply.exchange != Some(state.response.exchange)
                    || attempt.step.origin != state.response.origin
                {
                    return false;
                }
                state.tool = Some((command.clone(), attempt.step.clone()));
                true
            });
        }
        self.settle_attempt(&result);
        if matches!(
            result,
            Ok(ResultMsg::Verified(Evidence {
                verdict: Verdict::Confirmed { .. },
                ..
            }))
        ) && !incomplete
            && self.held.clear()
            && self.holding.is_none()
        {
            if let Some(task) = &mut self.turn {
                task.verified_progress();
            }
            if matches!(
                self.report.outcome,
                CommandOutcome::AppliedUnverified | CommandOutcome::Failed
            ) {
                self.report = CommandReport::new(CommandOutcome::Incomplete);
            }
        }
        self.finalize_active_step(&result);
        if self.block.is_none() {
            self.flush_dry_run_steps(&result);
            if matches!(
                result,
                Ok(ResultMsg::Executed { .. }
                    | ResultMsg::Verified(Evidence {
                        verdict: Verdict::Confirmed { .. },
                        ..
                    })
                    | ResultMsg::Block(BlockOutcome::Completed { .. }))
            ) && (self.instant_turn || reply.tool.is_some())
                && !self
                    .turn
                    .as_ref()
                    .and_then(|t| t.office.as_ref())
                    .is_some_and(office::Plan::pending)
            {
                crate::audio::earcon::play_if_enabled(
                    &self.audio,
                    self.muted,
                    crate::audio::earcon::Earcon::Done,
                );
            }
        }
        if matches!(
            result,
            Ok(ResultMsg::AppliedUnverified { .. }
                | ResultMsg::Verified(Evidence {
                    verdict: Verdict::Uncertain { .. },
                    ..
                }))
        ) {
            self.record_outcome(CommandOutcome::AppliedUnverified);
        }
        if let Some(mut run) = self.block.take() {
            if let Err(ControlError::Desktop(DesktopError::Preflight(code))) = &result
                && let Some(m) = &mut self.remote.inflight
            {
                m.refusal = Some(*code);
            }
            // Native capture refuses excluded windows before publication. A
            // failed post-sample with exclusions configured cannot prove that
            // any earlier checkpoint is still safe to deliver.
            if let Some(scope) = &run.workflow
                && !scope.excluded_apps.is_empty()
                && self.resume_gate != ResumeGate::HandoffPending
                && self
                    .client_observation
                    .as_ref()
                    .or(self.last.as_ref())
                    .is_none_or(|frame| frame.active_window.is_none())
                && let Some(m) = &mut self.remote.inflight
            {
                m.refusal.get_or_insert(RefusalCode::PolicyDenied);
                run.discard_tail();
            }
            if let Some(scope) = &mut run.workflow
                && let Some(frame) = self.client_observation.as_ref().or(self.last.as_ref())
                && match &result {
                    Ok(
                        ResultMsg::Executed { receipt, .. }
                        | ResultMsg::AppliedUnverified { receipt, .. },
                    ) => {
                        (wait || frame.observation_id != receipt.observation_id)
                            && frame.captured_at >= receipt.completed_at
                    }
                    Ok(ResultMsg::Verified(evidence)) => {
                        frame.observation_id == evidence.observation_id
                    }
                    _ => false,
                }
                && let Some(window) = self.desktop.window_identity(frame)
                && scope.owns_popup(&window)
                && scope.check_frame(self.desktop.as_ref(), frame).is_ok()
                && let Some(geometry) = execution::window_geometry(self.desktop.as_ref(), frame)
            {
                let scope = Arc::make_mut(scope);
                scope.window = window;
                scope.outer = geometry.outer_bounds;
                run.rebound = true;
            }
            let checkpoint = run.checkpoint();
            // Stop at the last complete step when only a prefix landed.
            if incomplete && let Ok(ResultMsg::AppliedUnverified { reason, .. }) = result {
                result = Ok(ResultMsg::Failed(reason));
            }
            match run.advance(result, self.status.state) {
                std::ops::ControlFlow::Continue(next) => {
                    // Never reuse a previous step's pixels as a terminal frame.
                    reply.post_frame = None;
                    reply.source = None;
                    if let (Some(ordinal), Some(image), Some(m)) =
                        (checkpoint, reply.inline.take(), &mut self.remote.inflight)
                    {
                        m.checkpoints.push((ordinal, *image));
                    }
                    if run.rebound && admission::uses_frame_coordinates(&next) {
                        // Only a new proposal can supply coordinates for the popup.
                        let result =
                            run.abort(self.status.state, RefusalCode::StaleTarget.label().into());
                        self.respond(reply, Ok(result));
                        return;
                    }
                    self.block = Some(run);
                    self.admit(next, reply);
                    return;
                }
                std::ops::ControlFlow::Break(message) => {
                    if !run.last_step() || !reply.options.return_observation {
                        reply.inline = None;
                        reply.post_frame = None;
                    }
                    result = Ok(message);
                    self.flush_dry_run_steps(&result);
                }
            }
        }
        // Bind the second target only after the first click has settled. Never
        // replay a partly delivered command through the model. Leave the pending
        // entry for prepare_brain to take so window binding and fail-closed
        // second-button checks receive `continuation = Some(..)`.
        let pending_next = self
            .turn
            .as_ref()
            .and_then(|t| t.next_button.as_ref())
            .map(|(_, next)| next.clone());
        let office = self
            .turn
            .as_mut()
            .and_then(|task| task.office.take())
            .filter(office::Plan::pending);
        match instant::sequence_advance(
            pending_next.is_some() || office.is_some(),
            self.instant_turn,
            incomplete,
            self.config.single_click_per_turn,
            self.status.state == Running,
            self.permits(&reply.origin),
            matches!(result, Ok(ResultMsg::Executed { .. })),
        ) {
            instant::SequenceAdvance::Continue => {
                if let Some(plan) = office {
                    self.prepare_office(plan, reply.command_reply.take());
                    return;
                }
                let input = BrainInput::Text(pending_next.unwrap_or_default());
                self.prepare_brain(input, reply.command_reply.take());
                return;
            }
            instant::SequenceAdvance::Stop => {
                if office.is_some() {
                    let stopped = match result {
                        Ok(ResultMsg::Executed { .. }) => Err(ControlError::InvalidRequest(
                            "Office sequence interrupted before completion".into(),
                        )),
                        other => other,
                    };
                    self.respond(reply, stopped);
                    return;
                }
                if let Some(task) = self.turn.as_mut() {
                    task.next_button = None;
                }
                self.respond(
                    reply,
                    Err(ControlError::InvalidRequest(
                        "Second button unavailable after first step outcome changed".into(),
                    )),
                );
                return;
            }
            instant::SequenceAdvance::Normal => {}
        }
        self.respond(reply, result);
    }

    fn admit(&mut self, mut update: Update, reply: Destination) {
        if !self.permits(&reply.origin) {
            self.finish_step(reply, Ok(self.nack("Execution authority expired")));
            return;
        }
        // A mode change cannot grant execution to the tail of a preview.
        let dry_run = self.block.as_ref().is_some_and(block::BlockRun::is_dry_run);
        if !dry_run {
            self.open_attempt(&reply, &update);
        }
        if matches!(update, Update::StillExport)
            && (!reply.still
                || reply.local()
                || reply.tool.is_none()
                || !self.still_enabled()
                || self
                    .turn
                    .as_mut()
                    .is_none_or(|turn| std::mem::replace(&mut turn.still_requested, true)))
        {
            self.finish_step(
                reply,
                Ok(ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into())),
            );
            return;
        }
        ControlValidation::normalize(&mut update);
        self.active_command = reply.active_tool();
        let mut work = self.work_for(&reply);
        if dry_run && work.ctx.task_kind == TaskKind::Run {
            work.ctx.task_kind = TaskKind::Plan;
        }
        let scope = self.workflow();
        let outstanding = self.deferred_capture.is_some();
        let reconcile = self.reconcile_after.is_some() && effect(&update).is_actuation();
        let protected = self.protected_windows.clone();
        let unidentified = self.protected_input && protected.is_empty();
        self.job = Some(Box::pin(async move {
            let mut protected_window = None;
            // Internal, non-spatial commands can acquire their own baseline.
            // Never silently rebind client evidence or frame coordinates.
            let mut result = async {
                if (unidentified || !protected.is_empty())
                    && work.binding.kind == SurfaceKind::Native
                {
                    let (entry, window) = capture_probe(&work).await?;
                    if capture_denied(&entry, window.as_ref(), &protected, unidentified) {
                        protected_window = window;
                        let code = RefusalCode::ProtectedEntry;
                        if let Some(attempt) = &work.attempt {
                            attempt.refuse(code);
                        }
                        work.entry = Some(TextEntryEvidence::Protected);
                        return Ok(AdmissionDecision::Block(code.label().into()));
                    }
                }
                if reconcile {
                    work.capture(work.capture_request.clone()).await?;
                }
                if let Some(scope) = &scope {
                    scope.check(&work, false).await?;
                }
                TextEntryEvidence::with_probe(async {
                    let decision = AdmissionDecision::decide(&update, &mut work).await;
                    if matches!(work.entry, Some(TextEntryEvidence::Protected)) {
                        protected_window = TextEntryEvidence::Protected.sampled_window(None);
                    }
                    decision
                })
                .await
            }
            .await;
            if let Some(window) = protected_window {
                // Only the probe identity crosses the refusal boundary with the reply.
                return (work, Completion::Protected(reply, window));
            }
            // A client-managed action leaves the next input without a baseline.
            if outstanding
                && matches!(result, Ok(AdmissionDecision::Allow))
                && let Err(error) = work.before().await
            {
                result = Err(error);
            }
            (work, Completion::Admitted(reply, update, result))
        }));
    }

    fn execute(&mut self, update: Update, mut reply: Destination) {
        if effect(&update).requires_execution_authority() && !self.permits(&reply.origin) {
            self.finish_step(reply, Ok(self.nack("Execution authority expired")));
            return;
        }
        if let Some(error) = self.input_error(&update, false) {
            self.finish_step(reply, Err(error));
            return;
        }
        if effect(&update).is_actuation() && self.config.task_kind != TaskKind::Run {
            self.finish_step(
                reply,
                Ok(ResultMsg::Failed(
                    "Desktop input not authorized in this mode".into(),
                )),
            );
            return;
        }
        if self.config.single_click_per_turn
            && reply.tool.is_some()
            && !self
                .turn
                .as_mut()
                .is_some_and(|turn| turn.click.admit(&update))
        {
            self.finish_step(
                reply,
                Ok(ResultMsg::Failed(
                    "Single-click limit reached. Stop and report the observed state.".into(),
                )),
            );
            return;
        }
        let entering = self.status.state != Running;
        let background = ControlValidation::background_target(&update).is_some();
        if reply.tool.is_some()
            && self.active_replay_key.is_none()
            && self.command_origin.is_some_and(|o| o.can_remember())
            && !self.protected_input
            && self.config.task_kind == TaskKind::Run
            && let Some(step) = replay::ReplayStep::from_update(&update)
            && let Some(obj) = self.context.objective.as_ref()
        {
            let app_key = self
                .last
                .as_ref()
                .and_then(|f| f.active_window.as_ref())
                .and_then(|w| w.app.as_deref().or(Some(w.title.as_str())))
                .unwrap_or("")
                .to_owned();
            self.pending_replay_step = Some((obj.text.clone(), app_key, step));
        }
        self.status.state = Running;
        if effect(&update) == Effect::StillExport {
            if !self.still_enabled() || self.dialogue.as_ref().is_none_or(|d| !d.connected()) {
                self.still_notice = Some((StillExportNotice::Unavailable, Instant::now()));
                self.finish_step(
                    reply,
                    Ok(ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into())),
                );
                return;
            }
            let work = self.work();
            let settings = self.config.screenshots.clone();
            self.notify_still(StillExportNotice::Saving);
            self.active_command = reply.active_tool();
            self.job = Some(Box::pin(async move {
                let result = work.export_still(settings).await;
                (work, Completion::Submitted(reply, None, Ok(result)))
            }));
            return;
        }
        let pin = if self.instant_turn {
            None
        } else {
            self.attempt
                .as_ref()
                .and_then(|a| a.resolved.get().cloned())
        };
        let acts = effect(&update).is_actuation();
        if acts {
            if let Some(brain) = &mut self.dialogue {
                brain.clear_delivery();
            }
            if let Some(a) = self.attempt.as_ref().filter(|a| a.hold.is_some()) {
                *a.phase.lock().unwrap() = HoldState::Reserved;
                self.holding = Some(a.clone());
                self.release_retry_finished = false;
            }
            self.motion.clear();
            self.input_window = Default::default();
        }
        if let Some(changes) = canvas::changes(&update) {
            self.annotate(reply, changes, None);
            return;
        }
        if !matches!(update, Update::Begin(_) | Update::Delta(_)) {
            self.active_step = Step::new(&update, false);
        }
        let mut work = self.work_for(&reply);
        let mut wait_until = None;
        if let Update::Ready(Action::Wait(delay)) = &update
            && let Some(task) = &mut self.turn
        {
            let now = Instant::now();
            let bound = task
                .deadline
                .into_iter()
                .chain(
                    self.block
                        .as_ref()
                        .and_then(block::BlockRun::window)
                        .map(|window| window.expiry),
                )
                .chain(
                    self.block
                        .as_ref()
                        .and_then(|run| run.workflow.as_ref())
                        .map(|scope| scope.deadline),
                )
                .min();
            let wait_end = match (now.checked_add(*delay), bound) {
                (Some(end), Some(limit)) => end.min(limit),
                (Some(end), None) => end,
                (None, Some(limit)) => limit,
                (None, None) => now + Duration::from_secs(u32::MAX.into()),
            };
            task.deadlines.wait_end = Some(wait_end);
            wait_until = task.deadlines.wait_end;
            task.response.observing = true;
            let capture_budget = wait_end
                .checked_add(self.config.model_timeout)
                .unwrap_or(wait_end);
            work.ctx.deadline = match bound {
                Some(limit) => limit,
                None => work.ctx.deadline.max(capture_budget),
            };
        }
        if let Update::Ready(Action::Scroll { delta, .. }) = &update
            && self.config.task_kind == TaskKind::Run
        {
            self.last_scroll = Some((Instant::now(), *delta));
        }
        if let Some(emit) = &self.runtime.transcript
            && let Some(step_label) = describe_step(&update)
        {
            emit(TranscriptEntry::Step(&step_label));
        }
        if matches!(update, Update::Ready(Action::Inspect { .. }))
            && let Some(task) = &mut self.turn
        {
            task.response.observing = true;
            if let Update::Ready(Action::Inspect {
                target: Some(Target::Point(pt)),
            }) = &update
            {
                reply.inspect_zoom = Some(*pt);
            }
        }
        let instant = self.instant_turn;
        // A delivered intermediate key only permits another observation. The
        // final key still carries the usual unverified delivery receipt.
        let observing_next = instant
            && self
                .turn
                .as_ref()
                .and_then(|t| t.office.as_ref())
                .is_some_and(office::Plan::pending);
        let keyboard = matches!(update, Update::Ready(Action::Key { .. } | Action::Text(_)));
        let scope = self.workflow();
        let wants_image = self
            .block
            .as_ref()
            .is_some_and(|run| run.checkpoint().is_some())
            || (reply.options.return_observation
                && self.block.as_ref().is_none_or(block::BlockRun::last_step));
        let held_clear = self.held.clear();
        let external = self.remote.inflight.as_ref().and_then(|m| match m.id {
            crate::host::RequestKey::Explicit(id) if reply.external => Some((m.client, id)),
            _ => None,
        });
        let late = self.late_protection.0.clone();
        work.options = reply.options;
        let checkpoints = self
            .block
            .as_ref()
            .filter(|run| run.workflow.is_some())
            .map(|run| run.checkpoints.clone());
        let defer = work.options.post_action == PostAction::ClientManaged
            && self.deferred_capture.is_none()
            && !reply.options.return_observation;
        let presentation = (entering || instant).then(|| (self.scene(), self.hud_context()));
        let cues = self.feedback();
        let fragment = matches!(update, Update::Begin(_) | Update::Delta(_));
        let ack = self.ack();
        self.active_command = reply.active_tool();
        self.job = Some(Box::pin(async move {
            let mut progress = None;
            let fixed = work
                .attempt
                .clone()
                .filter(|a| a.effect == Effect::ExternalInput || a.hold.is_some());
            let result = async {
                if let Some((scene, context)) = presentation {
                    work.wait(work.overlay.present_hud(scene, context)).await?;
                }
                if fragment {
                    return Ok(ack);
                }
                let raw_desktop = work.desktop.clone();
                if background {
                    if work.overlay.is_visible_surface() {
                        cues.send(HudCueKind::Phase(HudPhase::BackgroundAction));
                    }
                } else if fixed.is_none() {
                    ActionFeedback::attach(&mut work, cues.clone(), scope.clone());
                }
                let is_move = matches!(update, Update::Ready(Action::Move { .. }));
                let primitive = matches!(update, Update::Ready(_))
                    || matches!(&update, Update::SemanticAction { intent, .. } if intent.eq_ignore_ascii_case("clipboard_paste"));
                if wait_until.is_some() && let Some(scope) = &scope {
                    scope.check(&work, true).await?;
                }
                let mut before = if acts || fixed.is_some() {
                    Some(work.before().await?)
                } else {
                    None
                };
                let started_at = Instant::now();
                let update = match wait_until {
                    Some(end) => Update::Ready(Action::Wait(end.saturating_duration_since(started_at))),
                    None => update,
                };
                let mut result = if let Some(attempt) = &fixed {
                    let result = work.fixed_gesture(before.as_ref().unwrap(), attempt, move |mut event| {
                        event.external = external;
                        let _ = late.send(event);
                    }).await;
                    work.last = None;
                    result?
                } else {
                    match work.execute(update, instant, pin.as_ref(), before.as_mut(), raw_desktop.as_ref(), checkpoints.as_deref()).await {
                        Ok(result) => result,
                        Err(error) => {
                            if primitive && let Some(receipt) = work.attempt.as_ref()
                                .and_then(|a| a.interrupted_input(started_at))
                            {
                                return Ok(receipt);
                            }
                            return Err(error);
                        }
                    }
                };
                if instant && fixed.is_none() {
                    work.last = None;
                    return Ok(result);
                }
                if wait_until.is_some() && let ResultMsg::Executed { receipt, .. } = result {
                    if let Some(scope) = &scope {
                        // Check the newly captured window directly. The feedback
                        // wrapper still pins input to the previous step.
                        work.desktop = raw_desktop.clone();
                        scope.check(&work, true).await?;
                    }
                    if (reply.tool.is_some() || wants_image) && work.last.as_ref().is_some_and(|frame| {
                        frame.captured_at >= receipt.started_at && frame.observation_id == receipt.observation_id
                    }) {
                        if wants_image {
                            reply.post_frame = work.last.clone().map(Box::new);
                        }
                    } else if reply.tool.is_some() || wants_image {
                        match work.after(receipt).await {
                            Ok(after) if wants_image => reply.post_frame = Some(Box::new(after)),
                            Err(failure) if reply.tool.is_some() => return Ok(failure),
                            _ => {}
                        }
                    }
                }
                if let Some(before) = before {
                    if fixed.is_some() && matches!(result, ResultMsg::AppliedUnverified { .. }) {
                        return Ok(result);
                    }
                    if defer && matches!(result, ResultMsg::Executed { .. }) {
                        progress = Some(gate::ActionProgress::AwaitingCapture {
                            before_id: before.observation_id,
                        });
                        work.last = None;
                        return Ok(result);
                    }
                    if reply.tool.is_none() {
                        work.desktop = raw_desktop.clone();
                    }
                    if let ResultMsg::Executed { receipt, .. } = result {
                        let since = receipt.completed_at;
                        let already_refreshed = reply.tool.is_none()
                            && work.continuous
                            && work.last.as_ref().is_some_and(|after| {
                                after.observation_id != before.observation_id
                                    && after.captured_at >= since
                            });
                        if !already_refreshed && let Err(failure) = work.after(receipt).await {
                            return Ok(failure);
                        }
                        if keyboard && fixed.is_none() {
                            let after = work.last.as_ref().expect("successful post-action capture");
                            let confirmed = held_clear && work.attempt.as_ref().is_some_and(|a| {
                                a.keyboard_progress(raw_desktop.as_ref(), &before, after, receipt)
                            });
                            progress = Some(gate::ActionProgress::Compared(confirmed));
                            if confirmed {
                                result = ResultMsg::Verified(Evidence {
                                    observation_id: after.observation_id,
                                    verdict: Verdict::Confirmed { reason: "Observed target change".into() },
                                    elapsed: receipt.started_at.elapsed(),
                                });
                            }
                        }
                    }
                    if matches!(
                        result,
                        ResultMsg::Executed { .. }
                            | ResultMsg::Verified(_)
                            | ResultMsg::AppliedUnverified { .. }
                    ) && let Some(after) = &work.last
                        && before.observation_id != after.observation_id
                    {
                        if wants_image && reply.local() {
                            reply.post_frame = Some(Box::new(after.clone()));
                        }
                        if progress.is_none() {
                            let made_progress = gate::progressed_for(is_move, &before, after);
                            progress = Some(gate::ActionProgress::Compared(made_progress));
                        }
                    }
                }
                Ok(result)
            }
            .await;
            // Include shortcuts that deliberately skip post-action capture.
            let result = match result {
                Ok(ResultMsg::Executed { receipt, .. })
                    if keyboard && fixed.is_none() && !observing_next =>
                {
                    Ok(ResultMsg::AppliedUnverified {
                        receipt,
                        reason: KEY_DELIVERED.into(),
                    })
                }
                other => other,
            };
            if reply.external
                && let Some(frame) = reply.post_frame.take()
            {
                let image = if let Some(scope) = &scope {
                    if scope.check_frame(work.desktop.as_ref(), &frame).is_ok() {
                        crate::host::local::workflow_observation(
                            *frame,
                            scope.deadline,
                            work.ctx.cancellation_token.clone(),
                        )
                        .await
                    } else {
                        None
                    }
                } else {
                    crate::host::local::inline_observation(*frame, Default::default()).await
                };
                reply.inline = image.map(Box::new);
            }
            if !fragment {
                cues.send(HudCueKind::ActionFinished);
            }
            (work, Completion::Submitted(reply, progress, result))
        }));
    }

    fn annotate(
        &mut self,
        reply: Destination,
        changes: Vec<OverlayShape>,
        receipt: Option<ResultMsg>,
    ) {
        let owner = self
            .remote
            .inflight
            .as_ref()
            .filter(|m| reply.external && matches!(m.id, crate::host::RequestKey::Explicit(_)))
            .map_or(AnnotationOwner::Session, |m| {
                AnnotationOwner::Client(m.client)
            });
        let mut scene = self.scene();
        if self.annotations.as_ref().is_some_and(|layer| {
            layer.owner != owner || layer.topology_revision != Some(self.topology)
        }) {
            scene.shapes.clear();
        }
        let mut context = self.hud_context();
        scene.revision += 1;
        let mut work = self.work_for(&reply);
        self.active_command = reply.active_tool();
        self.job = Some(Box::pin(async move {
            let result = async {
                if changes.is_empty() {
                    scene.shapes.clear();
                } else {
                    canvas::append(&mut scene, changes, &work.before().await?)?;
                }
                let layer = (!scene.shapes.is_empty()).then(|| {
                    Arc::new(AnnotationLayer {
                        owner,
                        source_observation: work.last.as_ref().and_then(|f| {
                            Some(crate::desktop::ObservationRef {
                                surface_id: work.binding.reference.surface_id,
                                observation_id: f.observation_id.try_into().ok()?,
                            })
                        }),
                        source_bounds: scene.bounds,
                        topology_revision: Some(work.topology),
                        shapes: scene.shapes.clone(),
                        lifecycle: AnnotationLifecycle::UntilCleared,
                    })
                });
                context.annotations = layer.clone();
                work.wait(work.overlay.present_hud(scene, context)).await?;
                Ok(layer)
            }
            .await;
            (work, Completion::Annotated(reply, result, receipt))
        }));
    }
}
