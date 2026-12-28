use std::{io, path::PathBuf, time::Duration};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    task::{JoinHandle, JoinSet},
};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::{
    DaemonServer, DaemonStatus, GrantOwner, InstanceMetadata, RuntimeSettings, RuntimeSettingsPatch,
};
pub(crate) mod image;
#[cfg(unix)]
#[path = "ipc/unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "ipc/windows.rs"]
mod transport;
use crate::{
    config::{MemoryProfileId, MemoryRevision},
    control::{Envelope, SessionResetOutcome, Update},
    desktop::{CaptureRequest, MonitorInfo, PointerState, Rect, WindowInfo},
};
pub(crate) use transport::Listener;
#[cfg(unix)]
pub(crate) use transport::resolve_endpoint;

/// Deadline for one exchange. A prompt may span many reads.
pub const IPC_CLIENT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IpcWireRequest {
    pub protocol_version: u32,
    pub request: IpcRequest,
    /// Only after StatusCurrent on this listener. Older v2 peers reject
    /// unknown keys, including keys whose value is nil.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_bin_v1: Option<Uuid>,
}

/// Available only when StatusCurrent advertises shell_v1.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ShellRequest {
    /// An empty profile selects the local Brain. Configured IDs are never empty.
    Select {
        profile: String,
    },
    Start {
        request_id: Uuid,
        prompt: String,
    },
    Read {
        request_id: Uuid,
    },
    Cancel {
        request_id: Uuid,
    },
    NewSession,
}

impl std::fmt::Debug for ShellRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Select { .. } => "Select",
            Self::Start { .. } => "Start",
            Self::Read { .. } => "Read",
            Self::Cancel { .. } => "Cancel",
            Self::NewSession => "NewSession",
        })
    }
}

