//! Foreground agent transport contracts. A run owns one process and one prompt.
mod acp;
mod command;
mod ndjson;
mod session;
#[cfg(test)]
mod tests;
mod text;

use crate::{
    config::{ShellProfile, shell::TextInput},
    connect::descriptor::ShellTransport,
    control::{ProposalOrigin, SurfaceBindingRef},
    models::{CapabilityRole, ExchangeKind, ResolvedRoute},
};
pub(crate) use session::run;
use std::{
    ffi::OsString,
    path::PathBuf,
    process::ExitStatus as ProcessExit,
    sync::atomic::{AtomicU8, Ordering},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellRoute {
    #[default]
    Native,
    Relay,
}

/// Definitive refusals issued before a shell invocation starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ShellRouteError {
    #[error("This shell does not support model relay.")]
    Unsupported,
    #[error("Choose a model profile for shell relay.")]
    Unconfigured,
    #[error(
        "This backend runs a continuous realtime session. Run it directly in DeskDive's native mode, or choose a turn-based HTTP model profile for shell relay."
    )]
    RequiresTurnHttp,
    #[error("This shell and model profile use incompatible request formats.")]
    UnsupportedDialect,
    #[error("Set up the credentials for the shell relay model profile.")]
    MissingCredential,
}

impl ShellRouteError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unsupported => "shell_relay_unsupported",
            Self::Unconfigured => "shell_relay_unconfigured",
            Self::RequiresTurnHttp => "shell_relay_requires_turn_http",
            Self::UnsupportedDialect => "shell_relay_unsupported_dialect",
            Self::MissingCredential => "shell_relay_missing_credential",
        }
    }
}

/// An invocation's resolved Brain route. Only shell validation may issue a plan.
#[derive(Clone, PartialEq, Eq)]
pub struct ValidatedRelayPlan(ResolvedRoute);

impl ValidatedRelayPlan {
    /// The caller checks shell support, dialect compatibility and credentials.
    pub(crate) fn new(route: ResolvedRoute) -> Result<Self, ShellRouteError> {
        if route.role != CapabilityRole::Brain {
            return Err(ShellRouteError::Unsupported);
        }
        if !route.protocol.supports_turn_http_relay() {
            return Err(match route.protocol.exchange_kind() {
                ExchangeKind::Interactive => ShellRouteError::RequiresTurnHttp,
                ExchangeKind::Bounded => ShellRouteError::UnsupportedDialect,
            });
        }
        Ok(Self(route))
    }

