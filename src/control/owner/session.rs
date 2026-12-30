//! Owner transitions, execution authority and completed-turn records.
use super::*;
use crate::models::{AtomicOutputState, OutputState, ShellSummary};
use crate::telemetry::history::{
    HistoryAction, HistoryDescriptor, HistoryPoint, HistoryStep, HistoryVersion,
};

/// Pre-commit deliberation carries no executable Turn identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvisionalOrigin {
    pub session_id: String,
    pub epoch: ExecutionEpoch,
    pub generation_id: u64,
}

#[derive(Default)]
pub(super) struct Utterance {
    pub(super) output: AtomicOutputState,
    pub(super) heard: String,
    pub(super) answer: String,
    reply: ReplyStream,
    pub(super) speech_interrupted: bool,
    pub(super) audio: bool,
    pub(super) thinking: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResponseDecision {
    Continue,
    Settle,
}

#[derive(Default)]
pub(super) struct Response {
    pub(super) tool: bool,
    pub(super) observing: bool,
    pub(super) progressed: bool,
}

// The turn ID remains the task identity on the wire and in the ledger.
#[derive(Default)]
pub(super) struct FailedActions {
    previous: Option<Update>,
    failures: u8,
    pending: Option<Update>,
    recent: VecDeque<Update>,
}

impl FailedActions {
    pub(super) fn begin(&mut self, update: &Update) -> bool {
        if self.previous.as_ref() != Some(update) {
            self.previous = Some(update.clone());
            self.failures = 0;
        }
        if self.failures >= 3 || self.forms_two_cycle(update) {
            self.pending = None;
            return false;
        }
        self.pending = Some(update.clone());
        true
    }

    fn forms_two_cycle(&self, next: &Update) -> bool {
        // Block alternating A, B, A, B -> A failed loops after two full failed pairs.
        let len = self.recent.len();
        if len < 4 {
            return false;
        }
        let a1 = &self.recent[len - 4];
        let b1 = &self.recent[len - 3];
        let a2 = &self.recent[len - 2];
        let b2 = &self.recent[len - 1];
        a1 != b1 && a1 == a2 && b1 == b2 && a1 == next
    }

    pub(super) fn finish(&mut self, failed: bool) {
        let finished = self.pending.take();
        if failed {
            self.failures = self.failures.saturating_add(1);
            if let Some(update) = finished {
                if self.recent.len() >= 6 {
                    self.recent.pop_front();
                }
                self.recent.push_back(update);
            }
        } else {
            *self = Self::default();
        }
    }

    pub(super) fn recovery_hint(&self) -> Option<&'static str> {
        (self.failures >= 2 || self.recent.len() >= 2).then_some(
            " (Hint: repeated attempts had no effect; try a different target, keyboard shortcut, or inspect the active window.)",
        )
    }
}

#[test]
fn prop_failed_action_cycle_blocks_alternating_loop() {
    let a = Update::Ready(Action::Click {
        target: Target::Point(NormPoint { x: 0.2, y: 0.2 }),
        button: crate::desktop::MouseButton::Left,
        count: 1,
    });
    let b = Update::Ready(Action::Click {
        target: Target::Point(NormPoint { x: 0.8, y: 0.8 }),
        button: crate::desktop::MouseButton::Left,
        count: 1,
    });
    let mut guard = FailedActions::default();
    assert!(guard.begin(&a));
    guard.finish(true);
    assert!(guard.recovery_hint().is_none());
    assert!(guard.begin(&b));
    guard.finish(true);
    assert!(guard.recovery_hint().is_some());
    assert!(guard.begin(&a));
    guard.finish(true);
    assert!(guard.begin(&b));
    guard.finish(true);
    assert!(!guard.begin(&a), "A-B-A-B-A alternating loop must be blocked");

    // Any success resets the failure tracker.
    guard.finish(false);
    assert!(guard.begin(&b));
    guard.finish(true);
    assert!(guard.begin(&b));
    guard.finish(true);
    assert!(guard.begin(&b));
    guard.finish(true);
    assert!(!guard.begin(&b), "A-A-A-A identical loop must still be blocked");
}

pub(super) enum ButtonWindow {
    Original(WindowIdentity),
    Focused { id: String, title: String },
}

impl ButtonWindow {
    pub(super) fn matches(
        &self,
        window: &WindowIdentity,
        active: Option<&crate::desktop::WindowInfo>,
    ) -> bool {
        match self {
            Self::Original(w) => w == window,
            Self::Focused { id, title } => {
                !id.is_empty()
                    && window.id == *id
                    && active.is_some_and(|w| w.id == *id && w.title == *title)
            }
        }
    }
}

pub(super) struct Task {
    pub(super) failed_actions: FailedActions,
    pub(super) office: Option<office::Plan>,
    pub(super) next_button: Option<(ButtonWindow, String)>,
    pub(super) click: ClickBudget,
    admission: AdmissionStamp,
    pub(super) still_requested: bool,
    pub(super) origin: ProposalOrigin,
    pub(super) utterance: Utterance,
    pub(super) response: Response,
    pub(super) deadlines: TaskDeadlines,
    // The immutable bound also used by workflow and block admission.
    pub(super) deadline: Option<Instant>,
    pub(super) empty_retries: u8,
    pub(super) text_only_streak: u8,
    pub(super) schema_streak: usize,
    pub(super) finished: bool,
    pub(super) stop_reason: Option<ModelError>,
    pub(super) committed_answer: Option<String>,
    started: Instant,
    generation_id: u64,
    steps: Vec<HistoryStep>,
}

// Tags can straddle deltas. Retain only an incomplete tag and its nesting
// state, never the body of a reasoning or tool stream.
#[derive(Default)]
struct ReplyStream {
    markup: String,
    hidden: Vec<&'static str>,
    truncated: bool,
}

impl ReplyStream {
    fn push(&mut self, answer: &mut String, delta: &str, limit: usize) {
        const PRIVATE: [&str; 8] = [
            "think",
            "thinking",
            "thought",
            "reasoning",
            "analysis",
            "tool_call",
            "tool_calls",
            "function_call",
        ];
        for ch in delta.chars() {
            if self.truncated {
                return;
            }
            if ch == '<' {
                self.markup.clear();
                self.markup.push(ch);
                continue;
            }
            if self.markup == "<" && (ch.is_whitespace() || ch.is_ascii_digit() || ch == '=') {
                self.markup.clear();
                self.append(answer, "<", limit);
            }
            if !self.markup.is_empty() {
                if ch != '>' {
                    // Only the tag name is needed to recognize private spans.
                    if self.markup.len() < 128 {
                        self.markup.push(ch);
                    }
                    continue;
                }
                let tag = &self.markup[1..];
                let name = tag
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if let Some(name) = PRIVATE.into_iter().find(|t| t.eq_ignore_ascii_case(name)) {
                    if tag.starts_with('/') {
                        if self.hidden.last() == Some(&name) {
                            self.hidden.pop();
                        }
                    } else if self.hidden.len() < 32 {
                        self.hidden.push(name);
                    } else {
                        self.truncated = true;
                    }
                } else if self.hidden.is_empty() {
                    self.markup.push('>');
                    let markup = std::mem::take(&mut self.markup);
                    self.append(answer, &markup, limit);
                }
                self.markup.clear();
            } else if self.hidden.is_empty() {
                self.append(answer, ch.encode_utf8(&mut [0; 4]), limit);
            }
        }
    }

    fn append(&mut self, answer: &mut String, text: &str, limit: usize) {
        if self.truncated || !self.hidden.is_empty() {
            return;
        }
        let mut end = limit.saturating_sub(answer.len()).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        answer.push_str(&text[..end]);
        self.truncated = end < text.len();
    }
}

const TRUNCATED: &str = "\n[reply truncated]";

impl Task {
    pub(super) fn active_stream_deadline(&self) -> Instant {
        self.deadlines
            .task_end
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(u32::MAX.into()))
    }

    pub(super) fn start_response(&mut self, timeout: Duration) -> Option<Instant> {
        let now = Instant::now();
        if self.deadlines.task_end.is_some_and(|end| now >= end)
            || self.deadlines.responses_left == Some(0)
        {
            return None;
        }
        if let Some(left) = &mut self.deadlines.responses_left {
            *left -= 1;
        }
        let end = self
            .deadlines
            .task_end
            .map_or(now + timeout, |task_end| task_end.min(now + timeout));
        self.deadlines.response_end = Some(end);
        Some(end)
    }

    pub(super) fn verified_progress(&mut self) {
        self.empty_retries = 0;
        self.text_only_streak = 0;
        self.response.progressed = true;
    }

    pub(super) fn end_response(&mut self) -> Result<ResponseDecision, &'static str> {
        let response = std::mem::take(&mut self.response);
        let spoken = self.utterance.audio || !self.utterance.answer.trim().is_empty();
        if response.tool || response.progressed || response.observing {
            self.empty_retries = 0;
            self.text_only_streak = 0;
            return Ok(ResponseDecision::Continue);
        }
        if spoken {
            self.empty_retries = 0;
            self.text_only_streak = self.text_only_streak.saturating_add(1);
            if self.text_only_streak >= 3 {
                return Ok(ResponseDecision::Settle);
            }
            return Ok(ResponseDecision::Continue);
        }
        if self.utterance.thinking {
            return Ok(ResponseDecision::Continue);
        }
        if self.empty_retries >= 2 {
            return Err("empty_response");
        }
        self.empty_retries += 1;
        Ok(ResponseDecision::Continue)
    }
}

