use std::{
    io,
    sync::{Arc, Mutex},
};

use futures::{TryFutureExt, future::BoxFuture};

use super::{
    ClientId, ExternalHost, ExternalReply, ExternalRequest, Host, HostError, HostObservation,
    IPC_PROTOCOL_VERSION, ObserveResult, ObserveToken, SubmissionOutcome, observation::crop,
};
use crate::{
    control::{CommandOutcome, ControlStatus, Envelope, GrantOwner, SessionResetOutcome, Update},
    daemon::{DaemonIpc, ExternalIpcRequest, IpcRequest, IpcResponse},
    desktop::{CaptureRequest, Rect},
};

pub(crate) const EXTERNAL_UNSUPPORTED: &str = "external operations unsupported";

#[derive(Clone)]
pub struct IpcHost {
    ipc: Arc<dyn DaemonIpc>,
    submit_peer: Arc<Mutex<SubmitPeer>>,
    // Pin the initial negotiation even if a later read sees a replacement.
    prompt_protocol: Arc<std::sync::OnceLock<(uuid::Uuid, PromptProtocol)>>,
    // Status probes may discover a replacement daemon. Never rebind an
    // existing external client or its mutation IDs to that replacement.
    external_nonce: Arc<tokio::sync::OnceCell<uuid::Uuid>>,
    controller: Option<(uuid::Uuid, Option<ClientId>)>,
}

#[derive(Clone, Copy)]
enum PromptProtocol {
    Legacy,
    Report,
    Poll,
}

#[derive(Default)]
struct SubmitPeer {
    nonce: Option<uuid::Uuid>,
    jpeg_bin_v1: bool,
    controller_v1: bool,
    extensions: Option<(ClientId, super::HostOperations)>,
    options: Arc<tokio::sync::OnceCell<(bool, bool)>>,
}

impl IpcHost {
    pub fn new(ipc: Arc<dyn DaemonIpc>) -> Self {
        Self {
            ipc,
            submit_peer: Default::default(),
            prompt_protocol: Default::default(),
            external_nonce: Default::default(),
            controller: None,
        }
    }

    pub(crate) fn endpoint(&self) -> Option<&std::path::Path> {
        self.ipc.endpoint()
    }

    pub(crate) fn legacy_controller(&self) -> bool {
        let peer = self.submit_peer.lock().unwrap();
        peer.nonce.is_some() && !peer.controller_v1
    }

    pub(crate) fn with_controller(
        &self,
        nonce: uuid::Uuid,
        shell_client: Option<ClientId>,
    ) -> Self {
        Self {
            external_nonce: Arc::new(tokio::sync::OnceCell::new_with(Some(nonce))),
            controller: Some((nonce, shell_client)),
            ..self.clone()
        }
    }

