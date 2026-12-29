//! One persistent, revocable controller per negotiated MCP connection.
use super::{Dispatcher, McpError, OutputGate, serve_client, serve_loop};
use crate::{
    daemon::{
        LocalIpcClient, default_ipc_endpoint,
        ipc::{IPC_CLIENT_TIMEOUT, connect_controller},
    },
    host::{ExternalHost, ExternalReply, ExternalRequest, IpcHost},
    surface::{
        ConnectionBinding, ConnectionScope, SurfaceKind,
        local::{ControllerRequest, ControllerSignal, read_message, write_message},
    },
};
use std::{env, sync::Arc};
use tokio::{
    io::{self, AsyncBufRead, AsyncWrite, BufReader},
    sync::{RwLock, watch},
    time::timeout,
};
use uuid::Uuid;

pub(super) struct Callback {
    nonce: Uuid,
    session_id: String,
    run_id: Uuid,
}

/// Invocation-only entry point. Never create an Owner or disclose callback
/// identifiers in a startup diagnostic.
pub async fn serve_attach_only() -> Result<(), McpError> {
    let endpoint = default_ipc_endpoint();
    if env::var_os("DESKDIVE_IPC_ENDPOINT").as_deref() != Some(endpoint.as_os_str()) {
        return Err(McpError::Unavailable);
    }
    let required = |name| {
        env::var(name)
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or(McpError::Unavailable)
    };
    let callback = Callback {
        nonce: required("DESKDIVE_IPC_INSTANCE")?
            .parse()
            .map_err(|_| McpError::Unavailable)?,
        run_id: required("DESKDIVE_SHELL_RUN_ID")?
            .parse()
            .map_err(|_| McpError::Unavailable)?,
        session_id: required("DESKDIVE_SHELL_SESSION_ID")?,
    };
    let host = IpcHost::new(Arc::new(LocalIpcClient::new(endpoint)));
    serve(
        &host,
        BufReader::new(io::stdin()),
        io::stdout(),
        Some(callback),
    )
    .await
    .map_err(|_| McpError::Unavailable)
}

