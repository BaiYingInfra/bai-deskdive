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
};
pub(crate) use session::run;
use std::{ffi::OsString, path::PathBuf, process::ExitStatus as ProcessExit};
use uuid::Uuid;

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
