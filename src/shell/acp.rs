//! Minimal ACP v1 client. Requests from the agent are independent of the
//! outstanding client request, including during session restoration.
use super::{
    ResumeHandle, ShellEffect, ShellError,
    ShellFailure::{self, *},
    ShellPhase, ShellReply, ShellRun, WireInput, command, line,
};
use crate::connect::{
    McpState, ShellPermission,
    descriptor::{AttachmentTiming, ShellKind},
};
use serde_json::{Value, json};
use std::path::Path;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) struct PermissionGate {
    pub run: Uuid,
    pub origin: crate::control::ProposalOrigin,
    pub registration: watch::Receiver<McpState>,
    pub request: mpsc::Sender<ShellPermission>,
    pub cancel: CancellationToken,
}

pub(super) struct Acp {
    kind: ShellKind,
    phase: ShellPhase,
    pub(super) permission: Option<Box<PermissionGate>>,
    setup: Value,
    prompt: String,
    session: Option<String>,
    resumable: bool,
    waiting: bool,
    opened: bool,
    refused: bool,
    cancelling: bool,
}

impl Acp {
    pub(super) fn new(
        kind: ShellKind,
        timing: AttachmentTiming,
        run: &ShellRun,
        cwd: &Path,
    ) -> Result<Self, ShellError> {
        let cwd = cwd.to_str().ok_or(ShellProtocolUnsupported)?;
        let servers: Vec<_> = run
            .mcp
            .iter()
            .map(|m| m.acp_server())
            .collect::<Result<_, _>>()?;
        Ok(Self {
            kind,
            phase: ShellPhase::Starting,
            permission: None,
            setup: json!({"cwd":cwd,"mcpServers":servers}),
            prompt: run.prompt.clone(),
            session: run.resume.as_ref().map(|h| h.0.clone()),
            resumable: false,
            waiting: run.mcp.is_some() && timing == AttachmentTiming::EarlyBeforePrompt,
            opened: false,
            refused: false,
            cancelling: false,
        })
    }

    fn request(
        &mut self,
        phase: ShellPhase,
        id: u8,
        method: &str,
        params: Value,
        emit: &mut dyn FnMut(ShellEffect),
    ) {
        self.phase = phase;
        emit(ShellEffect::Status(phase));
        emit(line(
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        ));
    }

    fn open(
        &mut self,
        result: &Value,
        emit: &mut dyn FnMut(ShellEffect),
    ) -> Result<(), ShellError> {
        if result["protocolVersion"] != 1 {
            return Err(ShellProtocolUnsupported.into());
        }
        let caps = &result["agentCapabilities"];
        let resume = &caps["sessionCapabilities"]["resume"];
        let resume = resume == true || (resume.is_object() && resume["enabled"] != false);
        let load = caps["loadSession"] == true;
        self.resumable = resume || load;
        let mut setup = self.setup.take();
        let (phase, method) = if let Some(id) = &self.session {
            setup["sessionId"] = id.clone().into();
            if resume {
                (ShellPhase::Resuming, "session/resume")
            } else if load {
                (ShellPhase::Loading, "session/load")
            } else {
                return Err(ShellResumeUnavailable.into());
            }
        } else {
            (ShellPhase::Opening, "session/new")
        };
        self.request(phase, 2, method, setup, emit);
        Ok(())
    }

    // A load reply can share a read with trailing history. Keep consuming
    // setup records until stdout is drained, without a timer or replay guess.
    pub(super) fn prompt_when_ready(&mut self, drained: bool, emit: &mut dyn FnMut(ShellEffect)) {
        if self.opened && !self.waiting && (self.phase != ShellPhase::Loading || drained) {
            self.opened = false;
            let prompt = std::mem::take(&mut self.prompt);
            self.request(
                ShellPhase::Prompting,
                3,
                "session/prompt",
                json!({"sessionId":self.session, "prompt":[{"type":"text","text":prompt}]}),
                emit,
            );
        }
    }

