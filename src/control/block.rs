//! Bounded proposals. Each elementary step still needs its own admission decision.

use std::{ops::ControlFlow, sync::Arc, time::Duration};
use tokio::time::Instant;

use serde::{Deserialize, Serialize};

use super::{Action, ControlError, ControlValidation, Reason, ResultMsg, SessionState};
use crate::{desktop::MouseButton, models::Target, overlay::PreviewGeometry};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "BlockProposal")]
pub struct ActionBlock(BlockProposal);

/// The original array remains the wire format for unscheduled blocks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum BlockProposal {
    Immediate(Vec<ActionBlockStep>),
    Timed {
        steps: Vec<ActionBlockStep>,
        timing: Vec<StepTiming>,
    },
}

/// Both times are measured from the same monotonic block start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepTiming {
    #[serde(default)]
    pub offset_ms: u64,
    pub expiry_ms: u64,
}

#[derive(Clone, Copy)]
pub(super) struct StepWindow {
    pub due: Instant,
    pub expiry: Instant,
}

impl StepWindow {
    pub fn contains(self, now: Instant) -> bool {
        self.due <= now && now < self.expiry
    }
}

pub const MAX_WORKFLOW_STEPS: usize = 12;
pub const MAX_WORKFLOW_IMAGES: usize = 4;
pub const MAX_WORKFLOW_CHECKPOINTS: usize = MAX_WORKFLOW_IMAGES - 1;
pub const MAX_WORKFLOW_JPEG_BYTES: usize = 786_432;
pub const WORKFLOW_ENCODE_TIMEOUT: Duration = Duration::from_millis(100);
pub const MAX_WORKFLOW_BYTES: usize = 16_384;
pub const MAX_WORKFLOW_WAIT_MS: u64 = 1_000;
pub const MAX_WORKFLOW_TOTAL_WAIT_MS: u64 = 2_000;
pub const MAX_WORKFLOW_TEXT_SCALARS: usize = 256;
pub const MAX_WORKFLOW_CHORD_KEYS: usize = 8;
pub const MAX_WORKFLOW_CLICK_COUNT: u8 = 3;
pub const WORKFLOW_DEADLINE_SECS: u64 = 12;

pub type WorkflowStep = ActionBlockStep;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub steps: Vec<WorkflowStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoints: Vec<u8>,
}

impl ActionBlock {
    pub const MAX_STEPS: usize = 3;

    pub fn new(steps: Vec<ActionBlockStep>) -> Result<Self, ControlError> {
        Self::try_from(BlockProposal::Immediate(steps))
    }

    pub fn timed(
        steps: Vec<ActionBlockStep>,
        timing: Vec<StepTiming>,
    ) -> Result<Self, ControlError> {
        Self::try_from(BlockProposal::Timed { steps, timing })
    }

    pub fn timing(&self) -> Option<&[StepTiming]> {
        match &self.0 {
            BlockProposal::Immediate(_) => None,
            BlockProposal::Timed { timing, .. } => Some(timing),
        }
    }

    pub fn steps(&self) -> &[ActionBlockStep] {
        match &self.0 {
            BlockProposal::Immediate(steps) | BlockProposal::Timed { steps, .. } => steps,
        }
    }

    pub(crate) fn steps_mut(&mut self) -> &mut [ActionBlockStep] {
        match &mut self.0 {
            BlockProposal::Immediate(steps) | BlockProposal::Timed { steps, .. } => steps,
        }
    }

    pub fn into_steps(self) -> Vec<ActionBlockStep> {
        match self.0 {
            BlockProposal::Immediate(steps) | BlockProposal::Timed { steps, .. } => steps,
        }
    }
}

impl TryFrom<BlockProposal> for ActionBlock {
    type Error = ControlError;

    fn try_from(proposal: BlockProposal) -> Result<Self, Self::Error> {
        let block = Self(proposal);
        ControlValidation::action_block(&block)?;
        Ok(block)
    }
}

impl TryFrom<Vec<ActionBlockStep>> for ActionBlock {
    type Error = ControlError;

    fn try_from(steps: Vec<ActionBlockStep>) -> Result<Self, Self::Error> {
        Self::new(steps)
    }
}

fn default_mouse_button() -> MouseButton {
    MouseButton::Left
}

fn default_click_count() -> u8 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionBlockStep {
    Move {
        target: Target,
    },
    Click {
        target: Target,
        #[serde(default = "default_mouse_button")]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u8,
    },
    TypeText {
        text: String,
    },
    PressKey {
        chord: Vec<String>,
    },
    Scroll {
        target: Target,
        delta: i32,
    },
    Wait {
        ms: u64,
    },
}

