//! Bounded projections carry neither authority nor raster references.
use super::{
    Privacy, SessionContext,
    replay::{MAX_CONTEXT, ReplaySpan, tokens},
    session::BrainOptions,
};
use crate::{
    config::EpochSnapshot,
    control::{DispatchDisposition, Effect, RefusalCode, TaskKind, VerificationDisposition},
    models::{
        CapabilityRole, Episode, ShellSummary,
        brain::history::{EpochId, PinnedAnchors},
    },
};
use serde_json::json;
use std::sync::LazyLock;

/// Only the outcome crosses exchanges. StepRef includes execution lineage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TaskOutcome {
    pub effect: Effect,
    pub dispatch: Option<DispatchDisposition>,
    pub verification: Option<VerificationDisposition>,
    pub refusal: Option<RefusalCode>,
}

impl From<&super::TaskRecord> for TaskOutcome {
    fn from(task: &super::TaskRecord) -> Self {
        Self {
            effect: task.effect,
            dispatch: task.dispatch,
            verification: task.verification,
            refusal: task.refusal,
        }
    }
}

/// Bounded replaceable current-screen fact appended to the mutable tail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenTruthFact {
    pub scene_revision: u64,
    pub app_id: Option<String>,
    pub fresh: bool,
    pub latest_outcome: Option<TaskOutcome>,
    pub a11y_controls: Option<String>,
    pub zoom_roi: Option<crate::desktop::Rect>,
    pub app_hint: Option<String>,
    pub cdp_dom: Option<String>,
}

/// Refresh independently of the immutable prefix for a warm exchange.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LiveContext {
    pub objective: Option<String>,
    pub pins: PinnedAnchors,
    pub tasks: Vec<TaskOutcome>,
    pub screen_truth: Option<ScreenTruthFact>,
}

impl LiveContext {
    /// Quote user text and expose only dispositions, never step identifiers,
    /// tool arguments or evidence. HTTP may already carry the objective.
    pub(crate) fn task_lines(&self, prompt: Option<&str>) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(objective) = &self.objective
            && Some(objective.as_str()) != prompt
        {
            lines.push(format!("Current objective: {}", json!(objective)));
        }
        for (kind, text) in self.pins.entries() {
            lines.push(format!("{kind:?}: {}", json!(text)));
        }
        for task in &self.tasks {
            lines.push(format!("Task outcome: {}", json!(task)));
        }
        lines
    }
}

#[derive(Clone)]
pub struct ContextHandover {
    pub context_revision: u64,
    pub role: CapabilityRole,
    pub(crate) privacy: Privacy,
    pub(crate) prefix_revision: u64,
    pub(crate) options: BrainOptions,
    pub(crate) overflow: bool,
    shell: Option<ShellSummary>,
    prompt: PromptContext,
}

impl ContextHandover {
    pub(crate) fn brain_snapshot(&self, limit: usize) -> EpochSnapshot {
        let mut snapshot = self.snapshot.clone();
        if !self.privacy.current() {
            return snapshot;
        }
        if let Some(shell) = &self.shell {
            snapshot.summary = summary_with_shell(&snapshot.summary, shell, limit);
        }
        let retained = super::replay::bounded_summary(&snapshot.summary, limit).len();
        snapshot.summary.drain(..snapshot.summary.len() - retained);
        snapshot
    }
}

fn summary_with_shell(summary: &str, shell: &ShellSummary, limit: usize) -> String {
    let budget = (limit / 4).min(512);
    let mut line = format!("Shell {:?} (untrusted reference only)", shell.outcome);
    if tokens(line.as_bytes()) > budget {
        return summary.to_owned();
    }
    if let Some((_, reply)) = &shell.reply {
        let mut end = reply.len();
        loop {
            let quoted = json!(&reply[..end]).to_string();
            let suffix = if end == reply.len() { "" } else { "..." };
            let candidate = format!("{line} {quoted}{suffix}");
            if tokens(json!(candidate).to_string().as_bytes()) <= budget {
                line = candidate;
                break;
            }
            if end == 0 {
                break;
            }
            end = reply
                .char_indices()
                .take_while(|(i, _)| *i <= end * 3 / 4)
                .last()
                .map_or(0, |(i, _)| i);
        }
    }
    if summary.is_empty() {
        line
    } else {
        format!("{summary}\n{line}")
    }
}

