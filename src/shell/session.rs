//! One foreground invocation, one protocol state machine. Only an Owner
//! notification can make an invocation desktop-ready.
use super::{
    Completion, Driver, ShellCompletion, ShellDriver, ShellEffect,
    ShellFailure::{self, *},
    ShellPhase, ShellProfile, ShellReply, ShellRun, WireInput, login_required,
};
use crate::subprocess::{HelperError, ShellEvent, ShellLimits, ShellPipes, supervise_shell};
use crate::{
    connect::{McpState, ShellLink},
    models::exchange::relay,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{thread, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub(crate) async fn run(
    run: ShellRun,
    profile: ShellProfile,
    deadline: Instant,
    cancel: CancellationToken,
    link: ShellLink,
) -> Result<ShellReply, ShellFailure> {
    let setup = deadline.min(Instant::now() + ShellLimits::SETUP);
    let ShellLink {
        bound,
        permissions,
        completion,
        progress,
        revoked,
        relay,
    } = link;
    if !completion.transition(Completion::Starting, Completion::Negotiating) {
        return Err(ShellInterrupted);
    }
    let kind = profile.kind;
    let relay = if let Some((dispatch, home)) = relay {
        let server = relay::listen(dispatch, kind)
            .await
            .map_err(|_| ShellAttachFailed)?;
        Some((server, home))
    } else if profile.route == super::ShellRoute::Relay {
        return Err(ShellProtocolUnsupported);
    } else {
        None
    };
    let invocation = cancel.clone();
    supervise_shell(cancel, move |cancel| {
        let mut driver = Driver::New(profile);
        if cancel.is_cancelled() {
            return Err(ShellInterrupted);
        }
        let mut spec = driver.prepare(&run).map_err(|e| e.0)?;
        if let Some((server, home)) = &relay {
            super::command::redirect(&mut spec, kind, &home.0, server).map_err(|e| e.0)?;
        }
        let pending = run.mcp.is_some();
        if pending && let Driver::Acp(acp) = &mut driver {
            acp.permission = Some(Box::new(super::acp::PermissionGate {
                registration: bound.clone(),
                run: run.run_id,
                origin: run.origin.clone(),
                cancel: cancel.clone(),
                request: permissions,
            }));
        }
        let end_turn = run.end_turn.clone();
        drop(run);
        if Instant::now() >= setup {
            return Err(ShellTimeout);
        }
        let pipes = ShellPipes::spawn(spec.program, spec.args, spec.env, &spec.cwd, cancel.clone())
            .map_err(|e| match e {
                HelperError::Cancelled => ShellInterrupted,
                HelperError::SpawnFailed => ShellNotFound,
                _ => ShellExited,
            })?;
        let mut pipes = pipes;
        pipes.json = !matches!(driver, Driver::Text(_));
        let mut pump = Pump {
            end_turn,
            completion,
            invocation,
            pipes,
            deadline,
            setup,
            bound,
            cancel,
            progress,
            revoked,
            pending,
            phase: ShellPhase::Starting,
            failure: None,
            close_when_drained: false,
            text: String::new(),
            truncated: false,
            reply: None,
        };
        let outcome = pump.drive(&mut driver);
        if let Err(reason) = outcome
            && pump.failure.is_none()
        {
            pump.revoke(reason);
            let _ = driver.advance(WireInput::Cancel, &mut |effect| pump.emit(effect));
            if reason == ShellInterrupted
                && let Driver::Acp(acp) = &mut driver
            {
                pump.finish_cancel(acp);
            }
        }
        outcome
    })
    .await
    .map_err(|_| ShellExited)?
}

struct Pump {
    pipes: ShellPipes,
    deadline: Instant,
    setup: Instant,
    bound: watch::Receiver<McpState>,
    end_turn: Arc<AtomicBool>,
    completion: Arc<ShellCompletion>,
    invocation: CancellationToken,
    cancel: CancellationToken,
    progress: mpsc::Sender<ShellPhase>,
    revoked: watch::Sender<Option<ShellFailure>>,
    pending: bool,
    phase: ShellPhase,
    failure: Option<ShellFailure>,
    close_when_drained: bool,
    text: String,
    truncated: bool,
    reply: Option<ShellReply>,
}

impl Pump {
    fn revoke(&mut self, reason: ShellFailure) {
        if self.failure.is_none() {
            self.failure = Some(reason);
            self.revoked.send_replace(Some(reason));
            self.invocation.cancel();
        }
    }

    fn terminal(&mut self) {
        if self
            .completion
            .transition(Completion::Prompting, Completion::TerminalSeen)
        {
            self.end_turn.store(true, Ordering::Release);
            self.pipes.terminal_seen();
        } else {
            self.revoke(ShellInterrupted);
        }
    }

    fn emit(&mut self, effect: ShellEffect) {
        match effect {
            ShellEffect::Fail(reason) => self.revoke(reason),
            ShellEffect::Write(bytes) => {
                if let Err(error) = self.pipes.write(bytes, self.failure.is_some()) {
                    self.revoke(match error {
                        HelperError::LimitExceeded => ShellProtocolError,
                        _ => ShellExited,
                    });
                }
            }
            // Drain already-issued RPC requests before sending EOF on ACP.
            ShellEffect::CloseStdin if self.phase == ShellPhase::Settling => {
                self.close_when_drained = true
            }
            ShellEffect::CloseStdin => self.pipes.close_stdin(),
            ShellEffect::Status(phase) if phase != self.phase => {
                if phase == ShellPhase::Prompting
                    && !self
                        .completion
                        .transition(Completion::Negotiating, Completion::Prompting)
                {
                    return self.revoke(ShellInterrupted);
                }
                if phase == ShellPhase::Settling {
                    self.terminal();
                }
                self.pipes.loading = phase == ShellPhase::Loading;
                self.phase = phase;
                let _ = self.progress.try_send(phase);
            }
            ShellEffect::Status(_) => {}
            ShellEffect::TextDelta(text) => {
                if self.truncated {
                    return;
                }
                for ch in text.chars() {
                    if ch.is_control() && !matches!(ch, '\n' | '\t')
                        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                    {
                        continue;
                    }
                    if self.text.len() + ch.len_utf8() > ShellLimits::REPLY {
                        self.truncated = true;
                        break;
                    }
                    self.text.push(ch);
                }
            }
            ShellEffect::Complete(mut reply) => {
                if self.completion.load() == Completion::Prompting && !self.pipes.json {
                    self.terminal();
                }
                if self.completion.load() != Completion::TerminalSeen {
                    return self.revoke(ShellProtocolError);
                }
                if self.truncated {
                    const MARK: &str = "\n[truncated]";
                    while self.text.len() + MARK.len() > ShellLimits::REPLY {
                        self.text.pop();
                    }
                    self.text.push_str(MARK);
                }
                reply.text = std::mem::take(&mut self.text);
                self.reply = Some(reply);
            }
        }
    }

    fn advance(&mut self, driver: &mut Driver, input: WireInput<'_>) -> Result<(), ShellFailure> {
        driver
            .advance(input, &mut |effect| self.emit(effect))
            .map_err(|e| e.0)?;
        self.failure.map_or(Ok(()), Err)
    }

    fn check(&mut self, driver: &mut Driver) -> Result<(), ShellFailure> {
        if self.cancel.is_cancelled() {
            return Err(ShellInterrupted);
        }
        let now = Instant::now();
        if now >= self.deadline {
            return Err(ShellTimeout);
        }
        let registration = *self.bound.borrow();
        if self.pending
            && matches!(
                registration,
                McpState::Bound(_) | McpState::Retired | McpState::Finished
            )
        {
            self.pending = false;
            if matches!(registration, McpState::Bound(_)) {
                self.advance(driver, WireInput::McpBound)?;
            }
        }
        if matches!(registration, McpState::Retired)
            && self.completion.load() == Completion::Prompting
        {
            self.pipes.retire().map_err(|_| ShellInterrupted)?;
        }
        if self.pending {
            if self.bound.has_changed().is_err() {
                return Err(ShellAttachFailed);
            }
            if now >= self.setup || self.phase == ShellPhase::Settling {
                return Err(ShellMcpMissing);
            }
        }
        if now >= self.setup && !matches!(self.phase, ShellPhase::Prompting | ShellPhase::Settling)
        {
            return Err(ShellTimeout);
        }
        Ok(())
    }

    // Revocation has already reached Owner. Service any requests crossing
    // session/cancel on the supervisor thread, never accepting new output.
    fn finish_cancel(&mut self, acp: &mut super::acp::Acp) {
        let deadline = self.pipes.teardown_deadline();
        while std::time::Instant::now() < deadline {
            match self.pipes.read() {
                Ok(ShellEvent::Record(bytes)) => {
                    if acp
                        .advance(WireInput::Record(&bytes), &mut |effect| self.emit(effect))
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(ShellEvent::Idle { .. }) => thread::sleep(Duration::from_millis(2)),
                Ok(ShellEvent::Progress) => {}
                Ok(ShellEvent::Exited(_)) | Err(_) => break,
            }
        }
    }

    fn drive(&mut self, driver: &mut Driver) -> Result<ShellReply, ShellFailure> {
        self.advance(driver, WireInput::Started)?;
        loop {
            self.check(driver)?;
            match self.pipes.read() {
                Ok(ShellEvent::Idle {
                    partial,
                    stderr_progress,
                }) => {
                    if !partial {
                        if self.close_when_drained {
                            self.pipes.close_stdin();
                            self.close_when_drained = false;
                        } else if self.phase == ShellPhase::Loading
                            && let Driver::Acp(acp) = driver
                        {
                            acp.prompt_when_ready(true, &mut |effect| self.emit(effect));
                            if let Some(reason) = self.failure {
                                return Err(reason);
                            }
                        }
                    }
                    if !stderr_progress {
                        thread::sleep(Duration::from_millis(2));
                    }
                }
                Ok(ShellEvent::Progress) => {}
                Ok(ShellEvent::Record(record)) => {
                    self.advance(driver, WireInput::Record(&record))?
                }
                Ok(ShellEvent::Exited(status)) => {
                    if !status.success() && login_required(self.pipes.diagnostic()) {
                        return Err(ShellLoginRequired);
                    }
                    self.advance(driver, WireInput::Exited(status))?;
                    self.check(driver)?;
                    return self.reply.take().ok_or(ShellProtocolError);
                }
                Err(HelperError::LimitExceeded)
                    if self.phase == ShellPhase::Loading && self.pipes.history_exceeded() =>
                {
                    return Err(ShellResumeLimit);
                }
                Err(HelperError::LimitExceeded) => return Err(ShellProtocolError),
                Err(HelperError::Cancelled) => return Err(ShellInterrupted),
                Err(_) => return Err(ShellExited),
            }
        }
    }
}
