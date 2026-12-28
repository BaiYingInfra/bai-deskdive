use super::{BudgetAction, projection::ScreenTruthFact};
use crate::{
    config::{MemorySnapshot, MemoryStore},
    control::{
        DispatchDisposition, Effect, EvidenceRefs, RefusalCode, StepRef, VerificationDisposition,
    },
    desktop::ObservationRef,
    models::brain::history::{AnchorKind, PinnedAnchors, SessionMemory},
};
use std::collections::HashMap;

pub struct Objective {
    pub turn_id: u64,
    pub text: String,
}

pub struct PinnedAnchor {
    pub kind: AnchorKind,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRecord {
    pub step: StepRef,
    pub effect: Effect,
    pub dispatch: Option<DispatchDisposition>,
    pub verification: Option<VerificationDisposition>,
    pub evidence: EvidenceRefs,
    pub refusal: Option<RefusalCode>,
}

impl TaskRecord {
    pub fn new(step: StepRef, effect: Effect) -> Self {
        Self {
            step,
            effect,
            dispatch: None,
            verification: None,
            evidence: EvidenceRefs::default(),
            refusal: None,
        }
    }

    pub(super) fn settled(&self) -> bool {
        self.dispatch.is_some() || self.verification.is_some() || self.refusal.is_some()
    }

    // A later verification often carries only the post-action observation.
    fn retain_prior(&mut self, prior: &Self) {
        self.effect = prior.effect;
        self.dispatch = self.dispatch.or(prior.dispatch);
        self.verification = self.verification.or(prior.verification);
        self.refusal = self.refusal.or(prior.refusal);
        let new = &mut self.evidence;
        let old = prior.evidence;
        new.proposed_from = new.proposed_from.or(old.proposed_from);
        new.reviewed = new.reviewed.or(old.reviewed);
        new.rechecked = new.rechecked.or(old.rechecked);
        new.dispatched_against = new.dispatched_against.or(old.dispatched_against);
        new.observed_after = new.observed_after.or(old.observed_after);
        new.entry = new.entry.or(old.entry);
    }
}

/// Local dependency of a proposal or review ticket. Carries no authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRevision {
    step: StepRef,
    revision: u64,
}

/// Unresolved receipts remain with Owner outside this evictable context.
#[derive(Default)]
pub struct SessionContext {
    pub context_revision: u64,
    pub objective: Option<Objective>,
    pub pins: Vec<PinnedAnchor>,
    pub conversation: SessionMemory,
    pub tasks: Vec<TaskRecord>,
    task_revisions: HashMap<StepRef, u64>,
    pub(super) screen_truth: Option<(ObservationRef, ScreenTruthFact)>,
    pub memory: Option<MemorySnapshot>,
    pub local_evictions: u64,
    // Only replacements invalidate an installed prefix. Ordinary commits,
    // including local compaction, change context_revision alone.
    pub(super) prefix_revision: u64,
    last_committed_turn: Option<u64>,
    flush: Option<(usize, String)>,
}

impl SessionContext {
    pub const MAX_TASKS: usize = 64;

    /// Owner publishes only the authorized identifier, never window titles.
    pub(crate) fn observe_screen(
        &mut self,
        observation: ObservationRef,
        scene_revision: u64,
        app_id: Option<&str>,
        fresh: bool,
    ) {
        // Omit oversized identities. A shortened ID could describe a different app.
        let app_id = app_id.filter(|id| {
            !id.trim().is_empty()
                && id.len() <= 256
                && !id.contains(crate::config::policy::prohibited_identity_char)
        });
        if let Some((source, fact)) = &mut self.screen_truth
            && source.surface_id == observation.surface_id
            && fact.scene_revision == scene_revision
            && fact.app_id.as_deref() == app_id
            && app_id.is_some()
        {
            *source = observation;
            if fact.fresh != fresh {
                fact.fresh = fresh;
                self.context_revision += 1;
            }
            return;
        }
        self.screen_truth = Some((
            observation,
            ScreenTruthFact {
                scene_revision,
                app_id: app_id.map(str::to_owned),
                fresh,
                latest_outcome: None,
            },
        ));
        self.context_revision += 1;
    }

    pub(crate) fn clear_screen(&mut self) {
        if self.screen_truth.take().is_some() {
            self.context_revision += 1;
        }
    }