pub(super) async fn serve(
    host: &IpcHost,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    callback: Option<Callback>,
) -> Result<(), McpError> {
    let Some(endpoint) = host.endpoint().filter(|_| !host.legacy_controller()) else {
        if callback.is_some() {
            return Err(McpError::Unavailable);
        }
        return serve_loop(host, reader, writer, None).await;
    };
    let status = host.daemon_status().await?;
    let nonce = status.instance.ok_or(McpError::Unavailable)?.nonce;
    if let Some(expected) = &callback {
        if !status.controller_v1
            || !status.shell_v1
            || expected.nonce != nonce
            || expected.session_id != status.session.session_id
        {
            return Err(McpError::Unavailable);
        }
    } else if !status.controller_v1 {
        return serve_loop(host, reader, writer, None).await;
    }

    // Do not read stdin (even initialize) until both the listener and the
    // Owner have acknowledged this same live registration.
    let (mut stream, host, caps) = timeout(IPC_CLIENT_TIMEOUT, async {
        let mut stream = connect_controller(endpoint).await?;
        let binding: ConnectionBinding = read_message(&mut stream).await?;
        if binding.scope != ConnectionScope::Controller
            || binding.session_id != status.session.session_id
        {
            return Err(McpError::Unavailable);
        }
        write_message(&mut stream, &ControllerRequest::Subscribe { nonce }).await?;
        if !matches!(read_message(&mut stream).await?, ControllerSignal::Ready) {
            return Err(McpError::Unavailable);
        }
        let client = binding.registration_id;
        let host = host.with_controller(nonce, callback.as_ref().map(|_| client));
        let request = match &callback {
            Some(expected) => ExternalRequest::BindShell {
                client,
                run_id: expected.run_id,
                session_id: expected.session_id.clone(),
                instance_id: binding.instance_id,
                surface: binding.surface,
            },
            None => ExternalRequest::Capabilities { client },
        };
        let ExternalReply::Registered(caps) = host.request(request).await? else {
            return Err(McpError::Unavailable);
        };
        if caps.client_scope != client
            || caps.instance_id != binding.instance_id
            || caps.surface.binding_generation != binding.surface.binding_generation
            || callback.is_some() && caps.surface.kind != SurfaceKind::Native
        {
            return Err(McpError::Unavailable);
        }
        Ok((stream, host, caps))
    })
    .await
    .map_err(|_| McpError::Unavailable)??;
    let dispatcher =
        Dispatcher::attached(&host, status.session.session_id, caps, callback.is_some());
    let result = async {
        let (revoke, isolation) = watch::channel(false);
        let responses = Arc::new(RwLock::new(()));
        let gate = OutputGate {
            isolation,
            responses: responses.clone(),
        };
        let mut serving =
            std::pin::pin!(serve_client(&dispatcher, reader, writer, None, Some(gate)));
        tokio::select! {
            biased;
            signal = read_message(&mut stream) => {
                if !matches!(signal?, ControllerSignal::Revoke) {
                    return Err(McpError::Unavailable);
                }
            }
            result = &mut serving => {
                result?;
                write_message(&mut stream, &ControllerRequest::Closed).await?;
                return Ok(());
            }
        }
        revoke.send_replace(true);
        // Drive the writer and encoder while waiting for all image deliveries.
        // A blocked text receipt must not delay the retirement acknowledgement.
        let completed = tokio::select! {
            _ = responses.write() => None,
            result = &mut serving => Some(result),
        };
        write_message(&mut stream, &ControllerRequest::Retired).await?;
        match completed {
            Some(result) => result,
            None => serving.await,
        }
    }
    .await;
    // The controller channel retires its own registration. Additional pooled
    // clients use ordinary Owner registrations and need explicit retirement.
    dispatcher.retire_handles().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::AppConfig,
        daemon::{DaemonServer, spawn_ipc_server},
        host::{Host, local::test_host},
        overlay::FakeOverlay,
        telemetry::JsonlLedger,
    };
    use serde_json::json;

    #[tokio::test]
    async fn attach_only_refuses_initialize_before_owner_accepts_the_run() {
        let (host, _) = test_host().await;
        let dir = tempfile::tempdir().unwrap();
        let server = DaemonServer::new(
            host.control().clone(),
            Arc::new(FakeOverlay::new()),
            dir.path().join("config.toml"),
            &AppConfig::default(),
            JsonlLedger::new(dir.path().join("logs")).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        let endpoint = dir.path().join("run/mcp.sock");
        #[cfg(windows)]
        let endpoint =
            std::path::PathBuf::from(format!(r"\\.\pipe\deskdive-test-{}", Uuid::new_v4()));
        let listener = spawn_ipc_server(&endpoint, server.clone()).unwrap();
        let nonce = server.instance().nonce;
        let id = host.status().await.unwrap().session_id;
        // The last case has a real listener and Session but no pending shell.
        for (nonce, session_id) in [
            (Uuid::new_v4(), id.clone()),
            (nonce, "stale".into()),
            (nonce, id),
        ] {
            let callback = Callback {
                nonce,
                session_id,
                run_id: Uuid::new_v4(),
            };
            let ipc = IpcHost::new(Arc::new(LocalIpcClient::new(&endpoint)));
            let mut stdout = Vec::new();
            let request = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
"#;
            assert!(
                serve(&ipc, request.as_slice(), &mut stdout, Some(callback))
                    .await
                    .is_err()
            );
            assert!(stdout.is_empty());
        }
        server.cancellation_token().cancel();
        listener.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn pinned_controller_never_renews_registered_identity_after_expiry_or_reset() {
        let (host, _) = test_host().await;
        let id = host.status().await.unwrap().session_id;
        let ExternalReply::Registered(caps) =
            host.request(ExternalRequest::RegisterClient).await.unwrap()
        else {
            panic!();
        };
        let dispatcher = Dispatcher::attached(&host, id, caps, false);
        let status = || {
            dispatcher.dispatch(json!({
                "jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"session_status"}
            }))
        };
        assert_eq!(status().await.unwrap()["result"]["isError"], false);
        tokio::time::advance(
            crate::control::REGISTRATION_TIMEOUT + std::time::Duration::from_secs(1),
        )
        .await;
        assert_eq!(status().await.unwrap()["error"]["code"], -32000);
        host.reset_session().await.unwrap();
        assert_eq!(status().await.unwrap()["error"]["code"], -32000);
        host.control().stop().await.unwrap();
    }

    #[tokio::test]
    async fn stateless_shell_callback_can_only_use_its_bound_registration() {
        let (host, _) = test_host().await;
        let id = host.status().await.unwrap().session_id;
        let ExternalReply::Registered(caps) =
            host.request(ExternalRequest::RegisterClient).await.unwrap()
        else {
            panic!();
        };
        let client = json!(caps.client_scope);
        let dispatcher = Dispatcher::attached(&host, id, caps, true);
        let observe = || {
            json!({
                "jsonrpc":"2.0", "id":1, "method":"tools/call",
                "params":{"name":"desktop_observe","_meta":{
                    "io.modelcontextprotocol/protocolVersion":"2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities":{}
                }}
            })
        };
        let mut failed = observe();
        failed["params"]["arguments"] = json!({"monitor_id":"missing"});
        assert!(dispatcher.dispatch(failed).await.unwrap()["error"].is_object());
        let reply = dispatcher.dispatch(observe()).await.unwrap();
        assert_eq!(reply["result"]["_meta"]["state_handle"], client, "{reply}");
        let second = dispatcher.dispatch(observe()).await.unwrap();
        assert_eq!(second["error"]["code"], -32602);
        let mut follow = observe();
        follow["params"]["arguments"]["state_handle"] = client.clone();
        let reply = dispatcher.dispatch(follow).await.unwrap();
        assert_eq!(reply["result"]["_meta"]["state_handle"], client);
        dispatcher
            .dispatch(json!({"jsonrpc":"2.0","id":2,"method":"initialize"}))
            .await;
        let legacy = dispatcher
            .dispatch(json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"session_status"}
            }))
            .await
            .unwrap();
        assert_eq!(legacy["error"]["code"], -32602);
        dispatcher.retire().await;
        host.control().stop().await.unwrap();
    }
}