// Decode only the operation name of a retired v2 request. Its payload is inert.
fn retired_request(bytes: &[u8]) -> bool {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire<'a> {
        protocol_version: u32,
        #[serde(borrow)]
        request: Operation<'a>,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Operation<'a> {
        Unit(&'a str),
        Tagged(std::collections::BTreeMap<&'a str, serde::de::IgnoredAny>),
    }

    let Ok(wire) = rmp_serde::from_slice::<Wire>(bytes) else {
        return false;
    };
    if wire.protocol_version != crate::host::IPC_PROTOCOL_VERSION {
        return false;
    }
    let name = match wire.request {
        Operation::Unit(name) => name,
        Operation::Tagged(map) if map.len() == 1 => map.into_keys().next().unwrap(),
        _ => return false,
    };
    matches!(
        name,
        "uplink_list" | "uplink_prompt" | "uplink_cancel" | "uplink_steer" | "uplink_progress"
    ) || name.starts_with("agent_permission")
}

/// Closed request set. Credential access stays local.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum IpcRequest {
    ReadSessionEvents {
        #[serde(default, with = "crate::decimal")]
        after: u64,
    },
    /// Original v2 wire request, restricted to the six legacy locales.
    Status,
    /// Keep the daemon's configured locale when the peer supports it.
    StatusCurrent,
    Shell(ShellRequest),
    StopBound {
        nonce: Uuid,
        client: crate::host::ClientId,
    },
    Prompt {
        text: String,
    },
    PromptWithReport {
        text: String,
        nonce: Uuid,
    },
    /// Negotiated by StatusCurrent. A missing acknowledgement permits only a read.
    StartPrompt {
        nonce: Uuid,
        request_id: Uuid,
        text: String,
    },
    ReadPrompt {
        nonce: Uuid,
        request_id: Uuid,
    },
    Observe(CaptureRequest),
    ObserveRoi {
        request: CaptureRequest,
        roi: Rect,
    },
    ObserveSince {
        request: CaptureRequest,
        #[serde(default)]
        roi: Option<Rect>,
        #[serde(default)]
        since: Option<crate::host::ObserveToken>,
    },
    Submit {
        envelope: Envelope,
        update: Update,
        #[serde(default)]
        owner: Option<GrantOwner>,
    },
    SubmitCapabilities,
    SubmitWithOptions {
        envelope: Envelope,
        update: Update,
        #[serde(default)]
        owner: Option<GrantOwner>,
        options: crate::host::SubmitOptions,
    },
    Pause,
    Resume,
    Stop,
    ResetSession,
    UpdateSettings(RuntimeSettingsPatch),
    ReplayHistory {
        session_id: Uuid,
        #[serde(default)]
        timestamp_ms: Option<u64>,
    },
    MemoryRead {
        profile: Option<MemoryProfileId>,
    },
    MemoryAppend {
        profile: Option<MemoryProfileId>,
        entry: String,
    },
    MemoryForget {
        profile: Option<MemoryProfileId>,
        #[serde(default)]
        revision: Option<MemoryRevision>,
        index: usize,
    },
    MemoryReload,
    RecordStart,
    RecordStop,
    RecordStatus,
    Shutdown,
    External(super::ExternalIpcRequest),
}

impl IpcRequest {
    pub(crate) fn may_return_image(&self) -> bool {
        use crate::host::ExternalRequest;
        matches!(
            self,
            Self::Observe(_)
                | Self::ObserveRoi { .. }
                | Self::ObserveSince { .. }
                | Self::SubmitWithOptions { .. }
                | Self::External(super::ExternalIpcRequest {
                    request: ExternalRequest::Observe {
                        include_image: true,
                        ..
                    } | ExternalRequest::Crop { .. }
                        | ExternalRequest::Act { .. }
                        | ExternalRequest::LegacySubmit { .. }
                        | ExternalRequest::GetResult { .. },
                    ..
                })
        )
    }
}

impl std::fmt::Debug for IpcRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ReadSessionEvents { .. } => "IpcRequest::ReadSessionEvents",
            Self::Status { .. } => "IpcRequest::Status",
            Self::StatusCurrent { .. } => "IpcRequest::StatusCurrent",
            Self::Shell(_) => "IpcRequest::Shell",
            Self::StopBound { .. } => "IpcRequest::StopBound",
            Self::StartPrompt { .. } => "IpcRequest::StartPrompt",
            Self::ReadPrompt { .. } => "IpcRequest::ReadPrompt",
            Self::PromptWithReport { .. } => "IpcRequest::PromptWithReport",
            Self::Prompt { .. } => "IpcRequest::Prompt",
            Self::Observe { .. } => "IpcRequest::Observe",
            Self::ObserveRoi { .. } => "IpcRequest::ObserveRoi",
            Self::ObserveSince { .. } => "IpcRequest::ObserveSince",
            Self::Submit { .. } => "IpcRequest::Submit",
            Self::SubmitCapabilities { .. } => "IpcRequest::SubmitCapabilities",
            Self::SubmitWithOptions { .. } => "IpcRequest::SubmitWithOptions",
            Self::Pause { .. } => "IpcRequest::Pause",
            Self::Resume { .. } => "IpcRequest::Resume",
            Self::Stop { .. } => "IpcRequest::Stop",
            Self::ResetSession { .. } => "IpcRequest::ResetSession",
            Self::UpdateSettings { .. } => "IpcRequest::UpdateSettings",
            Self::ReplayHistory { .. } => "IpcRequest::ReplayHistory",
            Self::MemoryRead { .. } => "IpcRequest::MemoryRead",
            Self::MemoryAppend { .. } => "IpcRequest::MemoryAppend",
            Self::MemoryForget { .. } => "IpcRequest::MemoryForget",
            Self::MemoryReload { .. } => "IpcRequest::MemoryReload",
            Self::RecordStart { .. } => "IpcRequest::RecordStart",
            Self::RecordStop { .. } => "IpcRequest::RecordStop",
            Self::RecordStatus { .. } => "IpcRequest::RecordStatus",
            Self::Shutdown { .. } => "IpcRequest::Shutdown",
            Self::External { .. } => "IpcRequest::External",
        })
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum IpcResponse {
    SessionEvents(Vec<crate::session_events::SessionEvent>),
    Status(DaemonStatus),
    Shell {
        outcome: Option<crate::control::CommandOutcome>,
        text: Option<String>,
        error: Option<String>,
    },
    Accepted,
    CommandOutcome(crate::control::CommandOutcome),
    PromptReport {
        outcome: crate::control::CommandOutcome,
        failure: Option<crate::control::FailureDetail>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    Submitted(crate::host::SubmissionOutcome),
    SubmitCapabilities {
        options: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        desktop_post_v1: bool,
    },
    SubmittedWithOptions(crate::host::SubmitReply),
    Planned {
        #[serde(default)]
        observation_id: Option<u64>,
        #[serde(default)]
        planned_steps: Option<usize>,
    },
    Busy {
        owner: GrantOwner,
    },
    Observation {
        observation_id: u64,
        bounds: Rect,
        #[serde(with = "image")]
        image: Vec<u8>,
        #[serde(default)]
        monitors: Vec<MonitorInfo>,
        #[serde(default)]
        active_window: Option<WindowInfo>,
        #[serde(default)]
        pointer: Option<PointerState>,
    },
    ObservationUnchanged {
        observation_id: u64,
        bounds: Rect,
        #[serde(default)]
        monitors: Vec<MonitorInfo>,
        #[serde(default)]
        active_window: Option<WindowInfo>,
        #[serde(default)]
        pointer: Option<PointerState>,
        digest: u128,
    },
    Settings(RuntimeSettings),
    Reset(SessionResetOutcome),
    Memory {
        profile: MemoryProfileId,
        revision: MemoryRevision,
        entries: Vec<String>,
    },
    Recording(crate::recording::RecordingStatus),
    Error {
        code: String,
        message: String,
    },
    External(crate::host::ExternalReply),
}

impl std::fmt::Debug for IpcResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SessionEvents { .. } => "IpcResponse::SessionEvents",
            Self::Status { .. } => "IpcResponse::Status",
            Self::Shell { .. } => "IpcResponse::Shell",
            Self::Accepted { .. } => "IpcResponse::Accepted",
            Self::PromptReport { .. } => "IpcResponse::PromptReport",
            Self::CommandOutcome { .. } => "IpcResponse::CommandOutcome",
            Self::Submitted { .. } => "IpcResponse::Submitted",
            Self::SubmitCapabilities { .. } => "IpcResponse::SubmitCapabilities",
            Self::SubmittedWithOptions { .. } => "IpcResponse::SubmittedWithOptions",
            Self::Planned { .. } => "IpcResponse::Planned",
            Self::Busy { .. } => "IpcResponse::Busy",
            Self::Observation { .. } => "IpcResponse::Observation",
            Self::ObservationUnchanged { .. } => "IpcResponse::ObservationUnchanged",
            Self::Settings { .. } => "IpcResponse::Settings",
            Self::Reset { .. } => "IpcResponse::Reset",
            Self::Memory { .. } => "IpcResponse::Memory",
            Self::Recording { .. } => "IpcResponse::Recording",
            Self::Error { .. } => "IpcResponse::Error",
            Self::External { .. } => "IpcResponse::External",
        })
    }
}

