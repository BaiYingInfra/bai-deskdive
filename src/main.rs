use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{CommandFactory, Parser};
use deskdive::cli::{StartupCode, StartupFailure, StartupStage};
use deskdive::{
    audio, bench,
    cli::{
        Cli, Command, DaemonCommand, DaemonProcess, ExitStatusCode, ManagementError, TaskOptions,
        bare_command, dispatch_config, dispatch_credentials, dispatch_management,
        dispatch_provider, dispatch_record, dispatch_session, ipc_error_exit,
        ipc_management_output, ipc_permission_denied_error, machine_error, print_result_localized,
    },
    config::{
        AppConfig, CredentialsStore, EnvFileStore, MemoryStore, RoleRoutes, default_config_dir,
    },
    control::{self, ControlHandle, ControlRuntime, DesktopClaim, TaskKind},
    daemon::{
        DaemonIpc, DaemonServer, IpcRequest, IpcResponse, LocalIpcClient, spawn_ipc_listeners,
        spawn_ipc_server, watch::Watcher,
    },
    desktop::{self, DesktopBackend},
    host::{HostError, IpcHost, ShellRouteError},
    i18n::{I18nCatalog, Locale, MsgKey},
    logging::{self, LogOverrides, LoggingSettings, ProcessRole},
    mcp,
    models::{BrainPlan, Catalog, DecisionPlan, ModelBundle, ModelError, RoutePlan, SessionMeter},
    overlay::{self, Overlay},
    recording,
    runtime_scope::RuntimePaths,
    telemetry::JsonlLedger,
    tui,
};

mod doctor;
#[cfg(target_os = "linux")]
mod headless;
mod interactive;
use interactive::Stderr;

type Error = Box<dyn std::error::Error + Send + Sync>;

fn default_toml_path() -> Result<PathBuf, Error> {
    Ok(default_config_dir()
        .ok_or("Home directory unavailable")?
        .join("deskdive.toml"))
}

#[cfg(any(target_os = "macos", test))]
fn needs_appkit(cli: &Cli) -> bool {
    match &cli.command {
        Some(Command::Mcp {
            print_config,
            headless,
            attach_only,
        }) => !print_config && !headless && !attach_only,
        Some(Command::Run { options, .. } | Command::Plan(options) | Command::Guide(options)) => {
            !options.headless
        }
        Some(Command::Doctor {
            auth,
            list_microphones,
            test_microphone,
            ..
        }) => !auth && !list_microphones && test_microphone.is_none(),
        Some(Command::SelfCheck) | Some(Command::Daemon(deskdive::cli::DaemonCommand::Run)) => true,
        Some(Command::Bench { gui, .. }) => *gui,
        _ => false,
    }
}

fn cli_app_config(cli: &Cli) -> Result<AppConfig, Error> {
    if let Some(path) = &cli.config {
        // Keep a missing explicit file distinct from an invalid document.
        std::fs::symlink_metadata(path)?;
    }
    let (loaded, _) = deskdive::config::load(cli.config.as_deref())?;
    let mut config = match &cli.command {
        Some(Command::Run {
            task_kind, options, ..
        }) => {
            let mut app = loaded.interactive(options.text_only)?;
            if let Some(kind) = task_kind {
                app.control.task_kind = *kind;
            }
            app
        }
        Some(Command::Doctor { .. }) => loaded.interactive(false)?,
        _ => loaded.app,
    };
    if matches!(cli.command, Some(Command::Bench { .. })) {
        config.routing.speech = "disabled".into();
    }
    Ok(config)
}

fn management_app_config(cli: &Cli) -> Result<(PathBuf, AppConfig), Error> {
    let path = match &cli.config {
        Some(file) => std::path::absolute(file)?,
        None => default_toml_path()?,
    };
    Ok((path, deskdive::cli::owner_settings(cli.config.as_deref())?))
}

fn run_dir() -> io::Result<PathBuf> {
    Ok(RuntimePaths::resolve()?.scoped.clone())
}

fn sanitized_id(value: &str) -> String {
    let mut out: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.:".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || !out.as_bytes()[0].is_ascii_alphanumeric() {
        out.insert(0, 'x');
    }
    out.truncate(96);
    out
}

fn desktop_claim(app: &AppConfig) -> Result<Option<DesktopClaim>, Error> {
    if app.control.task_kind != TaskKind::Run {
        return Ok(None);
    }
    Ok(Some(DesktopClaim::try_acquire_paths(
        RuntimePaths::resolve()?,
    )?))
}

/// A tool server has no speech or Brain turns. The resident host can also
/// supervise local work while an optional cloud route is unconfigured.
fn configure_host_roles(
    app: &AppConfig,
    store: &EnvFileStore,
    command: &Command,
) -> Result<RoleRoutes, ModelError> {
    let mcp = matches!(command, Command::Mcp { .. });
    let host = mcp || matches!(command, Command::Daemon(DaemonCommand::Run));
    let shell = matches!(command, Command::Run { .. })
        && app.routing.prompt_target == deskdive::config::PromptTarget::AgentShell;
    let mut routing = app.routing.clone();
    if mcp {
        routing.speech = "disabled".into();
        routing.brain = "disabled".into();
    }
    for (role, route, fallback) in [
        ("brain", &mut routing.brain, "disabled"),
        ("speech", &mut routing.speech, "disabled"),
        ("decide", &mut routing.decide, "local"),
        ("motor", &mut routing.motor, "direct"),
        ("verify", &mut routing.verify, "os"),
    ] {
        // A shell can run without credentials for the dormant native Brain.
        if !(host || role == "decide" || shell && role == "brain") {
            continue;
        }
        let Some(provider) = app.active_provider(role, route)? else {
            continue;
        };
        match store.resolve(&provider) {
            Ok(_) => continue,
            Err(ModelError::MissingEnv { .. }) => {
                tracing::warn!(target: "deskdive::cli",
                    role,
                    fallback,
                    "Missing credential, using built-in route for this session"
                );
                *route = fallback.into();
            }
            Err(error) => return Err(error),
        }
    }
    if (host || shell)
        && routing.brain.provider() == "disabled"
        && routing.speech.provider() == "passthrough"
    {
        routing.speech = "disabled".into();
    }
    Ok(routing)
}

fn bind_runtime(
    app: &AppConfig,
    store: &EnvFileStore,
    ledger: Arc<JsonlLedger>,
) -> Result<(ModelBundle, ControlRuntime, DecisionPlan), ModelError> {
    let plan = RoutePlan::resolve(app, &Catalog::builtin())?;
    let meter = SessionMeter::new(app.control.max_session_micro_usd);
    meter.set_usage_sink(deskdive::telemetry::usage::auxiliary_usage_sink(
        ledger.clone(),
    ));
    let mut models = plan.bind_with_pending(app, store, &meter, &app.shell_pending())?;
    models.speech =
        deskdive::models::speech::with_eot(models.speech, app.control.speech_eot.as_ref())?;
    let (provider, model, tariff) = match &plan.brain {
        BrainPlan::Remote(route) => (
            route.engine.as_str(),
            route.model.as_deref().unwrap_or("unknown"),
            route.tariff,
        ),
        BrainPlan::Disabled => ("disabled", "unknown", None),
    };
    let runtime = ControlRuntime {
        voice_output: deskdive::models::voice_output::build_with_store(
            &app.voice_output,
            store,
            meter.clone(),
        )?,
        pricing: Some(Arc::new(move |usage| {
            tariff.map(|rate| rate.quote_micro_usd(&usage))
        })),
        session_meter: Some(meter),
        telemetry: Some((ledger, sanitized_id(provider), sanitized_id(model))),
        ..Default::default()
    };
    Ok((models, runtime, plan.decide))
}

struct DesktopRuntime {
    desktop: Arc<dyn DesktopBackend>,
    models: ModelBundle,
    server: Option<DaemonServer>,
    timeline: Option<bench::ControlTimeline>,
    startup: String,
}

/// Bind the full policy before the watcher, Owner or Frame Tap sees the desktop.
/// Only this launch's config carries the merged exclusions. The backend owns the revision.
fn bind_visibility(
    desktop: &dyn DesktopBackend,
    app: AppConfig,
) -> Result<(AppConfig, u64), desktop::DesktopError> {
    let visibility = desktop::effective_visibility(&app.privacy, &app.boundaries);
    desktop.configure_visibility(&visibility.privacy)?;
    desktop.configure_boundaries(&app.boundaries);
    let app = AppConfig {
        privacy: visibility.privacy,
        ..app
    };
    Ok((app, desktop.visibility_revision()))
}