    /// Only an absent listener permits starting a standalone owner.
    pub async fn attach(ipc: Arc<dyn DaemonIpc>) -> Result<Option<Self>, HostError> {
        let host = Self::new(ipc);
        match host.status().await {
            Ok(_) => Ok(Some(host)),
            Err(HostError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn send(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
        if matches!(
            request,
            IpcRequest::Prompt { .. } | IpcRequest::PromptWithReport { .. }
        ) && matches!(
            self.prompt_protocol.get(),
            Some((_, PromptProtocol::Legacy | PromptProtocol::Report))
        ) {
            return self.ipc.legacy_prompt(request);
        }
        if request.may_return_image() {
            let peer = self.submit_peer.lock().unwrap();
            if peer.jpeg_bin_v1 {
                return self.ipc.request_with_jpeg_bin_v1(request, peer.nonce);
            }
        }
        self.ipc.request(request)
    }

    async fn ipc_request(&self, request: IpcRequest) -> Result<IpcResponse, HostError> {
        let external = matches!(request, IpcRequest::External(_));
        let shell = matches!(request, IpcRequest::Shell(_));
        let submitting = matches!(
            request,
            IpcRequest::PromptWithReport { .. }
                | IpcRequest::StartPrompt { .. }
                | IpcRequest::Shell(crate::daemon::ShellRequest::Start { .. })
                | IpcRequest::Prompt { .. }
                | IpcRequest::Submit { .. }
                | IpcRequest::SubmitWithOptions { .. }
                | IpcRequest::External(ExternalIpcRequest {
                    request: ExternalRequest::Act { .. }
                        | ExternalRequest::LegacySubmit { .. }
                        | ExternalRequest::Annotate { .. }
                        | ExternalRequest::BeginTurn { .. }
                        | ExternalRequest::Finish { .. }
                        | ExternalRequest::ReleaseAll
                        | ExternalRequest::Release { .. }
                        | ExternalRequest::TakeCommand { .. }
                        | ExternalRequest::Companion { .. },
                    ..
                })
        );
        let reply = self.send(request).await;
        // A pre-launch refusal is a definitive reply. Keep its wire code and
        // message intact so a caller never polls for a job that did not start.
        if shell
            && let Ok(IpcResponse::Error { code, .. }) = &reply
            && crate::ui_copy::shell_refusal(code).is_some()
        {
            return Ok(reply?);
        }
        if submitting
            && let Err(error) = &reply
            && matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            )
        {
            return Err(HostError::Unavailable(format!(
                "IPC submission reply lost ({error}). Outcome unknown. Check status before retrying."
            )));
        }
        if external
            && self.controller.is_none()
            && (matches!(&reply, Ok(IpcResponse::Error { code, .. }) if matches!(code.as_str(), "unknown_variant" | "invalid_data"))
                || matches!(&reply, Err(e) if matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData)))
        {
            return Err(HostError::ProtocolMismatch(EXTERNAL_UNSUPPORTED.into()));
        }
        self.check_reply(reply).await
    }

    async fn check_reply(&self, reply: io::Result<IpcResponse>) -> Result<IpcResponse, HostError> {
        let response = reply.map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                HostError::Unavailable(
                    "IPC request timed out. Outcome unknown. Check status before retrying.".into(),
                )
            } else {
                HostError::Io(e)
            }
        })?;
        match response {
            IpcResponse::Busy { owner } => Err(HostError::Busy(owner)),
            IpcResponse::Error { code, message } => Err(match code.as_str() {
                "protocol_mismatch" => HostError::ProtocolMismatch(message),
                "invalid_request" | "invalid_data" => HostError::Invalid(message),
                "blocked" => {
                    // A read-only status query is safe even after a failed mutation.
                    match self.ipc.request(IpcRequest::Status).await? {
                        IpcResponse::Status(status) => HostError::Blocked(status.session.state),
                        _ => HostError::Unavailable(message),
                    }
                }
                _ => HostError::Unavailable(message),
            }),
            reply => Ok(reply),
        }
    }

    async fn legacy_observation(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<ObserveResult, HostError> {
        let Some(roi) = roi else {
            return self.observe(request, None).await.map(ObserveResult::Full);
        };
        // ObserveRoi used to validate the crop but send the entire display.
        // Keep legacy decoding and scaling out of the normal path.
        let max_size = request.max_size.take();
        let mut obs = self.observe(request.clone(), Some(roi)).await?;
        let bounds = obs.bounds;
        if roi.width == 0
            || roi.height == 0
            || !bounds.contains(roi.x, roi.y)
            || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
            || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
        {
            return Err(crate::control::ControlError::InvalidRoi {
                monitor_id: request.monitor_id,
                bounds,
            }
            .into());
        }
        tokio::task::spawn_blocking(move || {
            let frame = image::load_from_memory(&obs.image)?.into_rgba8();
            let cropped = crop(&frame, bounds, roi, max_size);
            obs.image.clear();
            image::codecs::jpeg::JpegEncoder::new(&mut obs.image).encode_image(&cropped)?;
            Ok::<_, image::ImageError>(ObserveResult::Full(obs))
        })
        .await
        .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
        .map_err(|e| HostError::Unavailable(e.to_string()))
    }

    pub async fn daemon_status(&self) -> Result<crate::daemon::DaemonStatus, HostError> {
        let (reply, poll) = self.ipc.attachment_status().await?;
        match self.check_reply(Ok(reply)).await? {
            IpcResponse::Status(status) => {
                let Some(instance) = status
                    .instance
                    .as_ref()
                    .filter(|i| i.protocol_version == IPC_PROTOCOL_VERSION)
                else {
                    return Err(HostError::ProtocolMismatch(format!(
                        "Upgrade daemon to IPC v{IPC_PROTOCOL_VERSION}"
                    )));
                };
                self.prompt_protocol.get_or_init(|| {
                    let protocol = match (status.prompt_report, poll) {
                        (true, true) => PromptProtocol::Poll,
                        (true, false) => PromptProtocol::Report,
                        (false, _) => PromptProtocol::Legacy,
                    };
                    (instance.nonce, protocol)
                });
                if self
                    .controller
                    .is_some_and(|(nonce, ..)| nonce != instance.nonce || !status.controller_v1)
                {
                    return Err(HostError::ProtocolMismatch(
                        "daemon instance changed".into(),
                    ));
                }
                // Each request reconnects. The same endpoint can now belong to an older daemon.
                let mut peer = self.submit_peer.lock().unwrap();
                if peer.nonce != Some(instance.nonce) {
                    peer.nonce = Some(instance.nonce);
                    peer.options = Arc::default();
                    peer.extensions = None;
                }
                peer.jpeg_bin_v1 = status.jpeg_bin_v1;
                peer.controller_v1 = status.controller_v1;
                Ok(status)
            }
            _ => Err(HostError::Unavailable(
                "Unexpected IPC status response".into(),
            )),
        }
    }

    /// A missing reply never authorizes another Start. The caller retains
    /// the original request ID for a subsequent read against this same peer.
    pub async fn shell(
        &self,
        request: crate::daemon::ShellRequest,
    ) -> Result<IpcResponse, HostError> {
        let status = self.daemon_status().await?;
        if !status.shell_v1
            || !self.prompt_protocol.get().is_some_and(|(nonce, ..)| {
                status
                    .instance
                    .as_ref()
                    .is_some_and(|peer| peer.nonce == *nonce)
            })
        {
            return Err(HostError::ProtocolMismatch(
                "shell unavailable on this daemon".into(),
            ));
        }
        self.ipc_request(IpcRequest::Shell(request)).await
    }

    /// Send exactly one mutation. Only a peer that did not advertise reports
    /// on initial attachment receives the legacy request.
    pub async fn prompt(
        &self,
        text: String,
    ) -> Result<
        (
            Option<CommandOutcome>,
            Option<crate::control::FailureDetail>,
            Option<String>,
        ),
        HostError,
    > {
        if self.prompt_protocol.get().is_none() {
            self.daemon_status().await?;
        }
        let &(nonce, protocol) = self.prompt_protocol.get().expect("negotiated status");
        if self.submit_peer.lock().unwrap().nonce != Some(nonce) {
            return Err(HostError::ProtocolMismatch(
                "daemon instance changed".into(),
            ));
        }
        let response = match protocol {
            PromptProtocol::Legacy => {
                return Ok((self.command(IpcRequest::Prompt { text }).await?, None, None));
            }
            PromptProtocol::Report => {
                self.ipc_request(IpcRequest::PromptWithReport { text, nonce })
                    .await?
            }
            PromptProtocol::Poll => {
                self.check_reply(poll_prompt(self.ipc.as_ref(), nonce, text).await)
                    .await?
            }
        };
        match response {
            IpcResponse::PromptReport {
                outcome,
                failure,
                text,
            } => Ok((Some(outcome), failure, text)),
            _ => Err(HostError::ProtocolMismatch(
                "Unexpected IPC prompt response".into(),
            )),
        }
    }

    /// Session controls and older v2 daemons only acknowledge acceptance.
    pub async fn command(&self, request: IpcRequest) -> Result<Option<CommandOutcome>, HostError> {
        if !matches!(
            request,
            IpcRequest::Prompt { .. } | IpcRequest::Pause | IpcRequest::Resume | IpcRequest::Stop
        ) {
            return Err(HostError::Invalid("Expected session command".into()));
        }
        match self.ipc_request(request).await? {
            IpcResponse::CommandOutcome(outcome) => Ok(Some(outcome)),
            IpcResponse::Accepted => Ok(None),
            _ => Err(HostError::Unavailable(
                "Unexpected IPC command response".into(),
            )),
        }
    }
}

