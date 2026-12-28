//! Foreground process lifetime is independent of the desktop work slot.
//! Only the Owner can turn a listener-authenticated registration into a binding.
use super::*;
use crate::{
    config::PromptTarget,
    daemon::{IpcResponse, ShellRequest, ShellStatus},
    host::{ClientId, CommandDestination, ExternalReply, HostError},
    shell::{
        self, AttachmentState, McpBinding, ResumeHandle, ShellFailure, ShellPhase, ShellProfileId,
        ShellReply, ShellRun,
    },
    surface::ConnectionScope,
};
use std::{path::PathBuf, sync::OnceLock};
use tokio::{sync::watch, task::JoinHandle};

type ResultRecord = Result<ShellReply, ShellFailure>;

struct Invocation {
    request: Uuid,
    run: Uuid,
    end_turn: Arc<AtomicBool>,
    deadline: Instant,
    origin: ProposalOrigin,
    cwd: PathBuf,
    client: Option<ClientId>,
    attachment: AttachmentState,
    bound: watch::Sender<bool>,
    revoked: watch::Receiver<Option<ShellFailure>>,
    cancel: CancellationToken,
    phase: ShellPhase,
    progress: mpsc::Receiver<ShellPhase>,
    task: JoinHandle<ResultRecord>,
    result: Option<ResultRecord>,
}

struct Terminal {
    request: Uuid,
    outcome: CommandOutcome,
    attachment: AttachmentState,
    result: Result<Option<String>, ShellFailure>,
}

#[derive(Default)]
pub(in crate::control) struct ShellSession {
    pub(in crate::control) listener: Arc<OnceLock<(PathBuf, Uuid)>>,
    pub(super) generation: u64,
    active: Option<Invocation>,
    retiring: Option<JoinHandle<ResultRecord>>,
    terminal: Option<Terminal>,
    hud_request: Option<Uuid>,
    local: Option<(Uuid, oneshot::Receiver<Result<CommandReport, ControlError>>)>,
    resume: Option<(PathBuf, ResumeHandle)>,
}

pub(super) enum Event {
    Phase(ShellPhase),
    Done(ResultRecord),
}