impl Utterance {
    pub(super) fn commit(&self) -> bool {
        self.output
            .transition(OutputState::Draft, OutputState::OutputCommitted)
            || self.output.load() == OutputState::OutputCommitted
    }

    pub(super) fn close(&self, aborted: bool) {
        let from = self.output.load();
        let _ = self.output.transition(
            from,
            if aborted || from == OutputState::Draft {
                OutputState::Aborted
            } else {
                OutputState::Settled
            },
        );
    }

    pub(super) fn visible_text(&self) -> String {
        let mut text = self.answer.clone();
        if self.reply.truncated {
            text.push_str(TRUNCATED);
        }
        text
    }

    pub(super) fn clear_answer(&mut self) {
        self.answer.clear();
        self.reply = ReplyStream::default();
    }

    pub(super) fn append_visible(&mut self, delta: &str, limit: usize) -> Option<String> {
        if self.reply.truncated {
            return None;
        }
        let start = self.answer.len();
        self.reply.push(&mut self.answer, delta, limit);
        if self.answer.len() == start && !delta.trim().is_empty() {
            self.thinking = true;
        }
        let mut visible = self.answer[start..].to_owned();
        if self.reply.truncated {
            visible.push_str(TRUNCATED);
        }
        (!visible.is_empty()).then_some(visible)
    }
}

pub(super) enum ErrorReport<'a> {
    Notice(String),
    Failed(&'a ProposalOrigin, FailureDetail),
}

impl<T: std::fmt::Display> From<T> for ErrorReport<'_> {
    fn from(error: T) -> Self {
        Self::Notice(error.to_string())
    }
}

impl Owner {
    // The Owner is permanently bound to one surface. Keep only native identity
    // across handoff, so probing a different window needs no retained raster.
    fn protect_window(&mut self, window: Option<WindowIdentity>) {
        if let Some(window) = window
            && !self.protected_windows.contains(&window)
        {
            self.policy
                .remember_protected(self.binding.reference, window.clone());
            Arc::make_mut(&mut self.protected_windows).push(window);
        }
    }

    pub(super) fn clear_protection(&mut self, window: &WindowIdentity) {
        if let Some(index) = self.protected_windows.iter().position(|old| old == window) {
            Arc::make_mut(&mut self.protected_windows).swap_remove(index);
        }
        self.protected_input = false;
        self.stream.set_protected_input(false);
        self.remote.policy_reason = None;
    }

