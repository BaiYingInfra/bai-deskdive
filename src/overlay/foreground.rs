//! Foreground-only projection. No prompt, tool stream or read capability is
//! carried by QuickPanel, the tray, or the general status response.
use crate::{
    config::PromptTarget,
    control::CommandOutcome,
    daemon::{IpcResponse, ShellStatus},
    i18n::MsgKey,
};
use std::sync::Arc;
use tokio::sync::mpsc;
use unicode_segmentation::UnicodeSegmentation;

pub(crate) fn target_key(target: PromptTarget) -> MsgKey {
    match target {
        PromptTarget::LocalBrain => MsgKey::ShellLocalBrain,
        PromptTarget::AgentShell => MsgKey::ShellAgentShell,
    }
}

pub(crate) fn target(status: &ShellStatus) -> PromptTarget {
    if status.selected.is_some() {
        PromptTarget::AgentShell
    } else {
        PromptTarget::LocalBrain
    }
}

pub(crate) fn shell_error_notice(code: &str) -> MsgKey {
    use MsgKey::*;
    match code {
        "shell_timeout" => TuiTimedOut,
        "shell_busy" => TuiBusy,
        "shell_interrupted" => ActivityCancelled,
        _ => {
            crate::ui_copy::shell_refusal(code).map_or(ActivityFailed, |error| error.message_key())
        }
    }
}

pub(crate) fn shell_notice(status: &ShellStatus) -> MsgKey {
    use MsgKey::*;
    if let Some(code) = &status.error {
        return shell_error_notice(code);
    }
    match status.phase.as_str() {
        "idle" => StatusReady,
        "polling" => PromptChecking,
        "starting" | "initializing" | "opening" | "loading" | "resuming" | "prompting"
        | "settling" => StatusRunning,
        _ => TuiUnavailable,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AssistantReply(Arc<str>);

impl std::fmt::Debug for AssistantReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AssistantReply(..)")
    }
}

impl AssistantReply {
    /// The caller must match the request ID to its own accepted Start.
    pub fn from_response(response: &IpcResponse) -> Option<Self> {
        let IpcResponse::Shell {
            outcome:
                Some(
                    CommandOutcome::Completed
                    | CommandOutcome::Planned
                    | CommandOutcome::AppliedUnverified,
                ),
            text: Some(text),
            error: None,
        } = response
        else {
            return None;
        };
        Self::from_text(text)
    }

    pub(crate) fn from_text(text: &str) -> Option<Self> {
        const LIMIT: usize = 32 * 1024;
        let mut clean = String::with_capacity(text.len().min(LIMIT));
        for g in text.graphemes(true) {
            if clean.len() + g.len() > LIMIT {
                break;
            }
            for c in g.chars() {
                match c {
                    '\n' => clean.push('\n'),
                    '\t' => clean.push(' '),
                    '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}' => {}
                    c if c.is_control() => {}
                    _ => clean.push(c),
                }
            }
        }
        (!clean.trim().is_empty()).then(|| Self(Arc::from(clean)))
    }

    pub fn text(&self) -> &str {
        &self.0
    }

    pub(super) fn preview(&self) -> &str {
        let line = self
            .text()
            .lines()
            .find(|s| !s.trim().is_empty())
            .unwrap_or_default();
        &line[..line
            .grapheme_indices(true)
            .nth(96)
            .map_or(line.len(), |(i, _)| i)]
    }
}

/// The Owner supplies a fresh view and receives selection intents. A click
/// never changes the displayed destination until the Owner publishes it.
#[derive(Clone, Debug)]
pub struct Foreground {
    pub(super) target: PromptTarget,
    pub(super) notice: MsgKey,
    pub(super) reply: Option<AssistantReply>,
    pub(super) select: mpsc::Sender<PromptTarget>,
}

impl Foreground {
    pub fn new(
        status: &ShellStatus,
        select: mpsc::Sender<PromptTarget>,
        reply: Option<AssistantReply>,
    ) -> Self {
        Self {
            target: target(status),
            notice: shell_notice(status),
            reply: reply.filter(|_| {
                status.selected.is_some() && status.phase == "idle" && status.error.is_none()
            }),
            select,
        }
    }
}

#[test]
fn shell_refusal_polling_and_terminal_failure_have_distinct_notices() {
    use crate::shell::ShellRouteError::*;
    let mut status = ShellStatus {
        selected: Some("work".into()),
        phase: "polling".into(),
        attachment: "none".into(),
        error: None,
    };
    assert_eq!(shell_notice(&status), MsgKey::PromptChecking);
    for error in [
        Unsupported,
        Unconfigured,
        RequiresTurnHttp,
        UnsupportedDialect,
        MissingCredential,
    ] {
        status.error = Some(error.code().into());
        assert_eq!(shell_notice(&status), error.message_key());
    }
    status.phase = "idle".into();
    status.error = Some("shell_exited".into());
    assert_eq!(shell_notice(&status), MsgKey::ActivityFailed);
}