pub trait DaemonIpc: Send + Sync {
    fn endpoint(&self) -> Option<&std::path::Path> {
        None
    }

    fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>>;

    /// The attached host already negotiated a peer without prompt polling.
    fn legacy_prompt(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
        self.request(request)
    }

    fn request_with_jpeg_bin_v1(
        &self,
        request: IpcRequest,
        _nonce: Option<Uuid>,
    ) -> BoxFuture<'_, io::Result<IpcResponse>> {
        self.request(request)
    }

    /// The extension flag belongs to this status response and its instance nonce.
    fn attachment_status(&self) -> BoxFuture<'_, io::Result<(IpcResponse, bool)>> {
        Box::pin(async { self.status().await.map(|reply| (reply, false)) })
    }

    fn status(&self) -> BoxFuture<'_, io::Result<IpcResponse>> {
        self.request(IpcRequest::StatusCurrent)
    }
}

pub fn default_ipc_endpoint() -> PathBuf {
    #[cfg(unix)]
    {
        crate::runtime_scope::RuntimePaths::resolve()
            .map(|paths| paths.endpoint.clone())
            .unwrap_or_default()
    }
    #[cfg(windows)]
    {
        let user = transport::user_sid().unwrap_or_default();
        PathBuf::from(format!(r"\\.\pipe\deskdive-ipc-{user}"))
    }
}

#[derive(Clone, Debug)]
pub struct LocalIpcClient {
    endpoint: PathBuf,
    timeout: Duration,
}