    // An invocation keeps its original admission even if a subsequent probe is Clear.
    pub(super) fn invocation_tainted(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|task| task.admission != self.admission)
    }

    pub(super) fn visibility_changed(&self) -> bool {
        self.desktop.visibility_revision() != self.admission.visibility_revision
            || self.desktop.binding().reference != self.admission.binding
    }

    pub(super) fn revoke_observations(&mut self) {
        self.admission.protection_revision += 1;
        self.admission.visibility_revision = self.desktop.visibility_revision();
        self.admission.binding = self.desktop.binding().reference;
        self.admission.focus_generation += 1;
        if self.turn.is_none() && self.job.is_none() {
            self.overlay.invalidate_feedback(self.status.generation_id);
            self.status.generation_id += 1;
            self.status.scene_revision += 1;
        }
        self.release_hold();
        self.clear_voice();
        self.shell.revoke();
        self.shell.reset();
        // Dropping the exchange cancels its pending media and removes delivery
        // baselines. Retire provider replay before opening another exchange.
        self.dialogue = None;
        self.retire_provider = true;
        self.cancel_work();
        self.clear_playback();
        self.audio_queue.clear();
        self.stream_speech = None;
        let turn_id = self.turn.as_ref().map_or(0, |task| task.origin.turn_id);
        self.context.revoke_privacy(turn_id);
        self.context.reset();
        self.replacement_summary = None;
        self.report.text = None;
        self.active_step = None;
        self.dry_run_steps.clear();
        if let Some(task) = &mut self.turn {
            task.utterance.close(true);
            task.utterance = Utterance::default();
            task.committed_answer = None;
            task.stop_reason = None;
            task.steps.clear();
        }
        self.revoke_visual_history();
        self.deferred_capture = None;
        self.last = None;
        self.client_observation = None;
        self.client_monitor_id = None;
        self.client_max_size = None;
        self.capture_request = self.config.capture.clone();
        self.status.observation_id = None;
        self.annotations = None;
        self.hud_command = None;
        self.index.slots.fill(None);
        self.index.next = 0;
        self.remote.view = None;
        self.remote.post_owner = None;
        self.remote.semantic = None;
        if let Some(m) = &mut self.remote.inflight {
            m.checkpoints.clear();
        }
        // The registry evicts cached images at revision boundaries while
        // keeping request watermarks and already settled input receipts.
        self.remote.registry.refresh_visibility(
            self.admission
                .visibility_revision
                .wrapping_add(self.admission.protection_revision),
        );
        self.refresh_capabilities();
        self.revoke_connections(true);
    }

    pub(super) async fn refresh_privacy(&mut self) {
        if self.visibility_changed() {
            self.revoke_observations();
            if !blocked(self.status.state) && (self.turn.is_some() || self.job.is_some()) {
                let _ = self.interrupt(Paused).await;
            }
        }
        if std::mem::take(&mut self.retire_provider) {
            self.models
                .brain
                .retire_session(&self.status.session_id)
                .await;
        }
    }

    pub(super) fn provisional_origin(&self) -> ProvisionalOrigin {
        ProvisionalOrigin {
            session_id: self.status.session_id.clone(),
            epoch: self.authority.epoch(),
            generation_id: self.status.generation_id,
        }
    }

    pub(super) fn proposal_origin(&self) -> ProposalOrigin {
        ProposalOrigin {
            session_id: self.status.session_id.clone(),
            epoch: self.authority.epoch(),
            generation_id: self.status.generation_id,
            turn_id: self.turn.as_ref().map_or(0, |turn| turn.origin.turn_id),
        }
    }

    pub(super) fn permits(&self, origin: &ProposalOrigin) -> bool {
        // Never dispatch if the admission job failed to transfer its time bound.
        self.block.as_ref().is_none_or(|run| {
            run.grant
                .is_none_or(|owner| self.authority.current_owner() == Some(owner))
                && run.window().is_none_or(|window| {
                    self.attempt
                        .as_ref()
                        .is_none_or(|a| a.deadline <= window.expiry)
                })
        }) && self.authority.permits(origin)
            && self.authority.bound_to(self.binding.reference)
            && self.turn.as_ref().is_some_and(|t| t.origin == *origin)
            && origin.session_id == self.status.session_id
            && origin.generation_id == self.status.generation_id
    }

    pub(super) fn intervention_available(&self) -> bool {
        let caps = self.desktop.capabilities();
        (caps.physical_input_monitoring && caps.intervention.is_some())
            || self.desktop.external_intervention()
    }

    pub(super) fn require_monitor(&self) -> Result<(), ControlError> {
        let acting =
            self.config.task_kind == TaskKind::Run && self.desktop.capabilities().input_injection;
        if self
            .desktop
            .external()
            .is_some_and(|(surface, _)| surface.revoked())
        {
            return Err(DesktopError::Preflight(RefusalCode::SurfaceRevoked).into());
        }
        if self.monitor != MonitorState::Healthy || (acting && !self.intervention_available()) {
            return Err(
                DesktopError::Unavailable("Physical input monitor unavailable".into()).into(),
            );
        }
        Ok(())
    }

    pub(super) fn target_capture(&self, reply: &Destination) -> CaptureRequest {
        let mut request = self.config.capture.clone();
        // Retain the selected source, even if it is no longer present.
        // Keep the original resolution for target checks.
        if reply.local()
            && self.client_observation.is_some()
            && let Some(id) = &self.client_monitor_id
        {
            request.monitor_id = Some(id.clone());
        }
        request
    }

    /// The only automatic close transition. Called by the Owner loop after
    /// processing a driver event, callback, or ordinary desktop completion.
    /// Returns true only when audio drain needs a timed wakeup.
    pub(super) async fn settle_turn(&mut self) -> bool {
        if self.cancelled_job.is_some() {
            return false;
        }
        self.settle_pointing();
        self.schedule_admission();
        self.prepare_block_image();
        if self.playback.is_some() {
            return false;
        }
        if self.draining_audio() {
            return true;
        }
        // A callback Finish ends coordination only. An idle tick or a capture
        // completing cannot close a live foreground process or execution step.
        if self.shell.awaiting_result()
            || (self.input_use == InputUse::Free && self.hint_repaint.is_some())
            || (!self.shell.running() && self.remote.active())
            || !self.dialogue_ready().await
            || self.turn.is_none()
            || self.remote.inflight.is_some()
            || self.job.is_some()
            || self.attempt.is_some()
        {
            return false;
        }
        // Keep the final sentence available for finish_command when retiring
        // the model stream clears its playback state.
        Sampling::drain(self.passive.take()).await;
        let speech = self.stream_speech.take();
        self.retire_dialogue();
        self.stream_speech = speech;
        let was_running = self.status.state == Running;
        if was_running {
            if self.speech.is_some() {
                self.status.state = Listening;
            } else {
                self.status.state = Ready;
                self.listen();
            }
        }
        self.finish_command();
        if was_running
            && let Err(error) = self
                .overlay
                .finish_hud(self.scene(), self.hud_context())
                .await
        {
            self.report_error(error);
        }
        if was_running
            && self.report.outcome == CommandOutcome::Completed
            && !self.muted
            && !self.protected_input
            && matches!(self.status.state, Listening | Ready)
            && self.authority.is_active()
        {
            if let Some(next) = self.pending_followup.take() {
                if let Some(emit) = &self.runtime.transcript {
                    emit(TranscriptEntry::Step("继续执行后续指令…"));
                }
                self.command(CommandOrigin::CommittedSpeech, next, None)
                    .await;
            } else if let Some((lead, goal)) = self.pending_handover_goal.take() {
                tokio::time::sleep(Duration::from_millis(180)).await;
                if let Some(emit) = &self.runtime.transcript {
                    emit(TranscriptEntry::Step("前半步完成，正在交由视觉模型继续…"));
                }
                self.command(
                    CommandOrigin::CommittedSpeech,
                    format!("已完成「{lead}」，请继续完成：{goal}"),
                    None,
                )
                .await;
            }
        }
        false
    }

    pub(super) async fn reset_session(
        &mut self,
        reason: SessionResetReason,
    ) -> Result<SessionResetOutcome, ControlError> {
        self.finish_pending_cleanup().await?;
        let caps = self.desktop.capabilities();
        let next_state = match self.status.state {
            Paused | Terminated | Editing => self.status.state,
            _ if self.monitor == MonitorState::Failed && caps.capture && !caps.input_injection => {
                Ready
            }
            _ if self.monitor != MonitorState::Healthy => Paused,
            _ => Ready,
        };
        self.status.error_pause = false;
        let drained = self.interrupt(next_state).await;
        drained?;
        self.spending_limit_reached();
        self.revoke_visual_history();
        self.deferred_capture = None;
        self.last_scroll = None;
        self.command_acted = false;
        self.models
            .brain
            .retire_session(&self.status.session_id)
            .await;
        self.revoke_connections(false);
        self.shell.reset();
        self.status.session_id = Uuid::new_v4().to_string();
        self.session_tag = crate::logging::session_tag();
        self.protected_input = matches!(
            self.resume_gate,
            ResumeGate::HandoffReady | ResumeGate::HandoffPending
        );
        let turn_id = self.turn.as_ref().map_or(0, |task| task.origin.turn_id);
        self.context.revoke_privacy(turn_id);
        self.context.reset();
        self.replacement_summary = None;
        self.remote = external::Remote::new(
            &self.status.session_id,
            self.index.instance_id,
            &self.config,
            self.desktop.as_ref(),
            self.overlay.as_ref(),
        );
        self.pause = None;
        self.authority.bind(self.binding.reference);
        self.index.session_id.clone_from(&self.status.session_id);
        self.clock = Default::default();
        self.index.slots.fill(None);
        self.index.next = 0;
        self.stream = LocalSessionEvents::new(
            &self.config.session_events,
            self.index.instance_id,
            self.status.session_id.clone(),
        );
        if self.protected_input {
            self.stream.set_protected_input(true);
            self.remote.policy_reason = Some(PolicyRestriction::Deny(PolicyReason::ProtectedEntry));
        }
        self.refresh_capabilities();
        self.status.pause_cause = None;
        self.status.error_pause = false;
        self.client_observation = None;
        self.capture_request = self.config.capture.clone();
        if next_state == Ready {
            self.listen();
        }
        Ok(SessionResetOutcome::Reset {
            session_id: self.status.session_id.clone(),
            reason,
        })
    }

    pub(super) async fn begin_edit(&mut self) -> Result<(), ControlError> {
        self.require_monitor()?;
        if matches!(self.status.state, Terminated | Paused) {
            return Err(ControlError::Blocked(self.status.state));
        }
        // A shell's MCP registration is a callback, never the recipient of HUD text.
        // Editing revokes authority and cancels the turn. Only its recipient survives.
        if self.status.state != Editing {
            self.remote.edit_destination = self
                .remote
                .registry
                .turn()
                .filter(|turn| turn.active() && !self.shell.owns(turn.client))
                .map_or(self.destination(), |turn| {
                    crate::host::CommandDestination::External(turn.client)
                });
        }
        self.interrupt(Editing).await
    }

    // Poll separately from interruption. Cancelled browser and foreground reads
    // can leave a native worker running even without a Watch or Frame Tap.
    pub(super) fn wait_for_capture_idle(&mut self) {
        let desktop = self.desktop.clone();
        let responses = self.image_responses.clone();
        self.handoff_idle = Some(Box::pin(async move {
            desktop.wait_passive_captures_idle().await;
            drop(responses.write().await);
        }));
    }

    pub(super) fn begin_handoff(&mut self) {
        let window = self
            .attempt
            .as_ref()
            .and_then(|a| a.bound.get())
            .and_then(|bound| bound.request().target.evidence.foreground.clone())
            .or_else(|| {
                self.client_observation
                    .as_ref()
                    .or(self.last.as_ref())
                    .and_then(|frame| self.desktop.window_identity(frame))
            });
        // A retained target can restrict input, but cannot identify a new probe.
        self.latch_handoff(None);
        self.isolate_handoff(window);
    }

    pub(super) fn handoff_for(&mut self, sampled: Option<WindowIdentity>) {
        self.latch_handoff(sampled.as_ref());
        self.isolate_handoff(sampled);
    }

    pub(super) fn schedule_handoff(&mut self) {
        if self.resume_gate == ResumeGate::HandoffPending {
            self.block = None;
            if !self.handoff_managed.load(Ordering::Acquire) {
                self.wait_for_capture_idle();
            }
        }
    }

    fn isolate_handoff(&mut self, window: Option<WindowIdentity>) {
        self.protect_window(window);
        if let Some(m) = &mut self.remote.inflight {
            m.checkpoints.clear();
            self.remote.registry.forget_protected(m.client, m.id);
        }
        self.protected_input = true;
        self.stream.set_protected_input(true);
        self.remote.policy_reason = Some(PolicyRestriction::Deny(PolicyReason::ProtectedEntry));
        if matches!(
            self.resume_gate,
            ResumeGate::HandoffPending | ResumeGate::HandoffReady
        ) {
            return;
        }
        self.resume_gate = ResumeGate::HandoffPending;
        self.handoff_stop_failed = false;
        self.handoff_isolation.send_replace(true);
        self.revoke_observations();
    }

    pub(super) async fn resume(&mut self, origin: ResumeOrigin) -> Result<(), ControlError> {
        if self.resume_gate == ResumeGate::HandoffPending
            || (self.resume_gate != ResumeGate::Ordinary && origin == ResumeOrigin::Ipc)
        {
            return Err(ControlError::Blocked(self.status.state));
        }
        self.require_monitor()?;
        if matches!(self.status.state, Terminated | Paused | Editing) {
            self.finish_pending_cleanup().await?;
            self.hint_repaint = None;
            if self.resume_gate != ResumeGate::Ordinary {
                if self.resume_gate == ResumeGate::HandoffReady {
                    self.handoff_isolation.send_replace(false);
                }
                self.resume_gate = ResumeGate::Ordinary;
                self.handoff_stop_failed = false;
            }
            self.motion.clear();
            self.authority.reactivate();
            if let Some(pause_id) = self.pause.take() {
                self.emit(SessionFact::SessionResumed {
                    pause_id,
                    resume_observation: None,
                });
            }
            self.deferred_capture = None;
            self.status.state = Ready;
            self.status.pause_cause = None;
            self.status.error_pause = false;
            self.listen();
            self.present().await?;
        }
        Ok(())
    }

    pub(super) async fn apply_task_kind(&mut self, mode: TaskKind) -> Result<(), ControlError> {
        let changed = mode != self.config.task_kind;
        self.config.task_kind = mode;
        if changed && (self.status.state == Running || self.attempt.is_some()) {
            let result = self.end_task().await;
            self.refresh_capabilities();
            return result;
        }
        self.refresh_capabilities();
        if self.dialogue.as_ref().is_some_and(|brain| brain.dormant) {
            self.dialogue = None;
        }
        Ok(())
    }

    pub(super) async fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            self.clear_voice();
            self.speech = None;
            if self.status.state == Listening {
                self.status.state = Ready;
                if let Err(error) = self.present().await {
                    self.report_error(error);
                }
            }
        } else if self.status.state == Ready {
            self.listen();
            if self.status.state == Listening
                && let Err(error) = self.present().await
            {
                self.report_error(error);
            }
        }
    }

    pub(super) fn retain_heard_prefix(&mut self, text: &str) {
        if self.protected_input || self.shell.running() || self.invocation_tainted() {
            return;
        }
        self.heard_revision = self.heard_revision.saturating_add(1);
        if let Some(turn) = &mut self.turn
            && !text.is_empty()
        {
            let heard = &mut turn.utterance.heard;
            let remaining = crate::models::brain::history::SessionMemory::MAX_CHARS
                .saturating_sub(heard.chars().count());
            let separator = if heard.is_empty() { "" } else { " " };
            heard.extend(separator.chars().chain(text.chars()).take(remaining));
        }
    }

    pub(super) fn clear_playback(&mut self) {
        self.playback = None;
        self.playing_turn = None;
        if let Some(speech) = &mut self.stream_speech {
            speech.abort_now();
        }
    }

    pub(super) fn cancel_work(&mut self) {
        self.release_hold();
        self.motion.clear();
        self.retire_pointing();
        if matches!(
            self.still_notice,
            Some((StillExportNotice::Saving | StillExportNotice::Reviewing, _))
        ) {
            self.still_notice = None;
        }
        self.input_use = InputUse::Free;
        self.active_command = None;
        std::mem::take(&mut self.token).cancel();
    }

    pub(super) fn clear_turn(&mut self) {
        self.clear_voice();
        self.deferred_capture = None;
        self.cancel_work();
        self.audio_queue.clear();
        self.clear_playback();
        self.hud_command = None;
        self.instant_turn = false;
        self.remote.semantic = None;
        self.status.generation_id += 1;
    }

    pub(super) fn retire_generation(&mut self) {
        self.clear_turn();
        self.dialogue = None;
        self.speech = None;
    }

    // Keep the first step or cleanup error unless a terminal failure supersedes it.
    pub(super) fn record_failure(&mut self, detail: FailureDetail) {
        self.record_outcome(CommandOutcome::Failed);
        self.report.failure.get_or_insert(detail);
    }

    pub(super) fn report_error<'a>(&self, error: impl Into<ErrorReport<'a>>) {
        match error.into() {
            ErrorReport::Notice(message) => {
                let _ = self.events.send(SessionEvent::Error(message));
            }
            ErrorReport::Failed(_, _) if self.protected_input => {}
            ErrorReport::Failed(origin, detail) => {
                tracing::error!(target: "deskdive::control",
                stage = ?detail.stage, kind = ?detail.kind,
                http_status = detail.http_status, rpc_code = detail.rpc_code, os_error = detail.os_error,
                session_tag = self.session_tag.as_str(), epoch = origin.epoch.0,
                generation = origin.generation_id, turn = (origin.turn_id != 0).then_some(origin.turn_id),
                pause = self.pause.map(|id| id.0), "command_failed");
            }
        }
    }

    pub(super) async fn end_task(&mut self) -> Result<(), ControlError> {
        let microphone = self.speech.take();
        let state = if microphone.is_some() {
            Listening
        } else {
            Ready
        };
        let result = self.interrupt(state).await;
        if self.status.state == state {
            self.speech = microphone;
            if state == Ready {
                self.listen();
            }
        }
        result
    }

    pub(super) async fn fail_task(&mut self, error: impl std::fmt::Display, detail: FailureDetail) {
        self.record_outcome(CommandOutcome::Failed);
        self.report.failure = Some(detail);
        if self.status.pause_cause == Some(PauseCause::MonitorLost)
            || self.resume_gate == ResumeGate::HandoffPending
            || self.hold_state() == HoldState::ReleasePending
            || !self.held.clear()
        {
            self.status.error_pause = self.status.pause_cause.is_none();
            let _ = self.interrupt(Paused).await;
        } else {
            self.report_error(error);
            let _ = self.end_task().await;
            return;
        }
        self.report_error(error);
    }

    pub(super) async fn fail_control(&mut self, error: impl std::fmt::Display) {
        self.fail_task(
            error,
            FailureDetail::new(FailureStage::Control, FailureKind::Failed),
        )
        .await;
    }

    pub(super) async fn pause_for(&mut self, cause: PauseCause) -> Result<(), ControlError> {
        self.pending_followup = None;
        self.pending_handover_goal = None;
        self.pending_replay_step = None;
        self.status.pause_cause = Some(cause);
        self.status.error_pause = false;
        self.interrupt(Paused).await
    }

    pub(super) async fn interrupt(&mut self, state: SessionState) -> Result<(), ControlError> {
        let cause = if blocked(state) {
            ControlError::Blocked(state)
        } else {
            ModelError::Cancelled.into()
        };
        self.interrupt_with(state, cause).await
    }

    pub(super) fn status_snapshot(&mut self) -> ControlStatus {
        self.status.supervision = Some(self.supervision());
        self.status.execution_epoch = self.authority.epoch();
        self.status.grant_owner = self.authority.owner(Instant::now().into());
        self.status.clone()
    }

    pub(super) fn presented_state(&self) -> SessionState {
        self.status.state
    }

    // The destination state alone cannot distinguish an explicit model
    // cancellation from a blocked desktop or a failed transport.
    pub(super) async fn interrupt_with(
        &mut self,
        state: SessionState,
        cause: ControlError,
    ) -> Result<(), ControlError> {
        if matches!(state, Paused | Terminated) {
            self.pending_followup = None;
            self.pending_handover_goal = None;
            self.pending_replay_step = None;
        }
        self.pending_finish_summary = None;
        self.release_hold();
        self.shell.revoke();
        if self.attempt.as_ref().is_some_and(|a| {
            a.progress.lock().unwrap().refusal == Some(RefusalCode::ProtectedEntry)
        }) {
            self.begin_handoff();
        }
        let state = if self.resume_gate == ResumeGate::HandoffPending && state != Terminated {
            Paused
        } else {
            state
        };
        let redirect = state == Running && self.turn.is_some();
        let deferred_capture = self.deferred_capture.take().filter(|_| redirect);
        self.redirect_deadlines = self.turn.as_ref().filter(|_| redirect).map(|t| t.deadlines);
        if matches!(state, Paused | Terminated | Editing) {
            self.revoke_visual_history();
            let keep = match self.remote.edit_destination {
                crate::host::CommandDestination::External(id) if state == Editing => Some(id),
                _ => None,
            };
            self.revoke_except(false, keep);
            self.close_voice_gate();
            let epoch = self.authority.revoke();
            if state == Paused {
                self.next_pause += 1;
                let pause_id = PauseId(self.next_pause);
                self.pause = Some(pause_id);
                let origin = self
                    .intervention
                    .take()
                    .unwrap_or(match self.status.pause_cause {
                        Some(PauseCause::PhysicalTakeover) => InterventionOrigin::PhysicalTakeover,
                        Some(PauseCause::ExternalInput) => InterventionOrigin::ExternalInjected,
                        Some(PauseCause::MonitorLost) => InterventionOrigin::MonitorLost,
                        _ => InterventionOrigin::Operator,
                    });
                self.interrupted(InterventionKind::Paused { pause_id, origin });
            } else {
                self.pause = None;
            }
            self.emit(SessionFact::AuthorityRevoked { epoch });
            self.voice_grant = None;
        }
        if redirect {
            self.interrupted(InterventionKind::Superseded {
                reason: SupersessionReason::CommittedRedirect,
                retired_origin: self.proposal_origin(),
            });
        }
        self.overlay.invalidate_feedback(self.status.generation_id);
        self.record_heard_prefix();
        if let Some(mut speech) = self.stream_speech.take() {
            self.retain_heard_prefix(&speech.abort_and_settle().text);
        }
        if let Some(task) = &mut self.turn {
            let disconnected = matches!(state, Ready | Listening)
                && self.report.failure.is_some_and(|f| {
                    f.stage == FailureStage::Brain
                        && matches!(f.kind, FailureKind::Transport | FailureKind::Unavailable)
                });
            let output = task.utterance.output.load();
            if disconnected && output == OutputState::Draft {
                task.utterance.clear_answer();
            }
            let incomplete = output == OutputState::Aborted && matches!(state, Ready | Listening);
            task.utterance.close(true);
            if disconnected || incomplete {
                if task.utterance.answer.is_empty()
                    && let Some(text) = task.committed_answer.take()
                {
                    task.utterance.answer = text;
                }
            } else {
                task.utterance.speech_interrupted = true;
                task.utterance.clear_answer();
            }
        }
        self.retire_generation();
        if let Some(summary) = self.replacement_summary.take() {
            self.context.finish_flush(&summary);
        }
        self.deferred_capture = deferred_capture;
        self.status.scene_revision += 1;
        self.context.clear_screen();
        self.status.state = state;
        if state != Paused {
            self.status.pause_cause = None;
            self.status.error_pause = false;
        }
        self.status.review_id = None;
        self.still_notice = None;
        self.status.observation_id = None;
        self.last = None;
        self.client_observation = None;
        self.annotations = None;
        self.remote
            .transition(crate::host::ExternalTurnState::Cancelled);
        self.remote.view = None;
        let drained = self.drain_cancelled(true, cause).await;
        if state == Terminated
            && let Some((surface, _)) = self.desktop.external()
        {
            surface.revoke();
        }
        self.takeover_settled();
        if self.cancelled_job.is_some() {
            return drained;
        }
        self.finish_interruption(drained.is_err());
        // A replacement command draws Running in its cancellable capture job.
        if !matches!(self.status.state, Running | Paused | Terminated)
            && !(redirect && drained.is_err() && self.status.state == Ready)
        {
            self.present()
                .await
                .inspect_err(|error| self.report_error(error))?;
        }
        drained
    }

    pub(super) fn finish_interruption(&mut self, failed: bool) {
        let state = self.status.state;
        self.settle_attempt(&Err(ControlError::Blocked(state)));
        self.input_window = Default::default();
        if self.remote.inflight.is_some() {
            let result = match self.block.take() {
                Some(run) => Ok(run.abort(state, ControlError::Blocked(state).to_string())),
                None => Err(ControlError::Blocked(state)),
            };
            self.external_result(result, None);
        }
        if state == Terminated {
            self.record_outcome(CommandOutcome::Stopped);
        } else if self
            .turn
            .as_ref()
            .is_none_or(|task| task.utterance.speech_interrupted)
            || self.report.outcome != CommandOutcome::Incomplete
        {
            self.record_outcome(CommandOutcome::Cancelled);
        }
        let must_pause = state != Terminated
            && (self.status.pause_cause == Some(PauseCause::MonitorLost)
                || self.resume_gate == ResumeGate::HandoffPending
                || ((self.holding.is_none() || self.release_retry_finished) && !self.held.clear()));
        if must_pause {
            if self.authority.is_active() {
                self.revoke_visual_history();
                self.authority.revoke();
            }
            self.status.state = Paused;
            if failed {
                self.status.error_pause = self.status.pause_cause.is_none();
            }
        }
        self.schedule_handoff();
        self.finish_command();
        if failed && self.status.state == Running {
            self.status.state = Ready;
            self.redirect_deadlines = None;
        }
        if matches!(self.status.state, Paused | Terminated) {
            // Present on the Owner loop, after any paired capture restore.
            self.hint_repaint = Some(self.paint_pointing());
        }
    }

    async fn finish_pending_cleanup(&mut self) -> Result<(), ControlError> {
        if let Some(cause) = self.cancelled_job.take() {
            let (work, completion) = self.job.take().expect("cancelled job").await;
            self.settle_cancelled(&work, completion, cause);
            self.finish_interruption(false);
        }
        if let Some(drain) = self.media_drain.take() {
            drain.await?;
        }
        Ok(())
    }

    pub(super) async fn drain_cancelled(
        &mut self,
        flush_playback: bool,
        interrupted: ControlError,
    ) -> Result<(), ControlError> {
        let urgent = matches!(self.status.state, Paused | Terminated);
        let mut job = self.job.take();
        let mut drained = None;
        // A cancelled apply can still own the actuator lock. Drive it while
        // releasing, but leave any unfinished restore or encode on the Owner.
        let released = if self.holding.is_none() {
            let result = {
                let mut release = std::pin::pin!(hold::release(&self.desktop));
                tokio::select! {
                    biased;
                    result = &mut release => result,
                    done = async { job.as_mut().unwrap().await }, if job.is_some() => {
                        drained = Some(done);
                        release.await
                    }
                }
            };
            self.released(result.is_ok());
            self.takeover_settled();
            result
        } else {
            // The Hold worker owns its compensating UP and release receipt.
            if matches!(
                self.hold_state(),
                HoldState::Pressing | HoldState::Held | HoldState::Releasing
            ) && let Some(active) = &mut job
            {
                drained = Some(active.await);
            }
            Ok(())
        };
        if let Err(error) = &released {
            self.record_failure(FailureDetail::new(
                FailureStage::Desktop,
                FailureKind::Failed,
            ));
            self.report_error(error);
        }
        let sampling = self.passive.take();
        let audio = self.audio.clone().filter(|_| flush_playback);
        if self.media_drain.is_none() && (sampling.is_some() || audio.is_some()) {
            self.media_drain = Some(Box::pin(async move {
                let (flushed, ()) = tokio::join!(
                    async {
                        if let Some(audio) = audio {
                            audio.flush_playback().await?;
                        }
                        Ok(())
                    },
                    Sampling::drain(sampling)
                );
                flushed
            }));
        }
        if drained.is_none()
            && let Some(mut pending) = job
        {
            if urgent && let std::task::Poll::Ready(done) = futures::poll!(&mut pending) {
                drained = Some(done);
            } else if urgent {
                self.job = Some(pending);
                self.cancelled_job = Some(interrupted);
                return Ok(released?);
            } else {
                drained = Some(pending.await);
            }
        }
        self.cancelled_job = None;
        if let Some((work, completion)) = drained {
            self.settle_cancelled(&work, completion, interrupted);
        }
        if !urgent
            && let Some(drain) = self.media_drain.take()
            && let Err(error) = drain.await
        {
            self.record_failure(FailureDetail::new(FailureStage::Audio, FailureKind::Failed));
            self.report_error(&error);
            released?;
            return Err(error.into());
        }
        Ok(released?)
    }

    pub(super) fn settle_cancelled(
        &mut self,
        work: &Work,
        completion: Completion,
        interrupted: ControlError,
    ) {
        // Withdrawal suppresses the tool response, not the grant holder's outcome.
        if !matches!(completion, Completion::Observed(..)) {
            if let Completion::Protected(_, window) = &completion {
                self.handoff_for(Some(window.clone()));
            } else {
                self.record_work(work);
            }
            self.record_outcome(match interrupted {
                ControlError::Blocked(Terminated) => CommandOutcome::Stopped,
                ControlError::Model(ModelError::Cancelled) => CommandOutcome::Cancelled,
                _ => CommandOutcome::Failed,
            });
        }
        match completion {
            Completion::Submitted(
                mut reply,
                _,
                Ok(
                    message @ (ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Executed { .. }
                    | ResultMsg::Verified(_)),
                ),
            ) => {
                // The input already landed. Keep its receipt for the local
                // caller or reviewer, but do not answer a withdrawn tool.
                let unverified = |receipt| ResultMsg::AppliedUnverified {
                    receipt,
                    reason: format!("Action executed. Verification interrupted: {interrupted}"),
                };
                let message = match message {
                    ResultMsg::Executed { receipt, .. } => unverified(receipt),
                    ResultMsg::Verified(evidence) => {
                        // Verified carries the observation and elapsed time used by Host.
                        let completed_at = Instant::now();
                        unverified(Receipt {
                            observation_id: evidence.observation_id,
                            started_at: completed_at - evidence.elapsed,
                            completed_at,
                        })
                    }
                    message => message,
                };
                if let Some(run) = &mut self.block {
                    run.discard_tail();
                }
                self.record_outcome(CommandOutcome::AppliedUnverified);
                self.last = None;
                self.client_observation = None;
                self.status.observation_id = None;
                reply.tool = None;
                reply.post_frame = None;
                reply.inline = None;
                self.finish_step(reply, Ok(message));
            }
            Completion::Admitted(mut reply, _, _)
            | Completion::Protected(mut reply, _)
            | Completion::Submitted(mut reply, ..)
            | Completion::Annotated(mut reply, _, _) => {
                // A withdrawn call must never receive tool feedback.
                reply.tool = None;
                reply.post_frame = None;
                reply.inline = None;
                self.finish_step(reply, Err(interrupted));
            }
            Completion::Office(_, reply, _) | Completion::Prompt(_, reply, _, _, _) => {
                if let Some(reply) = reply {
                    let _ = reply.send(Err(interrupted));
                }
            }
            Completion::Observed(reply, ..) => {
                let _ = reply.send(Err(interrupted));
            }
            Completion::FrameDemanded(..) => {}
        }
    }

    // Successful stream completion cannot upgrade a failed or unverified action.
    pub(super) fn record_outcome(&mut self, outcome: CommandOutcome) {
        fn merge(current: &mut CommandOutcome, outcome: CommandOutcome) {
            match (*current, outcome) {
                (CommandOutcome::Incomplete, _) => *current = outcome,
                (CommandOutcome::Blocked, _) => {}
                (_, CommandOutcome::Blocked) => *current = outcome,
                (CommandOutcome::AppliedUnverified, _) => {}
                (_, CommandOutcome::AppliedUnverified) => *current = outcome,
                (CommandOutcome::Stopped, _) => {}
                (_, CommandOutcome::Stopped) => *current = outcome,
                (CommandOutcome::Failed, _) => {}
                (_, CommandOutcome::Completed) => {}
                _ => *current = outcome,
            }
        }
        merge(&mut self.report.outcome, outcome);
    }

    pub(super) fn begin_turn(&mut self) {
        if self.turn.is_none() {
            let deadlines = self
                .redirect_deadlines
                .take()
                .unwrap_or_else(|| TaskDeadlines::from_control(&self.config));
            self.begin_task(deadlines);
        }
    }

    pub(super) fn begin_turn_until(&mut self, deadline: Instant) {
        self.begin_task(TaskDeadlines {
            task_end: Some(deadline),
            ..TaskDeadlines::from_control(&self.config)
        });
    }

    fn begin_task(&mut self, mut deadlines: TaskDeadlines) {
        if self.turn.is_none() {
            deadlines.response_end = None;
            deadlines.action_end = None;
            deadlines.wait_end = None;
            self.motion.clear();
            self.still_notice = None;
            self.turn_id += 1;
            if !self.protected_input && !self.visibility_changed() {
                self.context.update_admission(
                    self.admission,
                    crate::desktop::ProtectionState::Ordinary,
                    self.turn_id,
                );
            }
            let origin = ProposalOrigin {
                turn_id: self.turn_id,
                ..self.proposal_origin()
            };
            self.authority.commit(origin.clone());
            self.emit(SessionFact::TurnOpened {
                origin: origin.clone(),
                binding: self.binding.reference,
            });
            self.turn = Some(Task {
                click: ClickBudget::default(),
                failed_actions: Default::default(),
                office: None,
                next_button: None,
                admission: self.admission,
                deadline: deadlines.task_end,
                deadlines,
                origin,
                utterance: Utterance::default(),
                response: Response::default(),
                empty_retries: 0,
                text_only_streak: 0,
                schema_streak: 0,
                finished: false,
                stop_reason: None,
                committed_answer: None,
                still_requested: false,
                started: Instant::now(),
                generation_id: self.status.generation_id,
                steps: Vec::new(),
            });
            self.dry_run_steps.clear();
            self.active_step = None;
            self.report = CommandReport::new(CommandOutcome::Incomplete);
            if let Some(mut speech) = self.stream_speech.take() {
                speech.abort_now();
            }
            self.stream_speech_closed = false;
        }
    }

    pub(super) fn acquire_voice_grant(&mut self) -> Result<(), ControlError> {
        if self.config.task_kind == TaskKind::Guide {
            return Ok(());
        }
        if self.voice_grant.is_none() {
            self.voice_grant = Some(
                self.authority
                    .acquire(GrantOwner::Voice, None, Instant::now().into())
                    .map_err(ControlError::Busy)?,
            );
        }
        Ok(())
    }

    pub(super) fn release_voice_grant(&mut self) {
        if let Some(lease) = self.voice_grant.take() {
            self.authority.release(lease.id);
        }
    }

    /// Called by finish_shell after the final desktop disposition is known.
    /// The sink is SessionContext's sole episode writer. Opaque history supplies no reply.
    pub(super) fn commit_shell_summary(
        &mut self,
        mut summary: ShellSummary,
        commit: impl FnOnce(&mut crate::context::SessionContext, ShellSummary),
    ) {
        let Some(task) = &self.turn else { return };
        if summary.turn_id != task.origin.turn_id
            || self.visibility_changed()
            || self.invocation_tainted()
            || self.protected_input
        {
            return;
        }
        summary.outcome = self.report.outcome;
        summary.reply = summary
            .reply
            .filter(|(stamp, text)| *stamp == task.admission && !text.trim().is_empty());
        commit(&mut self.context, summary);
    }

    fn usage_delta(&mut self) -> crate::models::brain::Usage {
        let current = self.models.brain.usage();
        let prev = self.last_usage;
        self.last_usage = current;
        if current.input_tokens < prev.input_tokens || current.output_tokens < prev.output_tokens {
            current
        } else {
            crate::models::brain::Usage {
                input_tokens: current.input_tokens - prev.input_tokens,
                text_input_tokens: current
                    .text_input_tokens
                    .saturating_sub(prev.text_input_tokens),
                image_input_tokens: current
                    .image_input_tokens
                    .saturating_sub(prev.image_input_tokens),
                audio_input_tokens: current
                    .audio_input_tokens
                    .saturating_sub(prev.audio_input_tokens),
                cached_input_tokens: current
                    .cached_input_tokens
                    .saturating_sub(prev.cached_input_tokens),
                cached_text_input_tokens: current
                    .cached_text_input_tokens
                    .saturating_sub(prev.cached_text_input_tokens),
                cached_image_input_tokens: current
                    .cached_image_input_tokens
                    .saturating_sub(prev.cached_image_input_tokens),
                cached_audio_input_tokens: current
                    .cached_audio_input_tokens
                    .saturating_sub(prev.cached_audio_input_tokens),
                output_tokens: current.output_tokens - prev.output_tokens,
                text_output_tokens: current
                    .text_output_tokens
                    .saturating_sub(prev.text_output_tokens),
                audio_output_tokens: current
                    .audio_output_tokens
                    .saturating_sub(prev.audio_output_tokens),
                retries: current.retries.saturating_sub(prev.retries),
                images_sent: current.images_sent.saturating_sub(prev.images_sent),
                frames_skipped: current.frames_skipped.saturating_sub(prev.frames_skipped),
                rotations: current.rotations.saturating_sub(prev.rotations),
            }
        }
    }

    pub(super) fn finish_command(&mut self) {
        if self.visibility_changed() {
            self.revoke_observations();
        }
        let tainted = self.invocation_tainted() || self.protected_input;
        if self.invocation_tainted() {
            // A late settlement may have restored a projection of the old step.
            // Reconciliation receipts live independently of this projection.
            let turn_id = self.turn.as_ref().map_or(0, |task| task.origin.turn_id);
            self.context.revoke_privacy(turn_id);
            self.context.reset();
        }
        if tainted {
            self.shell.revoke();
            self.report.text = None;
        }
        self.release_voice_grant();
        let shell = self.finish_shell();
        if shell && let Some(brain) = &self.dialogue {
            brain.refresh_projection(&self.context, self.config.task_kind, self.heard_revision);
        }
        let mut turn = self.turn.take();
        self.motion.clear();
        self.authority.retire();
        if self.report.outcome == CommandOutcome::Failed
            || (matches!(
                self.report.outcome,
                CommandOutcome::AppliedUnverified | CommandOutcome::Incomplete
            ) && self.report.failure.is_some())
        {
            let detail = *self.report.failure.get_or_insert(FailureDetail::new(
                FailureStage::Control,
                FailureKind::Failed,
            ));
            if let Some(t) = &turn {
                self.report_error(ErrorReport::Failed(&t.origin, detail));
            }
        } else {
            self.report.failure = None;
        }
        if let Some(t) = &mut turn {
            t.utterance.close(tainted);
            let cancelled = t.utterance.speech_interrupted
                || matches!(
                    self.report.outcome,
                    CommandOutcome::Cancelled | CommandOutcome::Stopped
                );
            if !shell && !tainted && (!cancelled || !t.utterance.heard.is_empty()) {
                let user = self
                    .context
                    .objective
                    .as_ref()
                    .map(|o| o.text.clone())
                    .unwrap_or_default();
                // A turn is committed once, even when tools interrupted earlier responses.
                let history = if t.utterance.heard.is_empty()
                    || (!cancelled && t.utterance.answer.starts_with(&t.utterance.heard))
                {
                    &t.utterance.answer
                } else {
                    if !cancelled && !t.utterance.answer.is_empty() {
                        t.utterance.heard.push(' ');
                        t.utterance.heard.push_str(&t.utterance.answer);
                    }
                    &t.utterance.heard
                };
                self.context.commit_turn(self.turn_id, &user, history);
                if !cancelled
                    && !blocked(self.status.state)
                    && matches!(
                        self.report.outcome,
                        CommandOutcome::Completed
                            | CommandOutcome::AppliedUnverified
                            | CommandOutcome::Blocked
                            | CommandOutcome::Planned
                    )
                {
                    if let Some(mut speech) = self.stream_speech.take() {
                        if !self.stream_speech_closed {
                            if let Some(fut) = speech.finish_future(&t.utterance.answer) {
                                self.playback = Some(Box::pin(async move {
                                    if let Err(_error) = fut.await {
                                        tracing::warn!(
                                            target: "deskdive::control::owner::dialogue",
                                            "voice_output_unavailable"
                                        );
                                    }
                                    Ok(())
                                }));
                            }
                            self.stream_speech = Some(speech);
                        } else {
                            speech.abort_now();
                        }
                    } else if !self.stream_speech_closed {
                        self.speak_final(&t.utterance.answer);
                    }
                }
                if !cancelled {
                    let trimmed = t.utterance.answer.trim();
                    self.report.text = if t.utterance.reply.truncated {
                        Some(format!("{trimmed}{TRUNCATED}"))
                    } else {
                        (!trimmed.is_empty()).then(|| trimmed.to_owned())
                    };
                }
            }
            self.context.retire_objective(self.turn_id);
            self.emit(SessionFact::TurnClosed {
                origin: t.origin.clone(),
                outcome: self.report.outcome,
            });
        }
        self.dry_run_steps.clear();
        self.active_step = None;
        // UsageOrigin::RelayBrain settles once through the shared usage sink.
        // A shell never consumes the native cursor, including late native usage.
        let bytes_avoided = std::mem::take(&mut self.bytes_avoided);
        let decider_calls_saved = std::mem::take(&mut self.decider_calls_saved);
        let usage = (!shell).then(|| self.usage_delta()).filter(|delta| {
            *delta != crate::models::brain::Usage::default()
                || bytes_avoided != 0
                || decider_calls_saved != 0
        });
        if !tainted
            && (turn.is_some() || usage.is_some())
            && let Some((sink, provider, model)) = self.runtime.telemetry.clone()
        {
            let timestamp_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let session_id =
                Uuid::parse_str(&self.status.session_id).expect("owner-generated session UUID");
            let turn_id = self.turn_id;
            let state = self.status.state;
            let finished = Instant::now();
            tokio::task::spawn_blocking(move || {
                if let Some(delta) = usage {
                    let record = crate::telemetry::UsageRecord::from_brain_usage(
                        timestamp_ms,
                        "brain",
                        provider,
                        model,
                        delta,
                        bytes_avoided,
                        decider_calls_saved,
                    );
                    if let Err(error) = sink.record(crate::telemetry::TelemetryEvent::Usage(record))
                    {
                        tracing::warn!(kind = ?error.kind(), "Failed to record usage telemetry");
                    }
                }
                if let Some(turn) = turn {
                    let record = crate::telemetry::HistoryRecord {
                        timestamp_ms,
                        session_id,
                        generation_id: turn.generation_id,
                        turn_id,
                        state,
                        elapsed_ms: finished.duration_since(turn.started).as_millis() as u64,
                        steps: crate::telemetry::history::HistorySteps::try_from(turn.steps)
                            .expect("monotonic owner history"),
                    };
                    if let Err(error) =
                        sink.record(crate::telemetry::TelemetryEvent::History(record))
                    {
                        tracing::warn!(kind = ?error.kind(), "Failed to record history telemetry");
                    }
                }
            });
        }
        let had_command = self.command_origin.take().is_some();
        let report = std::mem::replace(
            &mut self.report,
            CommandReport::new(CommandOutcome::Incomplete),
        );
        if had_command || self.terminal.is_some() {
            self.overlay.set_companion_outcome(report.outcome);
        }
        if let Some(reply) = self.terminal.take() {
            let _ = reply.send(Ok(report));
        }
    }

    pub(super) fn record_work(&mut self, work: &Work) {
        if self.invocation_tainted() {
            return;
        }
        if work.attempt.is_none()
            && let Some(window) = self.block.as_ref().and_then(block::BlockRun::window)
            && let Some(attempt) = self.attempt.as_mut().and_then(Arc::get_mut)
        {
            attempt.deadline = attempt.deadline.min(window.expiry);
            if let Some(task) = &mut self.turn {
                task.deadlines.action_end = Some(attempt.deadline);
            }
        }
        if matches!(work.entry, Some(TextEntryEvidence::Protected)) {
            self.begin_handoff();
            return;
        }
        self.record_policy();
        if self.resume_gate == ResumeGate::HandoffPending {
            return;
        }
        if work.ctx.cancellation_token.is_cancelled() || work.capture_failed.load(Ordering::Relaxed)
        {
            self.context.clear_screen();
        } else if let Some(frame) = &work.last {
            if let Some(run) = &mut self.block
                && run.workflow.is_none()
                && self.binding.kind == SurfaceKind::Native
                && let Some(before) = self.client_observation.as_ref().or(self.last.as_ref())
                && before.observation_id != frame.observation_id
                && self.desktop.window_identity(before) != self.desktop.window_identity(frame)
            {
                run.rebound = true;
            }
            self.publish_observation(frame, work.client_frame);
            // A proposal opened without a baseline may acquire it at admission.
            // Correct that dependency only, never synthesize dispatch evidence.
            if let Some(a) = &self.attempt
                && let Some(source) = a.progress.lock().unwrap().evidence.proposed_from
                && self.context.tasks.last().is_some_and(|record| {
                    record.step == a.step && record.evidence.proposed_from != Some(source)
                })
                && let Some(prior) = self.context.task_revision(&a.step)
            {
                let mut correction = crate::context::TaskRecord::new(a.step.clone(), a.effect);
                correction.evidence.proposed_from = Some(source);
                self.context.supersede_task(&prior, correction);
            }
            if work.client_frame
                && self.active_step.is_some()
                && let Some(m) = &self.remote.inflight
                && let Some(generation) = m.image_generation
                && work.attempt.as_ref().is_none_or(|a| {
                    let p = a.progress.lock().unwrap();
                    p.dispatch == DispatchDisposition::Dispatched
                        && p.evidence
                            .dispatched_against
                            .is_some_and(|id| id.observation_id.get() != frame.observation_id)
                })
            {
                self.remote.post_owner = Some((frame.observation_id, m.client, generation));
            }
        }
        self.decider_calls_saved += work.decider_calls_saved;
        if let Some(step) = &mut self.active_step
            && let Some(a) = &work.attempt
            && let Some(bound) = a.bound.get()
            && let policy::PolicyAction::Native(ResolvedStep::Move(target)) =
                &bound.request().action
            && let Some(after) = &work.last
            && let Some(before) = self.client_observation.as_ref().or(self.last.as_ref())
            && !work.capture_failed.load(Ordering::Relaxed)
            && !work.ctx.cancellation_token.is_cancelled()
        {
            let progress = a.progress.lock().unwrap();
            if progress.dispatch == DispatchDisposition::Dispatched
                && progress.refusal.is_none()
                && progress.evidence.dispatched_against.is_some_and(|source| {
                    source.surface_id == self.binding.reference.surface_id
                        && source.observation_id.get() == before.observation_id
                })
            {
                drop(progress);
                let pointer =
                    |frame: &Observation| frame.pointer?.point.to_pixel(frame.bounds).ok();
                step.observed_move = (before.bounds == after.bounds
                    && before.monitors == after.monitors
                    && pointer(before).is_some_and(|at| at != target.point)
                    && pointer(after) == Some(target.point))
                .then_some(after.observation_id);
            }
        }
        if let Some(step) = &mut self.active_step
            && work.location.is_some()
        {
            step.location = work.location;
        }
    }

    fn push_history_step(
        &mut self,
        step: Step,
        dry_run: bool,
        result: &Result<ResultMsg, ControlError>,
    ) {
        let turn = self.turn.as_mut().expect("step belongs to an active turn");
        let offset_ms = turn.started.elapsed().as_millis() as u64;
        let (display_ref, descriptor) = step
            .location
            .map_or((0, HistoryDescriptor::NonSpatial), |p| {
                (p.display_ref, p.descriptor)
            });
        turn.steps.push(HistoryStep {
            version: HistoryVersion::V1,
            action: step.action,
            descriptor,
            display_ref,
            offset_ms,
            disposition: step_disposition(result),
            confirmed: step.confirmed,
            dry_run,
        });
    }

    pub(super) fn finalize_active_step(&mut self, result: &Result<ResultMsg, ControlError>) {
        if let Some(step) = self.active_step.take() {
            self.push_history_step(step, false, result);
        }
    }

    pub(super) fn flush_dry_run_steps(&mut self, result: &Result<ResultMsg, ControlError>) {
        for step in std::mem::take(&mut self.dry_run_steps) {
            self.push_history_step(step, true, result);
        }
    }
}

