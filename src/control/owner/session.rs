//! Owner transitions, execution authority and completed-turn records.
use super::*;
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
    pub(super) heard: String,
    pub(super) answer: String,
    reply: ReplyStream,
    pub(super) speech_interrupted: bool,
    pub(super) audio: bool,
    pub(super) thinking: bool,
}

#[derive(Default)]
pub(super) struct Response {
    pub(super) tool: bool,
    pub(super) observing: bool,
    pub(super) progressed: bool,
}

// The turn ID remains the task identity on the wire and in the ledger.
pub(super) struct Task {
    pub(super) still_requested: bool,
    pub(super) origin: ProposalOrigin,
    pub(super) utterance: Utterance,
    pub(super) response: Response,
    pub(super) deadlines: TaskDeadlines,
    // The immutable bound also used by workflow and block admission.
    pub(super) deadline: Instant,
    pub(super) empty_retries: u8,
    pub(super) no_progress: u8,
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
    pub(super) fn start_response(&mut self, timeout: Duration) -> Option<Instant> {
        let now = Instant::now();
        if now >= self.deadlines.task_end || self.deadlines.responses_left == 0 {
            return None;
        }
        self.deadlines.responses_left -= 1;
        let end = self.deadlines.task_end.min(now + timeout);
        self.deadlines.response_end = Some(end);
        Some(end)
    }

    pub(super) fn verified_progress(&mut self) {
        self.no_progress = 0;
        self.empty_retries = 0;
        self.response.progressed = true;
    }

    pub(super) fn end_response(&mut self) -> Result<(), &'static str> {
        let response = std::mem::take(&mut self.response);
        let spoken = self.utterance.audio || !self.utterance.answer.trim().is_empty();
        if spoken || response.tool {
            self.empty_retries = 0;
        }
        if response.progressed
            || response.observing
            || (!spoken && !response.tool && self.utterance.thinking)
        {
            return Ok(());
        }
        if !spoken && !response.tool {
            if self.empty_retries >= 2 {
                return Err("empty_response");
            }
            self.empty_retries += 1;
        } else {
            self.no_progress += 1;
            if self.no_progress >= 3 {
                return Err("no_progress");
            }
        }
        Ok(())
    }
}