impl LocalIpcClient {
    pub fn new(endpoint: impl Into<PathBuf>) -> Self {
        Self {
            endpoint: endpoint.into(),
            timeout: IPC_CLIENT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn connect_default() -> Self {
        Self::new(default_ipc_endpoint())
    }

    pub fn endpoint(&self) -> &std::path::Path {
        &self.endpoint
    }

    /// Read the additive operator fields without creating a controller registration.
    pub async fn current_status(&self) -> io::Result<super::CurrentStatus> {
        Ok(self.status_fields().await?.current)
    }

    /// Include negotiated fields only when the daemon actually sent them.
    pub async fn status_fields(&self) -> io::Result<StatusFields> {
        let reply: CurrentReply =
            tokio::time::timeout(self.timeout, self.exchange(IpcRequest::StatusCurrent, None))
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??;
        match reply {
            CurrentReply::Status(fields) => Ok(*fields),
            CurrentReply::Error { .. } => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    // Direct clients have no IpcHost attachment. Negotiate before sending text.
    async fn prompt(&self, request: IpcRequest) -> io::Result<IpcResponse> {
        let (reply, poll) = self.attachment_status().await?;
        let IpcResponse::Status(status) = reply else {
            return Ok(reply);
        };
        let peer = status
            .instance
            .filter(|i| i.protocol_version == crate::host::IPC_PROTOCOL_VERSION);
        if let IpcRequest::PromptWithReport { nonce, .. } = request
            && peer.as_ref().map(|i| i.nonce) != Some(nonce)
        {
            return Ok(IpcResponse::Error {
                code: "protocol_mismatch".into(),
                message: "daemon instance changed".into(),
            });
        }
        if !poll || !status.prompt_report {
            return self.legacy_prompt(request).await;
        }
        let nonce = peer.ok_or(io::ErrorKind::InvalidData)?.nonce;
        let (text, report) = match request {
            IpcRequest::PromptWithReport { text, .. } => (text, true),
            IpcRequest::Prompt { text } => (text, false),
            _ => unreachable!(),
        };
        let reply = crate::host::ipc::poll_prompt(self, nonce, text).await?;
        match reply {
            IpcResponse::PromptReport { outcome, .. } if !report => {
                Ok(IpcResponse::CommandOutcome(outcome))
            }
            reply => Ok(reply),
        }
    }

    async fn exchange<T: DeserializeOwned>(
        &self,
        request: IpcRequest,
        jpeg_bin_v1: Option<Uuid>,
    ) -> io::Result<T> {
        // Keep legacy v2 attach behavior. The extension also checks the
        // endpoint modes before sending the registration or daemon nonce.
        #[cfg(unix)]
        if jpeg_bin_v1.is_some()
            || matches!(
                request,
                IpcRequest::External(_)
                    | IpcRequest::Shell(_)
                    | IpcRequest::StopBound { .. }
                    | IpcRequest::ReadSessionEvents { .. }
                    | IpcRequest::PromptWithReport { .. }
                    | IpcRequest::StartPrompt { .. }
                    | IpcRequest::ReadPrompt { .. }
            )
        {
            transport::check_endpoint(&self.endpoint)?;
        }
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request,
            jpeg_bin_v1,
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        receive(&mut stream, MAX_RESPONSE).await
    }
}

pub(crate) async fn connect_controller(
    base: &std::path::Path,
) -> io::Result<impl AsyncRead + AsyncWrite + Unpin + Send + use<>> {
    use crate::surface::{ConnectionScope, local::LocalListener};
    let endpoint = LocalListener::endpoint(base, ConnectionScope::Controller);
    #[cfg(unix)]
    {
        transport::check_endpoint(base)?;
        transport::check_endpoint(&endpoint)?;
    }
    transport::connect(&endpoint).await
}

// Same externally tagged "status" object as IpcResponse::Status, with the
// extra fields only on a StatusCurrent response.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CurrentReply {
    Status(Box<StatusFields>),
    Error { code: String, message: String },
}

#[derive(Serialize, Deserialize)]
pub struct StatusFields {
    #[serde(flatten)]
    current: super::CurrentStatus,
    #[serde(default, skip_serializing_if = "crate::control::is_false")]
    prompt_poll: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_kind: Option<crate::control::TaskKind>,
}

impl DaemonIpc for LocalIpcClient {
    fn endpoint(&self) -> Option<&std::path::Path> {
        Some(self.endpoint())
    }

    fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
        self.request_with_jpeg_bin_v1(request, None)
    }

    fn legacy_prompt(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
        // Older daemons deliver the terminal result on the submitting connection.
        Box::pin(async move {
            let deadline = crate::control::TaskDeadlines::default().task_end + self.timeout;
            tokio::time::timeout_at(deadline, self.exchange(request, None))
                .await
                .map_err(|_| io::ErrorKind::TimedOut)?
        })
    }

    fn attachment_status(&self) -> BoxFuture<'_, io::Result<(IpcResponse, bool)>> {
        Box::pin(async move {
            tokio::time::timeout(self.timeout, async {
                match self
                    .exchange::<CurrentReply>(IpcRequest::StatusCurrent, None)
                    .await
                {
                    Ok(CurrentReply::Status(fields)) => {
                        return Ok((
                            IpcResponse::Status(fields.current.status),
                            fields.prompt_poll,
                        ));
                    }
                    Ok(CurrentReply::Error { code, message })
                        if !matches!(code.as_str(), "unknown_variant" | "invalid_data") =>
                    {
                        return Ok((IpcResponse::Error { code, message }, false));
                    }
                    Ok(CurrentReply::Error { .. }) => (),
                    // Older v2 daemons close the stream or return an unknown variant.
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                        ) => {}
                    Err(e) => return Err(e),
                }
                self.exchange(IpcRequest::Status, None)
                    .await
                    .map(|reply| (reply, false))
            })
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
        })
    }