/// Send the text once. A lost acknowledgement permits only reads of this ID.
pub(crate) async fn poll_prompt(
    ipc: &dyn DaemonIpc,
    nonce: uuid::Uuid,
    text: String,
) -> io::Result<IpcResponse> {
    let request_id = uuid::Uuid::new_v4();
    const MAX_CONSECUTIVE_LOST_READS: u8 = 3;
    let lost = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::TimedOut
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
        )
    };
    match ipc
        .request(IpcRequest::StartPrompt {
            nonce,
            request_id,
            text,
        })
        .await
    {
        Ok(IpcResponse::Accepted) => {}
        Err(e) if lost(&e) || e.kind() == io::ErrorKind::InvalidData => {}
        Ok(reply @ (IpcResponse::Error { .. } | IpcResponse::Busy { .. })) => return Ok(reply),
        Err(e) => return Err(e),
        Ok(_) => {
            return Ok(IpcResponse::Error {
                code: "protocol_mismatch".into(),
                message: "Unexpected IPC prompt acknowledgement".into(),
            });
        }
    }
    let mut consecutive_lost = 0u8;
    loop {
        match ipc
            .request(IpcRequest::ReadPrompt { nonce, request_id })
            .await
        {
            Ok(IpcResponse::Accepted) => {
                consecutive_lost = 0;
            }
            Err(e) if lost(&e) => {
                consecutive_lost = consecutive_lost.saturating_add(1);
                if consecutive_lost >= MAX_CONSECUTIVE_LOST_READS {
                    return Err(e);
                }
            }
            reply => return reply,
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

impl ExternalHost for IpcHost {
    fn request(&self, request: ExternalRequest) -> BoxFuture<'_, Result<ExternalReply, HostError>> {
        Box::pin(async move {
            request.validate_selectors()?;
            let nonce = *self
                .external_nonce
                .get_or_try_init(|| async {
                    let known = self.submit_peer.lock().unwrap().nonce;
                    if let Some(nonce) = known {
                        return Ok::<_, HostError>(nonce);
                    }
                    Ok(self.daemon_status().await?.instance.unwrap().nonce)
                })
                .await?;
            if self.submit_peer.lock().unwrap().nonce != Some(nonce) {
                return Err(HostError::ProtocolMismatch(
                    "daemon instance changed".into(),
                ));
            }
            if let Some((client, workflow, post)) = request.required_extensions() {
                let cached = self.submit_peer.lock().unwrap().extensions;
                let operations = if let Some((_, ops)) = cached.filter(|(id, _)| *id == client) {
                    ops
                } else {
                    let IpcResponse::External(ExternalReply::Registered(caps)) = self
                        .ipc_request(IpcRequest::External(ExternalIpcRequest {
                            nonce,
                            request: ExternalRequest::Capabilities { client },
                        }))
                        .await?
                    else {
                        return Err(HostError::Unavailable(
                            "Desktop capabilities unavailable".into(),
                        ));
                    };
                    if caps.client_scope != client {
                        return Err(HostError::ProtocolMismatch(
                            "Client registration changed".into(),
                        ));
                    }
                    caps.operations
                };
                if (workflow && !operations.workflow_v1) || (post && !operations.desktop_post_v1) {
                    return Err(HostError::Unavailable(
                        "Requested desktop operation unavailable".into(),
                    ));
                }
            }
            if self.controller.is_none() && !self.submit_peer.lock().unwrap().controller_v1 {
                match request {
                    ExternalRequest::Capabilities { .. } => {
                        return Err(HostError::ProtocolMismatch(EXTERNAL_UNSUPPORTED.into()));
                    }
                    ExternalRequest::LegacySubmit {
                        envelope,
                        update,
                        options,
                        ..
                    } => {
                        let owner = (!matches!(update, Update::SceneDelta { .. }))
                            .then_some(GrantOwner::Mcp);
                        let reply = self
                            .submit_with_options(owner, envelope, update, options)
                            .await?;
                        return Ok(ExternalReply::Result(super::RequestState::Submitted(
                            Box::new(reply),
                        )));
                    }
                    _ => {}
                }
            }
            let semantic = matches!(
                request,
                ExternalRequest::Observe {
                    include_image: false,
                    ..
                }
            );
            let response = self
                .ipc_request(IpcRequest::External(ExternalIpcRequest { nonce, request }))
                .await;
            match response {
                Ok(IpcResponse::External(mut reply))
                    if !semantic || matches!(reply, ExternalReply::Semantic(_)) =>
                {
                    if let ExternalReply::Registered(caps) = &reply {
                        let mut peer = self.submit_peer.lock().unwrap();
                        if peer.nonce == Some(nonce) {
                            peer.extensions = Some((caps.client_scope, caps.operations));
                        }
                    }
                    reply.check_workflow_images();
                    Ok(reply)
                }
                Err(e) => Err(e),
                _ => Err(HostError::ProtocolMismatch(
                    "Unexpected external reply".into(),
                )),
            }
        })
    }
}

impl Host for IpcHost {
    fn external(&self) -> Option<&dyn ExternalHost> {
        Some(self)
    }

    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move { Ok(self.daemon_status().await?.session) })
    }

    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            let req = match roi {
                Some(roi) => IpcRequest::ObserveRoi { request, roi },
                None => IpcRequest::Observe(request),
            };
            full_observation(self.ipc_request(req).await?)
        })
    }

    fn observe_since(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<ObserveToken>,
    ) -> BoxFuture<'_, Result<ObserveResult, HostError>> {
        Box::pin(async move {
            let reply = self
                .send(IpcRequest::ObserveSince {
                    request: request.clone(),
                    roi,
                    since,
                })
                .await;
            // Earlier v2 listeners can also close the stream on an unknown variant.
            // Only this read-only operation can fall back. Never retry a timeout.
            if matches!(&reply, Ok(IpcResponse::Error { code, .. }) if matches!(code.as_str(), "protocol_mismatch" | "unavailable"))
                || matches!(&reply, Err(e) if e.kind() == io::ErrorKind::UnexpectedEof)
            {
                let reason = match &reply {
                    Ok(IpcResponse::Error { code, .. }) => code.as_str(),
                    _ => "unexpected_eof",
                };
                tracing::warn!(target: "deskdive::host", reason, "legacy_observation_fallback");
                return self.legacy_observation(request, roi).await;
            }
            match self.check_reply(reply).await? {
                IpcResponse::ObservationUnchanged {
                    observation_id,
                    bounds,
                    monitors,
                    active_window,
                    pointer,
                    digest,
                } => Ok(ObserveResult::Unchanged {
                    observation_id,
                    bounds,
                    monitors,
                    active_window,
                    pointer,
                    digest,
                }),
                reply => full_observation(reply).map(ObserveResult::Full),
            }
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            match self
                .ipc_request(IpcRequest::Submit {
                    envelope,
                    update,
                    owner,
                })
                .await?
            {
                IpcResponse::Submitted(outcome) => Ok(outcome),
                _ => Err(HostError::ProtocolMismatch(
                    "Expected a typed IPC v2 submission outcome".into(),
                )),
            }
        })
    }

    fn submit_with_options(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
        options: super::SubmitOptions,
    ) -> BoxFuture<'_, Result<super::SubmitReply, HostError>> {
        Box::pin(async move {
            if options == super::SubmitOptions::default() {
                return Ok(super::SubmitReply {
                    review_progress: None,
                    outcome: self.submit(owner, envelope, update).await?,
                    observation: None,
                    review_metadata: None,
                    observation_error: None,
                });
            }
            options.validate(owner, &update)?;
            let unsupported = || {
                HostError::Unavailable(
                    "Submission options unsupported by daemon. No action sent.".into(),
                )
            };
            let supported = self.submit_peer.lock().unwrap().options.clone();
            let &(has_options, desktop_post_v1) = supported
                .get_or_try_init(|| async {
                    match self.ipc.request(IpcRequest::SubmitCapabilities).await {
                        Ok(IpcResponse::SubmitCapabilities {
                            options,
                            desktop_post_v1,
                        }) => Ok((options, desktop_post_v1)),
                        Err(error)
                            if !matches!(
                                error.kind(),
                                io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                            ) =>
                        {
                            Err(HostError::Unavailable(format!(
                                "Submission capability check failed ({error}). No action sent."
                            )))
                        }
                        _ => Err(unsupported()),
                    }
                })
                .await?;
            if !has_options {
                return Err(unsupported());
            }
            if options.extended_post(&update) && !desktop_post_v1 {
                return Err(HostError::Unavailable(
                    "Expanded post-action options unsupported by daemon. No action sent.".into(),
                ));
            }
            // A lost reply is uncertain. Never fall back to Submit after dispatch.
            match self
                .ipc_request(IpcRequest::SubmitWithOptions {
                    envelope,
                    update,
                    owner,
                    options,
                })
                .await?
            {
                IpcResponse::SubmittedWithOptions(mut reply) => {
                    reply.check_post_image(options.return_observation);
                    Ok(reply)
                }
                _ => Err(HostError::ProtocolMismatch(
                    "Expected IPC v2 submission with options".into(),
                )),
            }
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Pause).map_ok(drop))
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Resume).map_ok(drop))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        if let Some((nonce, Some(client))) = self.controller {
            return Box::pin(async move {
                match self
                    .ipc_request(IpcRequest::StopBound { nonce, client })
                    .await?
                {
                    IpcResponse::Accepted | IpcResponse::CommandOutcome(_) => Ok(()),
                    _ => Err(HostError::ProtocolMismatch("Unexpected stop reply".into())),
                }
            });
        }
        Box::pin(self.command(IpcRequest::Stop).map_ok(drop))
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            match self.ipc_request(IpcRequest::ResetSession).await? {
                IpcResponse::Reset(outcome) => Ok(outcome),
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC reset response".into(),
                )),
            }
        })
    }
}