pub(super) struct Step {
    action: HistoryAction,
    observed_move: Option<u64>,
    pub(super) image_prepared: bool,
    pub location: Option<Location>,
    confirmed: bool,
}

#[derive(Default)]
pub(super) struct ClickBudget {
    spent: bool,
}

impl ClickBudget {
    pub(super) fn admit(&mut self, update: &Update) -> bool {
        if !matches!(
            Step::new(update, false),
            Some(Step {
                action: HistoryAction::Click,
                ..
            })
        ) {
            return true;
        }
        // Reserve before dispatch. A missing receipt cannot prove no click occurred.
        if self.spent || matches!(update, Update::Ready(Action::Click { count, .. }) if *count != 1)
        {
            return false;
        }
        self.spent = true;
        true
    }
}

impl Step {
    pub(super) fn observed_move(&self) -> Option<u64> {
        self.observed_move
            .filter(|_| matches!(self.action, HistoryAction::Move))
    }

    pub(super) fn observing(&self) -> bool {
        matches!(self.action, HistoryAction::Inspect)
    }

    pub(super) fn new(update: &Update, confirmed: bool) -> Option<Self> {
        use HistoryAction as A;
        let action = match update {
            Update::Ready(Action::Move { .. }) => A::Move,
            Update::Ready(Action::Click { .. }) => A::Click,
            Update::Ready(Action::Drag { .. } | Action::Draw { .. }) => A::Drag,
            Update::Ready(Action::Scroll { .. }) => A::Scroll,
            Update::Ready(Action::Key { .. }) => A::Key,
            Update::Ready(Action::Text(_)) => A::Text,
            Update::Ready(Action::Wait(_)) => A::Wait,
            Update::Ready(Action::Inspect { .. }) => A::Inspect,
            Update::SemanticAction { intent, .. } => match intent.to_ascii_lowercase().as_str() {
                "open_url" | "launch_app" => A::Launch,
                "focus_window" => A::Focus,
                "clipboard_paste" => A::Text,
                "click" | "press_button" => A::Click,
                _ => return None,
            },
            _ => return None,
        };
        Some(Self {
            action,
            observed_move: None,
            image_prepared: false,
            location: None,
            confirmed,
        })
    }
}