    pub fn set_objective(&mut self, turn_id: u64, text: impl Into<String>) {
        self.objective = Some(Objective {
            turn_id,
            text: text.into(),
        });
        self.context_revision += 1;
    }

    /// Settlement or cancellation of a superseded turn cannot retire its successor.
    pub fn retire_objective(&mut self, turn_id: u64) {
        if self
            .objective
            .as_ref()
            .is_some_and(|o| o.turn_id == turn_id)
        {
            self.objective = None;
            self.context_revision += 1;
        }
    }

    /// Record a projection only. Owner keeps any unresolved execution receipt
    /// independently until reconciliation, including after eviction or reset.
    pub fn record_task(&mut self, mut record: TaskRecord) {
        let step = record.step.clone();
        let latest =
            if let Some(index) = self.tasks.iter().position(|task| task.step == record.step) {
                let prior = &mut self.tasks[index];
                record.retain_prior(prior);
                if *prior == record {
                    return;
                }
                *prior = record;
                index + 1 == self.tasks.len()
            } else {
                if self.tasks.len() == Self::MAX_TASKS {
                    let evicted = self.tasks.remove(0);
                    self.task_revisions.remove(&evicted.step);
                }
                self.tasks.push(record);
                true
            };
        if latest
            && let Some((source, fact)) = &mut self.screen_truth
            && let Some(task) = self.tasks.last()
            && let Some(dispatch) = task.dispatch
        {
            fact.latest_outcome = Some(task.into());
            if matches!(
                dispatch,
                DispatchDisposition::Dispatched
                    | DispatchDisposition::Partial
                    | DispatchDisposition::Uncertain
            ) && task.evidence.observed_after != Some(*source)
                && task
                    .evidence
                    .dispatched_against
                    .is_none_or(|at| at.observation_id >= source.observation_id)
            {
                fact.fresh = false;
            }
        }
        self.context_revision += 1;
        self.task_revisions.insert(step, self.context_revision);
    }

    pub fn task_revision(&self, step: &StepRef) -> Option<TaskRevision> {
        Some(TaskRevision {
            revision: *self.task_revisions.get(step)?,
            step: step.clone(),
        })
    }

    /// Owner checks this before using a dependent proposal or ticket.
    pub fn is_current(&self, dependency: &TaskRevision) -> bool {
        self.task_revisions.get(&dependency.step) == Some(&dependency.revision)
    }

    /// Correct the current projection in place. Only Owner settlement can
    /// supply dispatch, verification, refusal or review evidence.
    pub fn supersede_task(&mut self, supersedes: &TaskRevision, correction: TaskRecord) -> bool {
        if correction.step != supersedes.step || !self.is_current(supersedes) {
            return false;
        }
        let Some(current) = self.tasks.iter_mut().find(|t| t.step == correction.step) else {
            return false;
        };
        let proposed_from = correction.evidence.proposed_from;
        if current.evidence.proposed_from == proposed_from
            && (current.settled() || current.effect == correction.effect)
        {
            return false;
        }
        if !current.settled() {
            current.effect = correction.effect;
            current.evidence = EvidenceRefs::default();
        }
        current.evidence.proposed_from = proposed_from;
        self.context_revision += 1;
        self.task_revisions
            .insert(correction.step, self.context_revision);
        true
    }

