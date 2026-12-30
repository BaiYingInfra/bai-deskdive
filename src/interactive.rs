use std::io::{self, BufRead, IsTerminal, Write};

use deskdive::{
    control::{
        CommandOrigin, CommandOutcome, ControlError, ControlHandle, FailureDetail, SessionEvent,
        SessionState, TaskKind,
    },
    daemon::{DaemonIpc, IpcRequest, IpcResponse, ShellRequest},
    host::{Host, HostError, IpcHost},
    i18n::{I18nCatalog, Locale, MsgKey::*},
};
use tokio::sync::mpsc;

use super::Error;

#[derive(Clone, Default)]
pub struct Stderr {
    pub transcript: Option<transcript::Sink>,
}

impl Stderr {
    pub fn line(&self, message: impl std::fmt::Display) {
        if let Some(sink) = &self.transcript {
            sink.emit(transcript::Entry::Notice(&message.to_string()));
        } else {
            let _ = writeln!(io::stderr(), "{message}");
        }
    }
}

/// Standalone only. The caller opts in by creating a sink and forwarding
/// speech directly to it, without publishing a session event.
#[allow(
    dead_code,
    reason = "The standalone CLI binds this observer separately"
)]
pub mod transcript {
    use super::{IsTerminal, Write, io, mpsc};
    use std::{
        sync::mpsc as sync,
        thread::{self, JoinHandle},
        time::Duration,
    };

    pub enum Entry<'a> {
        Notice(&'a str),
        Partial(&'a str),
        Final(&'a str),
        Step(&'a str),
        Ignored { reason: &'a str, text: &'a str },
    }

    enum Message {
        Line(String),
        Drain(sync::Sender<()>),
    }

    #[derive(Clone)]
    pub struct Sink(mpsc::Sender<Message>);

    impl Sink {
        pub fn stderr() -> io::Result<Self> {
            // A blocked pipe must not hold the process-wide stderr lock.
            let stderr = io::stderr();
            #[cfg(any(unix, windows))]
            if !stderr.is_terminal() {
                #[cfg(unix)]
                let pipe = {
                    use std::os::fd::AsFd;
                    stderr.as_fd().try_clone_to_owned()
                };
                #[cfg(windows)]
                let pipe = {
                    use std::os::windows::io::AsHandle;
                    stderr.as_handle().try_clone_to_owned()
                };
                if let Ok(pipe) = pipe {
                    return Self::with_writer(std::fs::File::from(pipe)).map(|(sink, _)| sink);
                }
            }
            Self::with_writer(stderr).map(|(sink, _)| sink)
        }

        pub(crate) fn with_writer(
            mut writer: impl Write + Send + 'static,
        ) -> io::Result<(Self, JoinHandle<()>)> {
            let (tx, mut rx) = mpsc::channel(16);
            // A full pipe must never block the runtime or its shutdown.
            let worker = thread::Builder::new()
                .name("deskdive-transcript".into())
                .spawn(move || {
                    while let Some(message) = rx.blocking_recv() {
                        match message {
                            Message::Line(line) => {
                                if writer.write_all(line.as_bytes()).is_err() {
                                    break;
                                }
                            }
                            Message::Drain(done) => {
                                let _ = done.send(());
                            }
                        }
                    }
                })?;
            Ok((Self(tx), worker))
        }

        pub fn emit(&self, entry: Entry<'_>) {
            let Ok(slot) = self.0.try_reserve() else {
                return;
            };
            let (mut line, text) = match entry {
                Entry::Notice(text) => (String::new(), text),
                Entry::Partial(text) => (String::from("Draft: "), text),
                Entry::Final(text) => (String::from("Final: "), text),
                Entry::Step(text) => (String::from("Step: "), text),
                Entry::Ignored { reason, text } => {
                    let mut line = String::from("Ignored (");
                    append(&mut line, reason, 64);
                    line.push_str("): ");
                    (line, text)
                }
            };
            append(&mut line, text, 512);
            line.push('\n');
            slot.send(Message::Line(line));
        }

        // Only after runtime shutdown, give the last diagnostic a chance to
        // reach a healthy reader. Never join a worker stuck in an OS write.
        pub fn drain(&self) {
            let (done, received) = sync::channel();
            if self.0.try_send(Message::Drain(done)).is_ok() {
                let _ = received.recv_timeout(Duration::from_millis(25));
            }
        }
    }

    fn append(line: &mut String, value: &str, limit: usize) {
        for (i, c) in value.chars().enumerate() {
            if i == limit {
                line.push('…');
                break;
            }
            if c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                line.extend(c.escape_default());
            } else {
                line.push(c);
            }
        }
    }
}

// A pending Tokio stdin read can keep runtime shutdown waiting for Enter
// after Stop or double-Escape. The console reader owns no session resources.
fn console() -> io::Result<mpsc::Receiver<io::Result<String>>> {
    let (tx, rx) = mpsc::channel(8);
    std::thread::Builder::new()
        .name("deskdive-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                let failed = line.is_err();
                if tx.blocking_send(line).is_err() || failed {
                    break;
                }
            }
        })?;
    Ok(rx)
}