    fn cancel(&mut self, fallback: Option<&str>, emit: &mut dyn FnMut(ShellEffect)) {
        if !self.cancelling
            && let Some(id) = self.session.as_deref().or(fallback)
        {
            emit(line(
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}),
            ));
        }
        self.cancelling = true;
        if self.refused {
            emit(ShellEffect::CloseStdin);
        }
    }

    // Never infer identity from a title, command line or tool name prefix.
    // The supervisor asks the Owner about the authenticated callback for each grant.
    fn allow_once<'a>(&self, params: &'a Value) -> Option<&'a str> {
        let gate = self.permission.as_ref()?;
        let McpState::Bound(client) = *gate.registration.borrow() else {
            return None;
        };
        let call = &params["toolCall"];
        let identity = &call["_meta"]["mcp"];
        if self.phase != ShellPhase::Prompting
            || self.cancelling
            || params["sessionId"].as_str()? != self.session.as_deref()?
            || call["toolCallId"].as_str()?.is_empty()
            || identity["serverName"] != "deskdive"
            || Uuid::parse_str(identity["runId"].as_str()?).ok()? != gate.run
            || Uuid::parse_str(identity["clientScope"].as_str()?).ok()? != client.0
            || gate.cancel.is_cancelled()
            || !matches!(
                identity["toolName"].as_str()?,
                "desktop_observe"
                    | "desktop_act"
                    | "session_status"
                    | "session_resume"
                    | "session_stop"
                    | "overlay_annotate"
            )
        {
            return None;
        }
        let options = params["options"].as_array()?;
        let id = options.iter().find(|o| o["kind"] == "allow_once")?["optionId"].as_str()?;
        if id.is_empty() || options.iter().filter(|o| o["optionId"] == id).count() != 1 {
            return None;
        }
        let changes_desktop = matches!(
            identity["toolName"].as_str()?,
            "desktop_act" | "overlay_annotate"
        );
        let (reply, decision) = oneshot::channel();
        gate.request
            .try_send(ShellPermission {
                changes_desktop,
                run: gate.run,
                client,
                origin: gate.origin.clone(),
                reply,
            })
            .ok()?;
        // Only the contained supervisor thread waits. Retirement drops the receiver.
        (decision.blocking_recv() == Ok(true)
            && !gate.cancel.is_cancelled()
            && matches!(*gate.registration.borrow(), McpState::Bound(current) if current == client))
        .then_some(id)
    }

    fn incoming(&mut self, method: &str, frame: &Value, emit: &mut dyn FnMut(ShellEffect)) {
        let params = &frame["params"];
        if let Some(id) = frame.get("id") {
            if method == "session/request_permission" {
                if let Some(option) = self.allow_once(params) {
                    emit(line(json!({"jsonrpc":"2.0","id":id,"result":{
                        "outcome":{"outcome":"selected","optionId":option}
                    }})));
                    return;
                }
                // Latch before any possibly backpressured protocol write.
                self.refused = true;
                emit(ShellEffect::Fail(ShellApprovalRequired));
                emit(line(
                    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}}),
                ));
                self.cancel(params["sessionId"].as_str(), emit);
            } else {
                emit(line(
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                ));
            }
            return;
        }
        let update = &params["update"];
        if !self.cancelling
            && method == "session/update"
            && self.phase == ShellPhase::Prompting
            && params["sessionId"].as_str() == self.session.as_deref()
            && update["sessionUpdate"] == "agent_message_chunk"
            && update["content"]["type"] == "text"
            && let Some(text) = update["content"]["text"].as_str()
        {
            emit(ShellEffect::TextDelta(text.to_owned()));
        }
    }

    fn record(
        &mut self,
        bytes: &[u8],
        emit: &mut dyn FnMut(ShellEffect),
    ) -> Result<(), ShellError> {
        let frame: Value = serde_json::from_slice(bytes).map_err(|_| ShellProtocolError)?;
        if frame["jsonrpc"] != "2.0" {
            return Err(if self.kind == ShellKind::Grok {
                ShellProtocolUnsupported
            } else {
                ShellProtocolError
            }
            .into());
        }
        if let Some(method) = frame["method"].as_str() {
            self.incoming(method, &frame, emit);
            return Ok(());
        }
        if self.cancelling {
            return Ok(());
        }
        let expected = match self.phase {
            ShellPhase::Initializing => 1,
            ShellPhase::Opening | ShellPhase::Resuming | ShellPhase::Loading if !self.opened => 2,
            ShellPhase::Prompting => 3,
            _ => return Ok(()),
        };
        if frame["id"] != expected {
            return Ok(());
        }
        if let Some(error) = frame.get("error") {
            return Err(rpc_failure(self.kind, self.phase, error).into());
        }
        let result = frame.get("result").ok_or(ShellProtocolError)?;
        match self.phase {
            ShellPhase::Initializing => self.open(result, emit)?,
            ShellPhase::Opening | ShellPhase::Resuming | ShellPhase::Loading => {
                if self.phase == ShellPhase::Opening {
                    let id = result["sessionId"].as_str().ok_or(ShellProtocolError)?;
                    command::check_handle(id)?;
                    self.session = Some(id.to_owned());
                } else if let Some(id) = result.get("sessionId")
                    && id.as_str() != self.session.as_deref()
                {
                    return Err(ShellResumeUnavailable.into());
                }
                self.opened = true;
                self.prompt_when_ready(false, emit);
            }
            ShellPhase::Prompting => {
                if let Some(id) = result.get("sessionId")
                    && id.as_str() != self.session.as_deref()
                {
                    return Err(ShellProtocolError.into());
                }
                match result["stopReason"].as_str() {
                    Some("end_turn") => {
                        self.phase = ShellPhase::Settling;
                        emit(ShellEffect::Status(self.phase));
                        emit(ShellEffect::CloseStdin);
                    }
                    Some("cancelled") => return Err(ShellInterrupted.into()),
                    _ if self.kind == ShellKind::Grok => {
                        return Err(ShellProtocolUnsupported.into());
                    }
                    _ => return Err(ShellProtocolError.into()),
                }
            }
            _ => return Err(ShellProtocolError.into()),
        }
        Ok(())
    }

    pub(super) fn advance(
        &mut self,
        input: WireInput<'_>,
        emit: &mut dyn FnMut(ShellEffect),
    ) -> Result<(), ShellError> {
        if self.refused || (self.cancelling && !matches!(input, WireInput::Record(_))) {
            return Ok(());
        }
        match input {
            WireInput::Started => self.request(
                ShellPhase::Initializing,
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
                emit,
            ),
            WireInput::Record(bytes) => self.record(bytes, emit)?,
            WireInput::McpBound => {
                self.waiting = false;
                self.prompt_when_ready(false, emit);
            }
            WireInput::Cancel if self.phase == ShellPhase::Initializing => {
                // The saved handle has not been negotiated with this process.
                self.session = None;
                self.cancelling = true;
                emit(ShellEffect::CloseStdin);
            }
            WireInput::Cancel => self.cancel(None, emit),
            WireInput::Exited(status) => {
                if !status.success() || self.phase != ShellPhase::Settling {
                    return Err(ShellExited.into());
                }
                let resume = self
                    .session
                    .take()
                    .filter(|_| self.resumable)
                    .map(ResumeHandle);
                emit(ShellEffect::Complete(ShellReply {
                    text: String::new(),
                    resume,
                }));
            }
        }
        Ok(())
    }
}