#[derive(Clone, Copy)]
pub(in crate::control) struct Location {
    display_ref: u32,
    descriptor: HistoryDescriptor,
}

impl Location {
    pub(in crate::control) fn new(
        frame: &Observation,
        from: Option<(i32, i32)>,
        to: (i32, i32),
    ) -> Result<Self, DesktopError> {
        let mut displays: Vec<_> = frame.monitors.iter().collect();
        displays.sort_by_key(|m| (m.bounds.x, m.bounds.y, &m.id));
        let display = |(x, y)| {
            if frame.bounds.contains(x, y) {
                if displays.is_empty() {
                    return Ok((0, frame.bounds));
                }
                if let Some((index, monitor)) = displays
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.bounds.contains(x, y))
                {
                    return Ok((index as u32, monitor.bounds));
                }
            }
            Err(DesktopError::InvalidInput(
                "Target outside active displays".into(),
            ))
        };
        let (display_ref, bounds) = display(to)?;
        let point = |bounds, (x, y)| {
            let p = NormPoint::from_pixel(bounds, x, y)?;
            HistoryPoint::try_from([p.x, p.y]).map_err(|e| DesktopError::InvalidInput(e.into()))
        };
        // V1 has one display index. Points are display-local, while both
        // endpoints of a drag use the desktop union, including cross-display drags.
        let descriptor = if let Some(from) = from {
            display(from)?;
            let union = if frame.monitors.is_empty() {
                frame.bounds
            } else {
                crate::desktop::CoordinateMapper::new(frame.monitors.clone())?.bounds(None)?
            };
            HistoryDescriptor::Vector {
                from: point(union, from)?,
                to: point(union, to)?,
            }
        } else {
            HistoryDescriptor::Point(point(bounds, to)?)
        };
        Ok(Self {
            display_ref,
            descriptor,
        })
    }
}