fn show(
    state: SessionState,
    cause: Option<deskdive::control::PauseCause>,
    error_pause: bool,
    locale: Locale,
    stderr: &Stderr,
) {
    let key = match state {
        SessionState::Ready => StatusReady,
        SessionState::Listening => StatusListening,
        SessionState::Running | SessionState::Reviewing => StatusRunning,
        SessionState::Paused => cause.map_or(
            if error_pause {
                StatusPausedError
            } else {
                StatusPausedShort
            },
            |cause| cause.message_key(),
        ),
        SessionState::Editing => StatusEditing,
        SessionState::Terminated => StatusStopped,
    };
    stderr.line(I18nCatalog::new(locale).text(key));
}

async fn shell_selected(control: &ControlHandle, text: &str) -> Result<bool, ControlError> {
    Ok(control.routes_to_shell(CommandOrigin::Cli, text)
        && control
            .shell_status()
            .await?
            .is_some_and(|s| s.selected.is_some()))
}

async fn submit_line(
    control: &ControlHandle,
    text: String,
) -> Result<Option<uuid::Uuid>, ControlError> {
    if shell_selected(control, &text).await? {
        let request_id = uuid::Uuid::new_v4();
        return match control
            .shell(ShellRequest::Start {
                request_id,
                prompt: text,
            })
            .await?
        {
            IpcResponse::Accepted => Ok(Some(request_id)),
            IpcResponse::Error { code, .. } => Err(ControlError::InvalidRequest(code)),
            _ => Err(ControlError::Unavailable),
        };
    }
    control.command(text).await?;
    Ok(None)
}

fn show_reply(reply: IpcResponse) -> Result<bool, Error> {
    match reply {
        IpcResponse::Shell {
            error: Some(code), ..
        }
        | IpcResponse::Error { code, .. } => Err(code.into()),
        IpcResponse::Shell {
            text,
            outcome: Some(outcome),
            ..
        } => {
            if let Some(text) = text {
                writeln!(io::stdout(), "{}", text.trim_end_matches('\n'))?;
            }
            match outcome {
                CommandOutcome::Completed => {}
                CommandOutcome::Planned => Stderr::default().line("Planned"),
                CommandOutcome::AppliedUnverified => {
                    Stderr::default().line("Applied without verification")
                }
                _ => return Err("The command did not finish.".into()),
            }
            Ok(true)
        }
        IpcResponse::Shell { .. } => Ok(false),
        _ => Err("Unexpected shell response".into()),
    }
}

fn host_interactive_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1" || v == "true")
}