impl ShellSession {
    pub(super) fn running(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn awaiting_result(&self) -> bool {
        self.active.as_ref().is_some_and(|s| s.result.is_none())
    }

    pub(super) fn cap(&self, deadline: Instant) -> Instant {
        self.active
            .as_ref()
            .map_or(deadline, |s| deadline.min(s.deadline))
    }

    pub(super) fn pending(&self, run: Uuid) -> bool {
        self.active
            .as_ref()
            .is_some_and(|s| s.run == run && s.attachment == AttachmentState::PendingAttach)
    }

    pub(super) fn owns(&self, client: ClientId) -> bool {
        self.active
            .as_ref()
            .is_some_and(|s| s.client == Some(client))
    }

    pub(super) fn retire_callback(&mut self, client: ClientId) {
        if let Some(active) = self.active.as_mut().filter(|s| s.client == Some(client)) {
            active.attachment = AttachmentState::Retired;
        }
    }

    pub(super) fn allows(&self, client: ClientId) -> bool {
        self.active.as_ref().is_none_or(|s| {
            s.client == Some(client)
                && s.attachment == AttachmentState::Bound
                && !s.end_turn.load(Ordering::Acquire)
                && s.revoked.borrow().is_none()
                && s.result.is_none()
                && !s.task.is_finished()
        })
    }

    pub(super) fn reset(&mut self) {
        self.generation += 1;
        self.hud_request = None;
        self.local = None;
        self.terminal = None;
        self.resume = None;
    }

    pub(super) async fn next(&mut self) -> Event {
        let Some(s) = self.active.as_mut().filter(|s| s.result.is_none()) else {
            return std::future::pending().await;
        };
        tokio::select! {
            biased;
            Ok(()) = s.revoked.changed() => Event::Done(Err(s.revoked.borrow_and_update().unwrap())),
            result = &mut s.task => Event::Done(result.unwrap_or(Err(ShellFailure::ShellExited))),
            Some(phase) = s.progress.recv() => Event::Phase(phase),
            _ = tokio::time::sleep_until(s.deadline) => Event::Done(Err(ShellFailure::ShellTimeout)),
        }
    }

    pub(super) async fn reap(&mut self) {
        if let Some(task) = self.retiring.take() {
            let _ = task.await;
        }
    }

    pub(super) fn revoke(&mut self) {
        self.hud_request = None;
        if let Some(active) = &mut self.active {
            active.cancel.cancel();
            let reason = *active.revoked.borrow();
            if !matches!(active.result, Some(Err(_))) {
                active.result = Some(Err(reason.unwrap_or(ShellFailure::ShellInterrupted)));
            }
        }
    }

    pub(super) fn hud_reply(&self) -> Option<crate::overlay::AssistantReply> {
        let request = self.hud_request?;
        crate::overlay::AssistantReply::from_response(&self.response(request))
    }

    fn has_request(&self, request: Uuid) -> bool {
        self.terminal.as_ref().is_some_and(|t| t.request == request)
            || self.local.as_ref().is_some_and(|(id, _)| *id == request)
    }

    fn read(&mut self, request: Uuid) -> IpcResponse {
        // A local alias submitted by a shell picker keeps the original read ID.
        if let Some((_, reply)) = self.local.as_mut().filter(|(id, _)| *id == request) {
            let outcome = match reply.try_recv() {
                Ok(Ok(report)) => report.outcome,
                Err(oneshot::error::TryRecvError::Empty) => {
                    return IpcResponse::Shell {
                        outcome: None,
                        text: None,
                        error: None,
                    };
                }
                _ => CommandOutcome::Failed,
            };
            self.local = None;
            self.terminal = Some(Terminal {
                request,
                outcome,
                attachment: AttachmentState::NotRequired,
                result: Ok(None),
            });
        }
        self.response(request)
    }

    fn response(&self, request: Uuid) -> IpcResponse {
        if self.active.as_ref().is_some_and(|s| s.request == request) {
            IpcResponse::Shell {
                outcome: None,
                text: None,
                error: None,
            }
        } else if let Some(t) = self.terminal.as_ref().filter(|t| t.request == request) {
            IpcResponse::Shell {
                outcome: Some(t.outcome),
                text: t.result.as_ref().ok().and_then(Clone::clone),
                error: t.result.as_ref().err().map(|e| e.code().into()),
            }
        } else {
            error("shell_unavailable")
        }
    }
}

fn error(code: &str) -> IpcResponse {
    IpcResponse::Error {
        code: code.into(),
        message: code.replace('_', " "),
    }
}

impl Owner {
    pub(super) fn destination(&self) -> CommandDestination {
        match self.config.prompt_target {
            PromptTarget::AgentShell => CommandDestination::AgentShell,
            PromptTarget::LocalBrain => CommandDestination::LocalBrain,
        }
    }

    pub(super) fn shell_selected(&self) -> bool {
        self.destination() == CommandDestination::AgentShell
    }

    pub(super) fn shell_status(&self) -> Option<ShellStatus> {
        if self.config.shells.is_empty() || self.binding.kind != SurfaceKind::Native {
            return None;
        }
        let (phase, attachment, failure) = if let Some(s) = &self.shell.active {
            (s.phase, s.attachment, *s.revoked.borrow())
        } else if let Some(t) = &self.shell.terminal {
            (
                ShellPhase::Idle,
                t.attachment,
                t.result.as_ref().err().copied(),
            )
        } else {
            (ShellPhase::Idle, AttachmentState::NotRequired, None)
        };
        Some(ShellStatus {
            selected: self
                .config
                .shell
                .selected
                .clone()
                .filter(|_| self.shell_selected()),
            phase: phase.as_str().into(),
            attachment: attachment.as_str().into(),
            error: failure.map(|e| e.code().into()),
        })
    }

