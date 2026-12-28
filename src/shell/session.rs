//! One foreground invocation, one protocol state machine. Only an Owner
//! notification can make an invocation desktop-ready.
use super::{
    Driver, ShellDriver, ShellEffect,
    ShellFailure::{self, *},
    ShellPhase, ShellProfile, ShellReply, ShellRun, WireInput, login_required,
};
use crate::subprocess::{HelperError, ShellEvent, ShellLimits, ShellPipes, supervise_shell};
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
    bound: watch::Receiver<bool>,
    cancel: CancellationToken,
    progress: mpsc::Sender<ShellPhase>,
    revoked: watch::Sender<Option<ShellFailure>>,
) -> Result<ShellReply, ShellFailure> {
    let setup = deadline.min(Instant::now() + ShellLimits::SETUP);
    supervise_shell(cancel, move |cancel| {
        let mut driver = Driver::New(profile);
        if cancel.is_cancelled() {
            return Err(ShellInterrupted);
        }
        let spec = driver.prepare(&run).map_err(|e| e.0)?;
        let pending = run.mcp.is_some();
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
        let mut pump = Pump {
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
        let outcome = pump.drive(&mut driver).and_then(|reply| {
            if matches!(driver, Driver::Acp(_))
                && !end_turn.load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(ShellProtocolError);
            }
            Ok(reply)
        });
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
    bound: watch::Receiver<bool>,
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
            self.cancel.cancel();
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
        if self.pending && *self.bound.borrow() {
            self.pending = false;
            self.advance(driver, WireInput::McpBound)?;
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
                    if self.phase == ShellPhase::Loading && self.pipes.stdout_exceeded() =>
                {
                    return Err(ShellResumeLimit);
                }
                Err(HelperError::LimitExceeded) => return Err(ShellProtocolError),
                Err(_) => return Err(ShellExited),
            }
        }
    }
}