/// Acquire exclusive input ownership before constructing any acting Owner.
/// Passive and attached benchmarks need only the capture and inference adapters.
async fn launch(
    command: &Command,
    mut app: AppConfig,
    hud: overlay::HudOptions,
    config_path: PathBuf,
    attached: bool,
    auto_hud: bool,
    stderr: &Stderr,
) -> Result<DesktopRuntime, Error> {
    let external = app.surface.source == deskdive::config::SurfaceSource::External;
    let resident = matches!(command, Command::Daemon(DaemonCommand::Run));
    let local = !attached && !matches!(command, Command::Bench { gui: false, .. });
    let root = default_config_dir().ok_or("Home directory unavailable")?;
    let store = EnvFileStore::new(root.join("env"));
    if local {
        app.bind_shell_routes(&store);
        if matches!(
            command,
            Command::Run { .. } | Command::Daemon(DaemonCommand::Run)
        ) && app.routing.prompt_target == deskdive::config::PromptTarget::AgentShell
            && let Some(profile) = app
                .shell
                .selected
                .as_ref()
                .and_then(|id| app.shells.get(id))
        {
            profile.validate_route(&app, &store)?;
        }
    }
    let claim = if local { desktop_claim(&app)? } else { None };
    let native = local
        .then(|| configure_host_roles(&app, &store, command))
        .transpose()?;
    #[cfg(target_os = "linux")]
    if let Some(gap_ms) = app.control.x11_repeat_key_gap_ms {
        deskdive::desktop::X11Desktop::set_repeat_key_gap_ms(gap_ms);
    }
    let desktop: Arc<dyn DesktopBackend> = if external {
        let mut settings = app.surface.external.clone().ok_or("adapter_unavailable")?;
        settings.allow_control &= local && claim.is_some();
        let dir = run_dir()?;
        fs_ensure_private_dir(&dir)?;
        let target = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("surface.lock"))?;
        deskdive::surface::external::AdapterDesktop::launch(
            &settings,
            deskdive::config::HARD_MAX_HOLD_MS,
            target,
        )
        .await?
    } else {
        #[cfg(target_os = "linux")]
        let native = linux_desktop(command, &app.control, stderr)?;
        #[cfg(not(target_os = "linux"))]
        let native = desktop::platform_desktop()?;
        native
    };
    let (mut app, visibility_revision) = bind_visibility(&*desktop, app)?;
    let Some(native) = native else {
        let models = deskdive::models::routing::build_models_for_app(&app, &store)?;
        return Ok(DesktopRuntime {
            desktop,
            models,
            server: None,
            timeline: None,
            startup: String::new(),
        });
    };
    // Shell admission uses the configured routes. Fallbacks apply only to native adapters.
    let owner = control::ControlConfig::from(&app);
    app.routing = native;
    let ledger = Arc::new(JsonlLedger::new(root.join("telemetry"))?);
    let (mut models, mut runtime, decision) = bind_runtime(&app, &store, ledger.clone())?;
    let timeline = matches!(command, Command::Bench { .. })
        .then(|| bench::ControlTimeline::new(app.routing.brain.provider(), false));
    runtime.timeline = timeline.as_ref().map(bench::ControlTimeline::sink);
    if let Some(sink) = stderr.transcript.clone() {
        use control::TranscriptEntry;
        use interactive::transcript::Entry;
        runtime.transcript = Some(Arc::new(move |entry| {
            sink.emit(match entry {
                TranscriptEntry::Partial(text) => Entry::Partial(text),
                TranscriptEntry::Final(text) => Entry::Final(text),
                TranscriptEntry::Step(text) => Entry::Step(text),
                TranscriptEntry::Ignored { reason, text } => Entry::Ignored { reason, text },
            });
        }));
    }
    if matches!(command, Command::Run { dev: true, .. }) {
        let stderr = stderr.clone();
        models.brain =
            deskdive::models::brain::with_standalone_trace_sink(models.brain, move |line| {
                stderr.line(line)
            });
    }
    let headless = match command {
        Command::Mcp { headless, .. } => *headless || !desktop.capabilities().capture,
        Command::Run { options, .. } => options.headless,
        _ => false,
    };
    let overlay: Arc<dyn Overlay> = if headless {
        Arc::new(overlay::NoopOverlay::new())
    } else {
        match overlay::platform_overlay_with_options(hud.clone()) {
            Ok(overlay) => overlay,
            Err(overlay::OverlayError::Unavailable(_)) if auto_hud || external => {
                Arc::new(overlay::NoopOverlay::new())
            }
            Err(error) => return Err(error.into()),
        }
    };
    let (audio, recording) = if resident || matches!(command, Command::Run { .. }) {
        let audio_tap = audio::AudioTap::new();
        let audio = if !matches!(
            command,
            Command::Run {
                options: TaskOptions {
                    text_only: true,
                    ..
                },
                ..
            }
        ) && (models.capabilities.speech_input
            || models.capabilities.brain_audio_output
            || runtime.voice_output.is_some())
        {
            match audio::platform_audio_with_microphone(
                app.control.microphone.as_deref(),
                Some(audio_tap.clone()),
            )
            .await
            {
                Ok(audio) => {
                    if let (Some(sink), Some(session)) =
                        (stderr.transcript.clone(), audio.session())
                        && std::env::var("DESKDIVE_MIC_LEVEL").as_deref() == Ok("1")
                    {
                        session.set_level_sink(Arc::new(move |level| {
                            sink.emit(interactive::transcript::Entry::Notice(&format!(
                                "Level: {level}"
                            )));
                        }));
                    }
                    Some(audio)
                }
                Err(_) if resident && app.control.microphone.is_none() => {
                    tracing::warn!(target: "deskdive::cli", "daemon_audio_unavailable");
                    None
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            None
        };
        let recording = recording::RecordingController::new(
            app.recording.clone(),
            app.control.monitor_id.clone(),
            Some(audio_tap),
        );
        (audio, Some(recording))
    } else {
        (None, None)
    };
    let watcher = (resident && app.watch.enabled && !external).then(|| {
        Watcher::new(
            &app,
            decision,
            runtime.session_meter.clone().expect("bound session meter"),
            models.decider.clone(),
            desktop.clone(),
            overlay.clone(),
        )
    });
    let control = ControlHandle::start_with_runtime(
        owner,
        desktop.clone(),
        overlay.clone(),
        audio.clone(),
        models.clone(),
        runtime,
    )
    .await?;
    if desktop.visibility_revision() != visibility_revision {
        let _ = control.stop().await;
        return Err("Desktop visibility changed during initialization".into());
    }
    if auto_hud && !overlay.is_visible_surface() {
        stderr.line(I18nCatalog::new(hud.locale).text(MsgKey::HudAutoHidden));
    }
    let caps = desktop.capabilities();
    let mut channels = vec!["Ctrl+C"];
    if matches!(command, Command::Run { .. }) || resident {
        channels.push("deskdive stop");
    }
    if caps.physical_input_monitoring {
        channels.push("double-Esc");
    }
    if overlay.is_visible_surface() {
        channels.push("HUD Stop");
    }
    #[cfg(unix)]
    channels.push("SIGUSR1");
    let b = &app.boundaries;
    let startup = format!(
        "task_kind={} private_apps={} blocked_apps={} blocked_regions={} only_apps={} open_url_hosts={} blocked_actions={} protect_password_managers={} capture={} input={} monitor={} stop=[{}]",
        interactive::task_name(app.control.task_kind),
        b.private_apps.len(),
        b.blocked_apps.len(),
        b.blocked_regions.len(),
        b.only_apps.len(),
        b.open_url_hosts.len(),
        b.blocked_actions.len(),
        b.protect_password_managers,
        caps.capture,
        caps.input_injection,
        caps.physical_input_monitoring,
        channels.join(", ")
    );
    let mut server = DaemonServer::new_with_options(
        control,
        overlay,
        config_path,
        &app,
        ledger,
        Some(&hud),
        (!headless).then(deskdive::tray::platform_tray),
        claim,
        Some(desktop.clone()),
    )?;
    if let Some(recording) = recording {
        server = server.with_recording(recording);
    }
    if let Some(watcher) = watcher {
        server = server.with_watcher(watcher);
    }
    if let Some(audio) = audio {
        server = server.with_voice_device(audio);
    }
    Ok(DesktopRuntime {
        desktop,
        models,
        server: Some(server),
        timeline,
        startup,
    })
}

// Register before publishing readiness. This task never waits on a model,
// terminal read, or IPC prompt before dispatching the Owner stop.
#[cfg(unix)]
fn priority_stop(server: &DaemonServer) -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut usr1 = signal(SignalKind::user_defined1())?;
    let server = server.clone();
    let cancel = server.cancellation_token();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                Some(()) = usr1.recv() => {
                    if let IpcResponse::Error { code, .. } = server.request(IpcRequest::Stop).await {
                        tracing::error!(%code, "stop_failed");
                    }
                }
            }
        }
    });
    Ok(())
}

fn read_daemon_logs(
    mut settings: LoggingSettings,
    overrides: &LogOverrides,
) -> io::Result<Vec<String>> {
    // Disabling writes does not preclude explicit reads of an earlier run.
    settings.max_file_bytes = LoggingSettings::default().max_file_bytes;
    let path = logging::resolve_target_path(&settings, overrides, ProcessRole::Daemon)?
        .expect("daemon log path");
    logging::tail(&path, 200)
}

fn log_overrides(cli: &Cli) -> Result<LogOverrides, logging::InitError> {
    Ok(LogOverrides {
        level: cli.log.clone(),
        format: cli.log_format.as_deref().map(str::parse).transpose()?,
        file: cli.log_file.clone(),
        base_dir: cli
            .config
            .as_deref()
            .and_then(|p| p.parent())
            .map(PathBuf::from),
        run_dir: run_dir().ok(),
    })
}