fn step_disposition(
    result: &Result<ResultMsg, ControlError>,
) -> crate::telemetry::history::HistoryDisposition {
    use crate::telemetry::history::HistoryDisposition as D;
    match result {
        Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. })) => {
            D::Planned
        }
        Ok(
            ResultMsg::StillExported { .. }
            | ResultMsg::Executed { .. }
            | ResultMsg::Block(BlockOutcome::Completed { .. }),
        ) => D::Executed,
        Ok(ResultMsg::Verified(ev)) => match ev.verdict {
            Verdict::Confirmed { .. } => D::Verified,
            Verdict::Uncertain { .. } => D::AppliedUnverified,
            Verdict::Contradicted { .. } => D::Failed,
        },
        Ok(ResultMsg::AppliedUnverified { .. }) => D::AppliedUnverified,
        Ok(ResultMsg::Nack { .. }) => D::Blocked,
        Ok(ResultMsg::Failed(_)) | Ok(ResultMsg::Block(BlockOutcome::Aborted { .. })) => D::Failed,
        Err(ControlError::Blocked(_)) => D::Blocked,
        Err(ControlError::Model(ModelError::Cancelled)) => D::Cancelled,
        Err(_) => D::Failed,
    }
}

#[test]
fn prop_single_click_per_turn() {
    use crate::desktop::MouseButton;
    use crate::models::Target;
    for sequence in 0..5usize.pow(5) {
        let mut budget = ClickBudget::default();
        let mut singles = 0;
        for pos in 0..5 {
            let item = sequence / 5usize.pow(pos) % 5;
            let update = match item {
                0 => Update::Ready(Action::Wait(Duration::ZERO)),
                1 => Update::SemanticAction {
                    intent: "click".into(),
                    target: "green".into(),
                    expected_effect: String::new(),
                },
                _ => Update::Ready(Action::Click {
                    target: Target::Query(format!("button {item}")),
                    button: MouseButton::Left,
                    count: if item == 4 { 2 } else { 1 },
                }),
            };
            if (1..=3).contains(&item) {
                singles += 1;
            }
            assert_eq!(
                budget.admit(&update),
                item == 0 || (item != 4 && singles == 1),
                "sequence={sequence} position={pos}"
            );
        }
    }
}

