//! Negotiated operations on IPC v2. Registration outlives a short-lived request.
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::{HostError, ObserveResult, ReviewId, SubmitOptions, SubmitReply};
use crate::{
    control::{
        Envelope, HoldSpec, PauseCause, ProposalOrigin, RefusalCode, SessionState, StepRef, Update,
    },
    decimal,
    desktop::{
        CoordinateSpace, NormPoint, ObservationRef, ObservationViewport, Rect, SemanticSnapshot,
        ViewRegion,
    },
    overlay::OverlayShape,
    session_events::SessionEvent,
    surface::{GestureSet, SurfaceKind, frame::FrameFormats},
};

/// Preserve the IPC v2 status map for clients that expect the legacy fields.
#[derive(Serialize, Deserialize)]
pub(crate) struct HandoffV2 {
    review_policy: String,
    app_scope: crate::control::AppScope,
    require_verified_non_protected_entry: bool,
    local_resume_required: bool,
    handoff_ready: Option<bool>,
}

impl From<crate::control::HandoffStatus> for HandoffV2 {
    fn from(status: crate::control::HandoffStatus) -> Self {
        Self {
            review_policy: "unattended".into(),
            app_scope: status.app_scope,
            require_verified_non_protected_entry: false,
            local_resume_required: status.local_resume_required,
            handoff_ready: status.handoff_ready,
        }
    }
}

impl From<HandoffV2> for crate::control::HandoffStatus {
    fn from(wire: HandoffV2) -> Self {
        Self {
            app_scope: wire.app_scope,
            local_resume_required: wire.local_resume_required,
            handoff_ready: wire.handoff_ready,
        }
    }
}

mod canonical;
mod registry;
mod requests;