fn log_override_args(cli: &Cli) -> Vec<std::ffi::OsString> {
    let mut args = Vec::new();
    if let Some(level) = &cli.log {
        args.push(format!("--log={level}").into());
    }
    if let Some(format) = &cli.log_format {
        args.push(format!("--log-format={format}").into());
    }
    if let Some(path) = &cli.log_file {
        let mut arg = std::ffi::OsString::from("--log-file=");
        arg.push(path);
        args.push(arg);
    }
    args
}

const BOOTSTRAP: &str = "DESKDIVE_DAEMON_BOOTSTRAP";

/// Only this private, non-inheritable duplicate can reach the parent. Ordinary
/// diagnostics (including those from libraries) never go to the bootstrap pipe.
#[derive(Default)]
struct Bootstrap(Option<std::fs::File>);

impl Bootstrap {
    fn detach() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::fd::{AsFd, AsRawFd};
            let writer = io::stderr().as_fd().try_clone_to_owned()?;
            let null = std::fs::File::create("/dev/null")?;
            // SAFETY: null stays open for dup2, which atomically replaces fd 2.
            if unsafe { libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(Some(writer.into())))
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::{AsHandle, AsRawHandle, IntoRawHandle};
            use windows_sys::Win32::{
                Foundation::CloseHandle,
                System::Console::{STD_ERROR_HANDLE, SetStdHandle},
            };
            let stderr = io::stderr();
            let writer = stderr.as_handle().try_clone_to_owned()?;
            let null = std::fs::File::create("NUL")?;
            // SAFETY: single-threaded child. Transfer NUL to the process and
            // close only the original pipe handle, never the owned duplicate.
            let old = stderr.as_raw_handle();
            if unsafe { SetStdHandle(STD_ERROR_HANDLE, null.as_raw_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let _ = null.into_raw_handle();
            unsafe {
                CloseHandle(old);
            }
            Ok(Self(Some(writer.into())))
        }
    }

    fn fail(&mut self, stage: StartupStage, err: &(dyn std::error::Error + 'static)) {
        let Some(mut writer) = self.0.take() else {
            return;
        };
        let io = err
            .downcast_ref::<io::Error>()
            .or_else(|| err.source()?.downcast_ref::<io::Error>());
        let code = if matches!(stage, StartupStage::Config)
            || matches!(
                err.downcast_ref::<ModelError>(),
                Some(ModelError::Config(_))
            ) {
            StartupCode::InvalidConfig
        } else if io.is_some_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::AddrInUse | io::ErrorKind::AlreadyExists
            )
        }) || matches!(
            err.downcast_ref::<control::ClaimError>(),
            Some(control::ClaimError::Busy(_))
        ) {
            StartupCode::Busy
        } else if matches!(stage, StartupStage::DesktopInit | StartupStage::IpcBind) {
            StartupCode::Unavailable
        } else {
            StartupCode::Failed
        };
        let report = StartupFailure {
            stage,
            code,
            os_error: io.and_then(io::Error::raw_os_error),
        };
        if let Ok(bytes) = serde_json::to_vec(&report) {
            let _ = writer.write_all(&bytes);
        }
    }
}

// Forward only CLI overrides. The process that owns the HUD reads its own
// config and detects its own locale when the user omitted an option.
fn hud_override_args(cli: &Cli) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(monitor) = &cli.hud_monitor {
        args.push(format!("--hud-monitor={monitor}"));
    }
    if cli.hud.is_some() {
        args.extend(["--hud".into(), "auto".into()]);
    }
    if let Some(locale) = cli.locale {
        args.extend(["--locale".into(), locale.tag().into()]);
    }
    for (flag, value) in [
        ("--hud-anchor", serde_json::to_value(cli.hud_anchor)),
        ("--hud-style", serde_json::to_value(cli.hud_style)),
    ] {
        if let Ok(serde_json::Value::String(value)) = value {
            args.extend([flag.into(), value]);
        }
    }
    if let Some(skin) = &cli.skin {
        // Skin IDs can start with a dash. Keep the value attached to its flag.
        args.push(format!("--skin={}", skin.as_str()));
    }
    if cli.hud_top_offset != overlay::DEFAULT_TOP_OFFSET {
        args.extend(["--hud-top-offset".into(), cli.hud_top_offset.to_string()]);
    }
    if let Some(scale) = cli.hud_scale {
        args.extend(["--hud-scale".into(), scale.to_string()]);
    }
    args
}

struct LocalDaemonProcess {
    config: Option<PathBuf>,
    hud_args: Vec<String>,
    log_args: Vec<std::ffi::OsString>,
    #[cfg(target_os = "linux")]
    session: Option<deskdive::session::Session>,
    hud: overlay::HudOptions,
    app: AppConfig,
    config_path: PathBuf,
}

impl LocalDaemonProcess {
    fn from_cli(cli: &Cli, app: AppConfig, config_path: PathBuf) -> Self {
        Self {
            config: cli.config.clone(),
            hud_args: hud_override_args(cli),
            log_args: log_override_args(cli),
            #[cfg(target_os = "linux")]
            session: cli.session,
            hud: cli.hud_options(&app),
            app,
            config_path,
        }
    }

    async fn run_until_signal(
        &self,
        bootstrap: &mut Bootstrap,
    ) -> Result<Option<ExitStatusCode>, Error> {
        let session = launch(
            &Command::Daemon(DaemonCommand::Run),
            self.app.clone(),
            self.hud.clone(),
            self.config_path.clone(),
            false,
            self.hud_args.iter().any(|arg| arg == "--hud"),
            &Stderr::default(),
        )
        .await
        .inspect_err(|e| bootstrap.fail(StartupStage::DesktopInit, e.as_ref()))?;
        let server = session
            .server
            .expect("daemon owns its local session")
            .with_config_explicit(self.config.is_some());
        #[cfg(unix)]
        priority_stop(&server)?;
        let mut task = match spawn_ipc_server(&RuntimePaths::resolve()?.endpoint, server.clone()) {
            Ok(task) => task,
            Err(error) => {
                bootstrap.fail(StartupStage::IpcBind, &error);
                let _ = server.host().control().stop().await;
                return Err(error.into());
            }
        };
        Stderr::default().line(session.startup);
        drop(bootstrap.0.take());
        tracing::info!(target: "deskdive::daemon", "daemon_ready");
        let shutdown = async {
            #[cfg(unix)]
            {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
                tokio::select! {
                    r = tokio::signal::ctrl_c() => r.map(|()| ExitStatusCode::SigInt),
                    _ = sigterm.recv() => Ok(ExitStatusCode::SigTerm),
                }
            }
            #[cfg(not(unix))]
            {
                tokio::signal::ctrl_c()
                    .await
                    .map(|()| ExitStatusCode::SigInt)
            }
        };
        tokio::select! {
            res = &mut task => {
                res.map_err(io::Error::other)??;
                Ok(None)
            }
            sig = shutdown => {
                server.cancellation_token().cancel();
                task.await.map_err(io::Error::other)??;
                Ok(Some(sig?))
            }
        }
    }
}

impl DaemonProcess for LocalDaemonProcess {
    fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            self.run_until_signal(&mut Bootstrap::default())
                .await
                .map_err(io::Error::other)?;
            Ok(())
        })
    }

    fn start(&self) -> io::Result<u32> {
        let exe = std::env::current_exe()?;
        let dir = run_dir()?;
        fs_ensure_private_dir(&dir)?;
        let mut cmd = std::process::Command::new(exe);
        if let Some(cfg) = &self.config {
            cmd.args(["--config"]).arg(cfg);
        }
        cmd.args(&self.hud_args).args(&self.log_args);
        #[cfg(target_os = "linux")]
        if let Some(session) = self.session {
            cmd.args(["--session", session.id()]);
        }
        cmd.args(["daemon", "run"])
            .stdin(std::process::Stdio::null())
            .env(BOOTSTRAP, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::Foundation::{
                HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
            };

            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
            }

            // Inheriting the launcher's pipe writers keeps the UI waiting for EOF.
            for stream in [-10i32, -11, -12] {
                let handle = unsafe { GetStdHandle(stream as u32) };
                if !handle.is_null()
                    && handle != INVALID_HANDLE_VALUE
                    && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            cmd.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        }
        let mut child = cmd.spawn()?;
        let pipe = child.stderr.take().expect("piped bootstrap");
        let (send, report) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if pipe.take(4096).read_to_end(&mut bytes).is_ok()
                && bytes.len() < 4096
                && let Ok(failure) = serde_json::from_slice::<StartupFailure>(&bytes)
            {
                let _ = send.send(failure);
            }
        });
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let probe = std::thread::spawn(move || -> io::Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let client = LocalIpcClient::connect_default();
            while std::time::Instant::now() < deadline {
                if let Some(status) = child.try_wait()? {
                    if let Ok(failure) = report.recv_timeout(std::time::Duration::from_millis(200))
                    {
                        return Err(io::Error::other(failure));
                    }
                    return Err(io::Error::other(format!("daemon exited early ({status})")));
                }
                if let Ok(IpcResponse::Status(status)) = rt.block_on(client.status())
                    && status.instance.as_ref().is_some_and(|meta| {
                        meta.pid == pid
                            && meta.protocol_version == deskdive::host::IPC_PROTOCOL_VERSION
                    })
                {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            child.kill()?;
            child.wait()?;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon did not become ready",
            ))
        });
        probe
            .join()
            .map_err(|_| io::Error::other("probe panicked"))??;
        Ok(pid)
    }

    fn logs(&self) -> io::Result<Vec<String>> {
        read_daemon_logs(
            self.app.logging.clone(),
            &LogOverrides {
                base_dir: self.config_path.parent().map(PathBuf::from),
                ..Default::default()
            },
        )
    }
}