    fn request_with_jpeg_bin_v1(
        &self,
        request: IpcRequest,
        nonce: Option<Uuid>,
    ) -> BoxFuture<'_, io::Result<IpcResponse>> {
        Box::pin(async move {
            if matches!(request, IpcRequest::StatusCurrent) {
                return self.attachment_status().await.map(|(reply, _)| reply);
            }
            if matches!(
                request,
                IpcRequest::Prompt { .. } | IpcRequest::PromptWithReport { .. }
            ) {
                return self.prompt(request).await;
            }
            let jpeg_bin_v1 = nonce.filter(|_| request.may_return_image());
            tokio::time::timeout(self.timeout, self.exchange(request, jpeg_bin_v1))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC request timed out"))?
        })
    }
}

// One big-endian u32 length and one MessagePack object per direction. Only
// responses carry screenshots. Bound the length before allocating the frame.
const MAX_REQUEST: usize = 1024 * 1024;
const MAX_RESPONSE: usize = 64 * 1024 * 1024;

async fn send(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
    limit: usize,
) -> io::Result<()> {
    send_tracked(stream, value, limit, &mut false).await
}

async fn send_tracked(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
    limit: usize,
    started: &mut bool,
) -> io::Result<()> {
    let bytes = rmp_serde::to_vec_named(value).map_err(io::Error::other)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC frame too large",
        ));
    }
    let header = (bytes.len() as u32).to_be_bytes();
    let n = stream.write(&header).await?;
    if n == 0 {
        return Err(io::ErrorKind::WriteZero.into());
    }
    *started = true;
    stream.write_all(&header[n..]).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

