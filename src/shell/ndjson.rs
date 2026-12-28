//! Claude stream-json and Codex exec --json. Only final assistant messages
//! are forwarded. Neither tool traces nor reasoning are reply text.
use super::{
    ResumeHandle, ShellEffect, ShellError, ShellFailure::*, ShellPhase, ShellReply, ShellRun,
    WireInput, command, line, login_required,
};
use crate::connect::descriptor::ShellKind;
use serde_json::{Value, json};

pub(super) struct Ndjson {
    kind: ShellKind,
    prompt: Vec<u8>,
    expected: Option<ResumeHandle>,
    observed: Option<ResumeHandle>,
    last_message: Option<String>,
    terminal: bool,
    _config: Option<command::PrivateConfig>,
}

impl Ndjson {
    pub(super) fn new(
        kind: ShellKind,
        run: &ShellRun,
        file: Option<command::PrivateConfig>,
    ) -> Self {
        Self {
            kind,
            prompt: run.prompt.as_bytes().to_vec(),
            expected: run.resume.clone(),
            observed: None,
            last_message: None,
            terminal: false,
            _config: file,
        }
    }

    fn observe(&mut self, id: &Value) -> Result<(), ShellError> {
        let id = id.as_str().ok_or(ShellProtocolError)?;
        command::check_handle(id)?;
        if self
            .expected
            .iter()
            .chain(&self.observed)
            .any(|handle| handle.0 != id)
        {
            return Err(ShellResumeUnavailable.into());
        }
        self.observed = Some(ResumeHandle(id.to_owned()));
        Ok(())
    }

    fn record(
        &mut self,
        bytes: &[u8],
        emit: &mut dyn FnMut(ShellEffect),
    ) -> Result<(), ShellError> {
        let frame: Value = serde_json::from_slice(bytes).map_err(|_| ShellProtocolError)?;
        let event = frame["type"].as_str().ok_or(ShellProtocolError)?;
        if self.terminal {
            return Err(ShellProtocolError.into());
        }
        if self.kind == ShellKind::Codex
            && event != "thread.started"
            && let Some(id) = frame.get("thread_id")
        {
            if self.observed.is_none() {
                return Err(ShellProtocolError.into());
            }
            self.observe(id)?;
        }
        match (self.kind, event) {
            (ShellKind::Claude, "result") => {
                if frame["subtype"] != "success"
                    || frame.get("is_error").is_some_and(|v| v != false)
                {
                    return Err(if frame["result"].as_str().is_some_and(login_required) {
                        ShellLoginRequired
                    } else {
                        ShellExited
                    }
                    .into());
                }
                self.observe(&frame["session_id"])?;
                let text = frame["result"].as_str().ok_or(ShellProtocolError)?;
                emit(ShellEffect::TextDelta(text.to_owned()));
                self.terminal = true;
            }
            (ShellKind::Claude, "system") if frame["subtype"] == "init" => {
                self.observe(&frame["session_id"])?;
            }
            (ShellKind::Codex, "thread.started") => {
                if self.observed.is_some() {
                    return Err(ShellProtocolError.into());
                }
                self.observe(&frame["thread_id"])?;
            }
            (ShellKind::Codex, "item.completed") if frame["item"]["type"] == "agent_message" => {
                if self.observed.is_none() {
                    return Err(ShellProtocolError.into());
                }
                let text = frame["item"]["text"].as_str().ok_or(ShellProtocolError)?;
                self.last_message = Some(text.to_owned());
            }
            (ShellKind::Codex, "turn.completed") => {
                if self.observed.is_none() {
                    return Err(ShellProtocolError.into());
                }
                emit(ShellEffect::TextDelta(
                    self.last_message.take().ok_or(ShellProtocolError)?,
                ));
                self.terminal = true;
            }
            (_, "turn.failed" | "error") => {
                let message = frame["error"]["message"]
                    .as_str()
                    .or_else(|| frame["message"].as_str());
                return Err(if message.is_some_and(login_required) {
                    ShellLoginRequired
                } else {
                    ShellExited
                }
                .into());
            }
            _ => {}
        }
        if self.terminal {
            emit(ShellEffect::Status(ShellPhase::Settling));
        }
        Ok(())
    }

    pub(super) fn advance(
        &mut self,
        input: WireInput<'_>,
        emit: &mut dyn FnMut(ShellEffect),
    ) -> Result<(), ShellError> {
        match input {
            WireInput::Started => {
                emit(ShellEffect::Status(ShellPhase::Prompting));
                let prompt = std::mem::take(&mut self.prompt);
                let frame = if self.kind == ShellKind::Claude {
                    let text = std::str::from_utf8(&prompt).map_err(|_| ShellProtocolError)?;
                    line(json!({"type":"user","message":{"role":"user","content":text}}))
                } else {
                    ShellEffect::Write(prompt)
                };
                emit(frame);
                emit(ShellEffect::CloseStdin);
            }
            WireInput::Record(bytes) => self.record(bytes, emit)?,
            WireInput::Exited(status) => {
                if !status.success() || !self.terminal {
                    return Err(ShellExited.into());
                }
                emit(ShellEffect::Complete(ShellReply {
                    text: String::new(),
                    resume: self.observed.take(),
                }));
            }
            WireInput::Cancel | WireInput::McpBound => {}
        }
        Ok(())
    }
}