fn full_observation(reply: IpcResponse) -> Result<HostObservation, HostError> {
    match reply {
        IpcResponse::Observation {
            observation_id,
            bounds,
            image,
            monitors,
            active_window,
            pointer,
        } if !image.is_empty() => Ok(HostObservation {
            observation_id,
            #[cfg(any(all(test, unix), target_os = "macos"))]
            ocr: None,
            bounds,
            image,
            monitors,
            active_window,
            pointer,
        }),
        _ => Err(HostError::Unavailable(
            "Unexpected IPC observation response".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::Dispatcher;
    use serde_json::json;

    #[tokio::test]
    async fn shell_start_preserves_only_known_route_refusals() {
        use crate::daemon::ShellRequest;
        use crate::host::ShellRouteError::*;
        struct Peer(&'static str);
        impl DaemonIpc for Peer {
            fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
                Box::pin(async move {
                    Ok(match request {
                        IpcRequest::StatusCurrent => IpcResponse::Status(serde_json::from_value(json!({
                            "session":{"state":"ready","session_id":"s","generation_id":1,"next_seq":1,"scene_revision":0},
                            "instance":{"pid":1,"protocol_version":2,"nonce":uuid::Uuid::nil()},
                            "shell_v1":true
                        })).unwrap()),
                        IpcRequest::Shell(ShellRequest::Start { .. }) => IpcResponse::Error {
                            code: self.0.into(),
                            message: "refused".into(),
                        },
                        other => panic!("unexpected follow-up {other:?}"),
                    })
                })
            }
        }
        let start = async |code| {
            IpcHost::new(Arc::new(Peer(code)))
                .shell(ShellRequest::Start {
                    request_id: uuid::Uuid::new_v4(),
                    prompt: "test".into(),
                })
                .await
        };
        for refusal in [
            Unsupported,
            Unconfigured,
            RequiresTurnHttp,
            UnsupportedDialect,
            MissingCredential,
        ] {
            assert!(matches!(start(refusal.code()).await,
                Ok(IpcResponse::Error { code, message }) if code == refusal.code() && message == "refused"));
        }
        assert!(matches!(
            start("shell_relay_unknown").await,
            Err(HostError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn shell_start_lost_ack_is_read_once_against_the_original_peer() {
        use crate::daemon::ShellRequest;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use uuid::Uuid;
        struct Peer {
            nonce: Mutex<Uuid>,
            id: Uuid,
            starts: AtomicUsize,
        }
        impl DaemonIpc for Peer {
            fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
                Box::pin(async move {
                    match request {
                        IpcRequest::StatusCurrent => Ok(IpcResponse::Status(serde_json::from_value(json!({
                            "session":{"state":"ready","session_id":"s","generation_id":1,"next_seq":1,"scene_revision":0},
                            "instance":{"pid":1,"protocol_version":2,"nonce":*self.nonce.lock().unwrap()},
                            "shell_v1":true,
                        })).unwrap())),
                        IpcRequest::Shell(ShellRequest::Start {request_id, ..}) => {
                            assert_eq!(request_id, self.id);
                            assert_eq!(self.starts.fetch_add(1, Ordering::Relaxed), 0);
                            Err(io::ErrorKind::UnexpectedEof.into())
                        }
                        IpcRequest::Shell(ShellRequest::Read { request_id }) if request_id == self.id => {
                            Ok(IpcResponse::Shell { outcome:Some(CommandOutcome::Completed), text:Some("done".into()), error:None })
                        }
                        request => panic!("unexpected request {request:?}"),
                    }
                })
            }
        }
        let peer = Arc::new(Peer {
            nonce: Mutex::new(Uuid::new_v4()),
            id: Uuid::new_v4(),
            starts: AtomicUsize::new(0),
        });
        let host = IpcHost::new(peer.clone());
        let request_id = peer.id;
        let error = host
            .shell(ShellRequest::Start {
                request_id,
                prompt: "private".into(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, HostError::Unavailable(message) if message.contains("Outcome unknown") && !message.contains("private"))
        );
        let read = ShellRequest::Read { request_id };
        assert!(
            matches!(host.shell(read.clone()).await.unwrap(), IpcResponse::Shell { text:Some(text), .. } if text == "done")
        );
        *peer.nonce.lock().unwrap() = Uuid::new_v4();
        assert!(matches!(
            host.shell(read).await,
            Err(HostError::ProtocolMismatch(_))
        ));
        assert!(matches!(
            IpcHost::new(Arc::new(OldDaemon))
                .shell(ShellRequest::NewSession)
                .await,
            Err(HostError::ProtocolMismatch(_))
        ));
    }

    struct OldDaemon;
    impl DaemonIpc for OldDaemon {
        fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
            Box::pin(async move {
                match request {
                    IpcRequest::StatusCurrent => Ok(IpcResponse::Status(serde_json::from_value(json!({
                        "session":{"state":"ready","session_id":"old","generation_id":1,"next_seq":1,"scene_revision":0},
                        "instance":{"pid":1,"protocol_version":2,"nonce":uuid::Uuid::nil()}
                    })).unwrap())),
                    IpcRequest::External(ExternalIpcRequest { request: ExternalRequest::RegisterClient, .. }) =>
                        Err(io::ErrorKind::UnexpectedEof.into()),
                    _ => panic!("unexpected legacy fallback: {request:?}"),
                }
            })
        }
    }

    #[tokio::test]
    async fn semantic_only_fails_closed_on_a_legacy_daemon() {
        let host = IpcHost::new(Arc::new(OldDaemon));
        let invalid = ExternalRequest::Observe {
            client: ClientId(uuid::Uuid::nil()),
            include_image: false,
            monitor_id: Some("left".into()),
            roi: None,
            max_size: None,
            since_observation_id: None,
            full_desktop: false,
        };
        assert!(matches!(
            host.request(invalid).await,
            Err(HostError::Invalid(_))
        ));
        assert!(host.external_nonce.get().is_none());
        let dispatcher = Dispatcher::new(&host);
        let response = dispatcher
            .dispatch(json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"desktop_observe","arguments":{"include_image":false}}
            }))
            .await
            .unwrap();
        assert_eq!(response["error"]["code"], -32000);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("semantic_only")
        );
        assert!(response.get("result").is_none());
    }
}
