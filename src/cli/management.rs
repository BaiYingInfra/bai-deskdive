use super::*;
use crate::config::{
    CredentialsStore, EnvFileStore, ModelEdit, ProviderConfig, RoleRoute, SecretValue,
    migrate::{apply_migration, preview_legacy_toml},
    persist::{BoundaryEdit, edit_boundary, save_model_edit},
};
use crate::models::ModelError;
use serde_json::{Value, json, to_value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagementError {
    pub code: ExitStatusCode,
    pub json: Option<Value>,
    pub detail: Option<String>,
}

impl From<ExitStatusCode> for ManagementError {
    fn from(code: ExitStatusCode) -> Self {
        Self {
            code,
            json: None,
            detail: None,
        }
    }
}

impl From<serde_json::Error> for ManagementError {
    fn from(_: serde_json::Error) -> Self {
        Self::from(ExitStatusCode::Runtime)
    }
}

/// The bootstrap pipe accepts only a closed, content-free report.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupStage {
    Config,
    Logging,
    Runtime,
    DesktopInit,
    IpcBind,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupCode {
    InvalidConfig,
    Unavailable,
    Busy,
    Failed,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupFailure {
    pub stage: StartupStage,
    pub code: StartupCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_error: Option<i32>,
}

impl std::fmt::Display for StartupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Daemon startup failed ({})", json!(self))
    }
}
impl std::error::Error for StartupFailure {}

fn startup_error(error: io::Error) -> ManagementError {
    let Some(report) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<StartupFailure>())
    else {
        return ExitStatusCode::Runtime.into();
    };
    let code = match report.code {
        StartupCode::InvalidConfig => ExitStatusCode::Config,
        StartupCode::Unavailable => ExitStatusCode::Unavailable,
        StartupCode::Busy => ExitStatusCode::Blocked,
        StartupCode::Failed => ExitStatusCode::Runtime,
    };
    ManagementError {
        code,
        detail: Some(report.to_string()),
        json: Some(json!({"ok":false, "error":code.name(), "detail":report})),
    }
}

/// Process ownership and logging belong to the executable, outside the IPC protocol.
pub trait DaemonProcess {
    fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>>;
    fn start(&self) -> io::Result<u32>;
    fn logs(&self) -> io::Result<Vec<String>>;
}

fn io_error_exit(kind: io::ErrorKind) -> ExitStatusCode {
    match kind {
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => ExitStatusCode::Config,
        io::ErrorKind::AlreadyExists => ExitStatusCode::Blocked,
        io::ErrorKind::PermissionDenied => ExitStatusCode::Runtime,
        _ => ExitStatusCode::Unavailable,
    }
}

pub fn ipc_output(result: io::Result<IpcResponse>) -> Result<Value, ExitStatusCode> {
    match result.map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => ExitStatusCode::Blocked,
        kind => io_error_exit(kind),
    })? {
        IpcResponse::Busy { .. } => Err(ExitStatusCode::Blocked),
        IpcResponse::Reset(crate::control::SessionResetOutcome::ReviewActive) => {
            Err(ExitStatusCode::Blocked)
        }
        IpcResponse::Error { code, .. } => Err(ipc_error_exit(&code)),
        response => to_value(response).map_err(|_| ExitStatusCode::Runtime),
    }
}

pub fn ipc_permission_denied_detail(error: &io::Error) -> String {
    let os = error
        .raw_os_error()
        .map(|code| format!(" (OS error {code})"))
        .unwrap_or_default();
    #[cfg(windows)]
    let guidance = "The daemon named pipe only accepts the current user outside AppContainer or sandboxed processes.";
    #[cfg(not(windows))]
    let guidance = "The daemon IPC socket only accepts connections from the owning user.";
    format!("IPC permission denied{os}. {guidance}")
}

pub fn ipc_permission_denied_error(error: &io::Error) -> ManagementError {
    let detail = ipc_permission_denied_detail(error);
    ManagementError {
        code: ExitStatusCode::Blocked,
        json: Some(json!({
            "ok": false,
            "error": "permission_denied",
            "detail": detail,
        })),
        detail: Some(detail),
    }
}

