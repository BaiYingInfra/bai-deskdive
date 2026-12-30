//! Foreground process lifetime is independent of the desktop work slot.
//! Only the Owner can turn a listener-authenticated registration into a binding.
use super::*;
use crate::{
    config::PromptTarget,
    connect::{McpState, ShellHome, ShellLink, ShellPermission},
    daemon::{IpcResponse, ShellRequest, ShellStatus},
    host::{ClientId, CommandDestination, ExternalReply, HostError},
    models::{SessionMeter, ShellSummary},
    shell::{
        self, AttachmentState, Completion, McpBinding, ResumeHandle, ShellCompletion, ShellFailure,
        ShellPhase, ShellProfileId, ShellReply, ShellRun,
    },
    surface::ConnectionScope,
};
use std::{path::PathBuf, sync::OnceLock};
use tokio::{sync::watch, task::JoinHandle, time::timeout};

type ResultRecord = Result<ShellReply, ShellFailure>;

struct Invocation {
    request: Uuid,
    run: Uuid,
    completion: Arc<ShellCompletion>,
    permissions: mpsc::Receiver<ShellPermission>,
    home: Option<Arc<ShellHome>>,
    admission: Option<crate::surface::AdmissionStamp>,
    deadline: Instant,
    origin: ProposalOrigin,
    cwd: PathBuf,
    client: Option<ClientId>,
    attachment: AttachmentState,
    bound: watch::Sender<McpState>,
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
    home: Option<Arc<ShellHome>>,
}

pub(super) enum Event {
    Phase(ShellPhase),
    Done(ResultRecord),
    Permission(ShellPermission),
    Retired,
}