    pub(super) async fn shell_request(&mut self, request: ShellRequest) -> IpcResponse {
        use ShellRequest::*;
        if self.config.shells.is_empty() || self.binding.kind != SurfaceKind::Native {
            return error("shell_unavailable");
        }
        match request {
            Read { request_id } => return self.shell.read(request_id),
            Cancel { request_id } => {
                if self
                    .shell
                    .active
                    .as_ref()
                    .is_none_or(|s| s.request != request_id)
                {
                    return error("shell_unavailable");
                }
                self.cancel_shell(ShellFailure::ShellInterrupted).await;
            }
            Start { request_id, prompt } if self.config.aliases.matches(&prompt) => {
                if request_id.is_nil()
                    || !self.shell_selected()
                    || self.shell.has_request(request_id)
                {
                    return error("invalid_request");
                }
                if !self.can_select_destination() {
                    return error("shell_busy");
                }
                let (tx, rx) = oneshot::channel();
                self.shell.terminal = None;
                self.shell.hud_request = None;
                self.shell.local = Some((request_id, rx));
                self.command(CommandOrigin::Cli, prompt, Some(CommandReply::Terminal(tx)))
                    .await;
            }
            Start { request_id, prompt } => {
                if let Err(code) = self.start_shell(request_id, prompt, CommandOrigin::Cli) {
                    return error(code);
                }
            }
            Select { .. } | NewSession if !self.can_select_destination() => {
                return error("shell_busy");
            }
            Select { profile } => {
                if profile.is_empty() {
                    self.config.prompt_target = PromptTarget::LocalBrain;
                } else {
                    if !self.config.shells.contains_key(&profile) {
                        return error("shell_unavailable");
                    }
                    self.config.shell.selected = Some(profile);
                    self.config.prompt_target = PromptTarget::AgentShell;
                }
                self.dialogue = None;
                self.shell.hud_request = None;
                self.shell.generation += 1;
                self.shell.resume = None;
                self.clear_voice();
                self.speech = None;
                self.listen();
            }
            NewSession => self.shell.reset(),
        }
        if let Err(error) = self.present().await {
            self.report_error(error);
        }
        IpcResponse::Accepted
    }

    fn can_select_destination(&self) -> bool {
        self.turn.is_none()
            && self.job.is_none()
            && self.shortcut_check.is_none()
            && self.authority.current_owner().is_none()
            && !self.remote.active()
            && self.remote.inflight.is_none()
            && self.holding.is_none()
            && self.held.clear()
            && matches!(self.status.state, Ready | Listening)
    }