/// Convert an IPC result into JSON output or a structured [`ManagementError`],
/// distinguishing transport permission-denied errors from an absent daemon
/// without weakening IPC ACLs.
pub fn ipc_management_output(result: io::Result<IpcResponse>) -> Result<Value, ManagementError> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            Err(ipc_permission_denied_error(&error))
        }
        other => Ok(ipc_output(other)?),
    }
}

pub fn ipc_error_exit(code: &str) -> ExitStatusCode {
    match code {
        // State conflicts, capacity and permissions block the requested transition.
        "blocked" | "busy" | "session_busy" | "revision_conflict" | "already_active"
        | "not_active" | "disk_full" | "permission_denied" => ExitStatusCode::Blocked,
        "config" | "invalid_data" | "invalid_request" => ExitStatusCode::Config,
        _ if crate::ui_copy::shell_refusal(code).is_some() => ExitStatusCode::Config,
        "unavailable" | "control_unavailable" | "no_ffmpeg" | "clean_unsupported" => {
            ExitStatusCode::Unavailable
        }
        "usage" => ExitStatusCode::Usage,
        // Encoder and filesystem failures are runtime errors.
        _ => ExitStatusCode::Runtime,
    }
}

pub async fn dispatch_daemon(
    ipc: &dyn DaemonIpc,
    process: &dyn DaemonProcess,
    action: DaemonCommand,
) -> Result<Value, ManagementError> {
    match action {
        DaemonCommand::Status => ipc_management_output(ipc.status().await),
        DaemonCommand::Stop => ipc_management_output(ipc.request(IpcRequest::Shutdown).await),
        DaemonCommand::Start => process
            .start()
            .map(|pid| json!({"pid":pid}))
            .map_err(startup_error),
        DaemonCommand::Run => process
            .run()
            .await
            .map(|()| json!({"state":"stopped"}))
            .map_err(|_| ManagementError::from(ExitStatusCode::Runtime)),
        DaemonCommand::Logs => process
            .logs()
            .map(|logs| json!({"logs":logs}))
            .map_err(|_| ManagementError::from(ExitStatusCode::Runtime)),
    }
}

/// Handle management before any model initialization. Leave UI, legacy commands
/// and platform-specific startup to the executable.
pub async fn dispatch_management(
    cli: &mut Cli,
    config: &AppConfig,
    ipc: &dyn DaemonIpc,
    process: &dyn DaemonProcess,
    ledger: &JsonlLedger,
    store: &MemoryStore,
) -> Result<Option<Value>, ManagementError> {
    let cmd = match cli.command.take() {
        Some(cmd) => cmd,
        None => bare_command()?,
    };
    let output = match cmd {
        Command::Daemon(action) => dispatch_daemon(ipc, process, action).await?,
        Command::Memory { action } => {
            match memory_request(ipc, store, action.unwrap_or_default()).await {
                Ok(response) => ipc_output(Ok(response))?,
                Err(MemoryError::Ipc(error)) => ipc_management_output(Err(error))?,
                Err(MemoryError::Local(error)) => return Err(io_error_exit(error.kind()).into()),
            }
        }
        Command::Stop => ipc_management_output(ipc.request(IpcRequest::Stop).await)?,
        Command::Session(action) => ipc_management_output(dispatch_session(ipc, action).await)?,
        Command::Record { action } => ipc_management_output(dispatch_record(ipc, action).await)?,
        Command::Usage { days } => {
            to_value(dispatch_usage(ledger, days).map_err(|_| ExitStatusCode::Runtime)?)?
        }
        Command::History { days } => {
            to_value(dispatch_history(ledger, days).map_err(|_| ExitStatusCode::Runtime)?)?
        }
        Command::SelfCheck => {
            match diagnostics::run_local_self_check(config, cli.hud_options(config)).await {
                Ok(check) => to_value(check)?,
                Err(error) => {
                    let detail = error.to_string();
                    return Err(ManagementError {
                        code: ExitStatusCode::Unavailable,
                        json: cli.json.then(|| {
                            serde_json::json!({
                                "ok": false,
                                "error": "unavailable",
                                "detail": detail,
                            })
                        }),
                        detail: Some(detail),
                    });
                }
            }
        }
        Command::Connect { host, host_config } => to_value(
            dispatch_connect(
                host,
                Some(&std::env::current_exe().map_err(|_| ExitStatusCode::Runtime)?),
                host_config.as_deref(),
            )
            .map_err(|_| ExitStatusCode::Config)?,
        )?,
        Command::Disconnect { host, host_config } => to_value(
            dispatch_connect(host, None, host_config.as_deref())
                .map_err(|_| ExitStatusCode::Config)?,
        )?,
        other => {
            cli.command = Some(other);
            return Ok(None);
        }
    };
    Ok(Some(output))
}