pub use registry::{ExternalRegistry, ExternalRoute};
pub use requests::{MAX_REQUEST_BYTES, MAX_REQUEST_RECORDS, RequestKey};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClientId(pub uuid::Uuid);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestId(#[serde(with = "decimal")] pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandDestination {
    LocalBrain,
    AgentShell,
    External(ClientId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalTurnState {
    Working,
    Executing,
    Reviewing(ReviewId),
    Finished,
    Cancelled,
}

/// Coordination only. Grants and approvals stay with Owner.
#[derive(Clone, Debug)]
pub struct ExternalTurn {
    pub id: u64,
    pub client: ClientId,
    pub origin: ProposalOrigin,
    pub state: ExternalTurnState,
    pub last_activity: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceCapabilities {
    pub kind: SurfaceKind,
    #[serde(with = "decimal")]
    pub binding_generation: u64,
    pub gestures: GestureSet,
    /// Zero when Hold and priority Release are unavailable.
    pub max_hold_ms: u16,
    pub frame_formats: FrameFormats,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<ViewRegion>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostOperations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility_revision: Option<u64>,
    pub observe: bool,
    pub semantic_only: bool,
    pub crop: bool,
    pub annotate: bool,
    pub act: bool,
    pub release: bool,
    pub wait: bool,
    pub verify: bool,
    pub get_result: bool,
    pub external_turn: bool,
    pub take_command: bool,
    pub companion: bool,
    pub read_session_events: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workflow_v1: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub desktop_post_v1: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review_receipt_v1: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    pub instance_id: uuid::Uuid,
    pub surface: SurfaceCapabilities,
    pub operations: HostOperations,
    pub intervention: bool,
    pub confirmation: bool,
    pub preflight: bool,
    pub client_scope: ClientId,
    pub action_admission: bool,
    pub text_entry: bool,
    #[serde(rename = "review", default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<crate::control::HandoffStatus>,
}

impl HostCapabilities {
    /// Negotiate down from the Owner's effective operations and bound surface.
    pub fn for_client(&self, client: ClientId) -> Self {
        let mut caps = self.clone();
        caps.client_scope = client;
        let surface = &mut caps.surface;
        caps.operations.semantic_only &=
            caps.operations.observe && surface.kind == SurfaceKind::Native;
        if surface.kind == SurfaceKind::ExternalCapture {
            surface.gestures = GestureSet::default();
            caps.operations.act = false;
            caps.operations.release = false;
            caps.action_admission = false;
        }
        caps.operations.workflow_v1 &= caps.operations.act && surface.kind == SurfaceKind::Native;
        caps.operations.desktop_post_v1 &= caps.operations.act;
        caps.operations.review_receipt_v1 &= caps.operations.act;
        if surface.kind != SurfaceKind::Native {
            caps.text_entry &= surface.gestures.text;
            surface.gestures.text = caps.text_entry;
        }
        surface.gestures.hold &=
            caps.operations.act && caps.operations.release && surface.max_hold_ms != 0;
        surface.max_hold_ms = if surface.gestures.hold {
            surface.max_hold_ms.min(crate::config::HARD_MAX_HOLD_MS)
        } else {
            0
        };
        caps
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointerHint {
    pub source: ObservationRef,
    pub display_id: String,
    pub bounds: Rect,
    #[serde(with = "decimal")]
    pub topology_revision: u64,
    pub point: NormPoint,
    /// Relative to local receipt, independent of the companion's clock.
    pub ttl_ms: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CompanionSignal {
    RequestStatus,
    Pause,
    Stop,
    SubmitPrompt { text: String },
    VoiceGateHint { open: bool },
    PointerHint(PointerHint),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondaryStatus {
    pub state: SessionState,
    pub pause_cause: Option<PauseCause>,
    #[serde(default, skip_serializing_if = "crate::control::is_false")]
    pub error_pause: bool,
    pub active: bool,
    pub recording: bool,
    pub microphone_active: bool,
    pub pending_review: bool,
    #[serde(rename = "review", default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<crate::control::HandoffStatus>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalAction {
    Update(Update),
    Hold(HoldSpec),
    Workflow(Box<crate::control::Workflow>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActRequest {
    pub observation: ObservationRef,
    #[serde(default)]
    pub coordinates: CoordinateSpace,
    pub action: ExternalAction,
    #[serde(default)]
    pub options: SubmitOptions,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnotationRequest {
    pub observation: ObservationRef,
    #[serde(default)]
    pub coordinates: CoordinateSpace,
    pub changes: Vec<OverlayShape>,
}

fn include_image_default() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalRequest {
    ReleaseAll,
    RegisterClient,
    Capabilities {
        client: ClientId,
    },
    BindShell {
        client: ClientId,
        run_id: uuid::Uuid,
        session_id: String,
        instance_id: uuid::Uuid,
        surface: crate::surface::SurfaceBindingRef,
    },
    RetireClient {
        client: ClientId,
    },
    BeginTurn {
        client: ClientId,
        request_id: RequestId,
    },
    TakeCommand {
        client: ClientId,
        request_id: RequestId,
    },
    Observe {
        client: ClientId,
        #[serde(default = "include_image_default")]
        include_image: bool,
        monitor_id: Option<String>,
        roi: Option<Rect>,
        max_size: Option<(u32, u32)>,
        #[serde(default, with = "decimal::optional")]
        since_observation_id: Option<u64>,
        #[serde(default, skip_serializing_if = "crate::control::is_false")]
        full_desktop: bool,
    },
    Crop {
        client: ClientId,
        source: ObservationRef,
        roi: Rect,
        max_size: Option<(u32, u32)>,
    },
    Annotate {
        client: ClientId,
        request_id: RequestId,
        annotation: AnnotationRequest,
    },
    Act {
        client: ClientId,
        request_id: RequestId,
        action: ActRequest,
    },
    LegacySubmit {
        client: ClientId,
        envelope: Envelope,
        update: Update,
        options: SubmitOptions,
    },
    Release {
        client: ClientId,
        request_id: RequestId,
        step: StepRef,
    },
    Wait {
        client: ClientId,
        duration_ms: u32,
    },
    Verify {
        client: ClientId,
        step: StepRef,
    },
    GetResult {
        client: ClientId,
        request_id: RequestId,
    },
    Finish {
        client: ClientId,
        request_id: RequestId,
        #[serde(with = "decimal")]
        turn_id: u64,
    },
    Companion {
        client: ClientId,
        #[serde(with = "decimal")]
        sequence: u64,
        signal: CompanionSignal,
    },
    ReadSessionEvents {
        client: ClientId,
        #[serde(with = "decimal")]
        after: u64,
    },
}

impl ExternalRequest {
    pub(crate) fn required_extensions(&self) -> Option<(ClientId, bool, bool)> {
        let (client, workflow, post) = match self {
            Self::Act { client, action, .. } => match &action.action {
                ExternalAction::Workflow(_) => (*client, true, action.options.return_observation),
                ExternalAction::Update(update) => {
                    (*client, false, action.options.extended_post(update))
                }
                _ => return None,
            },
            Self::LegacySubmit {
                client,
                options,
                update,
                ..
            } => (*client, false, options.extended_post(update)),
            _ => return None,
        };
        (workflow || post).then_some((client, workflow, post))
    }

    /// Validate before selecting either the local or attached observation path.
    pub fn validate_selectors(&self) -> Result<(), HostError> {
        if let Self::Observe {
            include_image,
            monitor_id,
            roi,
            max_size,
            since_observation_id,
            full_desktop,
            ..
        } = self
        {
            if !include_image
                && (monitor_id.is_some()
                    || roi.is_some()
                    || max_size.is_some()
                    || since_observation_id.is_some()
                    || *full_desktop)
            {
                return Err(HostError::Invalid(
                    "image selectors require include_image=true".into(),
                ));
            }
            if *full_desktop && monitor_id.is_some() {
                return Err(HostError::Invalid(
                    "full_desktop cannot be combined with monitor_id".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Owner compares normalized values within the instance, Session, client and Turn.
/// BeginTurn is reserved before a Turn exists.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalMutation {
    BeginTurn,
    TakeCommand,
    Annotate(AnnotationRequest),
    Act(ActRequest),
    LegacySubmit {
        envelope: Envelope,
        update: Update,
        options: SubmitOptions,
    },
    Release(StepRef),
    Finish {
        turn_id: u64,
    },
}

pub struct RequestRecord {
    pub request_id: RequestKey,
    /// Erased when a shell retires, leaving only the outcome and its identity.
    pub canonical: Option<CanonicalMutation>,
    pub state: RequestState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestState {
    Pending,
    InFlight(StepRef),
    Begun(ProposalOrigin),
    Command(Option<String>),
    Submitted(Box<SubmitReply>),
    Completed,
    Refused(RefusalCode),
}

impl RequestState {
    pub(crate) fn is_pending(&self) -> bool {
        match self {
            Self::Pending | Self::InFlight(_) => true,
            Self::Submitted(reply) => {
                matches!(reply.outcome, super::SubmissionOutcome::Reviewing(_))
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalReply {
    Registered(HostCapabilities),
    Image {
        result: ObserveResult,
        viewport: ObservationViewport,
    },
    Semantic(SemanticSnapshot),
    Result(RequestState),
    Workflow {
        reply: Box<SubmitReply>,
        checkpoints: Vec<(u8, super::HostObservation)>,
    },
    Status(SecondaryStatus),
    Events(Vec<SessionEvent>),
    Acknowledged,
}

pub(crate) fn crop_guidance(workflow: bool) -> &'static str {
    if workflow {
        "After a crop, workflows require a full uncropped view. Call desktop_observe without roi first, even when return_observation is false. Another crop cannot supply the full view."
    } else {
        "After a crop, call desktop_observe without roi for a full uncropped view before keeping return_observation=true. For a cropped follow-up, omit return_observation and call desktop_observe with roi after the action."
    }
}

impl SubmitReply {
    pub(crate) fn check_post_image(&mut self, requested: bool) {
        use super::SubmissionOutcome;
        use crate::control::BlockOutcome;
        if requested
            && self.observation.is_none()
            && matches!(
                self.outcome,
                SubmissionOutcome::Applied { .. }
                    | SubmissionOutcome::Block(
                        BlockOutcome::Completed { .. } | BlockOutcome::Aborted { .. }
                    )
            )
        {
            self.observation_error = Some(super::ObservationError {
                code: "observation_unavailable".into(),
                message: "Post-action observation unavailable. Call desktop_observe again without repeating the action.".into(),
                retryable: false,
            });
        }
    }
}

impl ExternalReply {
    /// Do not let an invalid optional image set erase a landed receipt.
    pub(crate) fn check_workflow_images(&mut self) {
        use crate::control::{BlockOutcome, block::*};
        let Self::Workflow { reply, checkpoints } = self else {
            return;
        };
        let completed = match reply.outcome {
            super::SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps }) => {
                completed_steps
            }
            super::SubmissionOutcome::Block(BlockOutcome::Aborted { .. }) => 0,
            _ => {
                checkpoints.clear();
                reply.observation = None;
                return;
            }
        };
        let duplicate = reply.observation.as_ref().is_some_and(|frame| {
            checkpoints
                .iter()
                .any(|(_, check)| check.observation_id == frame.observation_id)
        });
        let mut previous = 0;
        if checkpoints.len() > MAX_WORKFLOW_CHECKPOINTS
            || checkpoints.iter().any(|(ordinal, frame)| {
                let invalid = *ordinal <= previous
                    || usize::from(*ordinal) >= completed
                    || frame.image.len() > MAX_WORKFLOW_JPEG_BYTES;
                previous = *ordinal;
                invalid
            })
        {
            checkpoints.clear();
        }
        if reply.observation.as_ref().is_some_and(|frame| {
            duplicate || frame.image.is_empty() || frame.image.len() > MAX_WORKFLOW_JPEG_BYTES
        }) {
            reply.observation = None;
            reply.check_post_image(true);
        }
    }
}

pub trait ExternalHost: Send + Sync {
    fn request(&self, request: ExternalRequest) -> BoxFuture<'_, Result<ExternalReply, HostError>>;
}

#[cfg(test)]
mod registry_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_false_selects_semantic_only() {
        let client = ClientId(uuid::Uuid::nil());
        let mut body = serde_json::json!({"observe": {"client": client}});
        for expected in [true, false] {
            let request: ExternalRequest = serde_json::from_value(body.clone()).unwrap();
            assert!(
                matches!(request, ExternalRequest::Observe { include_image, .. } if include_image == expected)
            );
            body["observe"]["include_image"] = false.into();
        }
    }
}