    pub(super) fn start_shell(
        &mut self,
        request: Uuid,
        prompt: String,
        origin: CommandOrigin,
    ) -> Result<(), &'static str> {
        if self.binding.kind != SurfaceKind::Native
            || !self.shell_selected()
            || !origin.can_remember()
        {
            return Err("shell_unavailable");
        }
        if request.is_nil()
            || gate::local_command(&prompt)
            || prompt.trim().is_empty()
            || prompt.contains('\0')
            || prompt.len() > 256 * 1024
        {
            return Err("invalid_request");
        }
        if self.shell.running()
            || self.shell.has_request(request)
            || self
                .shell
                .retiring
                .as_ref()
                .is_some_and(|task| !task.is_finished())
            || self.turn.is_some()
            || self.remote.active()
            || self.remote.inflight.is_some()
            || self.job.is_some()
            || self.shortcut_check.is_some()
            || self.holding.is_some()
            || !self.held.clear()
            || self.authority.current_owner().is_some()
        {
            return Err(ShellFailure::ShellBusy.code());
        }
        if !matches!(self.status.state, Ready | Listening) || !self.authority.is_active() {
            return Err("blocked");
        }
        let name = self
            .config
            .shell
            .selected
            .clone()
            .ok_or("shell_unavailable")?;
        let profile = self
            .config
            .shells
            .get(&name)
            .ok_or("shell_unavailable")?
            .clone();
        let run_id = Uuid::new_v4();
        let mcp = if profile.desktop_required() {
            let (endpoint, nonce) = self.shell.listener.get().ok_or("shell_attach_failed")?;
            Some(McpBinding {
                executable: std::env::current_exe()
                    .and_then(|p| p.canonicalize())
                    .map_err(|_| "shell_attach_failed")?,
                endpoint: endpoint.clone(),
                instance_nonce: *nonce,
                session_id: self.status.session_id.clone(),
                run_id,
            })
        } else {
            None
        };
        let cwd = std::env::current_dir()
            .and_then(|p| p.canonicalize())
            .map_err(|_| "shell_not_found")?;
        if self
            .shell
            .resume
            .as_ref()
            .is_some_and(|(directory, _)| *directory != cwd)
        {
            return Err(ShellFailure::ShellResumeUnavailable.code());
        }
        let deadline = Instant::now() + Duration::from_secs(self.config.shell.timeout_secs);
        self.partial(String::new());
        self.dialogue = None;
        self.verify_budget = work::VerifyBudget::default();
        self.begin_turn_until(deadline);
        self.status.state = Running;
        self.command_origin = Some(origin);
        self.shell.hud_request = matches!(
            origin,
            CommandOrigin::LocalText | CommandOrigin::CommittedSpeech
        )
        .then_some(request);
        self.shell.local = None;
        self.command_acted = false;
        let origin = self.proposal_origin();
        let end_turn = Arc::new(AtomicBool::new(false));
        let run = ShellRun {
            end_turn: end_turn.clone(),
            profile: ShellProfileId(name),
            origin: origin.clone(),
            surface: self.binding.reference,
            run_id,
            cwd: cwd.clone(),
            prompt,
            resume: self.shell.resume.take().map(|(_, handle)| handle),
            mcp,
        };
        let attachment = if run.mcp.is_some() {
            AttachmentState::PendingAttach
        } else {
            AttachmentState::NotRequired
        };
        let (bound, rx) = watch::channel(false);
        let (tx, progress) = mpsc::channel(16);
        let (fail, revoked) = watch::channel(None);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(shell::run(
            run,
            profile,
            deadline,
            rx,
            cancel.clone(),
            tx,
            fail,
        ));
        self.shell.generation += 1;
        self.shell.terminal = None;
        self.shell.active = Some(Invocation {
            request,
            run: run_id,
            end_turn,
            origin,
            cwd,
            client: None,
            attachment,
            bound,
            deadline,
            cancel,
            revoked,
            progress,
            task,
            result: None,
            phase: ShellPhase::Starting,
        });
        Ok(())
    }

    pub(super) fn bind_shell(
        &mut self,
        client: ClientId,
        run_id: Uuid,
        session_id: String,
        instance_id: Uuid,
        surface: SurfaceBindingRef,
    ) -> Result<ExternalReply, HostError> {
        let refused = || HostError::Unavailable("shell_attach_failed".into());
        let active = self.shell.active.as_ref().ok_or_else(refused)?;
        if active.run != run_id
            || active.end_turn.load(Ordering::Acquire)
            || active.attachment != AttachmentState::PendingAttach
            || active.revoked.borrow().is_some()
            || active.task.is_finished()
            || Instant::now() >= active.deadline
            || self.status.state != Running
            || !self.permits(&active.origin)
            || !self.remote.connections.iter().any(|connection| {
                let binding = connection.binding();
                binding.scope == ConnectionScope::Controller
                    && connection.accepts(binding)
                    && binding.registration_id == client
                    && binding.instance_id == instance_id
                    && binding.session_id == session_id
                    && binding.surface == surface
            })
            || instance_id != self.index.instance_id
            || session_id != self.status.session_id
            || surface != self.binding.reference
            || self.desktop.binding() != self.binding
        {
            return Err(refused());
        }
        let active = self.shell.active.as_mut().unwrap();
        let caps =
            self.remote
                .registry
                .bind_shell(client, active.origin.clone(), Instant::now())?;
        active.client = Some(client);
        active.attachment = AttachmentState::Bound;
        active.bound.send_replace(true);
        Ok(ExternalReply::Registered(caps))
    }

    fn shell_work_pending(&self) -> bool {
        self.remote.inflight.is_some()
            || self.job.is_some()
            || self.block.is_some()
            || self.attempt.is_some()
            || self.holding.is_some()
            || !self.held.clear()
            || self.active_automated_control(Instant::now())
    }