pub fn dispatch_config(path: &Path, action: ConfigCommand) -> Result<Value, ModelError> {
    let boundary =
        |edit| -> Result<Value, ModelError> { Ok(json!({"changed":edit_boundary(path, edit)?})) };
    match action {
        ConfigCommand::Show { effective } => {
            let app = if effective {
                let loaded = match path.symlink_metadata() {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        crate::config::LoadedConfig::default()
                    }
                    _ => crate::config::LoadedConfig::read(path)?,
                };
                loaded.interactive(false)?
            } else {
                AppConfig::from_file(path)?
            };
            let mut result = json!(app);
            if effective {
                result["boundaries"] = json!(app.boundaries);
                result["background"] = json!(app.background);
                result["privacy"] = json!({
                    "allowed_apps":app.privacy.allowed_apps,
                    "excluded_apps":app.privacy.excluded_apps,
                    "allow_desktop":app.privacy.allow_desktop,
                    "allow_primary_taskbar":app.privacy.allow_primary_taskbar,
                });
            }
            Ok(result)
        }
        ConfigCommand::BlockApp { app } => boundary(BoundaryEdit::BlockApp(app)),
        ConfigCommand::UnblockApp { app } => boundary(BoundaryEdit::UnblockApp(app)),
        ConfigCommand::PrivateApp { app } => boundary(BoundaryEdit::PrivateApp(app)),
        ConfigCommand::BlockRegion(region) => boundary(BoundaryEdit::BlockRegion(region.into())),
        ConfigCommand::UnblockRegion(region) => {
            boundary(BoundaryEdit::UnblockRegion(region.into()))
        }
        ConfigCommand::Migrate { apply, .. } => {
            let source =
                crate::config::read_source(path).map_err(|e| ModelError::Config(e.to_string()))?;
            let preview = preview_legacy_toml(&source)?;
            if apply {
                let backup = apply_migration(path, &preview)?;
                Ok(json!({ "changed": backup.is_some(), "backup": backup }))
            } else {
                Ok(json!({ "changed": !preview.diff.is_empty(), "diff": preview.diff }))
            }
        }
    }
}

impl ProviderFields {
    fn apply(self, mut provider: ProviderConfig) -> ProviderConfig {
        if let Some(kind) = self.kind {
            provider.kind = kind;
        }
        provider.endpoint = self.endpoint.or(provider.endpoint);
        provider.model = self.model.or(provider.model);
        provider.protocol = self.protocol.or(provider.protocol);
        provider.api_key_env = self.api_key_env.or(provider.api_key_env);
        provider.credential_name = self.credential_name.or(provider.credential_name);
        provider.thinking = self.thinking.or(provider.thinking);
        provider
    }
}