async fn receive_bytes(stream: &mut (impl AsyncRead + Unpin), limit: usize) -> io::Result<Vec<u8>> {
    let len = stream.read_u32().await? as usize;
    if len > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC frame too large",
        ));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn receive<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> io::Result<T> {
    let bytes = receive_bytes(stream, limit).await?;
    rmp_serde::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Bind synchronously so a successful return means this instance owns the endpoint.
pub fn spawn_ipc_server(
    endpoint: impl Into<PathBuf>,
    server: DaemonServer,
) -> io::Result<JoinHandle<io::Result<()>>> {
    let listeners = bind_listeners(endpoint.into(), server.clone())?;
    let background = server.run_background();
    Ok(tokio::spawn(async move {
        let result = listeners.await;
        background.await.map_err(io::Error::other)?;
        result
    }))
}

/// Standalone runs already own a dispatcher and its shutdown sequence.
pub fn spawn_ipc_listeners(
    endpoint: impl Into<PathBuf>,
    server: DaemonServer,
) -> io::Result<JoinHandle<io::Result<()>>> {
    Ok(tokio::spawn(bind_listeners(endpoint.into(), server)?))
}

fn bind_listeners(
    endpoint: PathBuf,
    server: DaemonServer,
) -> io::Result<impl Future<Output = io::Result<()>>> {
    use crate::surface::{ConnectionScope, OwnerRestrictedListener, local::LocalListener};
    let mut listener = transport::Listener::bind(endpoint.clone(), server.instance())?;
    let mut controllers =
        LocalListener::bind(&endpoint, ConnectionScope::Controller, server.instance())?;
    let mut taps = server
        .tap_enabled()
        .then(|| LocalListener::bind(&endpoint, ConnectionScope::FrameTap, server.instance()))
        .transpose()?;
    let cancel = server.cancellation_token();
    let guard = cancel.clone().drop_guard();
    server
        .control()
        .bind_listener(endpoint, server.instance().nonce)?;
    Ok(async move {
        let _guard = guard;
        let mut clients = JoinSet::new();
        let stop_replies = TaskTracker::new();
        // Listener errors also settle the Owner before the runtime is torn down.
        let result = async {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(()),
                    Some(_) = clients.join_next() => {},
                    stream = controllers.accept() => {
                        clients.spawn(server.clone().persistent(ConnectionScope::Controller,stream?));
                    }
                    stream = async { taps.as_mut().unwrap().accept().await }, if taps.is_some() => {
                        clients.spawn(server.clone().persistent(ConnectionScope::FrameTap,stream?));
                    }
                    stream = listener.accept() => {
                        let stream = stream?;
                        clients.spawn(serve(stream, server.clone(), stop_replies.clone()));
                    }
                }
            }
        }.await;
        cancel.cancel();
        // A standalone console exits on the state change, before the Owner
        // has replied. Drain only accepted stop requests, never slow readers.
        stop_replies.close();
        stop_replies.wait().await;
        clients.abort_all();
        result
    })
}