    pub(super) async fn shell_disconnected(&mut self) {
        if self.shell_work_pending() {
            self.cancel_shell(ShellFailure::ShellInterrupted).await;
            return;
        }
        if let Some(active) = &self.shell.active
            && active.client.is_some()
            && active.revoked.borrow().is_none()
            && !active.cancel.is_cancelled()
            && self.permits(&active.origin)
            && (active.end_turn.load(Ordering::Acquire)
                || self.remote.registry.turn().is_some_and(|t| {
                    Some(t.client) == active.client
                        && t.state == crate::host::ExternalTurnState::Finished
                }))
        {
            // The callback is gone. Only the supervised exit can settle the Turn.
            self.shell.active.as_mut().unwrap().attachment = AttachmentState::Retired;
            return;
        }
        self.cancel_shell(ShellFailure::ShellInterrupted).await;
    }

    pub(super) async fn cancel_shell(&mut self, reason: ShellFailure) {
        if let Some(active) = &mut self.shell.active {
            let reason = active.revoked.borrow().unwrap_or(reason);
            active.result = Some(Err(reason));
            if reason != ShellFailure::ShellInterrupted {
                self.record_outcome(CommandOutcome::Failed);
            }
            // Release input and drain admitted desktop work on the ordinary
            // interruption path. The child is reaped independently.
            if self.interrupt(Ready).await.is_ok() && self.status.state == Ready {
                self.listen();
            }
        }
    }

    pub(super) async fn shell_event(&mut self, event: Event) {
        let outstanding = self.shell_work_pending();
        let active = self.shell.active.as_mut().unwrap();
        match event {
            Event::Phase(phase) => active.phase = phase,
            Event::Done(result) => {
                active.phase = ShellPhase::Settling;
                let result = match result {
                    Ok(_) if active.attachment == AttachmentState::PendingAttach => {
                        Err(ShellFailure::ShellMcpMissing)
                    }
                    Ok(_)
                        if outstanding
                            || active.cancel.is_cancelled()
                            || active.revoked.borrow().is_some() =>
                    {
                        Err(ShellFailure::ShellInterrupted)
                    }
                    other => other,
                };
                if let Err(reason) = result {
                    self.cancel_shell(reason).await;
                } else {
                    active.result = Some(result);
                }
            }
        }
    }

