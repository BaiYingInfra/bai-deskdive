//! Local session contracts. The daemon owns grants and physical review stays in control.

pub mod ipc;
pub mod lifecycle;
pub mod server;
pub mod watch;

pub use crate::control::GrantOwner;
pub use crate::host::{IPC_PROTOCOL_VERSION, ShellRouteError};
pub use ipc::{
    DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient, ShellRequest, default_ipc_endpoint,
    spawn_ipc_listeners, spawn_ipc_server,
};
pub use lifecycle::{
    CurrentStatus, DaemonStatus, InstanceMetadata, RuntimeSettings, RuntimeSettingsPatch,
    SHELL_SCOPE, ShellStatus,
};
pub use server::DaemonServer;
pub use watch::{WatchState, WatchStatus};

/// Short-lived IPC v2 extension. Reject a stale daemon nonce before routing
/// to ExternalHost. Registration is independent of the request connection.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalIpcRequest {
    pub nonce: uuid::Uuid,
    pub request: crate::host::ExternalRequest,
}

impl ExternalIpcRequest {
    pub fn validate(&self, instance: &InstanceMetadata) -> Result<(), crate::host::HostError> {
        if instance.protocol_version != IPC_PROTOCOL_VERSION || self.nonce != instance.nonce {
            return Err(crate::host::HostError::ProtocolMismatch(
                "daemon instance changed".into(),
            ));
        }
        self.request.validate_selectors()
    }
}
