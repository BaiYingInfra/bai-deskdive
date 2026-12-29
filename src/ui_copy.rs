use crate::{i18n::MsgKey, shell::ShellRouteError};

pub const STATUS_READY: &str = "Ready";
pub const STATUS_LISTENING: &str = "Listening";
pub const STATUS_RUNNING: &str = "Running";
pub const STATUS_PAUSED: &str = "Paused (you have control)";
pub const STATUS_EDITING: &str = "Type a command...";
pub const STATUS_TERMINATED: &str = "Stopped";
pub const BTN_STOP: &str = "Stop";
pub const BTN_RESUME: &str = "Resume";
pub const PLACEHOLDER_INPUT: &str = "Ask DeskDive to do something...";
pub const HINT_DOUBLE_ESC: &str = "Double-Esc to stop";
pub const ERR_MISSING_ENV: &str = "Missing environment variable {} for profile '{}'. Set it in your shell or ~/.config/deskdive/env.";
pub const ERR_MCP_BLOCKED: &str = "Action rejected: session is currently {}.";
pub const ERR_REVIEW_UNAVAILABLE: &str =
    "Action requires local confirmation, which is unavailable on the active overlay.";
pub const PHASE_THINKING: &str = "Thinking...";
pub const PHASE_LOCATING: &str = "Locating...";
pub const PHASE_MOVING: &str = "Moving...";
pub const PHASE_CLICKING: &str = "Clicking...";
pub const PHASE_DRAGGING: &str = "Dragging...";
pub const PHASE_SCROLLING: &str = "Scrolling...";
pub const PHASE_TYPING: &str = "Typing...";
pub const PHASE_CHECKING: &str = "Checking...";
pub const HINT_MCP_MOTION_EXEMPT: &str = "Pure pointer motion exempt during MCP Grant";
pub const HINT_OBS_ALLOWLIST: &str =
    "Observation allowlist active (desktop and taskbar default off)";
pub const HINT_OBS_COVERAGE_INCOMPLETE: &str =
    "Observation coverage incomplete on this platform. Capture withheld.";
pub const HINT_DISPLAY_SWITCHED: &str = "Display changed. Refresh observations before acting.";

/// Only the five pre-launch codes can select relay guidance.
pub fn shell_refusal(code: &str) -> Option<ShellRouteError> {
    use ShellRouteError::*;
    [
        Unsupported,
        Unconfigured,
        RequiresTurnHttp,
        UnsupportedDialect,
        MissingCredential,
    ]
    .into_iter()
    .find(|error| error.code() == code)
}

impl ShellRouteError {
    pub fn message_key(self) -> MsgKey {
        match self {
            Self::Unsupported => MsgKey::ShellRelayUnsupported,
            Self::Unconfigured => MsgKey::ShellRelayUnconfigured,
            Self::RequiresTurnHttp => MsgKey::ShellRelayRequiresTurnHttp,
            Self::UnsupportedDialect => MsgKey::ShellRelayUnsupportedDialect,
            Self::MissingCredential => MsgKey::ShellRelayMissingCredential,
        }
    }
}