impl Utterance {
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
        false
    }

    pub(super) async fn reset_session(
        &mut self,
        reason: SessionResetReason,
    ) -> Result<SessionResetOutcome, ControlError> {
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
        self.progress = gate::ProgressGuard::default();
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
        if let Some(m) = &mut self.remote.inflight {
            m.checkpoints.clear();
            self.remote.registry.forget_protected(m.client, m.id);
        }
        self.isolate_handoff();
    }

    pub(super) fn schedule_handoff(&mut self) {
        if self.resume_gate == ResumeGate::HandoffPending {
            self.block = None;
            if !self.handoff_managed.load(Ordering::Acquire) {
                self.wait_for_capture_idle();
            }
        }
    }

    pub(super) fn isolate_handoff(&mut self) {
        self.revoke_visual_history();
        self.clear_voice();
        self.context.clear_screen();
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
        self.remote.repeats.clear();
        self.repeats.reset();
        self.last = None;
        self.client_observation = None;
        self.remote.view = None;
        self.remote.semantic = None;
        self.status.observation_id = None;
        self.hud_command = None;
        self.release_hold();
    }

    pub(super) async fn resume(&mut self, origin: ResumeOrigin) -> Result<(), ControlError> {
        if self.resume_gate == ResumeGate::HandoffPending
            || (self.resume_gate != ResumeGate::Ordinary && origin == ResumeOrigin::Ipc)
        {
            return Err(ControlError::Blocked(self.status.state));
        }
        self.require_monitor()?;
        if matches!(self.status.state, Terminated | Paused | Editing) {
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
            self.progress = gate::ProgressGuard::default();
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
        self.repeats.reset();
        self.progress = gate::ProgressGuard::default();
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
        let progress = redirect.then(|| std::mem::take(&mut self.progress));
        self.redirect_deadlines = self.turn.as_ref().filter(|_| redirect).map(|t| t.deadlines);
        if matches!(state, Paused | Terminated | Editing) {
            self.revoke_visual_history();
            let keep = match self.remote.edit_destination {
                crate::host::CommandDestination::External(id) if state == Editing => Some(id),
                _ => None,
            };
            self.revoke_except(false, keep);
            self.close_voice_gate();
            self.remote.repeats.clear();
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
        if let Some(mut speech) = self.stream_speech.take() {
            let heard = speech.abort_and_settle();
            if !self.protected_input && !self.shell.running() {
                self.heard_revision = self.heard_revision.saturating_add(1);
                if let Some(turn) = &mut self.turn
                    && !heard.text.is_empty()
                {
                    let remaining = crate::models::brain::history::SessionMemory::MAX_CHARS
                        .saturating_sub(turn.utterance.heard.chars().count());
                    let separator = if turn.utterance.heard.is_empty() {
                        ""
                    } else {
                        " "
                    };
                    turn.utterance
                        .heard
                        .extend(separator.chars().chain(heard.text.chars()).take(remaining));
                }
            }
        }
        if let Some(task) = &mut self.turn {
            let disconnected = matches!(state, Ready | Listening)
                && self.report.failure.is_some_and(|f| {
                    f.stage == FailureStage::Brain
                        && matches!(f.kind, FailureKind::Transport | FailureKind::Unavailable)
                });
            if disconnected {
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
        if let Some(progress) = progress {
            self.progress = progress;
        }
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
        self.settle_attempt(&Err(ControlError::Blocked(state)));
        self.input_window = Default::default();
        self.takeover_settled();
        if self.remote.inflight.is_some() {
            let result = match self.block.take() {
                Some(run) => Ok(run.abort(state, ControlError::Blocked(state).to_string())),
                None => Err(ControlError::Blocked(state)),
            };
            self.external_result(result, None);
        }
        self.record_outcome(if state == Terminated {
            CommandOutcome::Stopped
        } else {
            CommandOutcome::Cancelled
        });
        let must_pause = state != Terminated
            && (self.status.pause_cause == Some(PauseCause::MonitorLost)
                || self.resume_gate == ResumeGate::HandoffPending
                || ((self.holding.is_none() || self.release_retry_finished) && !self.held.clear()));
        if must_pause {
            if self.authority.is_active() {
                self.revoke_visual_history();
                self.remote.repeats.clear();
                self.authority.revoke();
            }
            self.status.state = Paused;
            if drained.is_err() {
                self.status.error_pause = self.status.pause_cause.is_none();
            }
        }
        self.schedule_handoff();
        self.finish_command();
        if drained.is_err() && self.status.state == Running {
            self.status.state = Ready;
            self.redirect_deadlines = None;
        }
        // A replacement command draws Running in its cancellable capture job.
        if self.status.state != Running
            && !(redirect && drained.is_err() && self.status.state == Ready)
        {
            self.present()
                .await
                .inspect_err(|error| self.report_error(error))?;
        }
        drained
    }

    pub(super) async fn drain_cancelled(
        &mut self,
        flush_playback: bool,
        interrupted: ControlError,
    ) -> Result<(), ControlError> {
        // Poll cancellation while releasing. An in-flight apply may still hold
        // the backend lock that release_all_inputs needs. A hidden HUD also
        // needs its paired restore before we present the new state.
        let job = self.job.take();
        let sampling = self.passive.take();
        let (drained, released, flushed, ()) = tokio::join!(
            async move {
                match job {
                    Some(job) => Some(job.await),
                    None => None,
                }
            },
            async {
                if self.holding.is_some() {
                    return Ok(());
                }
                hold::release(&self.desktop).await
            },
            async {
                if flush_playback && let Some(audio) = &self.audio {
                    audio.flush_playback().await?;
                }
                Ok::<_, AudioError>(())
            },
            Sampling::drain(sampling)
        );
        if self.holding.is_none() {
            self.released(released.is_ok());
        }
        if let Some((work, completion)) = drained {
            // Withdrawal suppresses the tool response, not the grant holder's outcome.
            if !matches!(completion, Completion::Observed(..)) {
                self.record_work(&work);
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
                    self.finish_step(reply, Ok(message));
                }
                Completion::Admitted(mut reply, _, _)
                | Completion::Submitted(mut reply, ..)
                | Completion::Annotated(mut reply, _, _) => {
                    // A withdrawn call must never receive tool feedback.
                    reply.tool = None;
                    self.finish_step(reply, Err(interrupted));
                }
                Completion::Prompt(_, reply, _) => {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(interrupted));
                    }
                }
                Completion::Observed(reply, _) => {
                    let _ = reply.send(Err(interrupted));
                }
                Completion::FrameDemanded(..) => {}
            }
        }
        if let Err(error) = &released {
            self.record_failure(FailureDetail::new(
                FailureStage::Desktop,
                FailureKind::Failed,
            ));
            self.report_error(error);
        }
        if let Err(error) = &flushed {
            self.record_failure(FailureDetail::new(FailureStage::Audio, FailureKind::Failed));
            self.report_error(error);
        }
        released?;
        flushed?;
        Ok(())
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
            if self.redirect_deadlines.is_none() {
                self.verify_budget = work::VerifyBudget::default();
            }
            let deadlines = self.redirect_deadlines.take().unwrap_or_default();
            self.begin_task(deadlines);
        }
    }

    pub(super) fn begin_turn_until(&mut self, deadline: Instant) {
        let mut deadlines = TaskDeadlines::default();
        deadlines.task_end = deadlines.task_end.min(deadline);
        self.begin_task(deadlines);
    }

    fn begin_task(&mut self, mut deadlines: TaskDeadlines) {
        if self.turn.is_none() {
            deadlines.response_end = None;
            deadlines.action_end = None;
            deadlines.wait_end = None;
            self.motion.clear();
            self.still_notice = None;
            self.turn_id += 1;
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
                deadline: deadlines.task_end,
                deadlines,
                origin,
                utterance: Utterance::default(),
                response: Response::default(),
                empty_retries: 0,
                no_progress: 0,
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
        self.release_voice_grant();
        let shell = self.finish_shell();
        let mut turn = self.turn.take();
        self.motion.clear();
        self.authority.retire();
        if self.report.outcome == CommandOutcome::Failed
            || (self.report.outcome == CommandOutcome::AppliedUnverified
                && self.report.failure.is_some())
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
            let cancelled = t.utterance.speech_interrupted
                || matches!(
                    self.report.outcome,
                    CommandOutcome::Cancelled | CommandOutcome::Stopped
                );
            if !shell && !self.protected_input && (!cancelled || !t.utterance.heard.is_empty()) {
                let user = self
                    .context
                    .objective
                    .as_ref()
                    .map(|o| o.text.clone())
                    .unwrap_or_default();
                // A turn is committed once, even when tools interrupted earlier responses.
                let history = if t.utterance.heard.is_empty() {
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
        let delta = self.usage_delta();
        let bytes_avoided = std::mem::take(&mut self.bytes_avoided);
        let decider_calls_saved = std::mem::take(&mut self.decider_calls_saved);
        let has_usage = delta != crate::models::brain::Usage::default()
            || bytes_avoided != 0
            || decider_calls_saved != 0;
        if !self.protected_input
            && (turn.is_some() || has_usage)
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
                if has_usage {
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
        if work.attempt.is_none()
            && let Some(window) = self.block.as_ref().and_then(block::BlockRun::window)
            && let Some(attempt) = self.attempt.as_mut().and_then(Arc::get_mut)
        {
            attempt.deadline = attempt.deadline.min(window.expiry);
            if let Some(task) = &mut self.turn {
                task.deadlines.action_end = Some(attempt.deadline);
            }
        }
        self.record_policy();
        if matches!(work.entry, Some(TextEntryEvidence::Protected)) {
            self.begin_handoff();
        }
        if self.resume_gate == ResumeGate::HandoffPending {
            return;
        }
        if work.ctx.cancellation_token.is_cancelled() || work.capture_failed.load(Ordering::Relaxed)
        {
            self.context.clear_screen();
        } else if let Some(frame) = &work.last {
            self.publish_observation(frame, work.client_frame);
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
            && let policy::PolicyAction::Native(action) = &bound.request().action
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
                step.target_change = match action {
                    ResolvedStep::Move(target) => {
                        let pointer =
                            |frame: &Observation| frame.pointer?.point.to_pixel(frame.bounds).ok();
                        (before.bounds == after.bounds
                            && before.monitors == after.monitors
                            && pointer(before).is_some_and(|at| at != target.point)
                            && pointer(after) == Some(target.point))
                        .then_some(after.observation_id)
                    }
                    _ => gate::target_change(before, after, action),
                };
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
            if self.held.clear() && self.holding.is_none() && step.target_change.is_some() {
                if let Some(m) = &self.remote.inflight {
                    if let Some(guard) = self.remote.repeats.get_mut(&Some(m.client)) {
                        guard.verified(step.target_change, result);
                    }
                } else if self.authority.current_owner() == Some(GrantOwner::Mcp) {
                    if let Some(guard) = self.remote.repeats.get_mut(&None) {
                        guard.verified(step.target_change, result);
                    }
                } else {
                    self.repeats.verified(step.target_change, result);
                }
            }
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
    target_change: Option<u64>,
    pub(super) image_prepared: bool,
    pub location: Option<Location>,
    confirmed: bool,
}

impl Step {
    pub(super) fn observed_move(&self) -> Option<u64> {
        self.target_change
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
            Update::Ready(Action::Drag { .. }) => A::Drag,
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
            target_change: None,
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