fn fs_ensure_private_dir(dir: &std::path::Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// What to do about the session decision. Free of I/O so the policy can be tested.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Connect to the desktop the decision describes.
    Connect,
    /// Carry on without a display: conversation and tool discovery only.
    NoDisplay(String),
    /// Resolve the session declared by the desktop.
    Assume(deskdive::session::Session, String),
    Fail(String),
}

#[cfg(target_os = "linux")]
const HOW_TO_CHOOSE: &str =
    "Choose with --session wayland or --session x11, or set DESKDIVE_SESSION.";

/// Headless commands can continue without a display unless the user explicitly
/// requested an unsupported backend.
#[cfg(target_os = "linux")]
fn plan(outcome: &deskdive::session::Outcome, optional_display: bool, explicit: bool) -> Plan {
    use deskdive::session::Outcome;
    match outcome {
        Outcome::Ready { .. } => Plan::Connect,
        Outcome::Headless if optional_display => {
            Plan::NoDisplay("No display found. Desktop actions are unavailable.".into())
        }
        Outcome::Headless => Plan::Fail(
            "No display found. Run inside a graphical session, or use \
             `deskdive run --headless --text-only` for conversation only."
                .into(),
        ),
        // Variables point at a display server that is not there. As without any
        // display, these commands still offer conversation and tool discovery.
        Outcome::Unreachable { reason } if optional_display => {
            Plan::NoDisplay(format!("{reason}. Desktop actions are unavailable."))
        }
        Outcome::Unreachable { reason } => Plan::Fail(reason.clone()),
        // A build that cannot drive the detected desktop is no worse off than
        // having no display. But if the user asked for exactly this, say so.
        Outcome::Unsupported { reason, .. } if optional_display && !explicit => {
            Plan::NoDisplay(format!("{reason}. Desktop actions are unavailable."))
        }
        Outcome::Unsupported { reason, .. } => Plan::Fail(reason.clone()),
        Outcome::NeedsChoice {
            reason,
            fallback: None,
        } => Plan::Fail(format!("{reason}. {HOW_TO_CHOOSE}")),
        Outcome::NeedsChoice {
            reason,
            fallback: Some(session),
        } => Plan::Assume(*session, reason.clone()),
    }
}

/// Whether native Wayland is what the decision needs, so that failing to start
/// it is the new code's doing and not the user's X11 setup.
#[cfg(target_os = "linux")]
fn needs_wayland(outcome: &deskdive::session::Outcome) -> bool {
    use deskdive::session::{Outcome, Session};
    match outcome {
        Outcome::Ready { control, .. } => control.backend == Session::Wayland,
        Outcome::Unsupported { session, .. } => *session == Session::Wayland,
        _ => false,
    }
}

/// Resolve the display without reading stdin. Report the backend that will
/// drive the desktop, including any limits on the windows it can reach.
#[cfg(target_os = "linux")]
fn linux_desktop(
    command: &Command,
    settings: &deskdive::config::ControlSettings,
    stderr: &Stderr,
) -> Result<Arc<dyn DesktopBackend>, Error> {
    use deskdive::session::{self, Outcome};

    // These can run without a display, for conversation and tool discovery.
    let optional_display = matches!(
        command,
        Command::Mcp { .. }
            | Command::Run {
                options: TaskOptions { headless: true, .. },
                ..
            }
    );
    let mut outcome = session::resolve();
    let named = matches!(
        &outcome,
        Outcome::Ready {
            how: session::How::Requested(_),
            ..
        } | Outcome::Unsupported {
            how: session::How::Requested(_),
            ..
        }
    );
    let mut step = plan(&outcome, optional_display, named);
    if let Plan::Assume(session, reason) = step {
        stderr.line(format_args!("{reason}. {HOW_TO_CHOOSE}"));
        session::set_requested(session);
        outcome = session::resolve();
        step = plan(&outcome, optional_display, false);
    }
    match step {
        Plan::NoDisplay(why) => {
            stderr.line(why);
            return Ok(Arc::new(headless::NoDisplay));
        }
        Plan::Fail(reason) | Plan::Assume(_, reason) => return Err(reason.into()),
        Plan::Connect => {}
    }
    if let Outcome::Ready { control, how, .. } = &outcome {
        stderr.line(format_args!("Using {} display backend.", control.backend));
        if let Some(note) = control.note {
            stderr.line(note);
        } else if matches!(how, session::How::Detected(_))
            && std::env::var_os("WAYLAND_DISPLAY").is_some()
        {
            stderr.line(HOW_TO_CHOOSE);
        }
        tracing::info!(target: "deskdive::cli", backend = %control.backend, "display_selected");
    }
    match desktop::platform_desktop_with_settings(settings) {
        // The same courtesy once the backend was actually tried: no capture helper, a
        // compositor that went away, or a build without Wayland.
        Err(e) if optional_display && !named && needs_wayland(&outcome) => {
            stderr.line(format_args!("{e}. Desktop actions are unavailable."));
            Ok(Arc::new(headless::NoDisplay))
        }
        other => Ok(other?),
    }
}

#[derive(Debug)]
struct ExitCodeError {
    code: ExitStatusCode,
    announce: bool,
}

impl std::fmt::Display for ExitCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&deskdive::cli::machine_error(self.code))
    }
}

impl std::error::Error for ExitCodeError {}

// IPC and onboarding commands must keep working without a readable configuration.
fn output_locale(cli: &Cli) -> Locale {
    if cli.json {
        return Locale::En;
    }
    cli.locale.unwrap_or_else(|| {
        management_app_config(cli)
            .map(|(_, app)| cli.hud_options(&app).locale)
            .unwrap_or_else(|_| Locale::detect_system())
    })
}

fn emit_management_error(err: ManagementError, json: bool, stderr: &Stderr) -> Result<(), Error> {
    let announce = err.json.is_none() && err.detail.is_none();
    if let Some(payload) = err.json
        && (json || err.detail.is_none())
    {
        print_result_localized(&payload, true, Locale::En)?;
        stderr.line(machine_error(err.code));
    } else if !json && let Some(detail) = err.detail {
        stderr.line(detail);
    }
    Err(Box::new(ExitCodeError {
        code: err.code,
        announce,
    }))
}

fn record_error(cli: &Cli, code: &str, message: &str) -> Result<(), Error> {
    if cli.json {
        let value = serde_json::json!({"ok":false, "error":code, "detail":message});
        print_result_localized(&value, true, Locale::En)?;
    } else {
        let key = match code {
            "no_ffmpeg" => MsgKey::RecNoFfmpeg,
            "clean_unsupported" => MsgKey::RecCleanUnsupported,
            "disk_full" => MsgKey::RecDiskFull,
            "not_active" => MsgKey::RecOff,
            "already_active" => MsgKey::CliBlocked,
            "permission_denied" => MsgKey::TuiPermissionDenied,
            "unavailable" => MsgKey::RecUnavailable,
            _ => MsgKey::RecNoticeFailed,
        };
        let _ = writeln!(
            io::stderr(),
            "{} ({code})",
            I18nCatalog::new(output_locale(cli)).text(key)
        );
    }
    Err(Box::new(ExitCodeError {
        code: ipc_error_exit(code),
        announce: false,
    }))
}