impl ShellSession {
    pub(super) fn running(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn awaiting_result(&self) -> bool {
        self.active.as_ref().is_some_and(|s| s.result.is_none())
    }

    fn is_retiring(&self) -> bool {
        self.retiring
            .as_ref()
            .is_some_and(|task| !task.is_finished())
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
                && matches!(
                    s.completion.load(),
                    Completion::Negotiating | Completion::Prompting
                )
                && !s.cancel.is_cancelled()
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
        self.home = None;
    }

    pub(super) async fn next(&mut self) -> Event {
        let Some(s) = self.active.as_mut().filter(|s| s.result.is_none()) else {
            if self.retiring.is_some() {
                self.reap().await;
                return Event::Retired;
            }
            return std::future::pending().await;
        };
        tokio::select! {
            biased;
            Ok(()) = s.revoked.changed() => Event::Done(Err(s.revoked.borrow_and_update().unwrap())),
            result = &mut s.task => Event::Done(result.unwrap_or(Err(ShellFailure::ShellExited))),
            Some(request) = s.permissions.recv() => Event::Permission(request),
            Some(phase) = s.progress.recv() => Event::Phase(phase),
            _ = tokio::time::sleep_until(s.deadline) => Event::Done(Err(ShellFailure::ShellTimeout)),
        }
    }

    pub(super) async fn reap(&mut self) {
        // Keep the handle if a timeout or another event interrupts the wait.
        if let Some(task) = &mut self.retiring {
            let _ = task.await;
            self.retiring = None;
        }
    }

    pub(super) fn revoke(&mut self) {
        self.hud_request = None;
        if let Some(active) = &mut self.active {
            active.admission = None;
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
        let terminal = self.terminal.as_ref().filter(|t| t.request == request);
        if self.active.as_ref().is_some_and(|s| s.request == request)
            || (terminal.is_some() && self.is_retiring())
        {
            IpcResponse::Shell {
                outcome: None,
                text: None,
                error: None,
            }
        } else if let Some(t) = terminal {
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
        message: crate::ui_copy::shell_refusal(code)
            .map_or_else(|| code.replace('_', " "), |error| error.to_string()),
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
                if self.shell.is_retiring() {
                    let _ = timeout(Duration::from_millis(50), self.shell.reap()).await;
                }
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
                self.suspend_native();
                self.shell.hud_request = None;
                self.shell.generation += 1;
                self.shell.resume = None;
                self.shell.home = None;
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

    fn suspend_native(&mut self) {
        // Only an idle text exchange can keep its projection while the shell owns input.
        if self.models.capabilities.brain_audio_input
            || self.dialogue.as_ref().is_some_and(|d| !d.dormant)
        {
            self.dialogue = None;
        }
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
            || self.shell.is_retiring()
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
        let admission = profile.admit().map_err(|e| e.code())?;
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
        self.suspend_native();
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
        let completion = Arc::new(ShellCompletion::default());
        // A direct shell can preload history the Owner has never admitted.
        let clean = admission.is_some()
            && self.shell.resume.is_none()
            && !self.protected_input
            && !self.invocation_tainted()
            && !self.visibility_changed();
        let cancel = CancellationToken::new();
        let relay = admission.map(|admission| {
            let meter = self
                .runtime
                .session_meter
                .get_or_insert_with(|| SessionMeter::new(self.config.max_session_micro_usd))
                .clone();
            let home = self.shell.home.clone().unwrap_or_else(|| {
                Arc::new(ShellHome(
                    std::env::temp_dir().join(format!("deskdive-{run_id}")),
                ))
            });
            let mut ctx = self.context(cancel.clone());
            ctx.deadline = deadline;
            ctx.memory = Default::default();
            (
                crate::models::exchange::relay::Dispatch {
                    admission,
                    meter,
                    ctx,
                },
                home,
            )
        });
        let home = relay.as_ref().map(|(_, dir)| dir.clone());
        let prompt = if !self.protected_input
            && self.last.is_some()
            && (name.to_ascii_lowercase().contains("codex")
                || instant::parse_codex_handoff(&prompt).is_some())
        {
            let task = instant::parse_codex_handoff(&prompt).unwrap_or_else(|| prompt.clone());
            compose_visual_handoff_prompt(&task, self.last.as_ref(), None, self.protected_input)
        } else {
            prompt
        };
        let run = ShellRun {
            end_turn: Default::default(),
            profile: ShellProfileId(name),
            origin: origin.clone(),
            surface: self.binding.reference,
            run_id,
            cwd: cwd.clone(),
            prompt,
            resume: self.shell.resume.as_ref().map(|(_, handle)| handle.clone()),
            mcp,
        };
        let attachment = if run.mcp.is_some() {
            AttachmentState::PendingAttach
        } else {
            AttachmentState::NotRequired
        };
        let (bound, rx) = watch::channel(McpState::Pending);
        let (ask, permissions) = mpsc::channel(1);
        let (tx, progress) = mpsc::channel(16);
        let (fail, revoked) = watch::channel(None);
        let task = tokio::spawn(shell::run(
            run,
            profile,
            deadline,
            cancel.clone(),
            ShellLink {
                relay,
                bound: rx,
                completion: completion.clone(),
                permissions: ask,
                progress: tx,
                revoked: fail,
            },
        ));
        self.shell.generation += 1;
        self.shell.terminal = None;
        self.shell.active = Some(Invocation {
            request,
            run: run_id,
            completion,
            permissions,
            home,
            admission: clean.then_some(self.admission),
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
            || !matches!(
                active.completion.load(),
                Completion::Negotiating | Completion::Prompting
            )
            || active.cancel.is_cancelled()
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
        active.bound.send_replace(McpState::Bound(client));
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
        let Some(active) = &self.shell.active else {
            return;
        };
        let safe = active.client.is_some()
            && matches!(
                active.attachment,
                AttachmentState::Bound | AttachmentState::Retired
            )
            && active.revoked.borrow().is_none()
            && !active.cancel.is_cancelled()
            && self.permits(&active.origin)
            && !self.shell_work_pending()
            && self.desktop.held_inputs().is_none_or(|held| held.clear());
        let active = self.shell.active.as_mut().unwrap();
        active.attachment = AttachmentState::Retired;
        let finished = self.remote.registry.turn().is_some_and(|t| {
            Some(t.client) == active.client && t.state == crate::host::ExternalTurnState::Finished
        });
        active.bound.send_replace(if finished {
            McpState::Finished
        } else {
            McpState::Retired
        });
        // The supervisor may drain only the bytes in flight when the callback closed.
        if !safe
            || !matches!(
                active.completion.load(),
                Completion::Prompting | Completion::TerminalSeen
            )
        {
            self.cancel_shell(ShellFailure::ShellInterrupted).await;
        }
    }

    fn allow_shell_tool(&mut self, request: &ShellPermission) -> bool {
        let Some(active) = &self.shell.active else {
            return false;
        };
        active.run == request.run
            && active.origin == request.origin
            && active.completion.load() == Completion::Prompting
            && self.shell.allows(request.client)
            && self.status.state == Running
            && self.permits(&request.origin)
            && !self.protected_input
            && !self.invocation_tainted()
            && !self.visibility_changed()
            && self.remote.registry.turn().is_some_and(|turn| {
                turn.active() && turn.client == request.client && turn.origin == request.origin
            })
            && self.remote.policy_reason.is_none()
            && !self.shell_work_pending()
            && self.protected_windows.is_empty()
            && self
                .last
                .as_ref()
                .is_none_or(|frame| self.frame_refusal(frame).is_none())
            && (!request.changes_desktop || self.tool_inside_boundaries())
            && Instant::now() < active.deadline
            && self.remote.connections.iter().any(|c| {
                let b = c.binding();
                b.registration_id == request.client
                    && b.scope == ConnectionScope::Controller
                    && b.session_id == request.origin.session_id
                    && b.surface == self.binding.reference
                    && c.accepts(b)
            })
            && self
                .remote
                .registry
                .authorize_read(request.client, Instant::now())
                .is_ok()
    }

    // ACP identity carries no validated action or path. Never pre-approve
    // an effect whose target would need a finer boundary decision.
    fn tool_inside_boundaries(&self) -> bool {
        let rules = &self.config.boundaries;
        rules.blocked_regions.is_empty()
            && rules.blocked_actions.is_empty()
            && rules.open_url_hosts.is_empty()
            && (!self.policy.has_app_rules()
                || self
                    .last
                    .as_ref()
                    .and_then(|frame| frame.active_window.as_ref()?.app.as_deref())
                    .is_some_and(|app| self.policy.permits_app(app)))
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
        match event {
            Event::Retired => {}
            Event::Permission(request) => {
                let allowed = self.allow_shell_tool(&request);
                let _ = request.reply.send(allowed);
            }
            Event::Phase(phase) => self.shell.active.as_mut().unwrap().phase = phase,
            Event::Done(result) => {
                let outstanding = self.shell_work_pending();
                let active = self.shell.active.as_mut().unwrap();
                active.phase = ShellPhase::Settling;
                let result = match result {
                    Ok(_) if active.attachment == AttachmentState::PendingAttach => {
                        Err(ShellFailure::ShellMcpMissing)
                    }
                    Ok(_)
                        if outstanding
                            || active.completion.load() != Completion::TerminalSeen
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
        let Some(summary) = self.finish_shell_summary() else {
            return false;
        };
        self.commit_shell_summary(summary, |ctx, s| {
            ctx.commit_shell(s);
        });
        true
    }

    fn finish_shell_summary(&mut self) -> Option<ShellSummary> {
        let mut active = self.shell.active.take()?;
        if let Some(client) = active.client {
            self.forget_client(client);
            self.remote.registry.retire_client(client);
            for connection in &self.remote.connections {
                if connection.binding().registration_id == client {
                    connection.revoke();
                }
            }
        }
        let mut result = active
            .result
            .take()
            .unwrap_or(Err(ShellFailure::ShellInterrupted));
        // A final transport record can race a cancellation during setup or prompt.
        loop {
            use Completion::*;
            let state = active.completion.load();
            let terminal = match result {
                Ok(_) if state == TerminalSeen && !active.cancel.is_cancelled() => Settled,
                Ok(_) | Err(ShellFailure::ShellInterrupted) => Cancelled,
                Err(_) => Failed,
            };
            if matches!(state, Settled | Failed | Cancelled) {
                result = Err(ShellFailure::ShellInterrupted);
                break;
            }
            if active.completion.transition(state, terminal) {
                if terminal == Cancelled {
                    result = Err(ShellFailure::ShellInterrupted);
                }
                break;
            }
        }
        if !active.task.is_finished() {
            active.cancel.cancel();
            self.shell.retiring = Some(active.task);
        }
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
        let reply = result.as_ref().ok().and_then(|reply| {
            let stamp = active.admission?;
            let text = reply.text.trim();
            if stamp != self.admission
                || self.invocation_tainted()
                || self.protected_input
                || self.visibility_changed()
                || text.is_empty()
                || text.contains(";base64,")
                || crate::config::looks_secret(text)
            {
                return None;
            }
            Some((stamp, ShellSummary::bounded_reply(text)))
        });
        let result = result.map(|reply| {
            self.shell.home = reply.resume.as_ref().and(active.home);
            self.shell.resume = reply.resume.map(|handle| (active.cwd, handle));
            Some(reply.text)
        });
        self.shell.terminal = Some(Terminal {
            request: active.request,
            outcome: self.report.outcome,
            attachment,
            result,
        });
        Some(ShellSummary {
            turn_id: active.origin.turn_id,
            outcome: self.report.outcome,
            reply,
        })
    }
}

fn codex_context_png_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
        .join("deskdive-codex-context.png")
}

pub(super) fn compose_visual_handoff_prompt(
    prompt: &str,
    frame: Option<&Observation>,
    a11y: Option<&str>,
    protected_input: bool,
) -> String {
    if protected_input {
        return prompt.to_owned();
    }
    let mut parts = Vec::new();
    if let Some(frame) = frame {
        if let Some(win) = frame.active_window.as_ref() {
            let app = win.app.as_deref().unwrap_or("");
            if !app.is_empty() {
                parts.push(format!("active_app={app}"));
            }
            if !win.title.trim().is_empty() {
                parts.push(format!("active_title=\"{}\"", win.title.trim()));
            }
        }
        if frame.frame.width() > 0 && frame.frame.height() > 0 {
            let path = codex_context_png_path();
            if frame.frame.save(&path).is_ok() {
                parts.push(format!("screenshot={}", path.display()));
            }
        }
    }
    if let Some(a11y) = a11y.map(str::trim).filter(|s| !s.is_empty()) {
        let snippet: String = a11y.chars().take(400).collect();
        parts.push(format!("a11y={snippet}"));
    }
    if parts.is_empty() {
        prompt.to_owned()
    } else {
        format!("[Desktop Context] {}\n\n{prompt}", parts.join(" | "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_codex_visual_context_excludes_protected_input_and_parses_triggers() {
        assert_eq!(
            instant::parse_codex_handoff("让 Codex 帮我排查这个报错"),
            Some("排查这个报错".into())
        );
        assert_eq!(instant::parse_codex_handoff("不要让 Codex 修改"), None);
        let raw = "fix build failure";
        let frame = Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            monitors: Vec::new(),
            active_window: Some(crate::desktop::WindowInfo {
                id: "w1".into(),
                title: "main.rs - VS Code".into(),
                app: Some("code".into()),
                bounds: None,
                editable: None,
            }),
            frame: Arc::new(image::RgbaImage::from_pixel(
                2,
                2,
                image::Rgba([10, 20, 30, 255]),
            )),
            pointer: None,
        };
        assert_eq!(
            compose_visual_handoff_prompt(raw, Some(&frame), Some("btn:Run"), true),
            raw
        );
        let enriched = compose_visual_handoff_prompt(raw, Some(&frame), Some("btn:Run"), false);
        assert!(enriched.starts_with("[Desktop Context] "));
        assert!(enriched.contains("active_app=code"));
        assert!(enriched.contains("a11y=btn:Run"));
        assert!(enriched.ends_with(raw));
    }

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
            completion: Default::default(),
            permissions: mpsc::channel(1).1,
            admission: Some(owner.admission),
            home: None,
            deadline: Instant::now() + Duration::from_secs(5),
            origin: owner.proposal_origin(),
            cwd: PathBuf::new(),
            client: Some(client),
            attachment: AttachmentState::Bound,
            bound: watch::channel(McpState::Bound(client)).0,
            revoked: watch::channel(None).1,
            cancel: CancellationToken::new(),
            phase: ShellPhase::Prompting,
            progress: mpsc::channel(1).1,
            task: tokio::spawn(async move { exit.await.unwrap_or(Err(ShellFailure::ShellExited)) }),
            result: None,
        });
        (owner, tx)
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_read_waits_until_the_shell_can_restart() {
        let (mut owner, exit) = bound_owner();
        owner.config.prompt_target = PromptTarget::AgentShell;
        owner.config.shell.selected = Some("test".into());
        owner.config.shells.insert(
            "test".into(),
            serde_json::from_value(serde_json::json!({
                "kind": "custom", "desktop": "off", "transport": "text",
                "executable": std::env::current_exe().unwrap().with_file_name("test-shell")
            }))
            .unwrap(),
        );
        let active = owner.shell.active.as_mut().unwrap();
        let request = active.request;
        let cancel = active.cancel.clone();
        active.result = Some(Err(ShellFailure::ShellResumeUnavailable));
        owner.report.outcome = CommandOutcome::Failed;
        owner.settle_turn().await;

        assert!(owner.shell.terminal.is_some());
        assert_eq!(
            owner.shell.read(request),
            IpcResponse::Shell {
                outcome: None,
                text: None,
                error: None,
            }
        );
        assert!(cancel.is_cancelled());
        let retry = Uuid::new_v4();
        let start = ShellRequest::Start {
            request_id: retry,
            prompt: "retry".into(),
        };
        let started = Instant::now();
        assert_eq!(owner.shell_request(start).await, error("shell_busy"));
        assert!(started.elapsed() > Duration::ZERO && started.elapsed() < STOP_DEADLINE);
        assert!(owner.shell.retiring.is_some());

        assert!(exit.send(Err(ShellFailure::ShellExited)).is_ok());
        let event = timeout(Duration::from_secs(1), owner.shell.next())
            .await
            .unwrap();
        assert!(matches!(event, Event::Retired));
        owner.shell_event(event).await;
        assert!(owner.shell.retiring.is_none());
        assert_eq!(
            owner.shell.read(request),
            IpcResponse::Shell {
                outcome: Some(CommandOutcome::Failed),
                text: None,
                error: Some("shell_resume_unavailable".into()),
            }
        );
        owner
            .start_shell(retry, "retry".into(), CommandOrigin::Cli)
            .unwrap();
        owner.shell.active.take().unwrap().task.abort();
    }

    #[tokio::test]
    async fn callback_loss_uses_this_runs_marker_even_without_phase_delivery() {
        for success in [true, false] {
            let (mut owner, exit) = bound_owner();
            let active = owner.shell.active.as_ref().unwrap();
            let request = active.request;
            let client = active.client.unwrap();
            assert!(
                active
                    .completion
                    .transition(Completion::Starting, Completion::Negotiating)
            );
            assert!(
                active
                    .completion
                    .transition(Completion::Negotiating, Completion::Prompting)
            );
            assert!(
                active
                    .completion
                    .transition(Completion::Prompting, Completion::TerminalSeen)
            );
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
                assert!(
                    active
                        .completion
                        .transition(Completion::Starting, Completion::Negotiating)
                );
                assert!(
                    active
                        .completion
                        .transition(Completion::Negotiating, Completion::Prompting)
                );
                assert!(
                    active
                        .completion
                        .transition(Completion::Prompting, Completion::TerminalSeen)
                );
                owner.held.state = HeldInputState::ReleasePending;
            }
            owner.shell_disconnected().await;
            assert!(cancel.is_cancelled());
            assert!(!owner.shell.running());
            assert!(owner.held.clear());
            assert!(owner.shell.terminal.as_ref().unwrap().result.is_err());
        }
    }

    #[tokio::test]
    async fn shell_summary_preserves_outcome_and_never_relabels_revoked_text() {
        for mode in ["clean", "opaque", "protected_then_clear", "credential"] {
            let (mut owner, _exit) = bound_owner();
            let stamp = owner.admission;
            let active = owner.shell.active.as_mut().unwrap();
            assert!(
                active
                    .completion
                    .transition(Completion::Starting, Completion::Negotiating)
            );
            assert!(
                active
                    .completion
                    .transition(Completion::Negotiating, Completion::Prompting)
            );
            assert!(
                active
                    .completion
                    .transition(Completion::Prompting, Completion::TerminalSeen)
            );
            let id = active.origin.turn_id;
            let completion = active.completion.clone();
            if mode == "opaque" {
                active.admission = None;
            }
            active.result = Some(Ok(ShellReply {
                text: if mode == "credential" {
                    "Bearer private".into()
                } else {
                    "界".repeat(1000)
                },
                resume: None,
            }));
            if mode == "protected_then_clear" {
                owner.admission.protection_revision += 1;
                owner.protected_input = false;
            }
            owner.report.outcome = CommandOutcome::AppliedUnverified;
            owner.finish_command();
            if mode == "protected_then_clear" {
                assert!(owner.context.episodes.is_empty());
                continue;
            }
            let [crate::models::Episode::Shell(summary)] = owner.context.episodes.as_slice() else {
                panic!("Expected a single shell settlement");
            };
            assert_eq!(summary.turn_id, id);
            assert_eq!(summary.outcome, CommandOutcome::AppliedUnverified);
            if mode == "clean" {
                let (source, text) = summary.reply.as_ref().unwrap();
                assert_eq!(*source, stamp);
                assert_eq!(text.as_str(), "界".repeat(682));
            } else {
                assert!(summary.reply.is_none());
            }
            assert_eq!(completion.load(), Completion::Settled);
            assert!(owner.finish_shell_summary().is_none());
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
