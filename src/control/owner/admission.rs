use super::{Action, ControlError, Duration, Reason, Update, Work, gate};
use crate::control::{PolicyReason, TaskKind, policy::ActionClass};
use crate::desktop::TextEntryEvidence;
use crate::models::{
    ModelError,
    motor::{is_explicit, is_explicit_query},
};

/// Points and pixel bounds refer to the frame the model saw. Descriptive
/// queries can be resolved against a fresh capture on the first turn.
pub(super) fn uses_frame_coordinates(update: &Update) -> bool {
    match update {
        Update::SceneDelta { changes, .. } => !changes.is_empty(),
        Update::SemanticAction { intent, target, .. } if intent.eq_ignore_ascii_case("click") => {
            is_explicit_query(target)
        }
        Update::Ready(action) => match action {
            Action::Click { target, .. }
            | Action::Move { target }
            | Action::Scroll { target, .. }
            | Action::Inspect {
                target: Some(target),
            } => is_explicit(target),
            Action::Drag { from, to } => is_explicit(from) || is_explicit(to),
            Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. } => true,
            Action::Inspect { target: None }
            | Action::Clear
            | Action::Stop
            | Action::Wait(_)
            | Action::Key { .. }
            | Action::Text(_) => false,
        },
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| uses_frame_coordinates(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

/// Final disposition of one step, including the repeat guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Allow,
    Plan(crate::control::ResolvedAction),
    PlanButton { observation_id: u64 },
    Block(Reason),
    RepeatBlocked,
}

pub(super) struct SafetyAdmission {
    pub repeated: bool,
}

tokio::task_local! {
    static STEP_WINDOW: super::block::StepWindow;
}

impl super::Owner {
    /// Arm the admission job. Subsequent jobs
    /// inherit the deadline on the same attempt and never start another timer.
    pub(super) fn schedule_admission(&mut self) {
        let Some(run) = &mut self.block else { return };
        if self.job.is_none() {
            return;
        }
        let Some(mut window) = run.arm() else { return };
        if run.index() == 0 {
            run.grant = self.authority.current_owner();
        }
        if let Some(turn) = &self.turn {
            window.expiry = window.expiry.min(turn.deadline);
        }
        if let Some(expiry) = self.authority.expires_at() {
            window.expiry = window.expiry.min(expiry.into());
        }
        let job = self.job.take().unwrap();
        self.job = Some(Box::pin(async move {
            let (mut work, mut completion) = STEP_WINDOW.scope(window, job).await;
            if let super::Completion::Admitted(_, update, decision) = &mut completion {
                // Return exclusive ownership to the Owner before it builds
                // the dispatch job.
                work.attempt.take();
                let now = super::Instant::now();
                if !window.contains(now)
                    || matches!(update, Update::Ready(Action::Wait(delay))
                    if *delay >= window.expiry.saturating_duration_since(now))
                {
                    *decision = Err(ModelError::DeadlineExceeded.into());
                }
            }
            (work, completion)
        }));
    }
}

impl SafetyAdmission {
    pub async fn decide(
        &self,
        update: &Update,
        work: &mut Work,
    ) -> Result<AdmissionDecision, ControlError> {
        if let Ok(window) = STEP_WINDOW.try_with(|window| *window) {
            work.ctx.deadline = work.ctx.deadline.min(window.expiry);
            if super::Instant::now() < window.due {
                work.wait(async {
                    tokio::time::sleep_until(window.due).await;
                    Ok::<_, ModelError>(())
                })
                .await?;
            }
            if !window.contains(super::Instant::now()) {
                return Err(ModelError::DeadlineExceeded.into());
            }
            if work.ctx.cancellation_token.is_cancelled() {
                return Err(ModelError::Cancelled.into());
            }
        }
        let nodes = update.node_ids().next().is_some();
        let base = self.safety(update, work, nodes).await?;
        if base != AdmissionDecision::Allow {
            return Ok(base);
        }
        let Some(attempt) = work.attempt.clone() else {
            return Ok(base);
        };
        let policy = &work.policy.gate.settings;
        let background = super::ControlValidation::background_target(update).is_some();
        // Reject forbidden gestures before requesting any trajectory. The Motor
        // may reveal the pickup and drop in separate bursts.
        let streaming = if work.continuous
            && !nodes
            && attempt.hold.is_none()
            && attempt.effect == super::Effect::DesktopInput
            && !uses_frame_coordinates(update)
        {
            match update {
                Update::Ready(Action::Drag { .. }) => Some(ActionClass::Drag),
                Update::Ready(Action::Click { .. }) => Some(ActionClass::Click),
                Update::Ready(Action::Move { .. }) => Some(ActionClass::Move),
                _ => None,
            }
        } else {
            None
        };
        if streaming.is_some_and(|class| policy.blocked_actions.contains(&class)) {
            let reason = PolicyReason::ActionNotAllowed;
            attempt.deny(reason);
            return Ok(AdmissionDecision::Block(
                reason.refusal_code().label().into(),
            ));
        }
        // Move and click with app restrictions need a hit before any approach.
        let streamed = streaming == Some(ActionClass::Drag)
            || (streaming.is_some() && !work.policy.has_app_rules());
        let resolve_first = background
            || work.entry.is_some()
            || (!streamed && *policy != Default::default())
            || matches!(update, Update::SemanticAction { intent, .. } if intent.eq_ignore_ascii_case("launch_app"));
        // Unrestricted native trajectories resolve at their actual motor edge.
        if !nodes
            && !resolve_first
            && attempt.hold.is_none()
            && attempt.effect == super::Effect::DesktopInput
            && (matches!(update, Update::Ready(_))
                || matches!(update,Update::SemanticAction{intent,..} if intent.eq_ignore_ascii_case("focus_window")))
        {
            return Ok(base);
        }
        let frame = work.before().await?;
        let refusal = |err| match attempt.progress.lock().unwrap().refusal {
            Some(code) => Ok(AdmissionDecision::Block(code.label().into())),
            None => Err(err),
        };
        let decision = if background {
            let action = match work.resolve_button(update).await {
                Ok(action) => action,
                Err(err) => return refusal(err),
            };
            match work.evaluate_action(&frame, action, None).await {
                Ok(decision) => decision,
                Err(err) => return refusal(err),
            }
        } else {
            let pin = match work.resolve(update, &frame, frame.bounds).await {
                Ok(pin) => pin,
                Err(err) => return refusal(err),
            };
            let decision = match work.evaluate(&frame, &pin).await {
                Ok(decision) => decision,
                Err(err) => return refusal(err),
            };
            let _ = attempt.resolved.set(pin);
            decision
        };
        match decision.restrict(base) {
            Ok(AdmissionDecision::Allow) if nodes => {
                let live = work.capture(work.capture_request.clone()).await?;
                if live.bounds != frame.bounds {
                    let code = super::RefusalCode::StaleTarget;
                    attempt.refuse(code);
                    return Ok(AdmissionDecision::Block(code.label().into()));
                }
                if let Err(code) = work.check_nodes(update, &live).await {
                    attempt.refuse(code);
                    return Ok(AdmissionDecision::Block(code.label().into()));
                }
                Ok(AdmissionDecision::Allow)
            }
            Ok(admission) => Ok(admission),
            Err(code) => {
                attempt.refuse(code);
                Ok(AdmissionDecision::Block(code.label().into()))
            }
        }
    }

    async fn safety(
        &self,
        update: &Update,
        work: &mut Work,
        nodes: bool,
    ) -> Result<AdmissionDecision, ControlError> {
        if matches!(update, Update::StillExport) {
            return Ok(AdmissionDecision::Allow);
        }
        super::ControlValidation::update(update)?;
        let mode = work.ctx.task_kind;
        if mode == TaskKind::Guide {
            return Ok(AdmissionDecision::Block(
                "Desktop input is disabled in Guide mode".into(),
            ));
        }
        if nodes {
            let checked = if work.semantic.is_some() {
                let frame = work.capture(work.capture_request.clone()).await?;
                work.check_nodes(update, &frame).await
            } else {
                Err(super::RefusalCode::StaleContext)
            };
            match checked {
                Ok(_) => {}
                Err(code) => {
                    if let Some(attempt) = &work.attempt {
                        attempt.refuse(code);
                    }
                    return Ok(AdmissionDecision::Block(code.label().into()));
                }
            }
        }
        if mode == TaskKind::Plan {
            let frame = work.before().await?;
            if super::ControlValidation::background_target(update).is_some() {
                work.resolve_button(update).await?;
                return Ok(AdmissionDecision::PlanButton {
                    observation_id: frame.observation_id,
                });
            }
            let action = match update {
                Update::Ready(Action::Wait(delay)) => super::ResolvedAction::wait(&frame, *delay),
                _ => work.resolve(update, &frame, frame.bounds).await?,
            };
            return Ok(AdmissionDecision::Plan(action));
        }
        if self.repeated {
            return Ok(AdmissionDecision::RepeatBlocked);
        }
        #[cfg(windows)]
        if let Some(text) = gate::text_payload(update)
            && let Some(attempt) = &work.attempt
            && attempt.effect == super::Effect::DesktopInput
        {
            use crate::desktop::win32;
            let multiline = text.contains(['\r', '\n']);
            let (entry, target) = work
                .wait(win32::admit_text(
                    attempt.step.clone(),
                    multiline,
                    work.desktop.text_entry_evidence(),
                ))
                .await?;
            work.entry = Some(entry);
            match target {
                // Positive protection must still latch through the common path below.
                Some(Err(code)) if code != super::RefusalCode::ProtectedEntry => {
                    attempt.refuse(code);
                    return Ok(AdmissionDecision::Block(code.label().into()));
                }
                _ => {}
            }
        }
        if work.entry.is_none() && gate::protected_entry(update) {
            work.entry = Some(work.wait(work.desktop.text_entry_evidence()).await?);
        }
        let entry = &work.entry;
        if matches!(entry, Some(TextEntryEvidence::Protected)) {
            // The native probe can identify the window without acquiring pixels.
            let known = work
                .last
                .as_ref()
                .and_then(|frame| work.desktop.window_identity(frame));
            if let Some(window) = TextEntryEvidence::Protected.sampled_window(known) {
                work.policy
                    .remember_protected(work.binding.reference, window);
            }
            let code = super::RefusalCode::ProtectedEntry;
            if let Some(attempt) = &work.attempt {
                attempt.refuse(code);
            }
            return Ok(AdmissionDecision::Block(code.label().into()));
        }
        Ok(AdmissionDecision::Allow)
    }
}

impl super::ResolvedAction {
    pub(super) fn wait(frame: &super::Observation, delay: Duration) -> Self {
        Self {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step: super::ResolvedStep::Wait(delay),
        }
    }
}