async fn execute(mut cli: Cli, bootstrap: &mut Bootstrap, stderr: &Stderr) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    let requested_session = cli.session.map(|s| match s {
        deskdive::session::Session::X11 => "x11".to_owned(),
        deskdive::session::Session::Wayland => "wayland".to_owned(),
    });
    #[cfg(not(target_os = "linux"))]
    let requested_session: Option<String> = None;
    #[cfg(target_os = "linux")]
    if cli.forget_session {
        match deskdive::session::forget()? {
            true => stderr.line("Forgot the saved display server choice."),
            false => stderr.line("No saved display server choice to forget."),
        }
    }
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    if let Some(Command::Register { overwrite }) = &cli.command {
        let path = deskdive::desktop::kwin::register_current(*overwrite)?;
        print_result_localized(
            &serde_json::json!({"registered":path}),
            cli.json,
            output_locale(&cli),
        )?;
        return Ok(());
    }
    // These commands must work before onboarding and never start a desktop.
    match cli.command.take() {
        Some(Command::Credential(action)) => {
            let store = EnvFileStore::new(
                default_config_dir()
                    .ok_or("Home directory unavailable")?
                    .join("env"),
            );
            print_result_localized(
                &dispatch_credentials(&store, action)?,
                cli.json,
                output_locale(&cli),
            )?;
            return Ok(());
        }
        Some(Command::Config(action)) => {
            let hud_locale = output_locale(&cli);
            let path = cli.config.map_or_else(default_toml_path, Ok)?;
            let value = dispatch_config(&path, action)?;
            if !cli.json
                && let Some(diff) = value["diff"].as_str()
            {
                print!("{diff}");
            } else {
                print_result_localized(&value, cli.json, hud_locale)?;
            }
            return Ok(());
        }
        Some(Command::Provider(action)) => {
            let hud_locale = output_locale(&cli);
            let path = cli.config.map_or_else(default_toml_path, Ok)?;
            print_result_localized(
                &dispatch_provider(&path, action).await?,
                cli.json,
                hud_locale,
            )?;
            return Ok(());
        }
        command => cli.command = command,
    }
    if let Some(Command::Doctor {
        auth,
        all_routes,
        list_microphones,
        ref test_microphone,
    }) = cli.command
    {
        if list_microphones {
            let devices = audio::list_microphones().await?;
            print_result_localized(
                &serde_json::json!({"microphones":devices}),
                cli.json,
                output_locale(&cli),
            )?;
            return Ok(());
        }
        if let Some(device) = test_microphone {
            let (_, app) = management_app_config(&cli)?;
            let id = device.as_deref().or(app.control.microphone.as_deref());
            let report = audio::test_microphone(id, std::time::Duration::from_secs(3)).await?;
            print_result_localized(&report, cli.json, cli.hud_options(&app).locale)?;
            return Ok(());
        }
        let app = cli_app_config(&cli)?;
        let hud = cli.hud_options(&app);
        return doctor::run(&app, all_routes, auth, cli.json, hud).await;
    }
    if matches!(cli.command, Some(Command::Ui)) {
        let (config_path, app) = management_app_config(&cli)?;
        let config_root = default_config_dir().ok_or("Home directory unavailable")?;
        let ledger = JsonlLedger::new(config_root.join("telemetry"))?;
        let ipc = LocalIpcClient::connect_default();
        let hud = cli.hud_options(&app);
        let code = tui::Console::run_with_config(
            cli.config.as_ref().map(|_| config_path.as_path()),
            hud,
            requested_session,
            &ipc,
            &ledger,
        )
        .await?;
        return if code == ExitStatusCode::Ok {
            Ok(())
        } else {
            Err(Box::new(ExitCodeError {
                code,
                announce: false,
            }))
        };
    }
    match cli.command {
        Some(Command::Events { after, .. }) => {
            let response = LocalIpcClient::connect_default()
                .request(IpcRequest::ReadSessionEvents { after })
                .await;
            let events = match response {
                Ok(IpcResponse::SessionEvents(events)) => events,
                other => {
                    return match ipc_management_output(other) {
                        Ok(_) => Err(Box::new(ExitCodeError {
                            code: ExitStatusCode::Runtime,
                            announce: true,
                        })),
                        Err(err) => emit_management_error(err, cli.json, stderr),
                    };
                }
            };
            let mut stdout = io::stdout().lock();
            for event in events {
                serde_json::to_writer(&mut stdout, &event)?;
                writeln!(stdout)?;
            }
            return Ok(());
        }
        Some(Command::Daemon(DaemonCommand::Logs)) => {
            let settings = management_app_config(&cli)
                .map(|(_, app)| app.logging)
                .unwrap_or_default();
            let logs =
                read_daemon_logs(settings, &log_overrides(&cli)?).map_err(|_| ExitCodeError {
                    code: ExitStatusCode::Runtime,
                    announce: true,
                })?;
            print_result_localized(
                &serde_json::json!({"logs": logs}),
                cli.json,
                output_locale(&cli),
            )?;
            return Ok(());
        }
        Some(
            Command::Stop
            | Command::Daemon(DaemonCommand::Status | DaemonCommand::Stop)
            | Command::Session(_)
            | Command::Record { .. },
        ) => {
            let ipc = LocalIpcClient::connect_default();
            let result = match cli.command.take() {
                Some(
                    Command::Daemon(DaemonCommand::Status)
                    | Command::Session(deskdive::cli::SessionCommand::Status),
                ) => match ipc.status_fields().await {
                    Ok(status) => {
                        print_result_localized(
                            &serde_json::json!({"status":status}),
                            cli.json,
                            output_locale(&cli),
                        )?;
                        return Ok(());
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                        ) =>
                    {
                        ipc.request(IpcRequest::Status).await
                    }
                    Err(e) => Err(e),
                },
                Some(Command::Stop) => ipc.request(IpcRequest::Stop).await,
                Some(Command::Daemon(DaemonCommand::Stop)) => {
                    ipc.request(IpcRequest::Shutdown).await
                }
                Some(Command::Session(action)) => dispatch_session(&ipc, action).await,
                Some(Command::Record { action }) => match dispatch_record(&ipc, action).await {
                    Ok(IpcResponse::Error { code, message }) => {
                        return record_error(&cli, &code, &message);
                    }
                    reply => reply,
                },
                _ => unreachable!(),
            };
            let value = match ipc_management_output(result) {
                Ok(value) => value,
                Err(err) => return emit_management_error(err, cli.json, stderr),
            };
            print_result_localized(&value, cli.json, output_locale(&cli))?;
            return Ok(());
        }
        _ => {}
    }
    if matches!(
        cli.command,
        Some(
            Command::Daemon(_)
                | Command::Memory { .. }
                | Command::Connect { .. }
                | Command::Disconnect { .. }
                | Command::Usage { .. }
                | Command::History { .. }
                | Command::SelfCheck
        )
    ) {
        let (config_path, app) = match management_app_config(&cli) {
            // Let the child validate and report its own configuration.
            Err(_) if matches!(cli.command, Some(Command::Daemon(DaemonCommand::Start))) => (
                cli.config.clone().map_or_else(default_toml_path, Ok)?,
                AppConfig::default(),
            ),
            other => other.inspect_err(|e| bootstrap.fail(StartupStage::Config, e.as_ref()))?,
        };
        let config_root = default_config_dir().ok_or("Home directory unavailable")?;
        let ledger = JsonlLedger::new(config_root.join("telemetry"))?;
        let memory_store = MemoryStore::new(&config_root, &app.memory.profile)?;
        let ipc = LocalIpcClient::connect_default();
        let process = LocalDaemonProcess::from_cli(&cli, app.clone(), config_path);
        let hud_locale = process.hud.locale;
        if matches!(cli.command, Some(Command::Daemon(DaemonCommand::Run))) {
            match process.run_until_signal(bootstrap).await {
                Ok(Some(code)) => {
                    return Err(Box::new(ExitCodeError {
                        code,
                        announce: false,
                    }));
                }
                Ok(None) => {
                    print_result_localized(
                        &serde_json::json!({"state":"stopped"}),
                        cli.json,
                        hud_locale,
                    )?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        match dispatch_management(&mut cli, &app, &ipc, &process, &ledger, &memory_store).await {
            Ok(Some(value)) => {
                print_result_localized(&value, cli.json, hud_locale)?;
                return Ok(());
            }
            Ok(None) => {}
            Err(err) => return emit_management_error(err, cli.json, stderr),
        }
    }
    let app = cli_app_config(&cli)?;
    let command = cli.command.take().ok_or("Missing command")?;
    let observe_only = matches!(command, Command::Bench { gui: false, .. });
    let ipc = Arc::new(LocalIpcClient::connect_default());
    // Pin the shell client to the same first handshake as IpcHost. Only
    // an absent listener permits creating a standalone owner.
    let mut shell_peer = None;
    let attached = if observe_only {
        None
    } else {
        let host = IpcHost::new(ipc.clone());
        match host.daemon_status().await {
            Ok(status) => {
                shell_peer = status.instance.filter(|_| status.shell_v1).map(|i| i.nonce);
                Some(host)
            }
            Err(HostError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                None
            }
            Err(error) => return Err(error.into()),
        }
    };
    if attached.is_some()
        && (cli.log.is_some() || cli.log_format.is_some() || cli.log_file.is_some())
    {
        stderr.line(
            I18nCatalog::new(cli.hud_options(&app).locale).text(MsgKey::LogClientOverrideNotice),
        );
    }
    if let Some(host) = &attached
        && !matches!(command, Command::Bench { .. })
    {
        if let Command::Run {
            dev,
            options: TaskOptions { transcript, .. },
            ..
        } = command
            && (dev || transcript)
        {
            let flag = if dev { "--dev" } else { "--transcript" };
            return Err(format!(
                "{flag} requires a standalone session. A daemon is already running."
            )
            .into());
        }
        if let Command::Run { task_kind, .. } = command
            && (task_kind.is_some() || app.control.task_kind != TaskKind::Run)
            && host.daemon_status().await?.settings.mode != app.control.task_kind
        {
            return Err(ModelError::Config(
                "The attached session uses a different task kind".into(),
            )
            .into());
        }
        if cli.hud.is_some() {
            let status = host.daemon_status().await?;
            if let Some(state) = status.session.supervision
                && !state.hud_visible
            {
                stderr.line(
                    I18nCatalog::new(cli.hud_options(&app).locale).text(MsgKey::HudAutoHidden),
                );
            }
        }
        let work = async {
            match command {
                Command::Mcp { .. } => {
                    tracing::info!(target: "deskdive::cli", "MCP ready over resident daemon IPC");
                    Ok(mcp::serve_stdio_over_ipc(host).await?)
                }
                Command::Run { options, .. } => {
                    interactive::attached(host, &*ipc, shell_peer, options.prompt).await
                }
                _ => unreachable!(),
            }
        };
        #[cfg(unix)]
        let mut stop =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())?;
        let priority = async {
            #[cfg(unix)]
            let _ = stop.recv().await;
            #[cfg(not(unix))]
            std::future::pending::<()>().await;
        };
        return tokio::select! {
            biased;
            _ = priority => host.command(IpcRequest::Stop).await.map(|_| ()).map_err(Into::into),
            result = work => result,
            signal = tokio::signal::ctrl_c() => {
                signal?;
                Err(interrupted())
            }
        };
    }
    let config_path = match &cli.config {
        Some(path) => std::path::absolute(path)?,
        None => default_toml_path()?,
    };
    let capture = control::ControlConfig::from(&app).capture;
    let standalone = matches!(command, Command::Run { .. });
    let hud = cli.hud_options(&app);
    let hud_locale = hud.locale;
    if standalone && app.routing.prompt_target == deskdive::config::PromptTarget::AgentShell {
        stderr
            .line(deskdive::i18n::I18nCatalog::new(hud_locale).text(MsgKey::ShellScopeDisclosure));
    } else if standalone && app.routing.brain.provider() == "disabled" {
        stderr.line(
            "No brain selected. Set DEEPSEEK_API_KEY or GEMINI_API_KEY, or choose a profile with --config."
        );
    }
    let DesktopRuntime {
        startup,
        timeline,
        server,
        models,
        desktop,
    } = launch(
        &command,
        app,
        hud,
        config_path,
        attached.is_some(),
        cli.hud.is_some(),
        stderr,
    )
    .await?;
    let server = server.map(|server| server.with_config_explicit(cli.config.is_some()));
    #[cfg(unix)]
    if let Some(owner) = &server {
        priority_stop(owner)?;
    }
    let listeners = if standalone {
        Some(spawn_ipc_listeners(
            &RuntimePaths::resolve()?.endpoint,
            server.as_ref().unwrap().clone(),
        )?)
    } else {
        None
    };
    if server.is_some() {
        stderr.line(startup);
    }
    let panel = server.as_ref().map(DaemonServer::run_background);
    let host = server.as_ref().map(DaemonServer::host);
    let work = async {
        match command {
            Command::Run { options, .. } => {
                interactive::run(host.unwrap().control(), options.prompt, hud_locale, stderr)
                    .await?;
            }
            Command::Bench { output, .. } => {
                let session = match (host, &attached) {
                    (Some(host), _) => bench::BenchSession::Local(host),
                    (_, Some(remote)) => bench::BenchSession::Attached(remote, capture),
                    _ => bench::BenchSession::Observe(capture),
                };
                bench::run_benchmarks_with_timeline(
                    &output,
                    &*desktop,
                    &models,
                    Some(session),
                    bench::BenchOptions::default(),
                    timeline.as_slice(),
                )
                .await?;
                if cli.json {
                    let mut report = std::fs::File::open(output.join(bench::SUMMARY_JSON))?;
                    let mut stdout = io::stdout().lock();
                    io::copy(&mut report, &mut stdout)?;
                    writeln!(stdout)?;
                } else {
                    print_result_localized(&serde_json::json!({"path":output}), false, hud_locale)?;
                }
            }
            Command::Mcp { .. } => {
                tracing::info!(target: "deskdive::cli", "MCP ready on standard I/O");
                mcp::serve_stdio(host.unwrap()).await?;
            }
            _ => unreachable!(),
        }
        Ok::<_, Error>(())
    };
    let cancel = server
        .as_ref()
        .map(DaemonServer::cancellation_token)
        .unwrap_or_default();
    let result = tokio::select! {
        result = work => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            Err(interrupted())
        },
        _ = cancel.cancelled() => Ok(()),
    };
    if let Some(panel) = panel {
        cancel.cancel();
        panel.await?;
    }
    if let Some(listeners) = listeners {
        listeners.await??;
    }
    result
}