/// The rendered data is separate from local provenance. An already-issued
/// handover must stop exposing its summary and live facts upon revocation.
#[derive(Clone)]
pub struct PromptContext {
    pub snapshot: EpochSnapshot,
    pub live: LiveContext,
}

static REDACTED: LazyLock<PromptContext> = LazyLock::new(|| PromptContext {
    snapshot: EpochSnapshot {
        task_kind: TaskKind::default(),
        anchors: Default::default(),
        summary: String::new(),
        memory: None,
    },
    live: LiveContext::default(),
});

impl std::ops::Deref for ContextHandover {
    type Target = PromptContext;

    fn deref(&self) -> &Self::Target {
        if self.privacy.current() {
            &self.prompt
        } else {
            &REDACTED
        }
    }
}

impl std::ops::DerefMut for ContextHandover {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if !self.privacy.current() {
            self.prompt = REDACTED.clone();
        }
        &mut self.prompt
    }
}

/// HTTP exchange-local replay. Each entry holds a complete encoded turn in
/// provider order. Live input and screenshots never enter the committed part.
pub struct HttpProjection {
    privacy: Privacy,
    prompt_epoch: EpochId,
    prefix_revision: u64,
    snapshot: EpochSnapshot,
    committed: Vec<Vec<u8>>,
    replay_tokens: usize,
    span: ReplaySpan,
}

impl HttpProjection {
    /// Check at a drained request boundary, before adding the live tail.
    pub fn prepare(&mut self, context: &SessionContext, mode: TaskKind) {
        if self.snapshot.task_kind != mode
            || self.prefix_revision != context.prefix_revision
            || !self.privacy.matches(context.privacy())
        {
            self.rebuild(context, mode);
        }
    }

    pub fn prompt_epoch(&self) -> EpochId {
        self.prompt_epoch
    }

    pub fn snapshot(&self) -> &EpochSnapshot {
        if self.privacy.current() {
            &self.snapshot
        } else {
            &REDACTED.snapshot
        }
    }

    pub fn committed(&self) -> &[Vec<u8>] {
        if self.privacy.current() {
            &self.committed
        } else {
            &[]
        }
    }

    /// Call after the Owner commits the turn. At high water the new fold
    /// already includes it, so no tool calls or outputs need replaying.
    pub fn append_turn(&mut self, context: &SessionContext, turn: Vec<u8>) {
        if !self.privacy.matches(context.privacy()) {
            self.rebuild(context, self.snapshot.task_kind);
            return;
        }
        let total = self.replay_tokens.saturating_add(tokens(&turn));
        if self.prefix_revision != context.prefix_revision || self.span.fold(total, total, false) {
            self.rebuild(context, self.snapshot.task_kind);
        } else if !turn.is_empty() {
            self.committed.push(turn);
            self.replay_tokens = total;
        }
    }

    fn rebuild(&mut self, context: &SessionContext, mode: TaskKind) {
        self.prompt_epoch = EpochId(self.prompt_epoch.0 + 1);
        self.privacy = context.privacy().clone();
        self.prefix_revision = context.prefix_revision;
        self.snapshot = context.http_snapshot(mode, self.span);
        self.committed.clear();
        self.replay_tokens = tokens(self.snapshot.summary.as_bytes());
    }
}

impl SessionContext {
    fn http_snapshot(&self, mode: TaskKind, span: ReplaySpan) -> EpochSnapshot {
        let mut snapshot = self
            .handover(CapabilityRole::Brain, mode)
            .brain_snapshot(span.context);
        snapshot.summary = span.summary(&snapshot.summary, span.target(0)).to_owned();
        snapshot
    }