    pub fn pin(&mut self, kind: AnchorKind, text: impl Into<String>) -> Result<(), &'static str> {
        if self.pins.len() >= PinnedAnchors::MAX_ENTRIES {
            return Err("Replace an existing anchor");
        }
        let text = text.into();
        let used: usize = self.pins.iter().map(|pin| pin.text.chars().count()).sum();
        if text.trim().is_empty() || used + text.chars().count() > PinnedAnchors::MAX_CHARS {
            return Err("Expected nonempty text within the anchor budget");
        }
        self.pins.push(PinnedAnchor { kind, text });
        self.context_revision += 1;
        Ok(())
    }

    pub fn clear_pin(&mut self, index: usize) -> Result<(), &'static str> {
        if index >= self.pins.len() {
            return Err("Unknown anchor");
        }
        self.pins.remove(index);
        self.context_revision += 1;
        Ok(())
    }

    /// Install only the user's durable reference, independent of any drain.
    pub fn reload_memory(&mut self, memory: Option<MemorySnapshot>) -> Result<(), &'static str> {
        if memory
            .as_ref()
            .is_some_and(|m| m.text.chars().count() > MemoryStore::MAX_CHARS)
        {
            return Err("Memory exceeds the durable reference budget");
        }
        if self.memory != memory {
            self.memory = memory;
            self.context_revision += 1;
            self.prefix_revision = self.context_revision;
        }
        Ok(())
    }

    pub fn reset(&mut self) {
        *self = Self {
            memory: self.memory.take(),
            context_revision: self.context_revision + 1,
            prefix_revision: self.context_revision + 1,
            ..Self::default()
        };
    }

    /// Owner commits a complete, visible turn once. A microphone transcript
    /// for the same Owner-issued turn is not a second source of history.
    pub fn commit_turn(&mut self, turn_id: u64, user: &str, assistant: &str) -> BudgetAction {
        if self.last_committed_turn.is_some_and(|last| turn_id <= last)
            || (user.is_empty() && assistant.is_empty())
        {
            return BudgetAction::Keep;
        }
        let mut line = String::new();
        if !user.is_empty() {
            line.push_str("user: ");
            line.extend(user.chars().take(SessionMemory::MAX_CHARS));
        }
        if !assistant.is_empty() {
            if !line.is_empty() {
                line.push_str(" — ");
            }
            line.push_str("assistant: ");
            line.extend(assistant.chars().take(SessionMemory::MAX_CHARS));
        }
        let evicted = self.conversation.append(line).is_some();
        self.local_evictions += u64::from(evicted);
        self.last_committed_turn = Some(turn_id);
        self.context_revision += 1;
        BudgetAction::local(evicted)
    }

    /// Owner replaces its pending snapshot on every reload. Keep the first
    /// sequence for explicit replacements, but recognize the latest echo.
    pub fn begin_flush(&mut self) {
        let (_, snapshot) = self
            .flush
            .get_or_insert_with(|| (self.conversation.watermark(), String::new()));
        *snapshot = self.conversation.summary();
    }

    /// Apply the matching non-reset replacement once, after Owner drains.
    pub fn finish_flush(&mut self, summary: &str) {
        let Some((watermark, snapshot)) = self.flush.take() else {
            return;
        };
        // A memory-only reload echoes the fold from begin_flush. The live
        // records already include every retained commit, even after eviction.
        if summary.trim().is_empty()
            || summary == snapshot
            || summary == self.conversation.summary()
        {
            return;
        }
        let mut replacement = SessionMemory::from_summary(summary);
        // An explicit fold can include records at the same sequence positions.
        // Never infer their identity from matching text before the watermark.
        let end = replacement.watermark();
        let resume = if end > watermark
            && replacement.lines_since(watermark).eq(self
                .conversation
                .lines_since(watermark)
                .take(end - watermark))
        {
            end
        } else {
            watermark
        };
        for line in self.conversation.lines_since(resume) {
            replacement.append(line.to_owned());
        }
        self.conversation = replacement;
        self.context_revision += 1;
        self.prefix_revision = self.context_revision;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::MemoryRevision,
        control::{ExecutionEpoch, ProposalOrigin},
        desktop::ObservationRef,
    };

    fn step(proposal_id: u64) -> StepRef {
        StepRef {
            origin: ProposalOrigin {
                session_id: "local-session".into(),
                epoch: ExecutionEpoch(42),
                generation_id: 3,
                turn_id: 1,
            },
            proposal_id,
            step_index: 0,
        }
    }

    fn proposed(id: u64, source: u64) -> TaskRecord {
        let mut record = TaskRecord::new(step(id), Effect::DesktopInput);
        record.evidence.proposed_from = Some(ObservationRef {
            surface_id: 5,
            observation_id: source.try_into().unwrap(),
        });
        record
    }

    #[test]
    fn supersedes_invalidates_only_dependencies_on_the_current_step() {
        let mut context = SessionContext::default();
        let mut original = proposed(1, 10);
        original.evidence.reviewed = original.evidence.proposed_from;
        context.record_task(original.clone());
        let proposal = context.task_revision(&step(1)).unwrap();
        let review = proposal.clone();
        context.record_task(proposed(2, 11));
        let other = context.task_revision(&step(2)).unwrap();
        assert!(context.is_current(&proposal));

        let mut correction = proposed(1, 12);
        correction.evidence.reviewed = original.evidence.reviewed;
        correction.dispatch = Some(DispatchDisposition::Dispatched);
        assert!(context.supersede_task(&proposal, correction));
        assert!(!context.is_current(&proposal));
        assert!(!context.is_current(&review));
        assert!(context.is_current(&other));
        assert_eq!(context.tasks, [proposed(1, 12), proposed(2, 11)]);

        let current = context.task_revision(&step(1)).unwrap();
        let revision = context.context_revision;
        assert!(!context.supersede_task(&proposal, original));
        assert!(!context.supersede_task(&current, proposed(1, 12)));
        assert!(!context.supersede_task(&current, proposed(2, 13)));
        let mut foreign = proposed(1, 13);
        foreign.step.origin.turn_id += 1;
        assert!(!context.supersede_task(&current, foreign));
        let mut foreign = proposed(1, 13);
        foreign.step.origin.session_id.push('2');
        assert!(!context.supersede_task(&current, foreign));
        assert_eq!(context.context_revision, revision);
        assert_eq!(context.tasks, [proposed(1, 12), proposed(2, 11)]);
        assert!(context.is_current(&current) && context.is_current(&other));
    }

    #[test]
    fn supersedes_preserves_settlement_and_cannot_recreate_retired_records() {
        let mut context = SessionContext::default();
        context.record_task(proposed(1, 10));
        let pending = context.task_revision(&step(1)).unwrap();
        let mut settled = proposed(1, 10);
        settled.dispatch = Some(DispatchDisposition::Partial);
        settled.verification = Some(VerificationDisposition::Uncertain);
        settled.evidence.dispatched_against = proposed(1, 11).evidence.proposed_from;
        settled.evidence.observed_after = proposed(1, 12).evidence.proposed_from;
        context.record_task(settled.clone());
        assert!(!context.supersede_task(&pending, proposed(1, 13)));
        let before = context.interactive_projection().tasks;
        let ticket = context.task_revision(&step(1)).unwrap();
        let mut correction = proposed(1, 13);
        correction.effect = Effect::ReadOnly;
        correction.verification = Some(VerificationDisposition::Confirmed);
        assert!(context.supersede_task(&ticket, correction));
        settled.evidence.proposed_from = proposed(1, 13).evidence.proposed_from;
        assert_eq!(context.tasks, [settled]);
        assert_eq!(context.interactive_projection().tasks, before);

        let current = context.task_revision(&step(1)).unwrap();
        for id in 2..=SessionContext::MAX_TASKS as u64 + 1 {
            context.record_task(proposed(id, id));
        }
        assert_eq!(context.task_revisions.len(), SessionContext::MAX_TASKS);
        assert!(!context.supersede_task(&current, proposed(1, 14)));
        assert!(context.task_revision(&step(1)).is_none());
        context.reset();
        context.record_task(proposed(1, 10));
        assert!(!context.supersede_task(&pending, proposed(1, 14)));
        assert_eq!(context.tasks, [proposed(1, 10)]);
    }

    #[test]
    fn only_a_fresh_observation_can_refresh_an_unverified_screen() {
        use crate::{control::TaskKind, models::CapabilityRole};
        let mut context = SessionContext::default();
        let mode = TaskKind::Run;
        let mut http = context.http_projection(mode, 1_024, 2_048).unwrap();
        let epoch = http.prompt_epoch();
        let source = |id: u64| ObservationRef {
            surface_id: 5,
            observation_id: id.try_into().unwrap(),
        };
        let current =
            |context: &SessionContext| context.interactive_projection().screen_truth.unwrap();
        context.observe_screen(source(1), 8, Some("Player"), true);
        let mut task = TaskRecord::new(step(1), Effect::DesktopInput);
        task.dispatch = Some(DispatchDisposition::Dispatched);
        task.evidence.dispatched_against = Some(source(1));
        task.verification = Some(VerificationDisposition::Unavailable);
        context.record_task(task);
        assert!(!current(&context).fresh);
        assert_eq!(
            current(&context).latest_outcome.unwrap().verification,
            Some(VerificationDisposition::Unavailable)
        );
        context.observe_screen(source(2), 8, Some("Player"), true);
        assert!(current(&context).fresh);
        assert_eq!(
            current(&context).latest_outcome.unwrap().verification,
            Some(VerificationDisposition::Unavailable)
        );
        context.observe_screen(source(3), 9, Some("Player"), true);
        assert!(current(&context).latest_outcome.is_none());
        http.prepare(&context, mode);
        assert_eq!(http.prompt_epoch(), epoch);
        assert!(!http.snapshot().reference_prefix().contains("Player"));
        assert!(
            context
                .handover(CapabilityRole::Verify, mode)
                .live
                .screen_truth
                .is_none()
        );
        for invalid in ["", "secret\ntitle", &"x".repeat(257)] {
            context.observe_screen(source(4), 9, Some(invalid), true);
            assert!(current(&context).app_id.is_none());
        }
        context.reset();
        assert!(context.interactive_projection().screen_truth.is_none());
    }

    #[test]
    fn mixed_session_evicts_locally_without_losing_pins_or_step_outcomes() {
        let mut context = SessionContext::default();
        context.set_objective(1, "first");
        context
            .pin(AnchorKind::Constraint, "keep the draft")
            .unwrap();
        let observation = |id| ObservationRef {
            surface_id: 3,
            observation_id: std::num::NonZeroU64::new(id).unwrap(),
        };
        let mut dispatch = TaskRecord::new(step(1), Effect::DesktopInput);
        dispatch.dispatch = Some(DispatchDisposition::Partial);
        dispatch.evidence.dispatched_against = Some(observation(10));
        dispatch.refusal = Some(RefusalCode::StaleTarget);
        context.record_task(dispatch);
        for i in 1..=220 {
            if i == 110 {
                context.set_objective(i, "second");
                context.retire_objective(1);
                let mut verification = TaskRecord::new(step(1), Effect::DesktopInput);
                verification.verification = Some(VerificationDisposition::Contradicted);
                verification.evidence.observed_after = Some(observation(11));
                context.record_task(verification);
            }
            let (user, answer) = match i % 3 {
                0 => ("interrupted", ""),
                1 => ("next document", "found"),
                _ => ("", "continued"),
            };
            let action = context.commit_turn(i, user, &format!("{answer} {i}"));
            assert!(!action.requires_socket_rotation());
            assert!(context.conversation.summary().chars().count() <= 2_000);
        }
        assert!(context.local_evictions > 0);
        assert_eq!(context.pins[0].text, "keep the draft");
        assert_eq!(context.objective.as_ref().unwrap().text, "second");
        context.retire_objective(110);
        assert!(context.objective.is_none());
        assert_eq!(context.tasks.len(), 1);
        let task = &context.tasks[0];
        assert_eq!(task.dispatch, Some(DispatchDisposition::Partial));
        assert_eq!(
            task.verification,
            Some(VerificationDisposition::Contradicted)
        );
        assert_eq!(task.evidence.dispatched_against, Some(observation(10)));
        assert_eq!(task.evidence.observed_after, Some(observation(11)));
        assert_eq!(task.refusal, Some(RefusalCode::StaleTarget));
    }

    #[test]
    fn explicit_pins_and_step_history_have_separate_bounds() {
        let mut context = SessionContext::default();
        assert!(context.pin(AnchorKind::Fact, " ").is_err());
        for _ in 0..8 {
            context.pin(AnchorKind::Fact, "界".repeat(75)).unwrap();
        }
        assert!(context.pin(AnchorKind::Fact, "more").is_err());
        context.clear_pin(3).unwrap();
        assert!(context.pin(AnchorKind::Fact, "a".repeat(76)).is_err());
        context.pin(AnchorKind::Fact, "a").unwrap();
        assert!(context.pin(AnchorKind::Fact, "b").is_err());

        for i in 0..=SessionContext::MAX_TASKS {
            context.record_task(TaskRecord::new(step(i as u64), Effect::ReadOnly));
        }
        assert_eq!(context.tasks.len(), SessionContext::MAX_TASKS);
        assert_eq!(context.tasks[0].step, step(1));
        assert_eq!(context.pins.len(), 8);
    }

    #[test]
    fn memory_reload_during_drain_preserves_live_context_and_ignores_mic_repeats() {
        let mut context = SessionContext::default();
        let mut memory = MemorySnapshot {
            profile: Default::default(),
            revision: MemoryRevision(1),
            text: "old reference".into(),
        };
        context.reload_memory(Some(memory.clone())).unwrap();
        context.set_objective(7, "find documents");
        context.pin(AnchorKind::Fact, "shared folder").unwrap();
        context.commit_turn(6, "where", "here");
        context.begin_flush();
        context.commit_turn(7, "next", "");
        let revision = context.context_revision;
        context.commit_turn(7, "next", "");
        memory.text = "new reference".into();
        memory.revision = MemoryRevision(2);
        context.reload_memory(Some(memory.clone())).unwrap();
        context.finish_flush("");
        assert_eq!(context.context_revision, revision + 1);
        assert_eq!(context.memory.as_ref(), Some(&memory));
        assert_eq!(
            context.conversation.summary(),
            "user: where — assistant: here\nuser: next"
        );
        assert_eq!(context.objective.as_ref().unwrap().text, "find documents");
        assert_eq!(context.pins[0].text, "shared folder");
        context.begin_flush();
        context.reset();
        context.finish_flush("retired");
        assert_eq!(context.memory, Some(memory));
        assert!(context.objective.is_none() && context.pins.is_empty());
        assert!(context.conversation.summary().is_empty());
    }

    #[test]
    fn overlapping_flush_keeps_repeated_turns_once_each() {
        let mut context = SessionContext::default();
        context.commit_turn(1, "again", "");
        context.begin_flush();
        context.commit_turn(2, "again", "");
        context.begin_flush();
        let saved = context.conversation.summary();
        context.commit_turn(3, "later", "");
        let revision = context.context_revision;
        context.finish_flush(&saved);
        assert_eq!(
            context.conversation.summary(),
            "user: again\nuser: again\nuser: later"
        );
        assert_eq!(context.context_revision, revision);
    }

    #[test]
    fn a_repeated_request_across_the_watermark_is_a_distinct_turn() {
        for replacement in ["user: again", "user: again\nuser: again"] {
            let mut context = SessionContext::default();
            context.commit_turn(1, "again", "");
            context.begin_flush();
            context.commit_turn(2, "again", "");
            context.finish_flush(replacement);
            assert_eq!(context.conversation.summary(), "user: again\nuser: again");
        }
    }

    #[test]
    fn repeated_commit_after_eviction_survives_memory_reload() {
        let mut context = SessionContext::default();
        context.commit_turn(1, &"x".repeat(1_975), "");
        context.commit_turn(2, "again", "");
        context
            .reload_memory(Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(2),
                text: "updated".into(),
            }))
            .unwrap();
        context.begin_flush();
        let summary = context.conversation.summary();
        context.commit_turn(3, "again", "");
        assert_eq!(context.local_evictions, 1);
        context.finish_flush(&summary);
        assert_eq!(context.conversation.summary(), "user: again\nuser: again");
    }

    #[test]
    fn only_retained_late_turns_cross_eviction_during_drain() {
        let mut context = SessionContext::default();
        context.commit_turn(1, "old", "");
        context.begin_flush();
        context.commit_turn(2, &"界".repeat(2_000), "");
        context.commit_turn(3, "one", "");
        context.begin_flush();
        context.commit_turn(4, "two", "");
        context.finish_flush("summary");
        assert_eq!(
            context.conversation.summary(),
            "summary\nuser: one\nuser: two"
        );
    }

    #[test]
    fn drain_keeps_latest_fold_or_splices_only_the_missing_commits() {
        for (replacement, expected) in [
            ("", "user: old\nuser: one\nuser: two\nuser: two"),
            ("summary", "summary\nuser: one\nuser: two\nuser: two"),
            (
                "summary\nuser: one\nuser: two",
                "summary\nuser: one\nuser: two\nuser: two",
            ),
        ] {
            let mut context = SessionContext::default();
            context.commit_turn(1, "old", "");
            context.begin_flush();
            context.commit_turn(2, "one", "");
            context.commit_turn(3, "two", "");
            context.commit_turn(4, "two", "");
            context.finish_flush(replacement);
            context.finish_flush(replacement);
            assert_eq!(context.conversation.summary(), expected);
        }
    }
}