async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    server: DaemonServer,
    stop_replies: TaskTracker,
) -> io::Result<()> {
    let bytes = tokio::time::timeout(
        Duration::from_secs(10),
        receive_bytes(&mut stream, MAX_REQUEST),
    )
    .await??;
    let (request, jpeg_bin_v1) = match rmp_serde::from_slice::<IpcWireRequest>(&bytes) {
        Ok(wire) => {
            if wire.protocol_version == crate::host::IPC_PROTOCOL_VERSION
                || matches!(wire.request, IpcRequest::Status)
            {
                (wire.request, wire.jpeg_bin_v1)
            } else {
                let response = IpcResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!(
                        "IPC protocol v{} required",
                        crate::host::IPC_PROTOCOL_VERSION
                    ),
                };
                return send(&mut stream, &response, MAX_RESPONSE).await;
            }
        }
        Err(_) if retired_request(&bytes) => {
            let response = IpcResponse::Error {
                code: "uplink_removed".into(),
                message: "Use [shell] and [shells.<name>] for agent profiles".into(),
            };
            return send(&mut stream, &response, MAX_RESPONSE).await;
        }
        Err(_) => match rmp_serde::from_slice::<IpcRequest>(&bytes) {
            Ok(IpcRequest::Status) => (IpcRequest::Status, None),
            Ok(_) => {
                let response = IpcResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!(
                        "IPC protocol v{} required",
                        crate::host::IPC_PROTOCOL_VERSION
                    ),
                };
                return send(&mut stream, &response, MAX_RESPONSE).await;
            }
            Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
        },
    };
    // Reject a stale negotiation before dispatch, including mutations.
    if jpeg_bin_v1.is_some_and(|nonce| nonce != server.instance().nonce) {
        let response = IpcResponse::Error {
            code: "protocol_mismatch".into(),
            message: "daemon instance changed".into(),
        };
        return send(&mut stream, &response, MAX_RESPONSE).await;
    }
    // Keep the original v2 status shape and locale subset for legacy readers.
    let current_status = matches!(request, IpcRequest::StatusCurrent);
    let legacy_status_client = matches!(request, IpcRequest::Status);
    let shutdown = matches!(request, IpcRequest::Shutdown);
    let _stop = matches!(request, IpcRequest::Stop | IpcRequest::StopBound { .. })
        .then(|| stop_replies.token());
    // Register before capture, including encoders that run on blocking workers.
    // Let the request settle so cancellation never detaches a running encoder.
    use crate::host::{ExternalReply, ExternalRequest, RequestState};
    let mut delivery = if request.may_return_image() {
        let guard = server.control().image_responses.read().await;
        let mut isolation = server.control().handoff_isolation();
        let isolated = *isolation.borrow_and_update();
        Some((guard, isolation, isolated))
    } else {
        None
    };
    let receipt = matches!(
        &request,
        IpcRequest::External(super::ExternalIpcRequest {
            request: ExternalRequest::GetResult { .. }
                | ExternalRequest::Act { .. }
                | ExternalRequest::LegacySubmit { .. },
            ..
        })
    );
    let mut response = server.request(request).await;
    if current_status && let IpcResponse::Status(status) = response {
        return send(
            &mut stream,
            &CurrentReply::Status(Box::new(StatusFields {
                prompt_poll: true,
                task_kind: Some(status.settings.mode),
                current: server.project_current(status),
            })),
            MAX_RESPONSE,
        )
        .await;
    }
    let has_frame = match &response {
        IpcResponse::Observation { .. } | IpcResponse::External(ExternalReply::Image { .. }) => {
            true
        }
        IpcResponse::SubmittedWithOptions(reply) => reply.observation.is_some(),
        IpcResponse::External(ExternalReply::Workflow { reply, checkpoints }) => {
            !checkpoints.is_empty() || reply.observation.is_some()
        }
        IpcResponse::External(ExternalReply::Result(RequestState::Submitted(reply))) => {
            reply.observation.is_some()
        }
        _ => false,
    };
    if has_frame && let Some((_, isolation, isolated)) = delivery.as_mut() {
        let mut started = false;
        if !*isolated {
            let reply = image::Reply {
                response: &response,
                binary: jpeg_bin_v1.is_some(),
            };
            tokio::select! {
                biased;
                _ = isolation.changed() => {}
                result = send_tracked(&mut stream, &reply, MAX_RESPONSE, &mut started) => return result,
            }
        }
        // Once any length byte has landed, only closing the stream is safe.
        if started {
            return Ok(());
        }
        match &mut response {
            IpcResponse::External(ExternalReply::Workflow { reply, checkpoints }) if receipt => {
                checkpoints.clear();
                reply.observation = None;
            }
            IpcResponse::External(ExternalReply::Result(RequestState::Submitted(reply)))
                if receipt =>
            {
                reply.observation = None;
            }
            IpcResponse::SubmittedWithOptions(reply) => reply.observation = None,
            _ => return Ok(()),
        }
    }
    drop(delivery);
    if legacy_status_client && let IpcResponse::Status(status) = &mut response {
        status.settings.locale = status.settings.legacy_locale();
        status.still_export = None;
    }
    let result = send(&mut stream, &response, MAX_RESPONSE).await;
    if shutdown && response == IpcResponse::Accepted {
        server.cancellation_token().cancel();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{CommandOutcome, FailureDetail};

    fn prompt_peer() -> (
        tempfile::TempDir,
        Listener,
        LocalIpcClient,
        InstanceMetadata,
    ) {
        let instance = InstanceMetadata {
            pid: std::process::id(),
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            nonce: Uuid::new_v4(),
        };
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("prompt.sock");
        #[cfg(windows)]
        let endpoint = PathBuf::from(format!(r"\\.\pipe\deskdive-{}", instance.nonce));
        let listener = Listener::bind(endpoint.clone(), &instance).unwrap();
        (dir, listener, LocalIpcClient::new(endpoint), instance)
    }

    async fn prompt_status(listener: &mut Listener, instance: &InstanceMetadata, poll: bool) {
        let mut stream = listener.accept().await.unwrap();
        let wire: IpcWireRequest = receive(&mut stream, MAX_REQUEST).await.unwrap();
        assert_eq!(wire.request, IpcRequest::StatusCurrent);
        let status = serde_json::json!({"status":{
            "instance":instance, "prompt_report":true, "prompt_poll":poll,
            "session":{"state":"ready","session_id":"test","generation_id":1,
                       "scene_revision":0,"next_seq":1}
        }});
        send(&mut stream, &status, MAX_RESPONSE).await.unwrap();
    }

    #[tokio::test]
    async fn prompt_outlives_one_exchange_and_a_lost_ack_never_resends_text() {
        let (_dir, mut listener, client, instance) = prompt_peer();
        let report = IpcResponse::PromptReport {
            outcome: CommandOutcome::Completed,
            failure: None,
            text: Some("done".into()),
        };
        let peer = async {
            prompt_status(&mut listener, &instance, true).await;
            let mut stream = listener.accept().await.unwrap();
            let wire: IpcWireRequest = receive(&mut stream, MAX_REQUEST).await.unwrap();
            let IpcRequest::StartPrompt {
                nonce,
                request_id,
                text,
            } = wire.request
            else {
                panic!("expected a single prompt start");
            };
            assert_eq!(nonce, instance.nonce);
            assert_eq!(text, "work");
            drop(stream);
            for reply in [&IpcResponse::Accepted, &report] {
                let mut stream = listener.accept().await.unwrap();
                let wire: IpcWireRequest = receive(&mut stream, MAX_REQUEST).await.unwrap();
                assert_eq!(wire.request, IpcRequest::ReadPrompt { nonce, request_id });
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(8)).await;
                tokio::time::resume();
                send(&mut stream, reply, MAX_RESPONSE).await.unwrap();
            }
        };
        let start = tokio::time::Instant::now();
        let prompt = client.request(IpcRequest::PromptWithReport {
            text: "work".into(),
            nonce: instance.nonce,
        });
        let (result, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(prompt, peer)
        })
        .await
        .unwrap();
        assert!(start.elapsed() > IPC_CLIENT_TIMEOUT);
        assert_eq!(result.unwrap(), report);
    }

    #[tokio::test]
    async fn legacy_prompt_waits_on_one_connection_and_rejects_a_replacement_peer() {
        let (_dir, mut listener, client, instance) = prompt_peer();
        let request = IpcRequest::PromptWithReport {
            text: "work".into(),
            nonce: instance.nonce,
        };
        let report = IpcResponse::PromptReport {
            outcome: CommandOutcome::Completed,
            failure: None,
            text: None,
        };
        let peer = async {
            prompt_status(&mut listener, &instance, false).await;
            let mut stream = listener.accept().await.unwrap();
            let wire: IpcWireRequest = receive(&mut stream, MAX_REQUEST).await.unwrap();
            assert_eq!(wire.request, request);
            tokio::time::pause();
            tokio::time::advance(IPC_CLIENT_TIMEOUT + Duration::from_secs(1)).await;
            tokio::time::resume();
            send(&mut stream, &report, MAX_RESPONSE).await.unwrap();
        };
        let (reply, ()) = tokio::join!(client.request(request.clone()), peer);
        assert_eq!(reply.unwrap(), report);
        let replacement = InstanceMetadata {
            nonce: Uuid::new_v4(),
            ..instance
        };
        let (reply, ()) = tokio::join!(
            client.request(request),
            prompt_status(&mut listener, &replacement, false)
        );
        assert!(
            matches!(reply.unwrap(), IpcResponse::Error { code, .. } if code == "protocol_mismatch")
        );
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum LegacyResponse {
        PromptReport {
            outcome: CommandOutcome,
            failure: Option<FailureDetail>,
        },
    }

    #[test]
    fn named_v2_prompt_reports_omit_absent_text_and_default_to_none() {
        let legacy = LegacyResponse::PromptReport {
            outcome: CommandOutcome::Completed,
            failure: None,
        };
        let bytes = rmp_serde::to_vec_named(&legacy).unwrap();
        let reply = rmp_serde::from_slice::<IpcResponse>(&bytes).unwrap();
        assert!(matches!(
            reply,
            IpcResponse::PromptReport { text: None, .. }
        ));
        assert_eq!(rmp_serde::to_vec_named(&reply).unwrap(), bytes);
    }

    #[test]
    fn named_v2_prompt_reports_preserve_text_for_new_readers() {
        let reply = IpcResponse::PromptReport {
            outcome: CommandOutcome::Completed,
            failure: None,
            text: Some("done".into()),
        };
        let bytes = rmp_serde::to_vec_named(&reply).unwrap();
        assert_eq!(rmp_serde::from_slice::<IpcResponse>(&bytes).unwrap(), reply);
        assert_eq!(
            rmp_serde::from_slice::<LegacyResponse>(&bytes).unwrap(),
            LegacyResponse::PromptReport {
                outcome: CommandOutcome::Completed,
                failure: None,
            }
        );
        assert!(!format!("{reply:?}").contains("done"));
    }
}