fn rpc_failure(kind: ShellKind, phase: ShellPhase, error: &Value) -> ShellFailure {
    match error["code"].as_i64() {
        Some(-32601) => ShellProtocolUnsupported,
        Some(-32000) => {
            // Kiro uses the authentication code for unrelated model failures.
            if kind == ShellKind::Kiro {
                let mut typed = false;
                for key in ["errorType", "retryErrorType"] {
                    if let Some(label) = error["data"][key].as_str().or_else(|| error[key].as_str())
                    {
                        typed = true;
                        let lower = label.to_ascii_lowercase();
                        // Token counts and context limits are model errors.
                        if [
                            "auth",
                            "login",
                            "credential",
                            "expiredtoken",
                            "invalidtoken",
                            "tokenexpired",
                        ]
                        .iter()
                        .any(|word| lower.contains(word))
                        {
                            return ShellLoginRequired;
                        }
                    }
                }
                if typed {
                    return ShellProtocolError;
                }
            }
            ShellLoginRequired
        }
        _ if kind == ShellKind::Agy
            && error["message"].as_str().is_some_and(super::login_required) =>
        {
            ShellLoginRequired
        }
        _ if matches!(phase, ShellPhase::Loading | ShellPhase::Resuming) => ShellResumeUnavailable,
        _ => ShellProtocolError,
    }
}