pub async fn dispatch_provider(path: &Path, action: ProviderCommand) -> Result<Value, ModelError> {
    use ProviderCommand::*;
    let edit = match action {
        List => {
            let app = if path.exists() {
                AppConfig::from_file(path)?
            } else {
                AppConfig::default()
            };
            return Ok(json!({"providers":app.providers, "routing":app.routing}));
        }
        Add { name, fields } => ModelEdit::Add {
            name,
            provider: fields.apply(ProviderConfig::default()),
        },
        Edit {
            name,
            rename,
            fields,
        } => {
            let mut app = AppConfig::from_file(path)?;
            let provider = app
                .providers
                .remove(&name)
                .ok_or_else(|| ModelError::Config("Provider does not exist".into()))?;
            ModelEdit::Edit {
                name: rename.unwrap_or_else(|| name.clone()),
                original: name,
                provider: fields.apply(provider),
            }
        }
        Remove { name } => ModelEdit::Remove { name },
        Route {
            role,
            provider,
            model,
        } => ModelEdit::Bind {
            role,
            route: match model {
                Some(model) => RoleRoute::WithModel { provider, model },
                None => RoleRoute::Named(provider),
            },
        },
        Test { name, role } => {
            use crate::config::{ProbeStage, ProbeStatus, ProviderProbeResult};
            use crate::diagnostics::ProbeFailure;

            let app = AppConfig::from_file(path)?;
            let provider = if let Some(role) = role.as_deref() {
                let named = RoleRoute::Named(name.clone());
                let route = app
                    .routing
                    .iter()
                    .find(|(key, route)| *key == role && route.provider() == name)
                    .map_or(&named, |(_, route)| route);
                app.active_provider(role, route)?
            } else {
                app.providers.get(&name).cloned()
            }
            .ok_or_else(|| ModelError::Config("Provider does not exist".into()))?;
            let mut url = diagnostics::public_probe_url(&provider.profile())?;
            url.set_query(None);
            let ws = matches!(url.scheme(), "ws" | "wss");
            let start = std::time::Instant::now();
            let outcome = diagnostics::probe(&url).await;
            let ms = start.elapsed().as_millis() as u64;
            let probe = match outcome {
                Ok(()) => ProviderProbeResult {
                    status: ProbeStatus::Ok,
                    latency_ms: Some(ms),
                    stage: if ws {
                        ProbeStage::Websocket
                    } else {
                        ProbeStage::Http
                    },
                    http_status: None,
                },
                Err(ProbeFailure::Endpoint) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: None,
                    stage: ProbeStage::Endpoint,
                    http_status: None,
                },
                Err(ProbeFailure::Dns) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Dns,
                    http_status: None,
                },
                Err(ProbeFailure::Tcp) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Tcp,
                    http_status: None,
                },
                Err(ProbeFailure::Tls) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Tls,
                    http_status: None,
                },
                Err(ProbeFailure::Http) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Http,
                    http_status: None,
                },
                Err(ProbeFailure::WebSocket) => ProviderProbeResult {
                    status: ProbeStatus::Failed,
                    latency_ms: Some(ms),
                    stage: ProbeStage::Websocket,
                    http_status: None,
                },
                Err(ProbeFailure::Status(code)) => ProviderProbeResult {
                    status: if matches!(code, 401 | 403) {
                        ProbeStatus::AuthRequired
                    } else {
                        ProbeStatus::Failed
                    },
                    latency_ms: Some(ms),
                    stage: ProbeStage::Http,
                    http_status: Some(code),
                },
                Err(ProbeFailure::WebSocketStatus(code)) => ProviderProbeResult {
                    status: if matches!(code, 401 | 403) {
                        ProbeStatus::AuthRequired
                    } else {
                        ProbeStatus::Failed
                    },
                    latency_ms: Some(ms),
                    stage: ProbeStage::Websocket,
                    http_status: Some(code),
                },
            };
            return to_value(probe).map_err(|e| ModelError::Config(e.to_string()));
        }
    };
    let saved = save_model_edit(path, edit).map_err(|e| ModelError::Config(e.to_string()))?;
    Ok(json!({"providers": saved.providers, "routing": saved.routing}))
}

pub fn dispatch_credentials(
    store: &EnvFileStore,
    action: CredentialCommand,
) -> Result<Value, ModelError> {
    match action {
        CredentialCommand::List => Ok(json!({"credentials":store.names()?})),
        CredentialCommand::Set { name, stdin } => {
            use std::io::IsTerminal;
            if !stdin && io::stdin().is_terminal() {
                return Err(ModelError::Config(
                    "Pipe a credential to DeskDive or use --stdin".into(),
                ));
            }
            let mut input = String::new();
            io::stdin()
                .read_line(&mut input)
                .map_err(|e| ModelError::Unavailable(e.to_string()))?;
            store.store(
                &name,
                &SecretValue::new(input.trim_end_matches(['\r', '\n'])),
            )?;
            Ok(json!({"name":name, "stored":true}))
        }
        CredentialCommand::Remove { name } => {
            store.remove(&name)?;
            Ok(json!({"name":name, "removed":true}))
        }
    }
}