fn interrupted() -> Error {
    Box::new(ExitCodeError {
        code: ExitStatusCode::SigInt,
        announce: true,
    })
}

fn start(cli: Cli, mut bootstrap: Bootstrap, stderr: Stderr) -> Result<(), Error> {
    let runtime =
        tokio::runtime::Runtime::new().inspect_err(|e| bootstrap.fail(StartupStage::Runtime, e))?;
    let owns_shutdown = matches!(
        cli.command,
        Some(
            Command::Daemon(DaemonCommand::Run)
                | Command::Run { .. }
                | Command::Mcp { .. }
                | Command::Bench { .. }
        )
    );
    let result = runtime.block_on(async {
        tokio::select! {
            result = execute(cli, &mut bootstrap, &stderr) => result,
            signal = tokio::signal::ctrl_c(), if !owns_shutdown => {
                signal?;
                Err(interrupted())
            }
        }
    });
    if let Err(e) = &result {
        bootstrap.fail(StartupStage::Runtime, e.as_ref());
    }
    // Tokio stdin may still have a blocking read in progress after SIGINT.
    runtime.shutdown_background();
    deskdive::subprocess::shutdown();
    result
}

fn dispatch(cli: Cli, stderr: Stderr, locale: &mut Option<Locale>) -> Result<(), Error> {
    // Logging, IPC, capture and input must all see the same process selection.
    #[cfg(target_os = "linux")]
    if let Some(session) = cli.session {
        deskdive::session::set_requested(session);
    }
    if matches!(
        cli.command,
        Some(Command::Mcp {
            attach_only: true,
            ..
        })
    ) {
        // The callback inherits its binding from a single launch. Even broken
        // local settings must not divert it into standalone desktop startup.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(mcp::serve_attach_only());
        runtime.shutdown_background();
        return result.map_err(Into::into);
    }
    // Printing a config must not start AppKit, initialize a desktop, or read credentials.
    if let Some(Command::Mcp {
        print_config: true,
        headless,
        ..
    }) = cli.command
    {
        #[cfg(target_os = "linux")]
        if cli.forget_session {
            // Printing changes nothing, so forgetting would silently not happen.
            return Err(
                "--forget-session cannot be combined with `mcp --print-config`, \
                 which only prints. Run `deskdive run --forget-session` on its own first."
                    .into(),
            );
        }
        let mut command = vec![
            std::env::current_exe()?.canonicalize()?,
            PathBuf::from("mcp"),
        ];
        if headless {
            command.push(PathBuf::from("--headless"));
        }
        // The MCP client starts the server later, with its own environment. A
        // session chosen here must travel with the command, or a mixed desktop
        // would quietly fall back to XWayland. An explicit flag wins over the
        // environment, matching session detection precedence.
        #[cfg(target_os = "linux")]
        if let Some(session) = cli
            .session
            .or_else(|| std::env::var("DESKDIVE_SESSION").ok()?.parse().ok())
        {
            command.extend([PathBuf::from("--session"), PathBuf::from(session.id())]);
        }
        if let Some(file) = &cli.config {
            command.extend([PathBuf::from("--config"), std::path::absolute(file)?]);
        }
        command.extend(hud_override_args(&cli).into_iter().map(PathBuf::from));
        let config = serde_json::json!({"mcp":{"servers":{"deskdive":{
            "type":"local", "command":serde_json::to_value(command)?
        }}}});
        let mut stdout = io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &config)?;
        writeln!(stdout)?;
        return Ok(());
    }
    RuntimePaths::resolve()?;
    let daemon = matches!(cli.command, Some(Command::Daemon(DaemonCommand::Run)));
    let mut bootstrap = if daemon && std::env::var_os(BOOTSTRAP).is_some() {
        Bootstrap::detach()?
    } else {
        Bootstrap::default()
    };
    let settings = if matches!(cli.command, Some(Command::Stop)) {
        LoggingSettings::default()
    } else {
        match deskdive::config::load(cli.config.as_deref()) {
            Ok((loaded, _)) => {
                if locale.is_none() {
                    *locale = loaded.app.ui.locale.as_deref().and_then(Locale::from_tag);
                }
                if loaded.migrated
                    && matches!(
                        cli.command,
                        Some(
                            Command::Run { .. }
                                | Command::Mcp { .. }
                                | Command::Daemon(DaemonCommand::Run | DaemonCommand::Start)
                                | Command::Config(_)
                                | Command::Doctor { .. }
                                | Command::Bench { .. }
                                | Command::Ui
                        )
                    )
                {
                    let mode = if loaded.app.control.task_kind == TaskKind::Plan {
                        " step_confirm maps to Plan."
                    } else {
                        ""
                    };
                    stderr.line(format_args!(
                        r#"warning: legacy approval settings no longer apply.{mode} config_version=2 migrated_in_memory=true preview="deskdive config migrate --preview""#
                    ));
                }
                loaded.app.logging
            }
            Err(error) if daemon => {
                bootstrap.fail(StartupStage::Config, &error);
                return Err(error.into());
            }
            // IPC, config repair and onboarding must work even with an unreadable config.
            Err(_) => LoggingSettings::default(),
        }
    };
    let guard = match install_logging(&cli, settings) {
        Ok(guard) => guard,
        Err(e) => {
            bootstrap.fail(StartupStage::Logging, &e);
            return Err(e.into());
        }
    };
    if let Some(warning) = guard.warning() {
        stderr.line(warning);
    }
    tracing::debug!(target: "deskdive::cli", "logging_started");
    #[cfg(target_os = "macos")]
    let result = if needs_appkit(&cli) {
        deskdive::overlay::run_with_appkit(move || start(cli, bootstrap, stderr))?
    } else {
        start(cli, bootstrap, stderr)
    };
    #[cfg(not(target_os = "macos"))]
    let result = start(cli, bootstrap, stderr);
    guard.shutdown();
    result
}