#[test]
fn prop_failed_action_streak_resets_on_success_or_change() {
    for mask in 0..256u32 {
        let mut guard = FailedActions::default();
        let mut count = 0;
        let mut last = 0;
        for pos in 0..4 {
            let key = (mask >> (pos * 2)) & 1;
            let failure = (mask >> (pos * 2 + 1)) & 1 == 1;
            if last != key {
                count = 0;
            }
            let update = Update::Ready(Action::Key {
                chord: vec![key.to_string()],
            });
            assert_eq!(guard.begin(&update), count < 3);
            guard.finish(failure);
            count = if failure { count + 1 } else { 0 };
            last = key;
        }
    }
}

#[test]
fn prop_followup_requires_selected_foreground_window() {
    let selected = ButtonWindow::Focused {
        id: "5".into(),
        title: "项目".into(),
    };
    for mask in 0..16 {
        let w = WindowIdentity {
            id: if mask & 1 == 0 { "5" } else { "6" }.into(),
            app: None,
            process_id: None,
            lifetime: None,
        };
        let active = crate::desktop::WindowInfo {
            id: if mask & 2 == 0 { "5" } else { "6" }.into(),
            title: if mask & 4 == 0 {
                "项目"
            } else {
                "项目副本"
            }
            .into(),
            app: None,
            editable: None,
            bounds: None,
        };
        assert_eq!(
            selected.matches(&w, (mask & 8 == 0).then_some(&active)),
            mask == 0
        );
    }
}