pub async fn run(
    control: &ControlHandle,
    prompt: Option<String>,
    locale: Locale,
    stderr: &Stderr,
) -> Result<(), Error> {
    let mut events = control.events().await?;
    let interactive = io::stdin().is_terminal();
    let keep_alive =
        interactive || host_interactive_enabled(std::env::var_os("DESKDIVE_HOST_INTERACTIVE").as_deref());
    let mut lines = console()?;
    let initial = control.status().await?;
    let mut eof = false;
    let mut writing = false;
    let mut failed = false;
    let mut pending = false;
    let mut request = None;
    stderr.line("Type a command, /resume or quit.");
    show(
        initial.state,
        initial.pause_cause,
        initial.error_pause,
        locale,
        stderr,
    );
    if initial.state == SessionState::Terminated {
        return Ok(());
    }
    let mut terminal = None;
    if let Some(text) = prompt {
        if !interactive && !shell_selected(control, &text).await? {
            terminal = Some(Box::pin(
                control.command_with_origin(CommandOrigin::LocalText, text),
            ));
        } else {
            request = submit_line(control, text).await?;
            pending = request.is_some()
                || matches!(
                    control.status().await?.state,
                    SessionState::Running | SessionState::Reviewing
                );
        }
    }
    // Drain a command already accepted from stdin or --prompt. Continuous
    // voice input alone must never keep a closed terminal session running.
    while !eof || pending || terminal.is_some() {
        tokio::select! {
            biased;
            event = events.recv() => match event? {
                SessionEvent::State(state) => {
                    if writing {
                        writeln!(io::stdout())?;
                        writing = false;
                    }
                    if state == SessionState::Paused {
                        let status = control.status().await?;
                        if status.state == state {
                            show(state, status.pause_cause, status.error_pause, locale, stderr);
                            let review = status.supervision.and_then(|s| s.handoff);
                            for key in deskdive::control::HandoffStatus::notices(review, control.handoff_stop_failed()) {
                                stderr.line(I18nCatalog::new(locale).text(key));
                            }
                        }
                    } else {
                        show(state, None, false, locale, stderr);
                    }
                    if state == SessionState::Terminated {
                        break;
                    }
                    if !matches!(state, SessionState::Running | SessionState::Reviewing) {
                        pending = false;
                        if let Some(request_id) = request.take() {
                            match show_reply(control.shell(ShellRequest::Read { request_id }).await?) {
                                Ok(true) => {}
                                Ok(false) => {
                                    request = Some(request_id);
                                    pending = true;
                                }
                                Err(e) if interactive => {
                                    stderr.line(e);
                                    failed = true;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                }
                SessionEvent::Text(delta) => {
                    let mut stdout = io::stdout().lock();
                    stdout.write_all(delta.as_bytes())?;
                    stdout.flush()?;
                    writing = true;
                }
                SessionEvent::Error(reason) if !keep_alive => {
                    if let Ok(status) = control.status().await
                        && status.state == SessionState::Paused {
                        show(status.state, status.pause_cause, status.error_pause, locale, stderr);
                    }
                    return Err(reason.into());
                }
                SessionEvent::Error(reason) => {
                    if !interactive
                        && let Ok(status) = control.status().await
                        && status.state == SessionState::Paused
                    {
                        show(status.state, status.pause_cause, status.error_pause, locale, stderr);
                    }
                    stderr.line(reason);
                    failed = true;
                }
            },
            outcome = async { terminal.as_mut().unwrap().await }, if terminal.is_some() => {
                terminal = None;
                let outcome = outcome?;
                while let Ok(event) = events.try_recv() {
                    match event {
                        SessionEvent::Text(delta) => {
                            let mut stdout = io::stdout().lock();
                            stdout.write_all(delta.as_bytes())?;
                            stdout.flush()?;
                            writing = true;
                        }
                        SessionEvent::Error(reason) if !interactive => return Err(reason.into()),
                        SessionEvent::Error(reason) => {
                            stderr.line(reason);
                            failed = true;
                        }
                        _ => {}
                    }
                }
                failed |= matches!(outcome, CommandOutcome::Blocked | CommandOutcome::Failed);
            }
            line = lines.recv(), if !eof => {
                let Some(line) = line else {
                    eof = true;
                    continue;
                };
                let line = line?;
                let text = line.trim();
                if text.is_empty() {
                    continue;
                }
                if text.eq_ignore_ascii_case("quit") || matches!(text, "/quit" | "/stop") {
                    // The operator has already seen any recoverable error.
                    if interactive {
                        failed = false;
                    }
                    break;
                }
                let reconnect = text == "/reconnect";
                let resume = text == "/resume";
                let mute = text == "/mute";
                let unmute = text == "/unmute";
                let pause = text == "/pause";
                let retry_speech = text == "/retry-speech";
                let is_ptt_cmd = matches!(
                    text,
                    "/ptt-mode on" | "/ptt-mode off" | "/ptt-down" | "/ptt-up"
                );
                let ptt_ctrl = deskdive::models::speech::vad::PttController::global();
                let result = if reconnect {
                    control.reconnect_monitor().await
                } else if text == "/ptt-mode on" {
                    ptt_ctrl.set_enabled(true);
                    stderr.line("Step: 已切换为按住说话（PTT）模式");
                    Ok(())
                } else if text == "/ptt-mode off" {
                    ptt_ctrl.set_enabled(false);
                    stderr.line("Step: 已切换为自由对话（VAD）模式");
                    Ok(())
                } else if text == "/ptt-down" {
                    ptt_ctrl.press();
                    Ok(())
                } else if text == "/ptt-up" {
                    ptt_ctrl.release();
                    Ok(())
                } else if retry_speech {
                    control.retry_speech().await.map(|ok| {
                        if !ok {
                            stderr.line("Step: 没有可重试的失败语音（已过期或为空）");
                        }
                    })
                } else if mute {
                    control.set_muted(true).await
                } else if unmute {
                    control.set_muted(false).await
                } else if pause {
                    control.pause().await
                } else if resume && interactive {
                    control.resume_local().await
                } else if resume {
                    control.resume().await
                } else {
                    submit_line(control, line).await.map(|id| request = id)
                };
                match result {
                    Ok(()) => {
                        if reconnect {
                            stderr.line("Physical input monitor reconnected. Press or move on desktop, then run /resume.");
                        } else {
                            let is_meta =
                                resume || mute || unmute || pause || retry_speech || is_ptt_cmd;
                            if !is_meta {
                                pending = request.is_some() || matches!(control.status().await?.state, SessionState::Running | SessionState::Reviewing);
                            }
                            failed = false;
                        }
                    }
                    Err(ControlError::Blocked(_)) if keep_alive => {
                        failed = true;
                        stderr.line("Use /reconnect if the monitor disconnected or /resume after a pause.");
                    }
                    Err(ControlError::Model(deskdive::models::ModelError::Unavailable(reason))) if keep_alive => {
                        failed = true;
                        stderr.line(reason);
                    }
                    Err(ControlError::Desktop(e)) if keep_alive => {
                        failed = true;
                        stderr.line(format_args!("{e}. Use /reconnect after restoring physical input."));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    if writing {
        writeln!(io::stdout())?;
    }
    if failed {
        return Err("The command did not finish.".into());
    }
    Ok(())
}

pub fn task_name(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::Run => "run",
        TaskKind::Plan => "plan",
        TaskKind::Guide => "guide",
    }
}

async fn show_attached(host: &IpcHost, startup: bool) -> Result<(), Error> {
    let status = host.daemon_status().await?;
    let review = status.session.supervision.as_ref().and_then(|s| s.handoff);
    let stderr = Stderr::default();
    if startup {
        stderr.line(format_args!(
            "task_kind={} stop=[deskdive stop, /stop{}]",
            task_name(status.settings.mode),
            if cfg!(unix) { ", SIGUSR1" } else { "" }
        ));
    }
    let ui = I18nCatalog::new(status.settings.locale);
    if let Some(name) = status.shell.and_then(|s| s.selected) {
        stderr.line(format_args!(
            "{name} · {}",
            ui.text(deskdive::i18n::MsgKey::ShellScopeDisclosure)
        ));
    }
    for key in
        deskdive::control::HandoffStatus::notices(review, status.recording.error_code.is_some())
    {
        stderr.line(ui.text(key));
    }
    show(
        status.session.state,
        status.session.pause_cause,
        status.session.error_pause,
        status.settings.locale,
        &stderr,
    );
    Ok(())
}

fn failure_message(detail: FailureDetail) -> String {
    let mut message = format!("Command failed ({:?}, {:?})", detail.stage, detail.kind);
    if let Some(code) = detail.http_status {
        message.push_str(&format!(" HTTP {code}"));
    }
    if let Some(code) = detail.rpc_code {
        message.push_str(&format!(" RPC {code}"));
    }
    if let Some(code) = detail.os_error {
        message.push_str(&format!(" OS error {code}"));
    }
    message
}

async fn attached_shell(
    host: &IpcHost,
    ipc: &dyn DaemonIpc,
    prompt: String,
    locale: Locale,
) -> Result<(), Error> {
    let request_id = uuid::Uuid::new_v4();
    // Inspect the wire acknowledgement before a host error can erase its code
    // or turn a dropped reply into a generic unavailability message.
    let start = IpcRequest::Shell(ShellRequest::Start { request_id, prompt });
    match ipc.request(start).await {
        Ok(IpcResponse::Accepted) => {}
        Ok(IpcResponse::Error { code, .. }) => {
            return Err(ControlError::InvalidRequest(code).into());
        }
        Ok(IpcResponse::Busy { owner }) => return Err(HostError::Busy(owner).into()),
        Err(error) if deskdive::cli::uncertain_ack(&error) => {
            Stderr::default().line(format_args!(
                "{} {request_id}",
                I18nCatalog::new(locale).text(PromptChecking)
            ));
        }
        Err(error) => return Err(HostError::Io(error).into()),
        Ok(_) => {
            return Err(
                HostError::ProtocolMismatch("Unexpected shell acknowledgement".into()).into(),
            );
        }
    }
    // Accepted work and a missing acknowledgement both retain the original ID.
    loop {
        let reply = host.shell(ShellRequest::Read { request_id }).await?;
        if show_reply(reply)? {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// IPC v2 returns a terminal acknowledgement per prompt. Closing the console
/// detaches without stopping the resident session.
pub async fn attached(
    host: &IpcHost,
    ipc: &dyn DaemonIpc,
    shell_peer: Option<uuid::Uuid>,
    prompt: Option<String>,
) -> Result<(), Error> {
    let mut lines = console()?;
    let mut first = prompt;
    show_attached(host, true).await?;
    loop {
        let line = match first.take() {
            Some(prompt) => prompt,
            None => match lines.recv().await {
                Some(line) => line?,
                None => return Ok(()),
            },
        };
        match line.trim() {
            "" => continue,
            "/quit" => return Ok(()),
            text if text.eq_ignore_ascii_case("quit") => return Ok(()),
            "/stop" => return Ok(host.stop().await?),
            "/pause" => host.pause().await?,
            "/resume" => {
                let status = host.daemon_status().await?;
                if status
                    .session
                    .supervision
                    .and_then(|s| s.handoff)
                    .is_some_and(|r| r.local_resume_required)
                {
                    Stderr::default().line(
                        I18nCatalog::new(status.settings.locale).text(ReviewLocalResumeRequired),
                    );
                    continue;
                }
                host.resume().await?;
            }
            "/reconnect" => return Err("Reconnect the monitor at the resident desktop".into()),
            _ => {
                if let Some(nonce) = shell_peer
                    && ControlHandle::shell_prompt(CommandOrigin::Cli, &line)
                {
                    let status = host.daemon_status().await?;
                    if !status.shell_v1 || status.instance.is_none_or(|i| i.nonce != nonce) {
                        return Err(
                            HostError::ProtocolMismatch("daemon instance changed".into()).into(),
                        );
                    }
                    if status.shell.is_some_and(|s| s.selected.is_some()) {
                        attached_shell(host, ipc, line, status.settings.locale).await?;
                        continue;
                    }
                }
                let (outcome, failure, text) = host.prompt(line).await?;
                // IPC v2 projects a blocked finish as Failed without a failure detail.
                if let Some(text) = text
                    && matches!(
                        (outcome, failure),
                        (
                            Some(CommandOutcome::Completed | CommandOutcome::Failed),
                            None
                        ) | (
                            Some(CommandOutcome::AppliedUnverified | CommandOutcome::Blocked),
                            _
                        )
                    )
                {
                    writeln!(io::stdout(), "{}", text.trim_end_matches(['\r', '\n']))?;
                }
                // A later status failure must never overwrite a confirmed outcome.
                let status = show_attached(host, false).await;
                match outcome {
                    Some(
                        CommandOutcome::Failed
                        | CommandOutcome::Incomplete
                        | CommandOutcome::Blocked,
                    ) => {
                        let Some(detail) = failure else {
                            return Err("Command failed".into());
                        };
                        return Err(failure_message(detail).into());
                    }
                    Some(CommandOutcome::Cancelled | CommandOutcome::Stopped) => {
                        return Err("Command cancelled".into());
                    }
                    Some(CommandOutcome::Planned) => {
                        let _ = writeln!(io::stderr(), "Planned");
                    }
                    Some(CommandOutcome::AppliedUnverified) => {
                        if let Some(detail) = failure {
                            return Err(format!(
                                "Applied without verification. {}",
                                failure_message(detail)
                            )
                            .into());
                        }
                        let _ = writeln!(io::stderr(), "Applied without verification");
                    }
                    Some(CommandOutcome::Completed) | None => {}
                }
                status?;
                continue;
            }
        }
        show_attached(host, false).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::host_interactive_enabled;
    use std::ffi::OsStr;

    #[test]
    fn host_interactive_flag_only_accepts_explicit_truthy_values() {
        assert!(host_interactive_enabled(Some(OsStr::new("1"))));
        assert!(host_interactive_enabled(Some(OsStr::new("true"))));
        assert!(!host_interactive_enabled(Some(OsStr::new("0"))));
        assert!(!host_interactive_enabled(Some(OsStr::new("false"))));
        assert!(!host_interactive_enabled(Some(OsStr::new(""))));
        assert!(!host_interactive_enabled(None));
    }
}