    pub(crate) fn route(&self) -> &ResolvedRoute {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Completion {
    Starting,
    Negotiating,
    Prompting,
    TerminalSeen,
    Settled,
    Cancelled,
    Failed,
}

/// One supervisor and its transport share the terminal decision for a single run.
#[derive(Default)]
pub struct ShellCompletion(AtomicU8);

impl ShellCompletion {
    pub fn load(&self) -> Completion {
        use Completion::*;
        [
            Starting,
            Negotiating,
            Prompting,
            TerminalSeen,
            Settled,
            Cancelled,
            Failed,
        ][self.0.load(Ordering::Acquire) as usize]
    }

    /// Only success requires a protocol terminal. Cancellation and failure can end setup.
    #[must_use]
    pub fn transition(&self, from: Completion, to: Completion) -> bool {
        use Completion::*;
        matches!(
            (from, to),
            (Starting, Negotiating)
                | (Negotiating, Prompting)
                | (Prompting, TerminalSeen)
                | (TerminalSeen, Settled)
                | (
                    Starting | Negotiating | Prompting | TerminalSeen,
                    Cancelled | Failed
                )
        ) && self
            .0
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ShellProfileId(pub String);
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ResumeHandle(pub String);

pub(crate) struct ShellRun {
    pub profile: ShellProfileId,
    pub origin: ProposalOrigin,
    pub surface: SurfaceBindingRef,
    pub run_id: Uuid,
    pub end_turn: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub cwd: PathBuf,
    pub prompt: String,
    pub resume: Option<ResumeHandle>,
    pub mcp: Option<McpBinding>,
}

pub(crate) struct McpBinding {
    pub executable: PathBuf,
    pub endpoint: PathBuf,
    pub instance_nonce: Uuid,
    pub session_id: String,
    pub run_id: Uuid,
}

pub(crate) struct SpawnSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    pub transport: ShellTransport,
}

pub(crate) enum WireInput<'a> {
    Started,
    Record(&'a [u8]),
    McpBound,
    Exited(ProcessExit),
    Cancel,
}

pub(crate) enum ShellEffect {
    Write(Vec<u8>),
    CloseStdin,
    Status(ShellPhase),
    TextDelta(String),
    Complete(ShellReply),
    Fail(ShellFailure),
}

pub(crate) trait ShellDriver: Send {
    fn prepare(&mut self, run: &ShellRun) -> Result<SpawnSpec, ShellError>;
    fn advance(
        &mut self,
        input: WireInput<'_>,
        emit: &mut dyn FnMut(ShellEffect),
    ) -> Result<(), ShellError>;
}

enum Driver {
    New(ShellProfile),
    Acp(acp::Acp),
    Ndjson(ndjson::Ndjson),
    Text(text::Text),
}

impl ShellDriver for Driver {
    fn prepare(&mut self, run: &ShellRun) -> Result<SpawnSpec, ShellError> {
        use ShellFailure::*;
        let Self::New(profile) = self else {
            return Err(ShellProtocolError.into());
        };
        if run.profile.0.is_empty() || run.surface.binding_generation == 0 || run.run_id.is_nil() {
            return Err(ShellAttachFailed.into());
        }
        let mut private = None;
        let descriptor = profile.descriptor().map_err(|_| ShellProtocolUnsupported)?;
        let spec = command::prepare(profile, &descriptor, run, &mut private)?;
        *self = match spec.transport {
            ShellTransport::AcpStdio => Self::Acp(acp::Acp::new(
                profile.kind,
                descriptor.attachment_timing,
                run,
                &spec.cwd,
            )?),
            ShellTransport::Ndjson => Self::Ndjson(ndjson::Ndjson::new(profile.kind, run, private)),
            ShellTransport::Text => {
                if run.resume.is_some() {
                    return Err(ShellResumeUnavailable.into());
                }
                Self::Text(text::Text(
                    (profile.input != Some(TextInput::Argument))
                        .then(|| run.prompt.as_bytes().to_vec()),
                ))
            }
        };
        Ok(spec)
    }

    fn advance(
        &mut self,
        input: WireInput<'_>,
        emit: &mut dyn FnMut(ShellEffect),
    ) -> Result<(), ShellError> {
        match self {
            Self::New(_) => Err(ShellFailure::ShellProtocolError.into()),
            Self::Acp(driver) => driver.advance(input, emit),
            Self::Ndjson(driver) => driver.advance(input, emit),
            Self::Text(driver) => driver.advance(input, emit),
        }
    }
}

fn line(frame: serde_json::Value) -> ShellEffect {
    let mut bytes = frame.to_string().into_bytes();
    bytes.push(b'\n');
    ShellEffect::Write(bytes)
}

fn login_required(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    [
        "login required",
        "not logged in",
        "authentication required",
        "please log in",
        "please sign in",
        "oauth refresh failed",
        "failed to refresh oauth",
        "oauth token refresh failed",
    ]
    .iter()
    .any(|e| text.contains(e))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShellPhase {
    Idle,
    Starting,
    Initializing,
    Opening,
    Resuming,
    Loading,
    Prompting,
    Settling,
}

impl ShellPhase {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Initializing => "initializing",
            Self::Opening => "opening",
            Self::Resuming => "resuming",
            Self::Loading => "loading",
            Self::Prompting => "prompting",
            Self::Settling => "settling",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AttachmentState {
    NotRequired,
    PendingAttach,
    Bound,
    Failed,
    TimedOut,
    Retired,
}

impl AttachmentState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NotRequired => "not_required",
            Self::PendingAttach => "pending_attach",
            Self::Bound => "bound",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Retired => "retired",
        }
    }
}

pub(crate) struct ShellReply {
    pub text: String,
    pub resume: Option<ResumeHandle>,
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShellFailure {
    ShellNotFound,
    ShellLoginRequired,
    ShellMcpMissing,
    ShellAttachFailed,
    ShellBusy,
    ShellTimeout,
    ShellResumeUnavailable,
    ShellResumeLimit,
    ShellProtocolUnsupported,
    ShellProtocolError,
    ShellApprovalRequired,
    ShellExited,
    ShellInterrupted,
}

impl ShellFailure {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::ShellNotFound => "shell_not_found",
            Self::ShellLoginRequired => "shell_login_required",
            Self::ShellMcpMissing => "shell_mcp_missing",
            Self::ShellAttachFailed => "shell_attach_failed",
            Self::ShellBusy => "shell_busy",
            Self::ShellTimeout => "shell_timeout",
            Self::ShellResumeUnavailable => "shell_resume_unavailable",
            Self::ShellResumeLimit => "shell_resume_limit",
            Self::ShellProtocolUnsupported => "shell_protocol_unsupported",
            Self::ShellProtocolError => "shell_protocol_error",
            Self::ShellApprovalRequired => "shell_approval_required",
            Self::ShellExited => "shell_exited",
            Self::ShellInterrupted => "shell_interrupted",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0:?}")]
pub(crate) struct ShellError(pub ShellFailure);

impl From<ShellFailure> for ShellError {
    fn from(value: ShellFailure) -> Self {
        Self(value)
    }
}

macro_rules! redacted {
    ($($ty:ty),+ $(,)?) => {$(
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($ty)).finish_non_exhaustive()
            }
        }
    )+};
}