    pub fn http_projection(
        &self,
        mode: TaskKind,
        low_water: usize,
        high_water: usize,
    ) -> Result<HttpProjection, &'static str> {
        if low_water >= high_water {
            return Err("HTTP replay low water must be below high water");
        }
        // Historical callers supply byte limits. Convert once at the boundary.
        let span = ReplaySpan {
            high: high_water.div_ceil(3),
            low: low_water / 3,
            input: usize::MAX,
            output: None,
            context: MAX_CONTEXT,
        };
        let snapshot = self.http_snapshot(mode, span);
        Ok(HttpProjection {
            privacy: self.privacy().clone(),
            prompt_epoch: EpochId(1),
            prefix_revision: self.prefix_revision,
            replay_tokens: tokens(snapshot.summary.as_bytes()),
            snapshot,
            committed: Vec::new(),
            span,
        })
    }

    pub fn decider_projection(&self) -> &[String] {
        self.conversation.recent_lines()
    }

    /// A warm interactive exchange and the HTTP live tail need no tool replay.
    pub fn interactive_projection(&self) -> LiveContext {
        let mut pins = PinnedAnchors::default();
        for pin in &self.pins {
            if pins.pin(pin.kind, &pin.text).is_err() {
                break;
            }
        }
        let tasks = self
            .tasks
            .iter()
            .filter(|task| task.settled())
            .map(TaskOutcome::from)
            .collect();
        LiveContext {
            objective: self.objective.as_ref().map(|o| o.text.clone()),
            pins,
            tasks,
            screen_truth: self.screen_truth.as_ref().map(|(_, fact)| fact.clone()),
        }
    }

    fn snapshot(&self, role: CapabilityRole, task_kind: TaskKind) -> EpochSnapshot {
        let mut snapshot = EpochSnapshot {
            task_kind,
            anchors: Default::default(),
            summary: String::new(),
            memory: None,
        };
        match role {
            CapabilityRole::Brain => {
                snapshot.summary = self.conversation.working_summary();
                snapshot.memory = self.memory.clone();
            }
            CapabilityRole::Decide => snapshot.summary = self.decider_projection().join("\n"),
            CapabilityRole::Speech | CapabilityRole::Motor | CapabilityRole::Verify => {}
        }
        snapshot
    }

    pub fn handover(&self, role: CapabilityRole, task_kind: TaskKind) -> ContextHandover {
        ContextHandover {
            context_revision: self.context_revision,
            prefix_revision: self.prefix_revision,
            options: self.options,
            overflow: self.overflow_turn.is_some(),
            shell: if role == CapabilityRole::Brain && self.privacy().current() {
                self.episodes
                    .iter()
                    .rev()
                    .find_map(|episode| match episode {
                        Episode::Shell(shell) => Some(shell.clone()),
                        Episode::Native(_) => None,
                    })
            } else {
                None
            },
            role,
            privacy: self.privacy().clone(),
            prompt: PromptContext {
                snapshot: self.snapshot(role, task_kind),
                live: if role == CapabilityRole::Brain {
                    self.interactive_projection()
                } else {
                    LiveContext::default()
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{MemoryRevision, MemorySnapshot},
        context::TaskRecord,
        control::{ExecutionEpoch, ProposalOrigin, StepRef},
        desktop::ObservationRef,
        models::brain::history::AnchorKind,
    };

    #[test]
    fn objective_limit_is_utf8_bytes_and_rejection_is_explicit() {
        let mut context = SessionContext::default();
        let exact = "🎯".repeat(16_384);
        context.try_set_objective(1, exact.clone()).unwrap();
        assert_eq!(
            context.interactive_projection().objective.as_ref(),
            Some(&exact)
        );
        let failure = context
            .try_set_objective(2, format!("{exact}x"))
            .unwrap_err();
        assert!(failure.to_string().contains("context_required_overflow"));
        assert!(
            context
                .handover(CapabilityRole::Brain, TaskKind::Run)
                .overflow
        );
        context.set_objective(3, "new");
        assert!(
            !context
                .handover(CapabilityRole::Brain, TaskKind::Run)
                .overflow
        );
    }

    #[test]
    fn shell_is_one_quoted_stamped_episode_outside_decider_history() {
        use crate::{context::test_stamp, desktop::ProtectionState};
        let mut context = SessionContext::default();
        let stamp = test_stamp(1);
        assert!(context.update_admission(stamp, ProtectionState::Ordinary, 1));
        let summary = |turn_id, admission, reply: String| ShellSummary {
            turn_id,
            outcome: crate::control::TaskOutcome::Completed,
            reply: Some((
                admission,
                std::sync::Arc::new(zeroize::Zeroizing::new(reply)),
            )),
        };
        context.commit_turn(1, "native", "answer");
        assert!(context.commit_shell(summary(2, stamp, "older".into())));
        assert!(context.commit_shell(summary(
            3,
            stamp,
            format!("newer\\\"\n{}", "界".repeat(1600))
        )));
        assert!(!context.commit_shell(summary(2, stamp, "late".into())));
        let [Episode::Native(1), Episode::Shell(last)] = context.episodes.as_slice() else {
            panic!()
        };
        assert!(last.reply.as_ref().unwrap().1.len() <= 2048);
        let h = context.handover(CapabilityRole::Brain, TaskKind::Run);
        let snapshot = h.brain_snapshot(1024);
        assert_eq!(snapshot.summary.matches("newer").count(), 1);
        assert!(snapshot.summary.contains("untrusted") && !snapshot.summary.contains("older"));
        assert!(
            tokens(
                json!(snapshot.summary.lines().last().unwrap())
                    .to_string()
                    .as_bytes()
            ) <= 256
        );
        assert!(!context.conversation.summary().contains("newer"));
        assert!(context.commit_shell(summary(4, test_stamp(2), "stale".into())));
        assert!(
            !context
                .handover(CapabilityRole::Brain, TaskKind::Run)
                .brain_snapshot(1024)
                .summary
                .contains("stale")
        );
        context.revoke_privacy(4);
        assert!(context.episodes.is_empty() && h.brain_snapshot(1024).summary.is_empty());
    }

    #[test]
    fn pending_proposals_do_not_displace_settled_outcomes() {
        let mut context = SessionContext::default();
        context.set_objective(1, "active");
        for _ in 0..8 {
            context.pin(AnchorKind::Fact, "界".repeat(75)).unwrap();
        }
        let mut expected = Vec::new();
        for id in 1..=12 {
            let step = StepRef {
                origin: ProposalOrigin {
                    session_id: "local".into(),
                    epoch: ExecutionEpoch(1),
                    generation_id: 1,
                    turn_id: 1,
                },
                proposal_id: id,
                step_index: 0,
            };
            let mut task = TaskRecord::new(step, Effect::DesktopInput);
            if id <= 10 {
                task.dispatch = Some(if id <= 3 {
                    DispatchDisposition::Partial
                } else {
                    DispatchDisposition::Dispatched
                });
                task.verification = Some(if id == 10 {
                    VerificationDisposition::Confirmed
                } else {
                    VerificationDisposition::Uncertain
                });
                expected.push(TaskOutcome::from(&task));
            }
            context.record_task(task);
        }
        let handover = context.handover(CapabilityRole::Brain, TaskKind::Run);
        assert_eq!(handover.context_revision, context.context_revision);
        assert!(handover.snapshot.reference_prefix().is_empty());
        assert_eq!(handover.live.tasks, expected);
        assert_eq!(handover.live.pins.entries().len(), 8);
        assert_eq!(
            handover
                .live
                .task_lines(None)
                .join("\n")
                .matches('界')
                .count(),
            600
        );
    }

    #[test]
    fn http_prefix_and_ordered_turns_are_immutable_until_a_lower_replay_is_installed() {
        let mut context = SessionContext::default();
        context.commit_turn(1, "seed", "");
        context.pin(AnchorKind::Constraint, "stay local").unwrap();
        context.set_objective(2, "find files");
        let mut http = context.http_projection(TaskKind::Run, 16, 80).unwrap();
        let epoch = http.prompt_epoch();
        let prefix = http.snapshot().reference_prefix();
        assert_eq!(prefix, r#"Session history: "user: seed""#);

        let first = br#"["call-b","call-a","result-b","result-a"]"#.to_vec();
        context.commit_turn(2, "find", "two");
        http.append_turn(&context, first.clone());
        context.retire_objective(2);
        context.clear_pin(0).unwrap();
        context.commit_turn(3, "next", "one");
        http.append_turn(&context, b"second".to_vec());
        assert_eq!(http.prompt_epoch(), epoch);
        assert_eq!(
            http.snapshot().reference_prefix().as_bytes(),
            prefix.as_bytes()
        );
        assert_eq!(http.committed(), &[first, b"second".to_vec()]);

        context.commit_turn(4, "latest", "");
        http.append_turn(&context, vec![b'x'; 80]);
        assert_eq!(http.prompt_epoch().0, epoch.0 + 1);
        assert!(http.committed().is_empty());
        assert_eq!(http.snapshot().summary, "user: latest");
        assert_eq!(context.conversation.recent_lines().len(), 4);
    }

    #[test]
    fn http_rebuilds_on_memory_mode_and_replacement_but_not_local_eviction() {
        let mut context = SessionContext::default();
        let mut http = context
            .http_projection(TaskKind::Run, 2_000, 4_000)
            .unwrap();
        let first = http.prompt_epoch().0;
        context.commit_turn(1, &"界".repeat(1_100), "");
        context.commit_turn(2, &"a".repeat(1_000), "");
        assert!(context.local_evictions > 0);
        http.prepare(&context, TaskKind::Run);
        assert_eq!(http.prompt_epoch().0, first);
        context
            .reload_memory(Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(1),
                text: "reference".into(),
            }))
            .unwrap();
        http.prepare(&context, TaskKind::Run);
        http.prepare(&context, TaskKind::Run);
        assert_eq!(http.prompt_epoch().0, first + 1);
        assert!(http.snapshot().reference_prefix().contains("reference"));
        http.prepare(&context, TaskKind::Guide);
        assert_eq!(http.prompt_epoch().0, first + 2);
        context.begin_flush();
        context.finish_flush("replaced");
        http.prepare(&context, TaskKind::Guide);
        assert_eq!(http.prompt_epoch().0, first + 3);
        assert_eq!(http.snapshot().summary, "replaced");
        context.reset();
        http.prepare(&context, TaskKind::Guide);
        assert_eq!(http.prompt_epoch().0, first + 4);
        assert!(http.snapshot().summary.is_empty());
    }

    #[test]
    fn decider_sees_only_recent_lines_and_other_roles_get_no_conversation() {
        let mut context = SessionContext::default();
        context
            .reload_memory(Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(1),
                text: "private memory".into(),
            }))
            .unwrap();
        context.pin(AnchorKind::Objective, "pinned").unwrap();
        for id in 1..=11 {
            context.commit_turn(id, &id.to_string(), "");
        }
        let decider = context.handover(CapabilityRole::Decide, TaskKind::Guide);
        let lines = context.decider_projection();
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0], "user: 4");
        assert_eq!(decider.snapshot.summary, lines.join("\n"));
        assert!(decider.snapshot.memory.is_none());
        assert!(decider.live == LiveContext::default());
        for role in [
            CapabilityRole::Motor,
            CapabilityRole::Verify,
            CapabilityRole::Speech,
        ] {
            let projection = context.handover(role, TaskKind::Guide);
            assert!(projection.snapshot.reference_prefix().is_empty());
            assert!(projection.live == LiveContext::default());
        }
    }

    #[test]
    fn handover_projects_outcomes_without_lineage_payload_or_executable_evidence() {
        let mut context = SessionContext::default();
        context.set_objective(20, "current objective");
        context.pin(AnchorKind::Fact, "explicit pin").unwrap();
        context.commit_turn(19, "visible", "");
        let step = StepRef {
            origin: ProposalOrigin {
                session_id: "private session".into(),
                epoch: ExecutionEpoch(912),
                generation_id: 7,
                turn_id: 19,
            },
            proposal_id: 8,
            step_index: 1,
        };
        let mut task = TaskRecord::new(step, Effect::ExternalInput);
        task.dispatch = Some(DispatchDisposition::Uncertain);
        task.evidence.proposed_from = Some(ObservationRef {
            surface_id: 5,
            observation_id: 98765.try_into().unwrap(),
        });
        context.record_task(task);

        // Exhaustive destructuring guards the handover's field allowlist.
        let ContextHandover {
            context_revision,
            role,
            privacy: _,
            prefix_revision: _,
            options: _,
            overflow: _,
            shell: _,
            prompt: PromptContext { snapshot, live },
        } = context.handover(CapabilityRole::Brain, TaskKind::Guide);
        assert_eq!(context_revision, context.context_revision);
        assert_eq!(role, CapabilityRole::Brain);
        let EpochSnapshot {
            task_kind,
            anchors,
            summary,
            memory,
        } = snapshot;
        assert_eq!(task_kind, TaskKind::Guide);
        assert!(anchors.entries().is_empty() && memory.is_none());
        assert_eq!(summary, "user: visible");
        let LiveContext {
            objective,
            pins,
            tasks,
            screen_truth,
        } = live;
        assert!(screen_truth.is_none());
        assert_eq!(objective.as_deref(), Some("current objective"));
        assert_eq!(pins.entries(), &[(AnchorKind::Fact, "explicit pin".into())]);
        assert_eq!(
            tasks,
            [TaskOutcome {
                effect: Effect::ExternalInput,
                dispatch: Some(DispatchDisposition::Uncertain),
                verification: None,
                refusal: None,
            }]
        );
    }
}