impl From<ActionBlockStep> for Action {
    fn from(step: ActionBlockStep) -> Self {
        match step {
            ActionBlockStep::Move { target } => Self::Move { target },
            ActionBlockStep::Click {
                target,
                button,
                count,
            } => Self::Click {
                target,
                button,
                count,
            },
            ActionBlockStep::TypeText { text } => Self::Text(text),
            ActionBlockStep::PressKey { chord } => Self::Key { chord },
            ActionBlockStep::Scroll { target, delta } => Self::Scroll { target, delta },
            ActionBlockStep::Wait { ms } => Self::Wait(Duration::from_millis(ms)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum BlockOutcome {
    Planned {
        planned_steps: usize,
    },
    Completed {
        completed_steps: usize,
    },
    Aborted {
        completed_steps: usize,
        planned_steps: usize,
        state: SessionState,
        reason: Reason,
    },
}

/// Topology, deadlines and exclusions stay fixed across owned window changes.
#[derive(Clone)]
pub(super) struct WorkflowScope {
    pub deadline: Instant,
    pub binding: super::SurfaceBindingRef,
    pub topology: u64,
    pub layout: u64,
    pub window: crate::desktop::WindowIdentity,
    pub outer: crate::desktop::Rect,
    pub bounds: crate::desktop::Rect,
    pub monitors: Vec<crate::desktop::MonitorInfo>,
    pub excluded_apps: Vec<String>,
}

impl WorkflowScope {
    pub fn owns_popup(&self, next: &crate::desktop::WindowIdentity) -> bool {
        if next.id.trim().is_empty() || next.id == self.window.id {
            return false;
        }
        match (self.window.process_id, next.process_id) {
            (Some(owner), Some(pid)) => owner != 0 && owner == pid,
            (None, None) => {
                self.window
                    .app
                    .as_deref()
                    .is_some_and(|app| !app.trim().is_empty())
                    && self.window.app == next.app
            }
            _ => false,
        }
    }

    pub fn check_target(
        &self,
        target: &crate::desktop::TargetBinding,
    ) -> crate::desktop::CheckResult {
        let evidence = &target.evidence;
        if evidence.binding != self.binding
            || evidence.topology_revision != self.topology
            || evidence.layout_revision != self.layout
            || evidence.foreground.as_ref() != Some(&self.window)
            || evidence.geometry.map(|g| g.outer_bounds) != Some(self.outer)
        {
            return crate::desktop::CheckResult::Changed;
        }
        target.same_window()
    }
}

/// The owner holds exactly one cursor while an elementary job is in flight.
/// Removing it discards the tail. Each next step gets a new admission.
pub(super) struct BlockRun {
    pub proposal_id: u64,
    pub workflow: Option<Arc<WorkflowScope>>,
    pub rebound: bool,
    dry_run: bool,
    pub checkpoints: Vec<u8>,
    ordinal: u8,
    windows: Vec<StepWindow>,
    armed: bool,
    pub grant: Option<super::GrantOwner>,
    remaining: std::vec::IntoIter<ActionBlockStep>,
    observation_id: Option<u64>,
    total: usize,
    completed: usize,
    previews: Vec<super::PlanPreview>,
}

impl BlockRun {
    pub fn start(
        block: ActionBlock,
        observation_id: Option<u64>,
        proposal_id: u64,
        dry_run: bool,
    ) -> (Self, super::Update) {
        let start = Instant::now();
        let windows = block
            .timing()
            .unwrap_or_default()
            .iter()
            .map(|step| StepWindow {
                due: start + Duration::from_millis(step.offset_ms),
                expiry: start + Duration::from_millis(step.expiry_ms),
            })
            .collect();
        let (mut run, first) =
            Self::from_steps(block.into_steps(), observation_id, proposal_id, dry_run);
        run.windows = windows;
        (run, first)
    }

    /// Owner calls this only for a canonical, validated ExternalAction::Workflow.
    pub fn workflow(
        workflow: Workflow,
        observation_id: u64,
        proposal_id: u64,
        scope: WorkflowScope,
        dry_run: bool,
    ) -> (Self, super::Update) {
        let (mut run, first) =
            Self::from_steps(workflow.steps, Some(observation_id), proposal_id, dry_run);
        run.workflow = Some(Arc::new(scope));
        run.checkpoints = workflow.checkpoints;
        (run, first)
    }

    fn from_steps(
        steps: Vec<ActionBlockStep>,
        observation_id: Option<u64>,
        proposal_id: u64,
        dry_run: bool,
    ) -> (Self, super::Update) {
        let mut remaining = steps.into_iter();
        let total = remaining.len();
        let first = remaining.next().expect("validated nonempty block");
        (
            Self {
                proposal_id,
                workflow: None,
                rebound: false,
                dry_run,
                checkpoints: Vec::new(),
                ordinal: 0,
                windows: Vec::new(),
                armed: false,
                grant: None,
                remaining,
                observation_id,
                total,
                completed: 0,
                previews: Vec::new(),
            },
            super::Update::Ready(first.into()),
        )
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn window(&self) -> Option<StepWindow> {
        self.windows.get(usize::from(self.ordinal)).copied()
    }

    pub fn arm(&mut self) -> Option<StepWindow> {
        if self.armed || self.dry_run {
            return None;
        }
        let window = self.window()?;
        self.armed = true;
        Some(window)
    }

    pub fn checkpoint(&self) -> Option<u8> {
        let ordinal = self.ordinal + 1;
        self.checkpoints.contains(&ordinal).then_some(ordinal)
    }

    pub fn last_step(&self) -> bool {
        self.remaining.len() == 0
    }

    pub fn index(&self) -> u8 {
        self.ordinal
    }

    pub fn observation_id(&self) -> Option<u64> {
        self.observation_id
    }

    pub fn next(&mut self) -> Option<super::Update> {
        let step = self.remaining.next()?;
        self.ordinal += 1;
        self.armed = false;
        Some(super::Update::Ready(step.into()))
    }

    pub fn preview(
        &mut self,
        preview: Option<super::PlanPreview>,
        monitors: &[crate::desktop::MonitorInfo],
    ) {
        if let Some(mut preview) = preview {
            // Draw a path between successive spatial steps without adding a
            // badge for the connector or renumbering intervening waits/keys.
            if let Some(last) = self.previews.last()
                && let PreviewGeometry::Target(target) = preview.geometry
            {
                let from = match last.geometry {
                    PreviewGeometry::Target(previous) => previous.point,
                    PreviewGeometry::Drag { to, .. } => to,
                };
                let to = target.point;
                if from != to
                    && (monitors.is_empty()
                        || monitors.iter().any(|m| {
                            m.bounds.contains(from.0, from.1) && m.bounds.contains(to.0, to.1)
                        }))
                {
                    preview.geometry = PreviewGeometry::Drag { from, to };
                }
            }
            preview.step_index = std::num::NonZeroUsize::new(usize::from(self.ordinal) + 1);
            self.previews.push(preview);
        }
    }

    pub fn take_previews(&mut self) -> Vec<super::PlanPreview> {
        std::mem::take(&mut self.previews)
    }

    pub fn discard_tail(&mut self) {
        self.remaining = Default::default();
        self.checkpoints.clear();
    }

    pub fn abort(&self, state: SessionState, reason: Reason) -> ResultMsg {
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: self.completed,
            planned_steps: self.total - self.completed,
            state,
            reason,
        })
    }

    pub fn advance(
        &mut self,
        result: Result<ResultMsg, ControlError>,
        state: SessionState,
    ) -> ControlFlow<ResultMsg, super::Update> {
        let outcome = self.settle(result, state);
        if outcome.is_break() {
            self.discard_tail();
        }
        outcome
    }

    fn settle(
        &mut self,
        result: Result<ResultMsg, ControlError>,
        state: SessionState,
    ) -> ControlFlow<ResultMsg, super::Update> {
        match result {
            Ok(ResultMsg::Planned { .. }) => {
                return ControlFlow::Break(ResultMsg::Block(BlockOutcome::Planned {
                    planned_steps: self.total,
                }));
            }
            // Partial or uncertain dispatch is rejected by the Owner before
            // advancing. A complete dispatch with missing verification still
            // counts once. The next step must acquire fresh evidence.
            Ok(ResultMsg::Executed { .. } | ResultMsg::AppliedUnverified { .. }) => {
                self.completed += 1
            }
            Ok(ResultMsg::Verified(evidence)) => {
                self.completed += 1;
                match evidence.verdict {
                    crate::models::Verdict::Confirmed { .. } => {}
                    crate::models::Verdict::Contradicted { reason }
                    | crate::models::Verdict::Uncertain { reason } => {
                        return ControlFlow::Break(self.abort(state, reason));
                    }
                }
            }
            Ok(ResultMsg::Failed(reason) | ResultMsg::Nack { reason, .. }) => {
                return ControlFlow::Break(self.abort(state, reason));
            }
            Err(error) => return ControlFlow::Break(self.abort(state, error.to_string())),
            Ok(ResultMsg::Block(_) | ResultMsg::StillExported { .. }) => {
                unreachable!("invalid elementary result")
            }
        }
        if state == SessionState::Paused {
            return ControlFlow::Break(self.abort(state, "Session paused".into()));
        }
        if self.completed == self.total {
            return ControlFlow::Break(ResultMsg::Block(BlockOutcome::Completed {
                completed_steps: self.completed,
            }));
        }
        match self.next() {
            Some(next) => ControlFlow::Continue(next),
            None => ControlFlow::Break(self.abort(state, "Remaining steps cancelled".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{ControlConfig, Envelope, GrantOwner, Update, start_control};
    use crate::models::routing::{RoutingConfig, build_models};

    fn timing(offset_ms: u64, expiry_ms: u64) -> StepTiming {
        StepTiming {
            offset_ms,
            expiry_ms,
        }
    }

    fn wait(ms: u64) -> ActionBlockStep {
        ActionBlockStep::Wait { ms }
    }

    #[test]
    fn complete_unverified_input_advances_once_and_allows_later_verified_completion() {
        let steps = vec![
            ActionBlockStep::PressKey {
                chord: vec!["Ctrl".into(), "a".into()],
            },
            ActionBlockStep::TypeText {
                text: "sample".into(),
            },
            ActionBlockStep::PressKey {
                chord: vec!["Enter".into()],
            },
        ];
        let (mut run, _) = BlockRun::start(ActionBlock::new(steps).unwrap(), Some(1), 1, false);
        let receipt = crate::desktop::Receipt {
            observation_id: 1,
            started_at: Instant::now(),
            completed_at: Instant::now(),
        };
        for ordinal in [1, 2] {
            let next = run.advance(
                Ok(ResultMsg::AppliedUnverified {
                    receipt,
                    reason: "No visible change".into(),
                }),
                SessionState::Running,
            );
            assert!(next.is_continue());
            assert_eq!(run.index(), ordinal);
        }
        let verified = ResultMsg::Verified(crate::control::Evidence {
            observation_id: 3,
            elapsed: Duration::ZERO,
            verdict: crate::models::Verdict::Confirmed {
                reason: "Submitted".into(),
            },
        });
        assert!(matches!(
            run.advance(Ok(verified), SessionState::Running),
            ControlFlow::Break(ResultMsg::Block(BlockOutcome::Completed {
                completed_steps: 3
            }))
        ));
    }

    #[test]
    fn validates_the_entire_schedule_and_preserves_legacy_arrays() {
        for (steps, times) in [
            (vec![], vec![]),
            (vec![wait(1); 4], vec![timing(0, 100); 4]),
            (vec![wait(1); 2], vec![timing(0, 100)]),
            (vec![wait(1); 2], vec![timing(4, 100), timing(3, 100)]),
            (vec![wait(1); 2], vec![timing(0, 100), timing(10, 10)]),
            (vec![wait(1)], vec![timing(0, u64::MAX)]),
            (
                vec![
                    wait(1),
                    ActionBlockStep::TypeText {
                        text: String::new(),
                    },
                ],
                vec![timing(0, 100); 2],
            ),
        ] {
            assert!(ActionBlock::timed(steps, times).is_err());
        }
        let bare = serde_json::json!([{"wait":{"ms":1}}]);
        assert_eq!(
            serde_json::to_value(ActionBlock::new(vec![wait(1)]).unwrap()).unwrap(),
            bare
        );
        let mut proposal = serde_json::json!({"steps":bare, "timing":[{"expiry_ms":50}]});
        let block: ActionBlock = serde_json::from_value(proposal.clone()).unwrap();
        assert_eq!(block.timing().unwrap(), &[timing(0, 50)]);
        for key in ["loop", "branch", "stream"] {
            proposal[key] = true.into();
            assert!(serde_json::from_value::<ActionBlock>(proposal.clone()).is_err());
            proposal.as_object_mut().unwrap().remove(key);
        }
        assert!(serde_json::from_str::<ActionBlock>("[{\"wait\":{\"ms\":0}}").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn absolute_windows_are_half_open_and_cannot_restart_the_schedule() {
        let start = Instant::now();
        let block = ActionBlock::timed(
            vec![wait(0); 3],
            vec![timing(0, 20), timing(40, 60), timing(80, 100)],
        )
        .unwrap();
        let (mut run, _) = BlockRun::start(block, None, 1, false);
        assert!(run.arm().unwrap().contains(start));
        assert!(run.arm().is_none());
        run.next().unwrap();
        let window = run.arm().unwrap();
        assert!(!window.contains(start + Duration::from_millis(39)));
        assert!(window.contains(start + Duration::from_millis(40)));
        assert!(!window.contains(start + Duration::from_millis(60)));
        run.discard_tail();
        assert!(run.next().is_none());
        assert!(run.arm().is_none());
        assert_eq!(run.window().unwrap().expiry, window.expiry);
    }

    async fn session() -> (
        super::super::ControlHandle,
        Arc<crate::desktop::FakeDesktop>,
        Envelope,
    ) {
        let desktop = Arc::new(crate::desktop::FakeDesktop::new());
        let control = start_control(
            ControlConfig {
                ..Default::default()
            },
            desktop.clone(),
            Arc::new(crate::overlay::FakeOverlay::new()),
            None,
            build_models(&RoutingConfig::default()).unwrap(),
        )
        .await
        .unwrap();
        let status = control.status().await.unwrap();
        let envelope = Envelope {
            session_id: status.session_id,
            generation_id: status.generation_id,
            scene_revision: status.scene_revision,
            command_id: "timed".into(),
            seq: status.next_seq,
            observation_id: status.observation_id,
        };
        (control, desktop, envelope)
    }

    fn movement(x: f64) -> ActionBlockStep {
        ActionBlockStep::Move {
            target: Target::Point(crate::desktop::NormPoint { x, y: 0.5 }),
        }
    }

    #[tokio::test]
    async fn admitted_input_waits_for_its_offset_and_rechecks_the_live_target() {
        let (control, desktop, envelope) = session().await;
        let started = Instant::now();
        let block = ActionBlock::timed(
            vec![movement(0.2), movement(0.3)],
            vec![timing(20, 3000), timing(150, 3000)],
        )
        .unwrap();
        let submit = control.submit_with_owner(GrantOwner::Mcp, envelope, Update::Block(block));
        let drift = async {
            while desktop.recorded().is_empty() {
                tokio::task::yield_now().await;
            }
            assert!(started.elapsed() >= Duration::from_millis(20));
            desktop.inject_physical(crate::desktop::InputKind::Motion { dx: 20., dy: 0. });
            desktop.set_active_window(None);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(submit, drift)
        })
        .await
        .unwrap();
        let result = result.unwrap();
        assert!(
            matches!(
                result,
                ResultMsg::Block(BlockOutcome::Aborted {
                    completed_steps: 1,
                    planned_steps: 1,
                    ..
                })
            ),
            "{result:?}"
        );
        assert_eq!(desktop.recorded().len(), 1);
        assert_eq!(control.status().await.unwrap().pause_cause, None);
        control.stop().await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_interrupts_the_offset_wait_without_dispatch() {
        let (control, desktop, envelope) = session().await;
        let block = ActionBlock::timed(vec![movement(0.5)], vec![timing(5000, 6000)]).unwrap();
        let submit = control.submit_with_owner(GrantOwner::Mcp, envelope, Update::Block(block));
        let pause = async {
            while control.status().await.unwrap().grant_owner.is_none() {
                tokio::task::yield_now().await;
            }
            control.pause().await.unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(submit, pause)
        })
        .await
        .unwrap();
        assert!(matches!(
            result,
            Ok(ResultMsg::Block(BlockOutcome::Aborted {
                completed_steps: 0,
                planned_steps: 1,
                ..
            }))
        ));
        assert!(desktop.recorded().is_empty());
        control.stop().await.unwrap();
    }

    #[tokio::test]
    async fn owner_drops_late_step_and_tail_without_catch_up() {
        let (control, desktop, envelope) = session().await;
        let block = ActionBlock::timed(
            vec![
                wait(65),
                wait(0),
                ActionBlockStep::TypeText {
                    text: "late".into(),
                },
            ],
            vec![timing(0, 1000), timing(40, 60), timing(80, 1000)],
        )
        .unwrap();
        let result = control
            .submit_with_owner(GrantOwner::Mcp, envelope, Update::Block(block))
            .await
            .unwrap();
        assert!(
            matches!(
                result,
                ResultMsg::Block(BlockOutcome::Aborted {
                    completed_steps: 1,
                    planned_steps: 2,
                    ..
                })
            ),
            "{result:?}"
        );
        assert!(desktop.recorded().is_empty());
        assert!(control.status().await.unwrap().grant_owner.is_none());
        control.stop().await.unwrap();
    }
}