redacted!(
    ValidatedRelayPlan,
    ShellProfileId,
    ResumeHandle,
    ShellRun,
    McpBinding,
    SpawnSpec,
    WireInput<'_>,
    ShellEffect,
    ShellReply
);

#[test]
fn relay_plan_requires_a_turn_http_brain() {
    use crate::models::{Catalog, WireProtocol};
    let provider = crate::config::ProviderConfig {
        kind: "openai-compat".into(),
        model: Some("example".into()),
        endpoint: Some("http://localhost:8080/v1".into()),
        ..Default::default()
    };
    let mut route = Catalog::builtin()
        .resolve_provider("local", &provider, CapabilityRole::Brain)
        .unwrap();
    let plan = ValidatedRelayPlan::new(route.clone()).unwrap();
    assert_eq!(plan.route(), &route);
    route.protocol = WireProtocol::OllamaChat;
    assert_eq!(
        ValidatedRelayPlan::new(route.clone()),
        Err(ShellRouteError::UnsupportedDialect)
    );
    route.protocol = WireProtocol::OpenAiRealtime;
    assert_eq!(
        ValidatedRelayPlan::new(route.clone()),
        Err(ShellRouteError::RequiresTurnHttp)
    );
    route.protocol = WireProtocol::OpenAiChat;
    route.role = CapabilityRole::Motor;
    assert_eq!(
        ValidatedRelayPlan::new(route),
        Err(ShellRouteError::Unsupported)
    );
}

#[test]
fn shell_success_requires_terminal_and_only_one_closer_wins() {
    use Completion::*;
    let run = ShellCompletion::default();
    assert_eq!(run.load(), Starting);
    assert!(run.transition(Starting, Negotiating));
    assert!(run.transition(Negotiating, Prompting));
    assert!(!run.transition(Prompting, Settled));
    assert!(run.transition(Prompting, TerminalSeen));
    assert!(!run.transition(Prompting, Cancelled));
    assert!(run.transition(TerminalSeen, Settled));
    assert!(!run.transition(TerminalSeen, Failed));
    assert!(!run.transition(Settled, Cancelled));
    assert_eq!(run.load(), Settled);
}

#[test]
fn transport_debug_omits_turn_content() {
    let private = "private prompt";
    for debug in [
        format!("{:?}", WireInput::Record(private.as_bytes())),
        format!("{:?}", ShellEffect::TextDelta(private.into())),
        format!(
            "{:?}",
            ShellReply {
                text: private.into(),
                resume: Some(ResumeHandle(private.into()))
            }
        ),
    ] {
        assert!(!debug.contains(private));
        assert!(!debug.contains("112, 114"));
    }
}
