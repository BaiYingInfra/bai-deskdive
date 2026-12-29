//! Select the wire format before scheduling a request, including priority calls.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures::future::{AbortHandle, AbortRegistration};

use super::{ClientId, MAX_WAITS, RequestId, Value, error, json};

const MODERN: &str = "2026-07-28";
pub(super) const LEGACY: &str = "2025-11-25";
const VERSIONS: [&str; 2] = [MODERN, LEGACY];
const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const INFO: &str = "io.modelcontextprotocol/clientInfo";

#[derive(Default)]
pub(super) enum Protocol {
    // Older callers also issue tools directly, without initialize.
    #[default]
    Unspecified,
    Initialized,
    Stateless,
}

#[derive(Clone, Copy)]
pub(super) enum Scope {
    Legacy,
    Stateless(Option<ClientId>),
}

impl Scope {
    pub(super) fn handle(self) -> Option<ClientId> {
        match self {
            Self::Legacy => None,
            Self::Stateless(handle) => handle,
        }
    }

    pub(super) fn failure(self, id: &Value, mut error: Value) -> Value {
        if let Some(handle) = self.handle() {
            error["data"]["state_handle"] = json!(handle);
        }
        json!({"jsonrpc":"2.0","id":id,"error":error})
    }
}

// Keep numeric and string JSON-RPC IDs distinct. None is exclusively the
// legacy wait scope. Initial observations have no shared client identity.
type RpcId = (Option<ClientId>, Value);

#[derive(Clone, Default)]
pub(super) struct Active(Arc<Mutex<HashMap<RpcId, Pending>>>);

struct Pending {
    mutation: Option<RequestId>,
    abort: Option<AbortHandle>,
}

pub(super) struct InFlight {
    active: Active,
    key: RpcId,
    pub(super) wait: Option<AbortRegistration>,
}

impl InFlight {
    pub(super) fn scope(&self) -> Scope {
        match self.key.0 {
            Some(handle) => Scope::Stateless(Some(handle)),
            None => Scope::Legacy,
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.active.0.lock().unwrap().remove(&self.key);
    }
}

impl Active {
    pub(super) fn reserve(
        &self,
        scope: Scope,
        request: &Value,
        waiting: bool,
    ) -> Result<Option<InFlight>, Value> {
        if matches!(scope, Scope::Stateless(None)) || (!waiting && scope.handle().is_none()) {
            return Ok(None);
        }
        let key = (scope.handle(), request["id"].clone());
        let mut active = self.0.lock().unwrap();
        if active.contains_key(&key) {
            return Err(if key.0.is_some() {
                error(-32600, "Request ID already in flight")
            } else {
                super::busy()
            });
        }
        let mut pending = active
            .iter()
            .filter(|((client, _), _)| *client == key.0)
            .map(|(_, request)| request);
        if waiting && pending.clone().filter(|p| p.abort.is_some()).count() >= MAX_WAITS {
            return Err(super::busy());
        }
        // A different JSON-RPC ID cannot replace a pending mutation. After
        // delivery the Owner alone decides replay and watermark semantics.
        let mutation = request["params"]["arguments"]["request_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .map(RequestId);
        if mutation.is_some() && pending.any(|p| p.mutation == mutation) {
            return Err(error(-32602, "request_id already in flight"));
        }
        let (abort, wait) = if waiting {
            let (handle, registration) = AbortHandle::new_pair();
            (Some(handle), Some(registration))
        } else {
            (None, None)
        };
        active.insert(key.clone(), Pending { mutation, abort });
        Ok(Some(InFlight {
            active: self.clone(),
            key,
            wait,
        }))
    }

    pub(super) fn cancel(&self, scope: Scope, id: &Value) {
        if !matches!(scope, Scope::Stateless(None))
            && let Some(handle) = self
                .0
                .lock()
                .unwrap()
                .get(&(scope.handle(), id.clone()))
                .and_then(|p| p.abort.as_ref())
        {
            handle.abort();
        }
    }
}

impl Protocol {
    pub(super) fn select(&mut self, request: &mut Value) -> Result<Scope, Value> {
        let method = &request["method"];
        let params = &request["params"];
        if method == "initialize" {
            if request.get("params").is_none() || params.is_object() {
                *self = Self::Initialized;
            }
            return Ok(Scope::Legacy);
        }
        let meta = &params["_meta"];
        let explicit = [VERSION, CAPABILITIES, INFO, "state_handle"]
            .iter()
            .any(|key| meta.get(key).is_some())
            || params.get("state_handle").is_some()
            || params["arguments"].get("state_handle").is_some();
        if method != "server/discover"
            && !explicit
            && (matches!(self, Self::Initialized)
                || matches!(self, Self::Unspecified) && params.get("_meta").is_none())
        {
            return Ok(Scope::Legacy);
        }
        // A missing envelope after discovery must never reach the legacy client.
        if !matches!(self, Self::Initialized) {
            *self = Self::Stateless;
        }
        let invalid = || error(-32602, "Invalid or missing MCP request metadata");
        let version = meta[VERSION]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        if version != MODERN {
            return Err(json!({
                "code": -32022, "message": "Unsupported protocol version",
                "data": {"supported": VERSIONS, "requested": version}
            }));
        }
        if !meta[CAPABILITIES].is_object()
            || meta
                .get(INFO)
                .is_some_and(|info| !info["name"].is_string() || !info["version"].is_string())
        {
            return Err(invalid());
        }
        let mut handle = None;
        for value in [
            params["arguments"].get("state_handle"),
            params.get("state_handle"),
            meta.get("state_handle"),
        ]
        .into_iter()
        .flatten()
        {
            if handle.is_some() {
                return Err(error(-32602, "Supply state_handle only once"));
            }
            let id = value
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| error(-32602, "Invalid state_handle"))?;
            handle = Some(ClientId(id));
        }
        if params["arguments"].get("state_handle").is_some() {
            request["params"]["arguments"]
                .as_object_mut()
                .unwrap()
                .remove("state_handle");
        }
        Ok(Scope::Stateless(handle))
    }
}

pub(super) fn server_info() -> Value {
    json!({"name":"deskdive","version":env!("CARGO_PKG_VERSION")})
}

pub(super) fn discovery() -> Value {
    json!({
        "supportedVersions": VERSIONS,
        "capabilities":{"tools":{}},
        "instructions":"Call desktop_observe first. Pass the returned state_handle to subsequent tools for this client."
    })
}

pub(super) fn declare_handle(tools: &mut Value) {
    for tool in tools.as_array_mut().unwrap() {
        let observe = tool["name"] == "desktop_observe";
        let schema = &mut tool["inputSchema"];
        schema["properties"]["state_handle"] = json!({
            "type":"string", "description":"Client handle returned by desktop_observe. Omit only to start a new observation."
        });
        if !observe {
            if schema.get("required").is_none() {
                schema["required"] = json!([]);
            }
            schema["required"]
                .as_array_mut()
                .unwrap()
                .push("state_handle".into());
        }
    }
}

pub(super) fn complete(result: &mut Value, method: &str, handle: Option<ClientId>) {
    result["resultType"] = "complete".into();
    result["_meta"]["io.modelcontextprotocol/serverInfo"] = server_info();
    if let Some(handle) = handle {
        result["_meta"]["state_handle"] = json!(handle);
    }
    if matches!(method, "server/discover" | "tools/list") {
        result["ttlMs"] = 0.into();
        result["cacheScope"] = "private".into();
    }
}