fn install_logging(
    cli: &Cli,
    mut settings: LoggingSettings,
) -> Result<logging::Guard, logging::InitError> {
    let role = match cli.command {
        Some(Command::Daemon(DaemonCommand::Run)) => ProcessRole::Daemon,
        Some(Command::Mcp { .. }) => ProcessRole::Mcp,
        Some(Command::Ui) => ProcessRole::Ui,
        _ => ProcessRole::Foreground,
    };
    let overrides = log_overrides(cli)?;
    match cli.command {
        // The launcher passes the file to the child. The reader never opens a writer.
        Some(Command::Daemon(DaemonCommand::Start | DaemonCommand::Logs)) => {
            settings.max_file_bytes = 0;
        }
        Some(
            Command::Ui
            | Command::Stop
            | Command::Daemon(DaemonCommand::Stop | DaemonCommand::Status)
            | Command::Session(_)
            | Command::Record { .. }
            | Command::Mcp { .. },
        ) if overrides.file.is_none() => settings.file = None,
        _ => {}
    }
    let stopping = matches!(
        cli.command,
        Some(Command::Stop | Command::Daemon(DaemonCommand::Stop))
    );
    match logging::install(&settings, &overrides, role) {
        Err(logging::InitError::Io(e))
            if stopping
                || (role != ProcessRole::Daemon && e.kind() == io::ErrorKind::AddrInUse) =>
        {
            if stopping {
                let _ = writeln!(
                    io::stderr(),
                    "Could not open the log file. Using stderr for daemon stop."
                );
            }
            settings.max_file_bytes = 0;
            logging::install(&settings, &overrides, role)
        }
        result => result,
    }
}

fn shell_error(error: &(dyn std::error::Error + 'static)) -> Option<ShellRouteError> {
    let code = match error.downcast_ref::<HostError>() {
        Some(HostError::Invalid(code) | HostError::Unavailable(code)) => code,
        Some(HostError::Control(control::ControlError::InvalidRequest(code))) => code,
        _ => match error.downcast_ref::<control::ControlError>() {
            Some(control::ControlError::InvalidRequest(code)) => code,
            _ => return error.downcast_ref::<ShellRouteError>().copied(),
        },
    };
    deskdive::ui_copy::shell_refusal(code)
}

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    if let Some(code) = desktop::wayland::portal::raw::try_run_helper() {
        return code;
    }
    #[cfg(target_os = "macos")]
    if let Some(code) = desktop::semantic::ocr::try_run_helper() {
        return code;
    }
    #[cfg(windows)]
    if let Some(code) = desktop::semantic::uia::try_run_helper() {
        return code;
    }
    let usage_error = || {
        let _ = deskdive::cli::write_json(
            io::stdout().lock(),
            &serde_json::json!({
                "ok":false, "error":"usage", "detail":"Invalid command line arguments"
            }),
        );
        ExitStatusCode::Usage.into()
    };
    let mut cli = match Cli::try_parse_from(std::env::args_os()) {
        Ok(cli) => cli,
        Err(error)
            if error.exit_code() == 2
                && std::env::args_os()
                    .skip(1)
                    .take_while(|arg| arg != "--")
                    .any(|arg| arg == "--json") =>
        {
            // Parse only the command path. Diagnostics can quote private
            // arguments and MCP must not receive a management JSON object.
            if Cli::command()
                .mut_args(|arg| {
                    if arg.get_action().takes_values() {
                        arg.value_parser(clap::builder::OsStringValueParser::new())
                    } else {
                        arg
                    }
                })
                .ignore_errors(true)
                .try_get_matches()
                .is_ok_and(|args| args.subcommand_name() == Some("mcp"))
                || std::env::args_os()
                    .skip(1)
                    .take_while(|a| a != "--")
                    .find(|a| !a.as_encoded_bytes().starts_with(b"-"))
                    .is_some_and(|a| a == "mcp")
            {
                let _ = writeln!(io::stderr(), "Invalid command line arguments");
                return ExitStatusCode::Usage.into();
            }
            return usage_error();
        }
        Err(error) => error.exit(),
    };
    cli.command = match cli.command.take() {
        Some(Command::Plan(options)) => Some(Command::Run {
            options,
            dev: false,
            task_kind: Some(TaskKind::Plan),
        }),
        Some(Command::Guide(options)) => Some(Command::Run {
            options,
            dev: false,
            task_kind: Some(TaskKind::Guide),
        }),
        other => other,
    };
    // MCP reserves stdout for JSON-RPC even if a launcher passes --json.
    if matches!(cli.command, Some(Command::Mcp { .. })) {
        cli.json = false;
    }
    let json = cli.json;
    if cli.command.is_none() {
        cli.command = Some(match bare_command() {
            Ok(command) => command,
            Err(_) if json => return usage_error(),
            Err(code) => {
                let _ = writeln!(
                    io::stderr(),
                    "usage: deskdive <command> [options] (see --help)"
                );
                return code.into();
            }
        });
    }
    let mut stderr = Stderr::default();
    if let Some(Command::Run {
        dev,
        options: TaskOptions { transcript, .. },
        ..
    }) = cli.command
    {
        // clap propagates a global --json before the subcommand after checking conflicts.
        if json && (dev || transcript) {
            return usage_error();
        }
        if transcript {
            let Ok(sink) = interactive::transcript::Sink::stderr() else {
                return ExitStatusCode::Runtime.into();
            };
            stderr.transcript = Some(sink);
        }
    }
    let mut locale = cli.locale;
    let result = dispatch(cli, stderr.clone(), &mut locale).or_else(|error| {
        // Attachment and every later host request use the same IPC boundary.
        if let Some(HostError::Io(io)) = error.downcast_ref::<HostError>()
            && io.kind() == io::ErrorKind::PermissionDenied
        {
            return emit_management_error(ipc_permission_denied_error(io), json, &stderr);
        }
        Err(error)
    });
    let exit = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let status = e.downcast_ref::<ExitCodeError>();
            let refusal = shell_error(e.as_ref());
            let code = if refusal.is_some() {
                ExitStatusCode::Config
            } else if let Some(status) = status {
                status.code
            } else if e.downcast_ref::<logging::InitError>().is_some_and(|e| {
                !matches!(
                    e,
                    logging::InitError::Io(_) | logging::InitError::AlreadyInstalled
                )
            }) {
                ExitStatusCode::Usage
            } else {
                match e.downcast_ref::<ModelError>() {
                    Some(ModelError::Config(_) | ModelError::MissingEnv { .. }) => {
                        ExitStatusCode::Config
                    }
                    Some(ModelError::Unavailable(_)) => ExitStatusCode::Unavailable,
                    _ if matches!(
                        e.downcast_ref::<control::ClaimError>(),
                        Some(control::ClaimError::Busy(_))
                    ) || matches!(
                        e.downcast_ref::<HostError>(),
                        Some(HostError::Blocked(_) | HostError::Busy(_))
                    ) =>
                    {
                        ExitStatusCode::Blocked
                    }
                    _ if e.is::<HostError>() => ExitStatusCode::Unavailable,
                    _ => ExitStatusCode::Runtime,
                }
            };
            if let Some(error) = refusal {
                let key = if error == ShellRouteError::RequiresTurnHttp {
                    MsgKey::ShellContinuousBackend
                } else {
                    error.message_key()
                };
                let detail =
                    I18nCatalog::new(locale.unwrap_or_else(Locale::detect_system)).text(key);
                if json {
                    let _ = deskdive::cli::write_json(
                        io::stdout().lock(),
                        &serde_json::json!({"ok":false,"error":error.code(),"detail":error.to_string()}),
                    );
                }
                stderr.line(format_args!("DeskDive: {} ({})", detail, error.code()));
            } else if status.is_none_or(|s| s.announce) {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"ok":false,"error":code.name(),"detail":e.to_string()})
                    );
                }
                stderr.line(format_args!("DeskDive: {e}"));
            }
            code.into()
        }
    };
    if let Some(sink) = &stderr.transcript {
        sink.drain();
    }
    exit
}

#[test]
fn appkit_only_starts_for_commands_that_use_the_hud() {
    let check = |args: &[&str]| needs_appkit(&Cli::try_parse_from(args).unwrap());
    assert!(check(&["deskdive", "mcp"]));
    assert!(!check(&["deskdive", "mcp", "--headless"]));
    assert!(!check(&["deskdive", "mcp", "--attach-only"]));
    assert!(!check(&["deskdive", "mcp", "--print-config"]));
    assert!(!check(&["deskdive", "run", "--headless"]));
    assert!(check(&["deskdive", "doctor"]));
    assert!(check(&["deskdive", "self-check"]));
    assert!(check(&["deskdive", "daemon", "run"]));
}