    // Called exactly once by the common Turn closer, after any interrupted
    // dispatch has contributed its actual disposition to the command report.
    pub(super) fn finish_shell(&mut self) -> bool {
        let Some(mut active) = self.shell.active.take() else {
            return false;
        };
        if let Some(client) = active.client {
            self.forget_client(client);
            self.remote.registry.retire_client(client);
            for connection in &self.remote.connections {
                if connection.binding().registration_id == client {
                    connection.revoke();
                }
            }
        }
        if !active.task.is_finished() {
            self.shell.retiring = Some(active.task);
        }
        let result = active
            .result
            .take()
            .unwrap_or(Err(ShellFailure::ShellInterrupted));
        if result.is_ok() && self.report.outcome == CommandOutcome::Incomplete {
            self.record_outcome(CommandOutcome::Completed);
        }
        let attachment = match (active.attachment, &result) {
            (AttachmentState::NotRequired, _) => AttachmentState::NotRequired,
            (
                AttachmentState::PendingAttach,
                Err(ShellFailure::ShellTimeout | ShellFailure::ShellMcpMissing),
            ) => AttachmentState::TimedOut,
            (_, Err(ShellFailure::ShellAttachFailed)) => AttachmentState::Failed,
            _ => AttachmentState::Retired,
        };
        let result = result.map(|reply| {
            self.shell.resume = reply.resume.map(|handle| (active.cwd, handle));
            Some(reply.text)
        });
        self.shell.terminal = Some(Terminal {
            request: active.request,
            outcome: self.report.outcome,
            attachment,
            result,
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound_owner() -> (Owner, oneshot::Sender<ResultRecord>) {
        use crate::models::routing::{RoutingConfig, build_models};
        let mut owner = Owner::new(
            ControlConfig::default(),
            Arc::new(crate::desktop::FakeDesktop::new()),
            Arc::new(crate::overlay::FakeOverlay::new()),
            None,
            build_models(&RoutingConfig::default()).unwrap(),
            ControlRuntime::default(),
        );
        owner.status.state = Running;
        owner.begin_turn();
        let client = owner
            .remote
            .registry
            .register_client(Instant::now())
            .client_scope;
        let (tx, exit) = oneshot::channel();
        owner.shell.active = Some(Invocation {
            request: Uuid::new_v4(),
            run: Uuid::new_v4(),
            end_turn: Default::default(),
            deadline: Instant::now() + Duration::from_secs(5),
            origin: owner.proposal_origin(),
            cwd: PathBuf::new(),
            client: Some(client),
            attachment: AttachmentState::Bound,
            bound: watch::channel(true).0,
            revoked: watch::channel(None).1,
            cancel: CancellationToken::new(),
            phase: ShellPhase::Prompting,
            progress: mpsc::channel(1).1,
            task: tokio::spawn(async move { exit.await.unwrap_or(Err(ShellFailure::ShellExited)) }),
            result: None,
        });
        (owner, tx)
    }

    #[tokio::test]
    async fn callback_loss_uses_this_runs_marker_even_without_phase_delivery() {
        for success in [true, false] {
            let (mut owner, exit) = bound_owner();
            let active = owner.shell.active.as_ref().unwrap();
            let request = active.request;
            let client = active.client.unwrap();
            active.end_turn.store(true, Ordering::Release);
            assert!(!owner.shell.allows(client));
            owner.shell_disconnected().await;
            assert!(owner.shell.awaiting_result());
            assert!(owner.turn.is_some());
            assert!(owner.shell.terminal.is_none());
            let result = if success {
                Ok(ShellReply {
                    text: "answer".into(),
                    resume: Some(ResumeHandle("next".into())),
                })
            } else {
                Err(ShellFailure::ShellExited)
            };
            assert!(exit.send(result).is_ok());
            let done = owner.shell.next().await;
            owner.shell_event(done).await;
            owner.settle_turn().await;
            assert!(!owner.shell.running());
            assert!(owner.turn.is_none());
            assert!(!owner.finish_shell());
            assert_eq!(owner.shell.resume.is_some(), success);
            let IpcResponse::Shell {
                outcome,
                text,
                error,
            } = owner.shell.read(request)
            else {
                panic!()
            };
            assert_eq!(text.as_deref(), success.then_some("answer"));
            assert_eq!(outcome == Some(CommandOutcome::Completed), success);
            assert_eq!(error.is_some(), !success);
        }
    }

    #[tokio::test]
    async fn disconnect_before_end_turn_or_with_unresolved_input_cancels() {
        for unresolved in [false, true] {
            let (mut owner, _exit) = bound_owner();
            let active = owner.shell.active.as_ref().unwrap();
            let cancel = active.cancel.clone();
            if unresolved {
                active.end_turn.store(true, Ordering::Release);
                owner.held.state = HeldInputState::ReleasePending;
            }
            owner.shell_disconnected().await;
            assert!(cancel.is_cancelled());
            assert!(!owner.shell.running());
            assert!(owner.held.clear());
            assert!(owner.shell.terminal.as_ref().unwrap().result.is_err());
        }
    }

    #[test]
    fn hud_only_reads_its_own_successful_terminal_response() {
        let request = Uuid::new_v4();
        let mut session = ShellSession {
            terminal: Some(Terminal {
                request,
                outcome: CommandOutcome::Completed,
                attachment: AttachmentState::Retired,
                result: Ok(Some("private reply".into())),
            }),
            ..Default::default()
        };
        assert!(session.hud_reply().is_none());
        session.hud_request = Some(Uuid::new_v4());
        assert!(session.hud_reply().is_none());
        session.hud_request = Some(request);
        assert_eq!(session.hud_reply().unwrap().text(), "private reply");
        session.revoke();
        assert!(session.hud_reply().is_none());
        assert!(matches!(
            session.read(request),
            IpcResponse::Shell { text: Some(_), .. }
        ));
        session.reset();
        assert!(!session.has_request(request));
    }
}