#[tokio::test]
async fn watcher_and_owner_keep_the_initial_visibility_revision() {
    let desktop = Arc::new(desktop::FakeDesktop::new());
    let overlay = Arc::new(overlay::FakeOverlay::new());
    let mut app = AppConfig::default();
    app.privacy.allowed_apps = vec!["Fake".into()];
    app.privacy.excluded_apps = vec!["Mail".into()];
    app.boundaries.private_apps = vec!["Mail".into(), "Fake".into()];
    app.boundaries.protect_password_managers = false;
    let (app, revision) = bind_visibility(&*desktop, app).unwrap();
    assert_eq!(app.privacy.excluded_apps, ["Mail", "Fake"]);
    assert!(desktop.observe_passive(Default::default()).await.is_err());
    let models = deskdive::models::routing::build_models(&Default::default()).unwrap();
    let _watcher = Watcher::new(
        &app,
        DecisionPlan::Local,
        SessionMeter::new(Some(0)),
        models.decider.clone(),
        desktop.clone(),
        overlay.clone(),
    );
    let control = control::start_control(
        control::ControlConfig::from(&app),
        desktop.clone(),
        overlay,
        None,
        models,
    )
    .await
    .unwrap();
    assert_eq!(desktop.visibility_revision(), revision);
    assert!(desktop.observe(Default::default()).await.is_err());
    control.stop().await.unwrap();
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use deskdive::session::{Control, How, Outcome, Session};

    use super::*;

    #[tokio::test]
    async fn sigusr1_stops_again_after_resume() {
        let overlay = Arc::new(overlay::FakeOverlay::new());
        let control = control::start_control(
            Default::default(),
            Arc::new(desktop::FakeDesktop::new()),
            overlay.clone(),
            None,
            deskdive::models::routing::build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let server = DaemonServer::new(
            control.clone(),
            overlay,
            dir.path().join("app.toml"),
            &AppConfig::default(),
            JsonlLedger::new(dir.path().join("logs")).unwrap(),
        )
        .unwrap();
        priority_stop(&server).unwrap();
        let mut events = control.events().await.unwrap();
        for _ in 0..2 {
            assert!(
                std::process::Command::new("kill")
                    .args(["-USR1", &std::process::id().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !matches!(
                    events.recv().await.unwrap(),
                    control::SessionEvent::State(control::SessionState::Terminated)
                ) {}
            })
            .await
            .unwrap();
            control.resume().await.unwrap();
        }
        server.cancellation_token().cancel();
    }

    fn ready(session: Session, backend: Session, how: How) -> Outcome {
        Outcome::Ready {
            session,
            how,
            control: Control {
                backend,
                note: None,
            },
        }
    }

    fn unsupported(how: How) -> Outcome {
        Outcome::Unsupported {
            session: Session::Wayland,
            how,
            reason: "no wayland in this build".into(),
        }
    }

    fn unreachable() -> Outcome {
        Outcome::Unreachable {
            reason: "WAYLAND_DISPLAY=wayland-9 set, but nothing answers there".into(),
        }
    }

    fn disagree() -> Outcome {
        Outcome::NeedsChoice {
            reason: "they disagree".into(),
            fallback: Some(Session::X11),
        }
    }

    fn typo() -> Outcome {
        Outcome::NeedsChoice {
            reason: "DESKDIVE_SESSION: 'mir' is not 'wayland' or 'x11'".into(),
            fallback: None,
        }
    }

    fn no_display(plan: &Plan) -> bool {
        matches!(plan, Plan::NoDisplay(_))
    }

    #[test]
    fn commands_that_work_without_a_desktop_keep_working_when_none_is_usable() {
        let detected = || How::Detected("WAYLAND_DISPLAY=wayland-1".into());
        // No display, a dead one, or a build that cannot drive the one found.
        for outcome in [
            Outcome::Headless,
            unreachable(),
            unsupported(detected()),
            unsupported(How::Remembered),
        ] {
            assert!(no_display(&plan(&outcome, true, false)), "{outcome:?}");
            // Commands that need a desktop say why they cannot start.
            assert!(
                matches!(plan(&outcome, false, false), Plan::Fail(_)),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn naming_a_session_that_cannot_be_driven_is_an_error_even_for_mcp() {
        let named = unsupported(How::Requested("--session"));
        assert!(matches!(plan(&named, true, true), Plan::Fail(_)));
        // The same decision, reached by detection, is not.
        assert!(no_display(&plan(&named, true, false)));
    }

    #[test]
    fn a_mistyped_session_is_an_error() {
        for optional in [false, true] {
            let Plan::Fail(message) = plan(&typo(), optional, false) else {
                panic!("expected an invalid session error");
            };
            assert!(message.contains("'mir'") && message.contains("--session"));
        }
    }

    #[test]
    fn disagreeing_signals_use_the_declared_session_without_a_prompt() {
        for optional in [false, true] {
            assert_eq!(
                plan(&disagree(), optional, false),
                Plan::Assume(Session::X11, "they disagree".into())
            );
        }
    }

    #[test]
    fn a_decision_that_can_be_driven_is_connected_to() {
        let wayland = ready(Session::Wayland, Session::Wayland, How::Remembered);
        for optional in [false, true] {
            assert_eq!(plan(&wayland, optional, true), Plan::Connect);
        }
    }

    #[test]
    fn only_native_wayland_is_forgiven_when_it_fails_to_start() {
        let detected = || How::Detected("x".into());
        assert!(needs_wayland(&ready(
            Session::Wayland,
            Session::Wayland,
            detected()
        )));
        assert!(needs_wayland(&unsupported(detected())));
        // XWayland driven as X11, plain X11 and everything else keep failing
        // loudly, as they always did.
        assert!(!needs_wayland(&ready(
            Session::Wayland,
            Session::X11,
            detected()
        )));
        assert!(!needs_wayland(&ready(
            Session::X11,
            Session::X11,
            detected()
        )));
        assert!(!needs_wayland(&Outcome::Headless));
        assert!(!needs_wayland(&unreachable()));
    }

    #[test]
    fn missing_decision_credential_preserves_the_task_kind() {
        let dir = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(dir.path().join("env"));
        for mode in [TaskKind::Run, TaskKind::Plan, TaskKind::Guide] {
            let mut app = AppConfig::from_toml_str(
                r#"
                version = 1
                [routing]
                decide = "advice"
                [providers.advice]
                kind = "openai-compat"
                endpoint = "http://127.0.0.1:8181/v1"
                model = "fixture"
                credential_name = "missing"
            "#,
            )
            .unwrap();
            app.control.task_kind = mode;
            let native = configure_host_roles(
                &app,
                &store,
                &Command::Mcp {
                    headless: true,
                    print_config: false,
                    attach_only: false,
                },
            )
            .unwrap();
            assert_eq!(app.control.task_kind, mode);
            assert_eq!(native.decide.provider(), "local");
            assert_eq!(app.routing.decide.provider(), "advice");
        }
    }

    #[test]
    fn native_fallback_preserves_the_shell_source_route() {
        let dir = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(dir.path().join("env"));
        let app = AppConfig::from_toml_str(
            r#"
            version = 2
            [routing]
            prompt_target = "agent_shell"
            brain = "original"
            [providers.original]
            kind = "openai-compat"
            endpoint = "http://127.0.0.1:8181/v1"
            model = "fixture"
            credential_name = "missing"
            [shell]
            selected = "work"
            [shells.work]
            kind = "codex"
            desktop = "required"
        "#,
        )
        .unwrap();
        for command in [
            Command::Daemon(DaemonCommand::Run),
            Cli::try_parse_from(["deskdive", "run", "--text-only"])
                .unwrap()
                .command
                .unwrap(),
        ] {
            let native = configure_host_roles(&app, &store, &command).unwrap();
            assert_eq!(native.brain.provider(), "disabled");
            assert_eq!(app.routing.brain.provider(), "original");
            assert_eq!(app.shell.selected.as_deref(), Some("work"));
            assert_eq!(native.prompt_target, app.routing.prompt_target);
        }
    }

    #[test]
    fn host_keeps_a_bare_vllm_route_without_cloud_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(dir.path().join("env"));
        let mut app = AppConfig::from_toml_str(
            "version=1\n[routing]\nbrain='peer'\n[providers.peer]\nkind='vllm'",
        )
        .unwrap();
        app.routing =
            configure_host_roles(&app, &store, &Command::Daemon(DaemonCommand::Run)).unwrap();
        assert_eq!(app.routing.brain.provider(), "peer");
        deskdive::models::routing::build_models_for_app(&app, &store).unwrap();
    }

    #[test]
    fn runtime_prices_the_catalog_default_and_shares_the_session_limit() {
        use deskdive::config::SecretValue;
        use deskdive::models::brain::Usage;
        let dir = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(dir.path().join("env"));
        store.store("fixture", &SecretValue::new("test")).unwrap();
        let app = AppConfig::from_toml_str(
            r#"
            version=1
            [routing]
            brain = "work"
            [providers.work]
            kind = "gemini"
            credential_name = "fixture"
            [control]
            max_session_micro_usd=10
        "#,
        )
        .unwrap();
        let ledger = Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap());
        let (_, runtime, _) = bind_runtime(&app, &store, ledger).unwrap();
        let price = runtime.pricing.unwrap()(Usage {
            input_tokens: 1000,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(price, 750);
        let meter = runtime.session_meter.unwrap();
        assert!(!meter.exceeded());
        meter.record_micro_usd(price);
        assert!(meter.exceeded());
        let (_, provider, model) = runtime.telemetry.unwrap();
        assert_eq!(
            (provider.as_str(), model.as_str()),
            ("gemini", "gemini-4-live")
        );
    }
}
