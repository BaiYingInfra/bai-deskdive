//! Line-delimited JSON-RPC. Only the transport writes to stdout.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{
    StreamExt,
    future::{Abortable, BoxFuture},
    stream::FuturesUnordered,
};
use image::{ImageFormat, ImageReader};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{self, AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore, broadcast, watch};
use tokio::time::{Duration, Instant, sleep, timeout};

use crate::{
    control::{
        self, Action, ControlError, ControlHandle, ControlStatus, Envelope, HoldSpec, SessionEvent,
        SessionState, StepRef, Update,
    },
    daemon::{DaemonIpc, GrantOwner},
    desktop::{
        CaptureRequest, CoordinateSpace, DesktopError, ObservationRef, Rect, SemanticSnapshot,
        WindowIdentity,
    },
    host::{
        ActRequest, AnnotationRequest, Assessment, ClientId, ExternalAction, ExternalReply,
        ExternalRequest, Host, HostCapabilities, HostError, HostObservation, HostOperations,
        IpcHost, LocalHost, ObserveResult, ObserveToken, PostAction, Rejection, RequestId,
        RequestState, SubmissionOutcome, SubmitOptions, SubmitReply,
    },
    overlay::OverlayShape,
    ui_copy::ERR_MCP_BLOCKED,
};

mod controller;
mod protocol;
pub use controller::serve_attach_only;
use protocol::{Active, InFlight, Protocol, Scope};

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP is unavailable")]
    Unavailable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Host(#[from] HostError),
}

/// All desktop requests go through the owner. Stdout is reserved for JSON-RPC.
pub async fn serve_stdio(host: &LocalHost) -> Result<(), McpError> {
    serve_standalone(host, BufReader::new(io::stdin()), io::stdout()).await
}

pub async fn serve_stdio_over_ipc(host: &IpcHost) -> Result<(), McpError> {
    controller::serve(host, BufReader::new(io::stdin()), io::stdout(), None).await
}

enum Packet {
    Request(Value, Scope, Option<InFlight>),
    Response(Outbound),
    Conflict(Value),
}

impl Packet {
    fn hold(&self) -> bool {
        self.calls("desktop_act")
            && matches!(self, Self::Request(r, ..) if r["params"]["arguments"]["action"].get("hold").is_some())
    }

    fn release(&self) -> bool {
        let Self::Request(r, ..) = self else {
            return false;
        };
        let action = &r["params"]["arguments"]["action"];
        self.calls("desktop_act")
            && (action.get("release").is_some() || action.get("release_all").is_some())
    }

    fn lookup(&self) -> bool {
        self.calls("session_status")
            && matches!(self, Self::Request(r, ..) if is_lookup(&r["params"]["arguments"]))
    }

    fn waiter(&self) -> bool {
        matches!(self, Self::Request(_, _, Some(rpc)) if rpc.wait.is_some())
    }

    fn busy(self) -> Option<Outbound> {
        let (request, scope, rpc) = match self {
            Self::Response(reply) => return Some(reply),
            Self::Conflict(error) => return Some(error.into()),
            Self::Request(request, scope, rpc) => (request, scope, rpc),
        };
        let mut reply = Outbound::from(scope.failure(&request["id"], busy()));
        reply.rpc = rpc;
        Some(reply)
    }

    fn calls(&self, tool: &str) -> bool {
        matches!(self, Packet::Request(value, ..)
            if value["method"] == "tools/call" && value["params"]["name"] == tool)
    }
}

/// Run the stdio protocol on any pair of asynchronous streams.
pub async fn serve_rw(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_loop(&LocalHost::new(control), reader, writer, None).await
}

/// Run the standalone stdio protocol on any pair of asynchronous streams,
/// flushing pending replies and exiting once the session terminates.
pub async fn serve_rw_standalone(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_standalone(&LocalHost::new(control), reader, writer).await
}

pub use serve_rw as serve_rw_attached;

pub async fn serve_rw_over_ipc(
    ipc: Arc<dyn DaemonIpc>,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    controller::serve(&IpcHost::new(ipc), reader, writer, None).await
}

struct StopWatcher<'a> {
    control: &'a ControlHandle,
    events: broadcast::Receiver<SessionEvent>,
    terminated: bool,
    check_status: bool,
}

impl<'a> StopWatcher<'a> {
    async fn new(control: &'a ControlHandle) -> Result<Self, McpError> {
        let events = control.events().await?;
        let terminated = control.status().await?.state == SessionState::Terminated;
        Ok(Self {
            control,
            events,
            terminated,
            check_status: false,
        })
    }

    async fn wait(&mut self) {
        if self.terminated {
            return;
        }
        loop {
            if self.check_status {
                match self.control.status().await {
                    Ok(status) if status.state != SessionState::Terminated => {
                        self.check_status = false;
                    }
                    Ok(_) | Err(_) => {
                        self.terminated = true;
                        return;
                    }
                }
            }
            match self.events.recv().await {
                Ok(SessionEvent::State(SessionState::Terminated))
                | Err(broadcast::error::RecvError::Closed) => {
                    self.terminated = true;
                    return;
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.check_status = true;
                }
            }
        }
    }
}

async fn serve_standalone(
    host: &LocalHost,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    let stop = StopWatcher::new(host.control()).await?;
    serve_loop(host, reader, writer, Some(stop)).await
}

async fn serve_loop(
    host: &dyn Host,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    stop: Option<StopWatcher<'_>>,
) -> Result<(), McpError> {
    let dispatcher = Dispatcher::new(host);
    let gate = stop.as_ref().map(|s| OutputGate {
        isolation: s.control.handoff_isolation(),
        responses: s.control.image_responses.clone(),
    });
    let result = serve_client(&dispatcher, reader, writer, stop, gate).await;
    dispatcher.retire().await;
    result
}

const MAX_QUEUED: usize = 32;
const MAX_QUEUED_BASE64: usize = 32 * 1024 * 1024;
const MAX_WAITS: usize = 4;
type PacketFuture<'a> = BoxFuture<'a, Option<Outbound>>;

// Once ordinary replies fill the queue, reserve a bounded window for busy
// errors and another for control replies. Even a peer that never drains its
// output must still be able to cancel a wait, release input or stop.
const MAX_BUSY_REPLIES: usize = MAX_QUEUED * 2;
const MAX_CONTROL_REPLIES: usize = MAX_BUSY_REPLIES + MAX_QUEUED;

fn queue_reply(
    outbound: &mut VecDeque<Outbound>,
    reply: Option<Outbound>,
    limit: usize,
    overflow: &mut bool,
) {
    if let Some(reply) = reply {
        if outbound.len() < limit {
            outbound.push_back(reply);
        } else {
            *overflow = true;
        }
    }
}

// Poll by reference. A losing select branch must leave the original future
// (in particular a partially written JSON line) in its slot.
async fn complete<F: Future + Unpin>(slot: &mut Option<F>) -> F::Output {
    let output = slot.as_mut().unwrap().await;
    *slot = None;
    output
}

struct Outbound {
    value: Value,
    // Retain the reservation through the final write, even under backpressure.
    rpc: Option<InFlight>,
    image: Option<ImageReply>,
}

enum ImageReply {
    Observation {
        _bytes: OwnedSemaphorePermit,
    },
    // Keep the landed receipt separate from the optional encoded view.
    Mutation {
        data: Value,
        failed: bool,
        terminal: Option<PostView>,
        _bytes: Vec<OwnedSemaphorePermit>,
    },
}

impl From<Value> for Outbound {
    fn from(value: Value) -> Self {
        Self {
            value,
            rpc: None,
            image: None,
        }
    }
}

struct PostView {
    views: Arc<Mutex<ClientViews>>,
    previous: Option<u64>,
    bounds: Rect,
    id: u64,
}

impl Outbound {
    // A checkpoint has no action authority. A queued terminal image acquires
    // it only once delivered, and cannot replace a newer observation.
    fn delivered(&mut self) {
        let Some(ImageReply::Mutation { terminal, .. }) = &mut self.image else {
            return;
        };
        let Some(view) = terminal.take() else { return };
        let mut views = view.views.lock().unwrap();
        if views.last.as_ref().map(|last| last.id) != view.previous {
            return;
        }
        let source = views
            .last
            .as_ref()
            .and_then(|last| last.source)
            .and_then(|old| {
                Some(ObservationRef {
                    surface_id: old.surface_id,
                    observation_id: view.id.try_into().ok()?,
                })
            });
        views.last = Some(SentView {
            bounds: view.bounds,
            id: view.id,
            source,
            token: None,
            cropped: false,
            correlation: None,
        });
    }

    fn retire_image(&mut self) {
        const MESSAGE: &str = "Observation unavailable during handoff";
        let scope = self.rpc.as_ref().map_or(Scope::Legacy, InFlight::scope);
        match self.image.take() {
            None => {}
            Some(ImageReply::Observation { .. }) => {
                self.value = scope.failure(&self.value["id"], error(-32000, MESSAGE));
            }
            Some(ImageReply::Mutation {
                mut data, failed, ..
            }) => {
                data["observation_error"] = json!(MESSAGE);
                data["retryable"] = json!(false);
                self.value["result"] = tool_result(data, failed).value;
                if let Scope::Stateless(handle) = scope {
                    protocol::complete(&mut self.value["result"], "tools/call", handle);
                }
            }
        }
    }
}

struct OutputGate {
    isolation: watch::Receiver<bool>,
    responses: Arc<RwLock<()>>,
}

async fn serve_client(
    dispatcher: &Dispatcher<'_>,
    mut reader: impl AsyncBufRead + Unpin,
    output: impl AsyncWrite + Unpin,
    mut stop: Option<StopWatcher<'_>>,
    gate: Option<OutputGate>,
) -> Result<(), McpError> {
    let mut line = Vec::new();
    let mut ordinary: Option<PacketFuture<'_>> = None;
    let mut queued = VecDeque::<Packet>::new();
    let mut holding = false;
    let mut legacy_action = false;
    let mut waits = FuturesUnordered::new();
    let mut immediate_lookup: Option<PacketFuture<'_>> = None;
    let mut release: Option<PacketFuture<'_>> = None;
    let mut releases = VecDeque::new();
    let mut stop_call: Option<PacketFuture<'_>> = None;
    let mut stops = VecDeque::new();
    let mut before_stop = 0;
    // Only ordinary requests can produce images. Register before dispatch,
    // through encoding, queueing and the final write or cancellation.
    let mut delivery = None;
    let attached = stop.is_none() && gate.is_some();
    let mut isolation = gate.as_ref().map(|g| g.isolation.clone());
    let mut producing_image = false;
    let mut writing_image = false;
    let mut outbound = VecDeque::<Outbound>::new();
    let mut output = Some(output);
    let mut writer = None;
    let mut eof = false;
    let mut overflow = false;
    loop {
        let mut disconnected = None;
        if attached && isolation.as_ref().is_some_and(|rx| *rx.borrow()) {
            // Nothing from this controller can be submitted after revocation.
            // Keep admitted replies, including a priority Stop acknowledgement.
            eof = true;
            queued.retain(|packet| matches!(packet, Packet::Response(_)));
            before_stop = before_stop.min(queued.len());
        }
        if delivery.is_some()
            && !producing_image
            && !writing_image
            && outbound.iter().all(|reply| reply.image.is_none())
        {
            delivery = None;
        }
        if writer.is_none()
            && let Some(reply) = outbound.pop_front()
        {
            writing_image = reply.image.is_some();
            let cancel = if writing_image {
                isolation.clone()
            } else {
                None
            };
            writer = Some(Box::pin(write_response(
                output.take().unwrap(),
                reply,
                cancel,
            )));
        }
        // A lost reply is a transport failure. Keep the priority path open
        // until the writer drains, then finish outstanding work and disconnect.
        if overflow && writer.is_none() {
            eof = true;
        }
        let room = outbound.len() < MAX_QUEUED;
        // A second Release may be the one that matches the current Hold.
        // Neither control queue competes with ordinary input or the other slot.
        if release.is_none()
            && let Some(packet) = releases.pop_front()
        {
            release = Some(Box::pin(dispatcher.packet(packet)));
        }
        if stop_call.is_none()
            && let Some(packet) = stops.pop_front()
        {
            before_stop = queued.len();
            stop_call = Some(Box::pin(dispatcher.packet(packet)));
        }
        if room && stop_call.is_none() {
            if ordinary.is_none()
                && let Some(packet) = queued.pop_front()
            {
                holding = packet.hold();
                producing_image = packet.calls("desktop_observe")
                    || (packet.calls("desktop_act")
                        && matches!(&packet, Packet::Request(r, ..) if r["params"]["arguments"]["return_observation"] == true
                            || r["params"]["arguments"]["workflow"]["checkpoints"].is_array()));
                if producing_image
                    && delivery.is_none()
                    && let Some(gate) = &gate
                {
                    // Never block the transport on a retiring image delivery.
                    let Ok(guard) = gate.responses.try_read() else {
                        producing_image = false;
                        queue_reply(
                            &mut outbound,
                            packet.busy(),
                            MAX_BUSY_REPLIES,
                            &mut overflow,
                        );
                        continue;
                    };
                    delivery = Some(guard);
                    isolation.as_mut().unwrap().borrow_and_update();
                }
                legacy_action = packet.calls("desktop_act")
                    && matches!(&packet, Packet::Request(r, ..) if r["params"]["arguments"].get("request_id").is_none());
                ordinary = Some(Box::pin(dispatcher.packet(packet)));
            }
            if holding
                && immediate_lookup.is_none()
                && let Some(i) = queued.iter().position(Packet::lookup)
            {
                immediate_lookup = Some(Box::pin(dispatcher.packet(queued.remove(i).unwrap())));
            }
        }
        let yield_to_owner =
            ordinary.is_some() && !holding || release.is_some() || stop_call.is_some();
        tokio::select! {
            biased;
            _ = async { stop.as_mut().unwrap().wait().await }, if !eof && stop.is_some() => eof = true,
            reply = complete(&mut release), if release.is_some() => {
                queue_reply(&mut outbound, reply, MAX_CONTROL_REPLIES, &mut overflow);
            }
            reply = complete(&mut stop_call), if stop_call.is_some() => {
                // Stop takes effect immediately. Flush earlier ordinary replies in
                // order before acknowledging it, even if stdin stays open.
                if let Some(reply) = reply {
                    // Reserve one acknowledgement even if both reply windows filled.
                    if queued.len() < MAX_QUEUED || queued.len() == MAX_QUEUED && reply.value.get("result").is_some() {
                        queued.insert(before_stop, Packet::Response(reply));
                    } else {
                        queue_reply(&mut outbound, Some(reply), MAX_CONTROL_REPLIES, &mut overflow);
                    }
                }
            }
            Ok(()) = async { isolation.as_mut().unwrap().changed().await }, if delivery.is_some() || (attached && !eof) => {
                dispatcher.clear_view();
                for reply in &mut outbound {
                    reply.retire_image();
                }
            }
            done = complete(&mut writer), if writer.is_some() => {
                match done {
                    Ok((stream, unsent)) => {
                        output = Some(stream);
                        if let Some(reply) = unsent {
                            outbound.push_front(reply);
                        }
                        writing_image = false;
                    }
                    Err(error) => disconnected = Some(Err(error)),
                }
            }
            reply = complete(&mut immediate_lookup), if immediate_lookup.is_some() => outbound.extend(reply),
            Some(reply) = waits.next(), if !waits.is_empty() => outbound.extend(reply),
            reply = complete(&mut ordinary), if ordinary.is_some() && (!holding || release.is_none()) => {
                holding = false;
                legacy_action = false;
                producing_image = false;
                let mut reply = reply;
                if let Some(value) = &mut reply && isolation.as_ref().is_some_and(|rx| *rx.borrow()) {
                    dispatcher.clear_view();
                    value.retire_image();
                }
                outbound.extend(reply);
            }
            read = async {
                // Give the owner a turn to answer quick requests even when
                // the entire input pipeline is already buffered.
                if yield_to_owner {
                    tokio::task::yield_now().await;
                }
                reader.read_until(b'\n', &mut line).await
            }, if !eof => match read {
                Ok(0) => disconnected = Some(Ok(())),
                Err(e) => disconnected = Some(Err(e.into())),
                Ok(_) => {
                    let Some(packet) = dispatcher.decode(&mut line) else { continue };
                    if let Packet::Conflict(error) = packet {
                        // A conflicting request cannot wait behind the operation
                        // it tried to replace, which may itself need a Release.
                        queue_reply(&mut outbound, Some(error.into()), MAX_BUSY_REPLIES, &mut overflow);
                    } else if packet.release() || packet.calls("session_stop") {
                        let controls = if packet.release() { &mut releases } else { &mut stops };
                        if controls.len() < MAX_QUEUED {
                            controls.push_back(packet);
                        } else {
                            queue_reply(&mut outbound, packet.busy(), MAX_CONTROL_REPLIES, &mut overflow);
                        }
                    } else if !room || overflow {
                        queue_reply(&mut outbound, packet.busy(), MAX_BUSY_REPLIES, &mut overflow);
                    } else if packet.waiter() {
                        if waits.len() >= MAX_QUEUED {
                            outbound.extend(packet.busy());
                        } else {
                            waits.push(dispatcher.packet(packet));
                        }
                    } else if packet.lookup() && immediate_lookup.is_none()
                        && (holding || queued.len() >= MAX_QUEUED || queued.is_empty())
                    {
                        immediate_lookup = Some(Box::pin(dispatcher.packet(packet)));
                    } else if queued.len() < MAX_QUEUED {
                        queued.push_back(packet);
                    } else {
                        outbound.extend(packet.busy());
                    }
                }
            },
            else => break,
        }
        if let Some(result) = disconnected {
            // Drop borrowed work and delivery guards before waiting for the
            // Owner. Draining a broken pipe could delay release indefinitely.
            drop((
                ordinary,
                queued,
                waits,
                immediate_lookup,
                release,
                releases,
                stop_call,
                stops,
                writer,
                outbound,
                delivery,
            ));
            dispatcher.disconnect(legacy_action).await;
            return result;
        }
    }
    if overflow {
        return Err(io::Error::other("MCP client exceeded the reply backlog").into());
    }
    Ok(())
}

async fn write_response<W: AsyncWrite + Unpin>(
    mut writer: W,
    response: impl Into<Outbound>,
    isolation: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<(W, Option<Outbound>), McpError> {
    let mut response = response.into();
    let mut encoded = serde_json::to_vec(&response.value)?;
    encoded.push(b'\n');
    // Keep only the ID, isError and any landed receipt while stdout stalls.
    // The reservation stays charged through flush or cancellation.
    if response.image.is_some() {
        response.value["result"]["content"].take();
    } else {
        response.value.take();
    }
    if let Some(mut isolation) = isolation {
        let mut remaining = encoded.as_slice();
        tokio::select! {
            biased;
            _ = async { let _ = isolation.wait_for(|active| *active).await; } => {
                if remaining.len() == encoded.len() {
                    // Drop the image delivery guard before retrying blocked stdout.
                    response.retire_image();
                    return Ok((writer, Some(response)));
                }
                // A partial JSON line cannot be reused.
                return Err(McpError::Unavailable);
            }
            result = async {
                writer.write_all_buf(&mut remaining).await?;
                writer.flush().await
            } => result?,
        }
    } else {
        writer.write_all(&encoded).await?;
        writer.flush().await?;
    }
    response.delivered();
    Ok((writer, None))
}

fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

fn busy() -> Value {
    json!({"code":-32002,"message":"Connection busy. Retry after a pending request finishes.",
        "data":{"state":"busy"}})
}

fn error(code: i32, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

// Some nested action and geometry types accept unknown fields. Check keys
// before deserialization, leaving literal text and other values untouched.
fn review_argument_error(request: &Value) -> Option<Value> {
    fn contains_override(value: &Value) -> bool {
        match value {
            Value::Object(fields) => fields.iter().any(|(key, value)| {
                matches!(
                    key.as_str(),
                    "review_policy"
                        | "unattended"
                        | "reduced"
                        | "review_override"
                        | "skip_review"
                        | "bypass_review"
                        | "auto_confirm"
                        | "force_allow"
                ) || contains_override(value)
            }),
            Value::Array(items) => items.iter().any(contains_override),
            _ => false,
        }
    }
    if request["method"] != "tools/call" || !contains_override(&request["params"]["arguments"]) {
        return None;
    }
    Some(error(-32602, "Unsupported action policy override"))
}

/// One transport with a legacy client and bounded, Owner-issued state handles.
/// All clients share the output budget and the same desktop.
pub struct Dispatcher<'a> {
    protocol: Mutex<Protocol>,
    active: Active,
    host: &'a dyn Host,
    session: Mutex<Option<Arc<ClientSession<'a>>>>,
    handles: Mutex<HashMap<ClientId, Arc<ClientSession<'a>>>>,
    // A first stateless observation can be disconnected after registration
    // but before a state handle has been returned to the client.
    registering: Mutex<HashMap<ClientId, Arc<ClientSession<'a>>>>,
    binding: Binding,
    image_budget: Arc<Semaphore>,
}

#[derive(Clone, Copy)]
struct ReplyOptions {
    require_owned_view: bool,
}

enum Binding {
    Unbound,
    Controller,
    // A shell invocation is bound to exactly one client by the Owner. Its
    // first tool call selects which wire format may use that registration.
    Shell {
        stateless: std::sync::OnceLock<bool>,
    },
}

// Keep in-flight replies attached to their original Session, even if another
// call observes a reset while an image is being encoded.
struct ClientSession<'a> {
    id: String,
    host: &'a dyn Host,
    registration: tokio::sync::OnceCell<Option<HostCapabilities>>,
    read_caps: Mutex<Option<(control::ExecutionEpoch, ClientId, HostOperations)>>,
    // A traversal cannot replace this client's node IDs during submission.
    semantic: tokio::sync::Mutex<Option<SemanticSelection>>,
    last_activity: Mutex<Instant>,
    views: Arc<Mutex<ClientViews>>,
    image_budget: Arc<Semaphore>,
}

impl<'a> Dispatcher<'a> {
    pub fn new(host: &'a dyn Host) -> Self {
        Self {
            host,
            protocol: Mutex::default(),
            active: Active::default(),
            session: Mutex::default(),
            handles: Mutex::default(),
            registering: Mutex::default(),
            binding: Binding::Unbound,
            image_budget: Arc::new(Semaphore::new(MAX_QUEUED_BASE64)),
        }
    }

    fn attached(host: &'a dyn Host, id: String, caps: HostCapabilities, shell: bool) -> Self {
        let mut dispatcher = Self::new(host);
        let mut session = ClientSession::new(host, id, dispatcher.image_budget.clone());
        session.registration = tokio::sync::OnceCell::new_with(Some(Some(caps)));
        dispatcher.session = Mutex::new(Some(Arc::new(session)));
        dispatcher.binding = if shell {
            Binding::Shell {
                stateless: Default::default(),
            }
        } else {
            Binding::Controller
        };
        dispatcher
    }

    async fn read(
        &self,
        scope: Scope,
        renew_idle: bool,
    ) -> Result<(ControlStatus, Arc<ClientSession<'a>>), Value> {
        let status = self.host.status().await.map_err(host_error)?;
        if let Scope::Stateless(handle) = scope {
            let mut handles = self.handles.lock().unwrap();
            handles.retain(|_, client| client.id == status.session_id && !client.expired());
            if let Some(id) = handle {
                let client = handles.get(&id).cloned().ok_or_else(invalid_handle)?;
                return Ok((status, client));
            }
            if !matches!(self.binding, Binding::Shell { .. }) {
                if handles.len() >= MAX_STATE_HANDLES {
                    return Err(error(-32002, "Too many active state handles"));
                }
                let client = ClientSession::new(
                    self.host,
                    status.session_id.clone(),
                    self.image_budget.clone(),
                );
                return Ok((status, Arc::new(client)));
            }
            // Only the pinned registration can participate in this shell turn.
            if !handles.is_empty() {
                return Err(invalid_handle());
            }
        }
        let mut session = self.session.lock().unwrap();
        // Only a fresh read may replace an idle registration and its views.
        // Mutations and result lookups stay attached to the original scope.
        if session.as_ref().is_none_or(|s| {
            s.id != status.session_id
                || (renew_idle && matches!(s.registration.get(), Some(Some(_))) && s.expired())
        }) {
            if !matches!(self.binding, Binding::Unbound) {
                return Err(error(-32000, "Controller registration expired"));
            }
            *session = Some(Arc::new(ClientSession::new(
                self.host,
                status.session_id.clone(),
                self.image_budget.clone(),
            )));
        }
        Ok((status, session.as_ref().unwrap().clone()))
    }

    fn requires_owned_view(&self, scope: Scope) -> bool {
        matches!(scope, Scope::Stateless(_)) || !self.handles.lock().unwrap().is_empty()
    }

    fn state_handle(&self, handle: ClientId) -> Option<Arc<ClientSession<'a>>> {
        self.handles
            .lock()
            .unwrap()
            .get(&handle)
            .filter(|session| !session.expired())
            .cloned()
    }

    // A priority Release must not wait on another status round trip. Never
    // re-register and retry a mutation when its original client has expired.
    async fn current(&self, scope: Scope) -> Result<Arc<ClientSession<'a>>, Value> {
        if let Scope::Stateless(handle) = scope {
            return handle
                .and_then(|id| self.state_handle(id))
                .ok_or_else(invalid_handle);
        }
        let client = self.session.lock().unwrap().clone();
        match client {
            Some(client) => Ok(client),
            None => Ok(self.read(scope, false).await?.1),
        }
    }
}

const MAX_STATE_HANDLES: usize = 128;

fn invalid_handle() -> Value {
    error(
        -32602,
        "Missing or expired state_handle. Start with desktop_observe.",
    )
}

impl<'a> ClientSession<'a> {
    fn new(host: &'a dyn Host, id: String, image_budget: Arc<Semaphore>) -> Self {
        Self {
            id,
            host,
            image_budget,
            registration: Default::default(),
            read_caps: Default::default(),
            semantic: Default::default(),
            last_activity: Mutex::new(Instant::now()),
            views: Default::default(),
        }
    }

    fn expired(&self) -> bool {
        self.last_activity.lock().unwrap().elapsed() >= control::REGISTRATION_TIMEOUT
    }

    async fn retire(&self) {
        if let Some(Some(registration)) = self.registration.get()
            && let Some(host) = self.host.external()
        {
            let _ = host
                .request(ExternalRequest::RetireClient {
                    client: registration.client_scope,
                })
                .await;
        }
    }

    // Only the caller that negotiated the registration has a fresh snapshot.
    async fn register(&self) -> Result<(Option<&HostCapabilities>, bool), HostError> {
        let mut initial = false;
        let registration = self
            .registration
            .get_or_try_init(|| async {
                let Some(host) = self.host.external() else {
                    return Ok(None);
                };
                let sent = Instant::now();
                match host.request(ExternalRequest::RegisterClient).await {
                    Ok(ExternalReply::Registered(caps)) => {
                        *self.last_activity.lock().unwrap() = sent;
                        initial = true;
                        Ok(Some(caps))
                    }
                    Err(HostError::ProtocolMismatch(reason))
                        if reason == crate::host::ipc::EXTERNAL_UNSUPPORTED =>
                    {
                        Ok(None)
                    }
                    Err(err) => Err(err),
                    _ => Err(HostError::ProtocolMismatch("Expected registration".into())),
                }
            })
            .await?;
        Ok((registration.as_ref(), initial))
    }

    async fn read_capabilities(
        &self,
        epoch: control::ExecutionEpoch,
    ) -> Result<Option<(ClientId, HostOperations)>, HostError> {
        if let Some((cached, client, operations)) = *self.read_caps.lock().unwrap()
            && cached == epoch
        {
            return Ok(Some((client, operations)));
        }
        let caps = self
            .status_capabilities()
            .await?
            .map(|c| (c.client_scope, c.operations));
        *self.read_caps.lock().unwrap() = caps.map(|(client, ops)| (epoch, client, ops));
        Ok(caps)
    }

    async fn status_capabilities(&self) -> Result<Option<HostCapabilities>, HostError> {
        let (original, initial) = self.register().await?;
        let Some(original) = original else {
            return Ok(None);
        };
        if initial {
            return Ok(Some(original.clone()));
        }
        // Refresh the existing registration only. Older v2 daemons can
        // expose only the original negotiation and current supervision.
        let host = self.host.external().unwrap();
        let client = original.client_scope;
        let sent = Instant::now();
        match host.request(ExternalRequest::Capabilities { client }).await {
            Ok(ExternalReply::Registered(caps))
                if caps.client_scope == client
                    && caps.instance_id == original.instance_id
                    && caps.surface.binding_generation == original.surface.binding_generation =>
            {
                let mut last = self.last_activity.lock().unwrap();
                *last = (*last).max(sent);
                if let Some(revision) = caps.operations.visibility_revision {
                    let mut views = self.views.lock().unwrap();
                    if views
                        .last
                        .as_ref()
                        .and_then(|v| v.token.as_ref())
                        .is_some_and(|t| t.visibility_revision != revision)
                    {
                        views.last = None;
                    }
                }
                Ok(Some(caps))
            }
            Err(HostError::ProtocolMismatch(reason))
                if reason == crate::host::ipc::EXTERNAL_UNSUPPORTED =>
            {
                Ok(Some(original.clone()))
            }
            Err(error) => Err(error),
            _ => Err(HostError::ProtocolMismatch(
                "Expected current capabilities".into(),
            )),
        }
    }
}

impl Dispatcher<'_> {
    async fn disconnect(&self, legacy_action: bool) {
        self.clear_view();
        let primary = self.session.lock().unwrap().take();
        let mut clients = std::mem::take(&mut *self.handles.lock().unwrap());
        clients.extend(std::mem::take(&mut *self.registering.lock().unwrap()));
        if let Some(session) = primary
            && let Some(Some(caps)) = session.registration.get()
        {
            clients.insert(caps.client_scope, session);
        }

        // Owner retirement revokes client authority. Do not serialize the
        // emergency release behind any registration or an IPC round trip.
        let release = async {
            if let Some(host) = self.host.external() {
                let _ = host.request(ExternalRequest::ReleaseAll).await;
            }
        };
        let revoke = async {
            // An unnumbered legacy submission can outlive its registration.
            if legacy_action || self.host.external().is_none() {
                let _ = self.host.pause().await;
            }
        };
        let retire = futures::future::join_all(clients.values().map(|s| s.retire()));
        if timeout(control::STOP_DEADLINE, async {
            tokio::join!(biased; release, revoke, retire);
        })
        .await
        .is_err()
        {
            tracing::warn!("MCP disconnect cleanup was not confirmed before the stop deadline");
        }
    }

    pub async fn retire(self) {
        self.retire_handles().await;
        if let Some(session) = self.session.into_inner().unwrap() {
            session.retire().await;
        }
    }

    async fn retire_handles(&self) {
        if matches!(self.binding, Binding::Shell { .. }) {
            return;
        }
        let clients = std::mem::take(&mut *self.handles.lock().unwrap());
        for session in clients.into_values() {
            session.retire().await;
        }
    }

    fn clear_view(&self) {
        if let Some(session) = self.session.lock().unwrap().as_ref() {
            session.views.lock().unwrap().last = None;
        }
        for session in self.handles.lock().unwrap().values() {
            *session.views.lock().unwrap() = ClientViews::default();
        }
    }

    fn decode(&self, line: &mut Vec<u8>) -> Option<Packet> {
        let request = serde_json::from_slice(line);
        line.clear();
        match request {
            Ok(request) => self.prepare(request),
            Err(_) => Some(Packet::Response(
                json!({
                    "jsonrpc":"2.0","id":null,"error":error(-32700,"Parse error")
                })
                .into(),
            )),
        }
    }

    fn prepare(&self, mut request: Value) -> Option<Packet> {
        let id = request.get("id");
        if request["jsonrpc"] != "2.0"
            || !request["method"].is_string()
            || id.is_some_and(|id| !valid_id(id))
        {
            return Some(Packet::Response(
                json!({"jsonrpc":"2.0","id":null,"error":error(-32600,"Invalid Request")}).into(),
            ));
        }
        let cancel = request["method"] == "notifications/cancelled";
        // Never run a fire-and-forget mutation or initialize from a notification.
        if id.is_none() && !cancel {
            return None;
        }
        let scope = match self.protocol.lock().unwrap().select(&mut request) {
            Ok(scope) => scope,
            Err(error) => {
                return Some(Packet::Response(
                    json!({
                        "jsonrpc":"2.0","id":request.get("id")?,"error":error
                    })
                    .into(),
                ));
            }
        };
        if scope
            .handle()
            .is_some_and(|id| self.state_handle(id).is_none())
        {
            return Some(Packet::Response(
                scope.failure(request.get("id")?, invalid_handle()).into(),
            ));
        }
        if cancel && request.get("id").is_none() {
            // A rejected notification stays silent. Only abort a matching wait,
            // never an admitted action or a different client's request.
            self.active.cancel(scope, &request["params"]["requestId"]);
            return None;
        }
        let id = &request["id"];
        let failed = |error| Some(Packet::Response(scope.failure(id, error).into()));
        if cancel {
            return failed(error(-32602, "Expected a cancellation notification"));
        }
        if let Some(error) = review_argument_error(&request) {
            return failed(error);
        }
        let args = &request["params"]["arguments"];
        let lookup = request["method"] == "tools/call"
            && request["params"]["name"] == "session_status"
            && is_lookup(args);
        // Capacity limits must not turn malformed lookups into retryable requests.
        if lookup && let Err(error) = lookup_params(args.clone()) {
            return failed(error);
        }
        let waiting = lookup && args["wait_ms"].as_u64().is_some_and(|ms| ms > 0);
        match self.active.reserve(scope, &request, waiting) {
            Ok(rpc) => Some(Packet::Request(request, scope, rpc)),
            Err(error) => Some(Packet::Conflict(scope.failure(id, error))),
        }
    }

    pub async fn dispatch(&self, request: Value) -> Option<Value> {
        let mut reply = self.packet(self.prepare(request)?).await?;
        reply.delivered();
        Some(reply.value)
    }

    async fn packet(&self, packet: Packet) -> Option<Outbound> {
        let release = packet.release();
        let (request, scope, mut rpc) = match packet {
            Packet::Request(request, scope, rpc) => (request, scope, rpc),
            Packet::Response(response) => return Some(response),
            Packet::Conflict(error) => return Some(error.into()),
        };
        let _req = crate::logging::next_req();
        let id = &request["id"];
        let method = request["method"].as_str()?;
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let call = async {
            // The attached controller has a separate idle deadline. Refresh
            // only its revocation channel, never borrow its views or requests.
            if matches!(self.binding, Binding::Controller)
                && matches!(scope, Scope::Stateless(_))
                && method == "tools/call"
                && !release
            {
                let controller = self
                    .session
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(invalid_handle)?;
                controller.status_capabilities().await.map_err(host_error)?;
            }
            self.method(method, params, scope).await
        };
        let result = match rpc.as_mut().and_then(|rpc| rpc.wait.take()) {
            Some(registration) => Abortable::new(call, registration).await.ok()?,
            None => call.await,
        };
        let mut response = match result {
            Ok(mut result) => {
                if let Scope::Stateless(handle) = scope {
                    protocol::complete(&mut result.value, method, handle);
                }
                let mut response = json!({"jsonrpc":"2.0", "id":id});
                response["result"] = result.value;
                result.value = response;
                result
            }
            Err(error) => Outbound::from(scope.failure(id, error)),
        };
        if scope.handle().is_some() {
            response.rpc = rpc;
        }
        Some(response)
    }

    async fn method(&self, method: &str, params: Value, scope: Scope) -> Result<Outbound, Value> {
        if !params.is_object() {
            return Err(error(-32602, "Invalid params"));
        }
        match method {
            "initialize" => {
                let version = params["protocolVersion"]
                    .as_str()
                    .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                    .unwrap_or(protocol::LEGACY);
                let capabilities = json!({"tools":{"listChanged":false}});
                Ok(Outbound::from(json!({
                    "protocolVersion":version,
                    "capabilities":capabilities,
                    "serverInfo":protocol::server_info()
                })))
            }
            "server/discover" => Ok(Outbound::from(protocol::discovery())),
            "ping" => Ok(Outbound::from(json!({}))),
            "tools/call" => self.call(params, scope).await,
            "tools/list" => {
                let mut list = json!({"tools":tools()});
                if matches!(scope, Scope::Stateless(_)) {
                    protocol::declare_handle(&mut list["tools"]);
                    for example in list["tools"][1]["inputSchema"]["examples"]
                        .as_array_mut()
                        .unwrap()
                    {
                        example["state_handle"] = json!(uuid::Uuid::nil());
                    }
                }
                Ok(Outbound::from(list))
            }
            _ => Err(error(-32601, "Method not found")),
        }
    }
}

fn tools() -> &'static Value {
    static TOOLS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    TOOLS.get_or_init(tool_schemas)
}

fn tool_schemas() -> Value {
    use control::block::*;
    let number = json!({"type":"integer","minimum":0});
    let text = json!({"type":"string"});
    let id = json!({"type":"string","pattern":"^[0-9]+$"});
    let source = json!({"type":"object","required":["surface_id","observation_id"],
        "properties":{"surface_id":id,"observation_id":id}});
    let coordinates = json!({"type":["string","object"],"properties":{"view_normalized":id},
        "description":"source_normalized or {view_normalized: view_id}."});
    let origin = json!({"type":"object","required":["session_id","generation_id","epoch","turn_id"],
        "properties":{"session_id":text,"generation_id":id,"epoch":id,"turn_id":id}});
    let step = json!({"type":"object","required":["step"],"properties":{"step":{"type":"object",
        "required":["origin","proposal_id","step_index"],
        "properties":{"origin":origin,"proposal_id":id,"step_index":number},
        "description":"Step from session_status get_result."}}});
    let empty = json!({"type":"object","properties":{},"additionalProperties":false});
    let point = json!({
        "type":"object","required":["x","y"],
        "properties":{"x":{"type":"number","minimum":0,"maximum":1},"y":{"type":"number","minimum":0,"maximum":1}}
    });
    let target = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"point":point,"query":text,"node":{"type":"integer","minimum":0}}});
    let positive = json!({"type":"integer","minimum":1});
    let rect = json!({"type":"object","required":["x","y","width","height"],
        "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":positive,"height":positive}});
    let envelope = json!({
        "type":"object","required":["session_id","generation_id","seq","command_id","scene_revision"],
        "properties":{"session_id":text,"generation_id":number,"seq":number,"command_id":text,
            "observation_id":{"type":["integer","null"]},"scene_revision":number}
    });
    let circle = json!({"type":"object","required":["center","radius_px"],"properties":{"center":point,"radius_px":{"type":"number","exclusiveMinimum":0}}});
    let box_shape = json!({"type":"object","required":["bounds"],"properties":{"bounds":rect}});
    let arrow =
        json!({"type":"object","required":["from","to"],"properties":{"from":point,"to":point}});
    let label =
        json!({"type":"object","required":["at","text"],"properties":{"at":point,"text":text}});
    let shape = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,"properties":{
        "circle":circle,
        "box":box_shape,
        "normalized_rect":{"type":"object","required":["top_left","bottom_right"],"properties":{"top_left":point,"bottom_right":point},"additionalProperties":false},
        "arrow":arrow,
        "label":label
    }});
    let action = json!({
        "type":"object",
        "description":"Exactly one action key (for stopping or clearing overlays, use session_stop or overlay_annotate with shapes: []).",
        "minProperties":1,
        "maxProperties":1,
        "additionalProperties":false,
        "properties":{
            "text":{"type":"string","description":"Type literal text via Unicode injection; this is not a physical key press, so pages may see an empty KeyboardEvent.code. For a real key press (games, shortcut handlers), use key with a single-character chord instead."},
            "key":{"type":"object","description":"Press a real key chord, e.g. {\"chord\":[\"Down\"]} or {\"chord\":[\"s\"]} for a single printable character as a virtual-key press.","required":["chord"],"properties":{"chord":{"type":"array","items":text,"minItems":1}}},
            "click":{"type":"object","required":["target","button","count"],"properties":{"target":target,"button":{"type":"string","enum":["left","right","middle"]},"count":{"type":"integer","minimum":1,"maximum":255}}},
            "move":{"type":"object","required":["target"],"properties":{"target":target}},
            "drag":{"type":"object","required":["from","to"],"properties":{"from":target,"to":target}},
            "scroll":{"type":"object","required":["target","delta"],"properties":{"target":target,"delta":{"type":"integer"}}},
            "inspect":{"type":"object","properties":{"target":target}},
            "wait":{"type":"object","required":["secs","nanos"],"properties":{"secs":number,"nanos":number}},
            "begin_turn":empty,
            "finish":{"type":"object","required":["turn_id"],"properties":{"turn_id":id}},
            "hold":{"type":"object","required":["inputs","duration_ms"],"properties":{
                "duration_ms":{"type":"integer","minimum":1,"maximum":control::MAX_RENEWABLE_HOLD_MS},"inputs":{"type":"object","properties":{
                    "keys":{"type":"object","required":["keys"],"properties":{"keys":{"type":"array","items":text,"minItems":1,"maxItems":2},"modifier":text}},
                    "button":{"type":"object","required":["button","anchor"],"properties":{"button":text,"anchor":point}}
                }}}},
            "release":step,
            "release_all":step,
            "circle":circle,
            "box":box_shape,
            "arrow":arrow,
            "label":label
        }
    });
    let mut elementary = json!({"type":"object","minProperties":1,"maxProperties":1,"properties":{
        "move": action["properties"]["move"],
        "click": action["properties"]["click"],
        "scroll": action["properties"]["scroll"],
        "type_text":{"type":"object","required":["text"],"properties":{"text":{"type":"string","minLength":1}}},
        "press_key":{"type":"object","required":["chord"],"properties":{"chord":{"type":"array","minItems":1,"items":{"type":"string","pattern":"\\S"}}}},
        "wait":{"type":"object","required":["ms"],"properties":{"ms":number}}
    }});
    elementary["properties"]["click"]["required"] = json!(["target"]);
    elementary["properties"]["scroll"]["properties"]["delta"] =
        json!({"type":"integer","minimum":-20,"maximum":20,"not":{"const":0}});
    let legacy =
        json!({"type":"array","items":elementary,"minItems":1,"maxItems":ActionBlock::MAX_STEPS});
    let block = json!({"oneOf":[legacy, {
        "type":"object","required":["steps","timing"],"additionalProperties":false,
        "properties":{
            "steps":legacy,
            "timing":{"type":"array","minItems":1,"maxItems":ActionBlock::MAX_STEPS,
                "description":"One entry per step. Offsets and exclusive expiries are in milliseconds from the same block start. Offsets cannot decrease.",
                "items":{"type":"object","required":["expiry_ms"],"additionalProperties":false,
                    "properties":{"offset_ms":{"type":"integer","minimum":0,"default":0},
                        "expiry_ms":{"type":"integer","minimum":1,"maximum":12000}}}}
        }
    }]});
    let variants = &mut elementary["properties"];
    variants["click"]["properties"]["count"]["maximum"] = json!(MAX_WORKFLOW_CLICK_COUNT);
    variants["press_key"]["properties"]["chord"]["maxItems"] = json!(MAX_WORKFLOW_CHORD_KEYS);
    variants["type_text"]["properties"]["text"]["maxLength"] = json!(MAX_WORKFLOW_TEXT_SCALARS);
    variants["wait"]["properties"]["ms"]["maximum"] = json!(MAX_WORKFLOW_WAIT_MS);
    let workflow = json!({"type":"object","required":["steps"],"properties":{
        "steps":{"type":"array","minItems":1,"maxItems":MAX_WORKFLOW_STEPS,"items":elementary,
            "contains":{"not":{"required":["wait"]}},
            "description":"At least one input. All steps share the observed foreground window, a 12 second deadline, 2000 ms of waits and 256 text characters."},
        "checkpoints":{"type":"array","items":{"type":"integer","minimum":1,"maximum":MAX_WORKFLOW_STEPS-1},
            "maxItems":MAX_WORKFLOW_CHECKPOINTS,"uniqueItems":true,
            "description":"Increasing 1-based step numbers before the last step. Images are delivered once, independently of the final observation."}
    }});
    let update = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"ready":action,"block":block,"semantic_action":{"type":"object","required":["intent","target","expected_effect"],
            "properties":{"intent":{"type":"string","description":"Use open_url, launch_app, focus_window or clipboard_paste for native operations."},"target":text,"expected_effect":text}}}});
    let mut schemas = json!([
        {"name":"desktop_observe","description":"Capture a HUD-free JPEG. Optional roi crops virtual desktop pixels before max_size scaling. Keep using full source bounds for normalized desktop_act points.","inputSchema":{
            "type":"object","additionalProperties":false,"properties":{
                "monitor_id":{"type":"string","minLength":1},
                "include_image":{"type":"boolean","default":true,"description":"False reads semantics without pixels. Matching view_correlation hints link separate samples and confer no action authority."},
                "task_reference":{"type":"string","minLength":1,"description":"With include_image=false, find controls whose names contain this text, ignoring case. Returns up to 12 candidates. Clarify ambiguous matches before acting."},
                "source":source,
                "max_size":{"type":"array","items":positive,"minItems":2,"maxItems":2},
                "roi":rect,
                "since_observation_id":{"type":"integer","minimum":0,"description":"Pass the latest observation ID from this connection to omit unchanged images."}
            }}},
        {"name":"desktop_act","description":"Submit one action, update or guarded workflow using the latest delivered observation. Run performs actions within configured boundaries. Plan previews actions. Guide blocks desktop input.","inputSchema":{
            "type":"object","oneOf":[
                {"required":["action"]},{"required":["update"]},{"required":["workflow"]}
            ],"allOf":[
                {"if":{"required":["workflow"]},"then":{"required":["request_id"],"properties":{"coordinates":{"const":"source_normalized"},"post_action":{"const":"automatic"}}}}
            ],"properties":{
                "envelope":envelope,"action":action,"update":update,"workflow":workflow,"coordinates":coordinates,
                "view_correlation":{"type":"string","format":"uuid","description":"For node targets, echo the link between the current image and semantic read."},
                "sampled_mono_us":{"type":"string","pattern":"^[0-9]+$","description":"For node targets, echo the sampling time of that semantic read."},
                "request_id":{"type":"string","pattern":"^[0-9]+$","description":"Increasing ID for correlated actions, required for turn and hold controls."},
                "post_action":{"type":"string","enum":["automatic","client_managed"],"default":"automatic","description":"For point moves, clicks and scrolls, client_managed skips optional verification. Configured boundaries still apply."},
                "return_observation":{"type":"boolean","default":false,"description":"Return a fresh final JPEG for move, click, scroll, drag, text, key or an actuating block or workflow. A missing image does not undo the action."}
            },"additionalProperties":false}},
        {"name":"overlay_annotate","description":"Append shapes on the captured desktop, including in Guide. An empty list clears the canvas.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"base_revision":number,"request_id":id,"shapes":{"type":"array","items":shape}},"required":["shapes"],"additionalProperties":false}},
        {"name":"session_status","description":"Read session state, look up a result, or take a HUD command addressed to this client.","inputSchema":{
            "type":"object","dependentRequired":{"wait_ms":["get_result"]},"properties":{
                "get_result":id,
                "wait_ms":{"type":"integer","minimum":0,"maximum":MAX_WAIT_MS,"default":0,"description":"Wait for get_result to settle. On timeout the last pending result includes timed_out=true."},
                "take_command":{"type":"boolean","const":true,"description":"Consume one command. Supply request_id and omit get_result."},
                "request_id":{"type":"string","pattern":"^[0-9]+$","description":"Increasing request ID for take_command, shared with correlated actions."}
            },"additionalProperties":false}},
        {"name":"session_resume","description":"Check whether local control has resumed. This read-only check cannot clear a pause, stop or edit.","inputSchema":empty},
        {"name":"session_stop","description":"Stop automation, release held input and flush audio.","inputSchema":empty}
    ]);
    fn close(schema: &mut Value) {
        if let Some(variants) = schema.get_mut("oneOf").and_then(Value::as_array_mut) {
            for variant in variants {
                close(variant);
            }
        }
        if schema["properties"].is_object() {
            schema["additionalProperties"] = false.into();
            for property in schema["properties"].as_object_mut().unwrap().values_mut() {
                close(property);
            }
        }
        if schema["items"].is_object() {
            close(&mut schema["items"]);
        }
    }
    let act = &mut schemas[1]["inputSchema"];
    close(act);
    act["examples"] = json!([
        {"action":{"click":{"target":{"point":{"x":0.5,"y":0.5}},"button":"left","count":1}}},
        {"action":{"key":{"chord":["Ctrl","l"]}}},
        {"action":{"text":"Notes"}},
        {"action":{"hold":{"duration_ms":3000,"inputs":{"keys":{"keys":["Down"]}}}},"request_id":"1"},
        {"update":{"block":[{"press_key":{"chord":["Tab"]}},{"wait":{"ms":100}}]}},
        {"workflow":{"steps":[{"type_text":{"text":"Notes"}},{"press_key":{"chord":["Enter"]}}]},"request_id":"2"}
    ]);
    schemas
}

// Legacy Action, Target, Envelope and NormPoint are shared with other protocols
// and tolerate extra fields there. Apply the MCP field set before deserialization.
fn act_params(args: Value) -> Result<Act, Value> {
    fn known_fields(value: &Value, schema: &Value) -> bool {
        if !schema["properties"].is_object()
            && let Some(variants) = schema["oneOf"].as_array()
        {
            return variants.iter().any(|variant| known_fields(value, variant));
        }
        match value {
            Value::Object(fields) => fields.iter().all(|(key, value)| {
                schema["properties"]
                    .get(key)
                    .is_some_and(|s| known_fields(value, s))
            }),
            Value::Array(values) => values.iter().all(|v| known_fields(v, &schema["items"])),
            _ => true,
        }
    }
    if ["action", "update", "workflow"]
        .iter()
        .filter(|&&k| args.get(k).is_some())
        .count()
        != 1
        || args.get("request_id").is_some_and(|v| {
            !v.as_str()
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
        })
        || !known_fields(&args, &tools()[1]["inputSchema"])
    {
        return Err(error(
            -32602,
            "Expected one action, update or workflow with valid fields",
        ));
    }
    params(args)
}

const MAX_WAIT_MS: u64 = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    get_result: RequestId,
    #[serde(default)]
    wait_ms: u64,
}

fn is_lookup(args: &Value) -> bool {
    args.get("get_result").is_some() || args.get("wait_ms").is_some()
}

fn lookup_params(args: Value) -> Result<Lookup, Value> {
    let lookup: Lookup = params(args)?;
    if lookup.wait_ms > MAX_WAIT_MS {
        return Err(error(-32602, "wait_ms must be between 0 and 10000"));
    }
    Ok(lookup)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Act {
    envelope: Option<Envelope>,
    action: Option<McpAction>,
    update: Option<Update>,
    workflow: Option<Box<control::Workflow>>,
    request_id: Option<RequestId>,
    view_correlation: Option<uuid::Uuid>,
    #[serde(default, with = "crate::decimal::optional")]
    sampled_mono_us: Option<u64>,
    #[serde(default)]
    coordinates: CoordinateSpace,
    #[serde(default)]
    post_action: PostAction,
    #[serde(default)]
    return_observation: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum McpAction {
    Legacy(Action),
    Scoped(ScopedAction),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum ScopedAction {
    BeginTurn {},
    Finish {
        #[serde(with = "crate::decimal")]
        turn_id: u64,
    },
    Hold(HoldSpec),
    // Owner admits a single held group. Both forms require its exact step.
    #[serde(alias = "release_all")]
    Release {
        step: StepRef,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotate {
    envelope: Option<Envelope>,
    base_revision: Option<u64>,
    request_id: Option<RequestId>,
    shapes: Vec<AnnotationShape>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum AnnotationShape {
    Absolute(OverlayShape),
    Rectangle {
        normalized_rect: crate::overlay::NormalizedRect,
    },
}

fn params<T: DeserializeOwned>(value: Value) -> Result<T, Value> {
    serde_json::from_value(value).map_err(|err| error(-32602, err.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observe {
    include_image: Option<bool>,
    task_reference: Option<String>,
    source: Option<ObservationRef>,
    monitor_id: Option<String>,
    max_size: Option<(u32, u32)>,
    roi: Option<Rect>,
    since_observation_id: Option<u64>,
}

impl Observe {
    fn operation(&self, client: ClientId) -> ExternalRequest {
        ExternalRequest::Observe {
            client,
            include_image: self.include_image.unwrap_or(true),
            monitor_id: self.monitor_id.clone(),
            roi: self.roi,
            max_size: self.max_size,
            since_observation_id: self.since_observation_id,
            full_desktop: false,
        }
    }
}

fn capture_params(args: Value) -> Result<Observe, Value> {
    // An explicit null selector must never silently widen a capture.
    if args
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(error(
            -32602,
            "Omit unused capture options instead of passing null",
        ));
    }
    let request: Observe = params(args)?;
    if let Some(reference) = &request.task_reference
        && (request.include_image != Some(false) || reference.trim().is_empty())
    {
        return Err(error(
            -32602,
            "A nonblank task_reference requires include_image=false",
        ));
    }
    if request.source.is_some()
        && (request.roi.is_none()
            || request.monitor_id.is_some()
            || request.since_observation_id.is_some())
    {
        return Err(error(
            -32602,
            "A source crop requires only roi and optional max_size",
        ));
    }
    if request
        .monitor_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
        || matches!(request.max_size, Some((0, _) | (_, 0)))
        || request
            .roi
            .is_some_and(|roi| roi.width == 0 || roi.height == 0)
    {
        return Err(error(-32602, "Invalid capture region or size"));
    }
    Ok(request)
}

fn blocked(state: SessionState) -> Value {
    let state = json!(state);
    let message = ERR_MCP_BLOCKED.replacen("{}", state.as_str().unwrap(), 1);
    json!({"code":-32001,"message":message,"data":{"state":state}})
}

fn host_error(err: HostError) -> Value {
    match err {
        HostError::Busy(owner) => control_error(ControlError::Busy(owner)),
        HostError::Blocked(state) => blocked(state),
        HostError::Invalid(message) => error(-32602, message),
        HostError::Control(err) => control_error(err),
        _ => error(-32000, err.to_string()),
    }
}

fn control_error(err: ControlError) -> Value {
    match err {
        ControlError::Busy(owner) => json!({
            "code": -32002,
            "message": "Desktop busy. Retry after the active controller finishes.",
            "data": {"state": "busy", "owner": owner}
        }),
        ControlError::Blocked(state) => blocked(state),
        ControlError::InvalidRoi {
            ref monitor_id,
            bounds,
        } => json!({
            "code": -32602, "message": err.to_string(),
            "data": {"monitor_id":monitor_id, "bounds":bounds}
        }),
        ControlError::InvalidRequest(reason)
        | ControlError::Desktop(DesktopError::InvalidInput(reason)) => error(-32602, reason),
        _ => error(-32000, err.to_string()),
    }
}

fn tool_result(data: Value, failed: bool) -> Outbound {
    Outbound::from(json!({
        "content":[{"type":"text","text":data.to_string()}],
        "structuredContent":data,
        "isError":failed,
    }))
}

fn envelope(status: &ControlStatus) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        command_id: format!("mcp-{}", status.next_seq),
        seq: status.next_seq,
        observation_id: status.observation_id,
    }
}

impl Dispatcher<'_> {
    async fn call(&self, request: Value, scope: Scope) -> Result<Outbound, Value> {
        let name = request["name"]
            .as_str()
            .ok_or_else(|| error(-32602, "Expected a tool name"))?;
        let args = request
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return Err(error(-32602, "Expected an arguments object"));
        }
        if matches!(scope, Scope::Stateless(None)) && name != "desktop_observe" {
            return Err(invalid_handle());
        }
        if let Binding::Shell { stateless } = &self.binding {
            let modern = matches!(scope, Scope::Stateless(_));
            if *stateless.get_or_init(|| modern) != modern {
                return Err(error(
                    -32602,
                    "Shell callback is already bound to another client",
                ));
            }
        }
        // Stateless clients share this transport. Their capabilities apply
        // to this request only and cannot opt another handle into a receipt.
        let options = ReplyOptions {
            require_owned_view: self.requires_owned_view(scope),
        };
        match name {
            "session_status" if is_lookup(&args) => {
                self.lookup(lookup_params(args)?, scope, options).await
            }
            "session_status" if args.get("take_command").is_some() => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Take {
                    take_command: bool,
                    request_id: RequestId,
                }
                let Take {
                    take_command,
                    request_id,
                } = params(args)?;
                if !take_command {
                    return Err(error(-32602, "Expected take_command=true"));
                }
                let session = self.current(scope).await?;
                let client = session.client().await?;
                session
                    .result(
                        ExternalRequest::TakeCommand { client, request_id },
                        request_id,
                        false,
                        options,
                    )
                    .await
            }
            "session_status" | "session_stop" | "session_resume" => {
                if args != json!({}) {
                    return Err(error(-32602, "This tool takes no arguments"));
                }
                if name == "session_stop" {
                    if let Scope::Stateless(_) = scope {
                        let (_, session) = self.read(scope, false).await?;
                        session.status_capabilities().await.map_err(host_error)?;
                    }
                    self.host.stop().await.map_err(host_error)?;
                }
                let (mut status, session) = self.read(scope, name == "session_status").await?;
                if self.requires_owned_view(scope) {
                    let views = session.views.lock().unwrap();
                    status.observation_id = status
                        .observation_id
                        .filter(|id| views.last.as_ref().is_some_and(|view| view.id == *id));
                    status.review_id = None;
                }
                // A remote read never clears a physical pause.
                if name == "session_resume" && control::blocked(status.state) {
                    return Err(blocked(status.state));
                }
                let mut data = json!(status);
                if name == "session_status" {
                    let mut review = status.supervision.as_ref().and_then(|s| s.handoff);
                    if let Some(mut caps) =
                        session.status_capabilities().await.map_err(host_error)?
                    {
                        // Supervision describes this status even if a peer reports
                        // its original review policy on subsequent registrations.
                        review = review.or(caps.handoff);
                        caps.handoff = review;
                        // A blocked Owner cannot negotiate crop or semantic access.
                        *session.read_caps.lock().unwrap() = (!control::blocked(status.state))
                            .then_some((
                                status.execution_epoch,
                                caps.client_scope,
                                caps.operations,
                            ));
                        caps.operations.review_receipt_v1 = false;
                        data["host_capabilities"] = json!(caps);
                    }
                    if let Some(review) = review {
                        data["review"] = json!(review);
                    }
                }
                Ok(tool_result(data, false))
            }
            "desktop_observe" => self.observe(capture_params(args)?, scope).await,
            "desktop_act" => self.act(act_params(args)?, scope, options).await,
            "overlay_annotate" => self.annotate(params(args)?, scope, options).await,
            _ => Err(error(-32602, "Unknown tool")),
        }
    }

    async fn lookup(
        &self,
        lookup: Lookup,
        scope: Scope,
        options: ReplyOptions,
    ) -> Result<Outbound, Value> {
        let request_id = lookup.get_result;
        let mut last = None;
        let poll = async {
            // A missing result is ambiguous after reset. Check the Session once,
            // then pin every poll to its original registration.
            let session = match scope {
                Scope::Legacy => self.current(scope).await?,
                Scope::Stateless(_) => self.read(scope, false).await?.1,
            };
            let client = session.client().await?;
            let mut delay = 25;
            loop {
                let state = session
                    .request_state(ExternalRequest::GetResult { client, request_id })
                    .await?;
                if lookup.wait_ms == 0 || !state.is_pending() {
                    return session
                        .result_reply(state, request_id, false, options)
                        .await;
                }
                last = Some(state);
                sleep(Duration::from_millis(delay)).await;
                delay = (delay * 2).min(200);
            }
        };
        if lookup.wait_ms == 0 {
            return poll.await;
        }
        match timeout(Duration::from_millis(lookup.wait_ms), poll).await {
            Ok(reply) => reply,
            Err(_) => {
                let Some(state) = last else {
                    return Ok(unavailable_result(request_id));
                };
                Ok(tool_result(
                    json!({"request_id":request_id,"state":state,"timed_out":true}),
                    false,
                ))
            }
        }
    }
}

impl ClientSession<'_> {
    async fn client(&self) -> Result<ClientId, Value> {
        let (registration, _) = self.register().await.map_err(host_error)?;
        registration
            .map(|registration| registration.client_scope)
            .ok_or_else(|| {
                host_error(HostError::Unavailable(
                    "External operations unsupported".into(),
                ))
            })
    }

    async fn external(&self, request: ExternalRequest) -> Result<ExternalReply, Value> {
        let host = self
            .host
            .external()
            .ok_or_else(|| error(-32000, "External operations unsupported"))?;
        let read = matches!(
            request,
            ExternalRequest::Observe { .. } | ExternalRequest::Crop { .. }
        );
        let lookup = matches!(request, ExternalRequest::GetResult { .. });
        let sent = Instant::now();
        let reply = host.request(request).await;
        if lookup && matches!(reply, Err(HostError::ProtocolMismatch(_))) {
            // The daemon fences a previous instance's registration by nonce.
            return Ok(ExternalReply::Result(RequestState::Refused(
                control::RefusalCode::ResultUnavailable,
            )));
        }
        // Owner renews at observation access, before capture, crop or traversal can fail.
        let renewed = match &reply {
            Ok(_) => true,
            Err(
                HostError::Io(_)
                | HostError::ProtocolMismatch(_)
                | HostError::Blocked(_)
                | HostError::Control(ControlError::Blocked(_) | ControlError::Unavailable),
            ) => false,
            Err(_) => read,
        };
        if renewed {
            // An expired registration also returns ResultUnavailable on lookup.
            let mut last = self.last_activity.lock().unwrap();
            if sent.duration_since(*last) < control::REGISTRATION_TIMEOUT {
                *last = (*last).max(sent);
            }
        }
        reply.map_err(host_error)
    }
}

impl Dispatcher<'_> {
    async fn status(&self, scope: Scope) -> Result<(ControlStatus, Arc<ClientSession<'_>>), Value> {
        let (status, session) = self.read(scope, false).await?;
        if control::blocked(status.state) {
            return Err(blocked(status.state));
        }
        Ok((status, session))
    }

    async fn observe(&self, request: Observe, scope: Scope) -> Result<Outbound, Value> {
        // Reject invalid selectors before any host I/O or registration.
        request
            .operation(ClientId(uuid::Uuid::nil()))
            .validate_selectors()
            .map_err(host_error)?;
        if matches!(scope, Scope::Legacy)
            && request.include_image == Some(false)
            && self
                .session
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| matches!(s.registration.get(), Some(None)))
        {
            return Err(host_error(HostError::Unavailable(
                "semantic_only unavailable".into(),
            )));
        }
        let initial = matches!(scope, Scope::Stateless(None));
        if initial && (request.source.is_some() || request.since_observation_id.is_some()) {
            return Err(invalid_handle());
        }
        let (status, session) = self.read(scope, true).await?;
        if control::blocked(status.state) {
            return Err(blocked(status.state));
        }
        if let Scope::Stateless(Some(_)) = scope {
            let views = session.views.lock().unwrap();
            if request
                .source
                .is_some_and(|source| views.last.as_ref().and_then(|v| v.source) != Some(source))
                || request
                    .since_observation_id
                    .is_some_and(|id| views.last.as_ref().map(|v| v.id) != Some(id))
            {
                return Err(error(-32602, "stale_context"));
            }
        }
        let caps = session
            .read_capabilities(status.execution_epoch)
            .await
            .map_err(host_error)?;
        let handle = match scope {
            Scope::Legacy => None,
            Scope::Stateless(_) => Some(
                caps.ok_or_else(|| error(-32000, "State handles require client registration"))?
                    .0,
            ),
        };
        if let (true, Some(client)) = (initial, handle) {
            self.registering
                .lock()
                .unwrap()
                .insert(client, session.clone());
        }
        let result = self
            .observe_for(request, &session, status, caps, handle)
            .await;
        let (true, Some(client)) = (initial, handle) else {
            return result;
        };
        self.registering.lock().unwrap().remove(&client);
        // Publish only successful first observations. Failed attempts must not
        // leave unreachable registrations in the Owner.
        let published = result.and_then(|mut reply| {
            let mut handles = self.handles.lock().unwrap();
            if handles.len() >= MAX_STATE_HANDLES {
                return Err(error(-32002, "Too many active state handles"));
            }
            handles.insert(client, session.clone());
            reply.value["_meta"]["state_handle"] = json!(client);
            Ok(reply)
        });
        if published.is_err() && !matches!(self.binding, Binding::Shell { .. }) {
            session.retire().await;
        }
        published
    }

    async fn observe_for(
        &self,
        request: Observe,
        session: &ClientSession<'_>,
        status: ControlStatus,
        caps: Option<(ClientId, HostOperations)>,
        handle: Option<ClientId>,
    ) -> Result<Outbound, Value> {
        let add_handle = |data: &mut Value| {
            if let Some(client) = handle {
                data["state_handle"] = json!(client);
            }
        };
        if request.include_image == Some(false) {
            let (client, _) = caps.filter(|(_, ops)| ops.semantic_only).ok_or_else(|| {
                host_error(HostError::Unavailable("semantic_only unavailable".into()))
            })?;
            let mut selection = session
                .semantic
                .try_lock()
                .map_err(|_| error(-32000, "Semantic read busy"))?;
            *selection = None;
            return match session.external(request.operation(client)).await? {
                ExternalReply::Semantic(mut snapshot) => {
                    // A semantic traversal can span a scene change. Only check
                    // status again when there is a candidate link to publish.
                    let link = if let Some(hint) = session.view_hint(client, &status, &snapshot)
                        && let Ok(current) = self.host.status().await
                        && session.view_hint(client, &current, &snapshot) == Some(hint)
                    {
                        Some(hint)
                    } else {
                        None
                    };
                    let mut data = if let Some(reference) = &request.task_reference {
                        // The handle shares this object with the candidates.
                        // Its opening brace becomes a comma in the merged JSON.
                        let extra = handle.map_or(0, |client| {
                            json!({"state_handle": client}).to_string().len() - 1
                        });
                        let view = snapshot.candidate_view_reserving(reference, link, extra);
                        if !view.ambiguous && !view.truncated {
                            *selection = link.map(|hint| SemanticSelection {
                                hint,
                                sampled_mono_us: view.sampled_mono_us,
                                ids: view.candidates.iter().map(|node| node.id).collect(),
                            });
                        }
                        json!(view)
                    } else {
                        let visible = snapshot.unprotected_ids();
                        snapshot.nodes.retain(|node| visible.contains(&node.id));
                        *selection = link.map(|hint| SemanticSelection {
                            hint,
                            sampled_mono_us: snapshot.sampled_mono_us,
                            ids: visible.into_iter().collect(),
                        });
                        let mut data = json!({"semantic": snapshot});
                        if let Some(hint) = link {
                            data["view_correlation"] = json!(hint);
                        }
                        data
                    };
                    add_handle(&mut data);
                    Ok(tool_result(data, false))
                }
                _ => Err(error(-32000, "Expected a semantic snapshot")),
            };
        }

        let (result, viewport) = if let Some((client, ops)) = caps {
            let operation = if let (Some(source), Some(roi)) = (request.source, request.roi) {
                if !ops.crop {
                    return Err(error(-32000, "Crop unavailable"));
                }
                ExternalRequest::Crop {
                    client,
                    source,
                    roi,
                    max_size: request.max_size,
                }
            } else {
                request.operation(client)
            };
            let ExternalReply::Image { result, viewport } = session.external(operation).await?
            else {
                return Err(error(-32000, "Expected a desktop image"));
            };
            (result, Some(viewport))
        } else {
            if request.source.is_some() {
                return Err(error(-32000, "Crop unavailable"));
            }
            let capture = CaptureRequest {
                monitor_id: request.monitor_id.clone(),
                max_size: request.max_size,
                full_desktop: false,
            };
            let since = session
                .views
                .lock()
                .unwrap()
                .last
                .as_ref()
                .filter(|view| {
                    request.since_observation_id == Some(view.id)
                        && status.observation_id == Some(view.id)
                })
                .and_then(|view| view.token.clone());
            (
                self.host
                    .observe_since(capture, request.roi, since)
                    .await
                    .map_err(host_error)?,
                None,
            )
        };
        let correlation = viewport.as_ref().and_then(|view| {
            let (id, window) = match &result {
                ObserveResult::Full(obs) => (obs.observation_id, obs.active_window.as_ref()?),
                ObserveResult::Unchanged {
                    observation_id,
                    active_window,
                    ..
                } => (*observation_id, active_window.as_ref()?),
            };
            let (_, operations) = caps?;
            if !operations.semantic_only
                || view.source.observation_id.get() != id
                || window.id.trim().is_empty()
                || window.app.as_ref().is_none_or(|app| app.trim().is_empty())
            {
                return None;
            }
            Some(ViewCorrelation {
                hint: uuid::Uuid::new_v4(),
                generation: status.generation_id,
                scene: status.scene_revision,
                topology: view.topology_revision,
                window: WindowIdentity::from(window),
            })
        });
        let mut header = envelope(&status);
        match result {
            ObserveResult::Full(mut obs) => {
                let id = obs.observation_id;
                let bounds = obs.bounds;
                let cropped = request.roi.is_some_and(|roi| roi != obs.bounds);
                let token = obs.take_observe_token();
                if let Some(token) = &token
                    && let Some(revision) = caps.and_then(|(_, ops)| ops.visibility_revision)
                    && revision != token.visibility_revision
                {
                    // Owner supplied a fresh image after a policy change. Retire
                    // capability and node selections tied to the old pixels.
                    *session.read_caps.lock().unwrap() = None;
                    *session.semantic.lock().await = None;
                }
                let monitor_id = token
                    .as_ref()
                    .and_then(|t| t.monitor_id.clone())
                    .or(request.monitor_id);
                let (mut meta, image, bytes) =
                    encode_observation(obs, &session.image_budget).await?;
                add_handle(&mut meta);
                header.observation_id = Some(id);
                meta["monitor_id"] = json!(monitor_id);
                meta["max_size"] = json!(request.max_size);
                meta["roi"] = json!(request.roi);
                meta["envelope"] = json!(header);
                if let Some(viewport) = &viewport {
                    meta["viewport"] = json!(viewport);
                }
                if let Some(link) = &correlation {
                    meta["view_correlation"] = json!(link.hint);
                }
                session.views.lock().unwrap().last = Some(SentView {
                    bounds,
                    id,
                    token,
                    source: viewport.map(|v| v.source),
                    cropped,
                    correlation,
                });
                Ok(Outbound {
                    rpc: None,
                    value: image_result(&meta, image),
                    image: Some(ImageReply::Observation { _bytes: bytes }),
                })
            }
            ObserveResult::Unchanged { observation_id, .. } => {
                let mut views = session.views.lock().unwrap();
                let view = views
                    .last
                    .as_mut()
                    .filter(|v| Some(v.id) == request.since_observation_id)
                    .ok_or_else(|| error(-32603, "Missing comparison token"))?;
                view.id = observation_id;
                header.observation_id = Some(observation_id);
                let mut meta =
                    json!({"status":"unchanged","observation_id":observation_id,"envelope":header});
                add_handle(&mut meta);
                if let Some(viewport) = viewport {
                    meta["viewport"] = json!(viewport);
                    view.source = Some(viewport.source);
                }
                if let Some(link) = &correlation {
                    meta["view_correlation"] = json!(link.hint);
                }
                view.correlation = correlation;
                Ok(tool_result(meta, false))
            }
        }
    }
}

impl ClientSession<'_> {
    fn check_node_targets(
        &self,
        action: &ExternalAction,
        status: &ControlStatus,
        hint: Option<uuid::Uuid>,
        sampled_mono_us: Option<u64>,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, Option<SemanticSelection>>>, Value> {
        use control::ActionBlockStep::{Click, Move, Scroll};
        let (update, steps) = match action {
            ExternalAction::Workflow(workflow) => (None, workflow.steps.as_slice()),
            ExternalAction::Update(Update::Block(block)) => (None, block.steps()),
            ExternalAction::Update(update) => (Some(update), &[][..]),
            ExternalAction::Hold(_) => (None, &[][..]),
        };
        let mut ids = update
            .into_iter()
            .flat_map(Update::node_ids)
            .chain(steps.iter().filter_map(|step| match step {
                Move { target } | Click { target, .. } | Scroll { target, .. } => match target {
                    crate::models::Target::Node(id) => Some(*id),
                    _ => None,
                },
                _ => None,
            }))
            .peekable();
        if ids.peek().is_none() {
            return if hint.is_some() || sampled_mono_us.is_some() {
                Err(error(-32602, "Unexpected semantic reference"))
            } else {
                Ok(None)
            };
        }
        let stale = || error(-32602, "stale_context");
        let guard = self.semantic.try_lock().map_err(|_| stale())?;
        let selection = guard.as_ref().ok_or_else(stale)?;
        let views = self.views.lock().unwrap();
        let view = views.last.as_ref().ok_or_else(stale)?;
        let link = view.correlation.as_ref().ok_or_else(stale)?;
        if hint != Some(selection.hint)
            || sampled_mono_us != Some(selection.sampled_mono_us)
            || selection.hint != link.hint
            || status.session_id != self.id
            || status.observation_id != Some(view.id)
            || status.generation_id != link.generation
            || status.scene_revision != link.scene
            || !ids.all(|id| selection.ids.iter().any(|&n| u64::from(n) == id))
        {
            return Err(stale());
        }
        Ok(Some(guard))
    }

    // The immutable registration pins this session's client and host instance.
    // Match only native window identifiers shared by both samples, never titles.
    fn view_hint(
        &self,
        client: ClientId,
        status: &ControlStatus,
        sample: &SemanticSnapshot,
    ) -> Option<uuid::Uuid> {
        let registration = self.registration.get()?.as_ref()?;
        let views = self.views.lock().unwrap();
        let view = views.last.as_ref()?;
        let link = view.correlation.as_ref()?;
        (client == registration.client_scope
            && !control::blocked(status.state)
            && self.id == status.session_id
            && status.observation_id == Some(view.id)
            && link.generation == status.generation_id
            && link.scene == status.scene_revision
            && sample.binding.surface_id == view.source?.surface_id
            && sample.binding.binding_generation == registration.surface.binding_generation
            && sample.topology_revision == link.topology
            && sample.window.id == link.window.id
            && sample.window.app == link.window.app)
            .then_some(link.hint)
    }

    fn submission_header(
        &self,
        require_owned_view: bool,
        supplied: Option<Envelope>,
        status: &ControlStatus,
    ) -> Result<Envelope, Value> {
        let view = self.views.lock().unwrap().last.as_ref().map(|view| view.id);
        if require_owned_view
            && (view.is_none()
                || view != status.observation_id
                || supplied.as_ref().is_some_and(|h| h.observation_id != view))
        {
            return Err(error(-32602, "stale_context"));
        }
        Ok(supplied.unwrap_or_else(|| {
            let mut header = envelope(status);
            header.observation_id = view.or(header.observation_id);
            header
        }))
    }

    fn source(
        &self,
        id: RequestId,
        header: Option<&Envelope>,
        status: &ControlStatus,
    ) -> Result<ObservationRef, Value> {
        if header.is_some_and(|h| {
            h.session_id != status.session_id
                || h.generation_id != status.generation_id
                || h.scene_revision != status.scene_revision
        }) {
            return Err(error(-32602, "stale_context"));
        }
        let explicit = header.and_then(|h| h.observation_id);
        let mut views = self.views.lock().unwrap();
        // Resolve an omitted source once. Owner still compares the complete
        // canonical mutation and alone decides whether this is a replay.
        let prior = views.sources.iter().find(|(key, _)| *key == id);
        if let Some((_, source)) = prior
            && explicit.is_none_or(|n| n == source.observation_id.get())
        {
            return Ok(*source);
        }
        let source = views
            .last
            .as_ref()
            .filter(|view| explicit.is_none_or(|n| n == view.id))
            .and_then(|view| view.source)
            .ok_or_else(|| error(-32602, "Observe before a scoped action"))?;
        if prior.is_none() {
            if views.sources.len() == crate::host::MAX_REQUEST_RECORDS {
                views.sources.pop_front();
            }
            views.sources.push_back((id, source));
        }
        Ok(source)
    }
}

impl Dispatcher<'_> {
    async fn act(
        &self,
        act: Act,
        scope: Scope,
        mut receipt: ReplyOptions,
    ) -> Result<Outbound, Value> {
        let options = SubmitOptions {
            post_action: act.post_action,
            return_observation: act.return_observation,
        };
        let action = if let Some(workflow) = act.workflow {
            if act.request_id.is_none()
                || act.coordinates != CoordinateSpace::SourceNormalized
                || act.post_action != PostAction::Automatic
            {
                return Err(error(
                    -32602,
                    "Workflows require request_id, source_normalized coordinates and automatic post_action",
                ));
            }
            control::ControlValidation::workflow(&workflow).map_err(control_error)?;
            ExternalAction::Workflow(workflow)
        } else {
            match (act.action, act.update) {
                (Some(McpAction::Legacy(action)), None) => {
                    ExternalAction::Update(Update::Ready(action))
                }
                (
                    None,
                    Some(
                        update @ (Update::Ready(_)
                        | Update::SemanticAction { .. }
                        | Update::Block(_)),
                    ),
                ) => ExternalAction::Update(update),
                (Some(McpAction::Scoped(command)), None) if options == SubmitOptions::default() => {
                    if act.view_correlation.is_some() || act.sampled_mono_us.is_some() {
                        return Err(error(-32602, "Unexpected semantic reference"));
                    }
                    if let ScopedAction::Hold(hold) = command {
                        ExternalAction::Hold(hold)
                    } else {
                        if act.envelope.is_some()
                            || act.coordinates != CoordinateSpace::SourceNormalized
                        {
                            return Err(error(-32602, "Unexpected action coordinates or envelope"));
                        }
                        let request_id = act
                            .request_id
                            .ok_or_else(|| error(-32602, "Missing request_id"))?;
                        let session = self.current(scope).await?;
                        let client = session.client().await?;
                        let request = match command {
                            ScopedAction::BeginTurn {} => {
                                ExternalRequest::BeginTurn { client, request_id }
                            }
                            ScopedAction::Finish { turn_id } => ExternalRequest::Finish {
                                client,
                                request_id,
                                turn_id,
                            },
                            ScopedAction::Release { step } => ExternalRequest::Release {
                                client,
                                request_id,
                                step,
                            },
                            ScopedAction::Hold(_) => unreachable!(),
                        };
                        return session.result(request, request_id, false, receipt).await;
                    }
                }
                _ => return Err(error(-32602, "Provide one action, update or workflow")),
            }
        };
        if let ExternalAction::Update(update) = &action {
            control::ControlValidation::update(update).map_err(control_error)?;
            options
                .validate(Some(GrantOwner::Mcp), update)
                .map_err(host_error)?;
        }
        let (status, session) = self.status(scope).await?;
        let selection = session.check_node_targets(
            &action,
            &status,
            act.view_correlation,
            act.sampled_mono_us,
        )?;
        let workflow = matches!(action, ExternalAction::Workflow(_));
        if (act.return_observation || workflow)
            && session
                .views
                .lock()
                .unwrap()
                .last
                .as_ref()
                .is_some_and(|v| v.cropped)
        {
            return Err(error(-32602, crate::host::crop_guidance(workflow)));
        }
        let expanded = match &action {
            ExternalAction::Workflow(_) => options.return_observation,
            ExternalAction::Update(update) => options.extended_post(update),
            _ => false,
        };
        if workflow || expanded {
            let ops = session
                .read_capabilities(status.execution_epoch)
                .await
                .map_err(host_error)?
                .map(|(_, ops)| ops)
                .unwrap_or_default();
            if (workflow && !ops.workflow_v1) || (expanded && !ops.desktop_post_v1) {
                return Err(error(-32000, "Requested desktop operation unavailable"));
            }
        }
        if let Some(request_id) = act.request_id {
            let observation = session.source(request_id, act.envelope.as_ref(), &status)?;
            if selection.is_some()
                && Some(observation.observation_id.get()) != status.observation_id
            {
                return Err(error(-32602, "stale_context"));
            }
            let client = session.client().await?;
            let action = ActRequest {
                observation,
                coordinates: act.coordinates,
                action,
                options,
            };
            if workflow {
                crate::host::CanonicalMutation::Act(action.clone())
                    .normalized()
                    .map_err(host_error)?;
            }
            return session
                .result(
                    ExternalRequest::Act {
                        client,
                        request_id,
                        action,
                    },
                    request_id,
                    options.return_observation,
                    receipt,
                )
                .await;
        }
        let ExternalAction::Update(update) = action else {
            return Err(error(-32602, "Missing request_id"));
        };
        if act.coordinates != CoordinateSpace::SourceNormalized {
            return Err(error(-32602, "View coordinates require request_id"));
        }
        receipt.require_owned_view |= selection.is_some();
        let header =
            session.submission_header(receipt.require_owned_view, act.envelope, &status)?;
        session
            .legacy_submit(header, update, options, receipt)
            .await
    }

    async fn annotate(
        &self,
        annotation: Annotate,
        scope: Scope,
        receipt: ReplyOptions,
    ) -> Result<Outbound, Value> {
        let (status, session) = self.status(scope).await?;
        let base_revision = annotation.base_revision.unwrap_or_else(|| {
            annotation
                .envelope
                .as_ref()
                .map_or(status.scene_revision, |h| h.scene_revision)
        });
        let update = Update::SceneDelta {
            base_revision,
            changes: annotation
                .shapes
                .into_iter()
                .map(|shape| match shape {
                    AnnotationShape::Absolute(shape) => Ok(shape),
                    AnnotationShape::Rectangle { normalized_rect } => {
                        let views = session.views.lock().unwrap();
                        let source = views
                            .last
                            .as_ref()
                            .filter(|v| {
                                annotation
                                    .envelope
                                    .as_ref()
                                    .and_then(|e| e.observation_id)
                                    .is_none_or(|id| id == v.id)
                            })
                            .ok_or_else(|| error(-32602, "stale_context"))?;
                        normalized_rect
                            .resolve(source.bounds)
                            .map_err(|_| error(-32602, "invalid_request"))
                    }
                })
                .collect::<Result<_, _>>()?,
        };
        control::ControlValidation::update(&update).map_err(control_error)?;
        if let Some(request_id) = annotation.request_id {
            if base_revision != status.scene_revision {
                return Err(error(-32602, "stale_context"));
            }
            let observation = session.source(request_id, annotation.envelope.as_ref(), &status)?;
            let client = session.client().await?;
            let Update::SceneDelta { changes, .. } = update else {
                unreachable!()
            };
            let annotation = AnnotationRequest {
                observation,
                coordinates: CoordinateSpace::SourceNormalized,
                changes,
            };
            return session
                .result(
                    ExternalRequest::Annotate {
                        client,
                        request_id,
                        annotation,
                    },
                    request_id,
                    false,
                    receipt,
                )
                .await;
        }
        // Legacy scene deltas retain Session ownership across MCP connections.
        // Owner treats them as read-only and never acquires an execution grant.
        let header =
            session.submission_header(receipt.require_owned_view, annotation.envelope, &status)?;
        session
            .legacy_submit(header, update, SubmitOptions::default(), receipt)
            .await
    }
}

impl ClientSession<'_> {
    async fn legacy_submit(
        &self,
        envelope: Envelope,
        update: Update,
        options: SubmitOptions,
        receipt: ReplyOptions,
    ) -> Result<Outbound, Value> {
        let reply = if let Some(caps) = self.register().await.map_err(host_error)?.0 {
            // Only Owner allocates the internal ordinal. No public request ID
            // is consumed or synthesized for a legacy action or annotation.
            match self
                .request_state(ExternalRequest::LegacySubmit {
                    client: caps.client_scope,
                    envelope,
                    update,
                    options,
                })
                .await?
            {
                RequestState::Submitted(reply) => *reply,
                RequestState::Refused(code) => {
                    let data = control::ResultMsg::Failed(code.label().into()).wire_payload();
                    return Ok(tool_result(data, true));
                }
                _ => return Err(error(-32000, "Expected a submission receipt")),
            }
        } else {
            let owner = (!matches!(update, Update::SceneDelta { .. })).then_some(GrantOwner::Mcp);
            self.host
                .submit_with_options(owner, envelope, update, options)
                .await
                .map_err(host_error)?
        };
        submission_result(reply, options.return_observation, self, receipt, Vec::new()).await
    }

    async fn request_state(&self, request: ExternalRequest) -> Result<RequestState, Value> {
        match self.external(request).await? {
            ExternalReply::Result(state) => Ok(state),
            _ => Err(error(-32000, "Expected a request result")),
        }
    }

    async fn result(
        &self,
        request: ExternalRequest,
        request_id: RequestId,
        inline: bool,
        receipt: ReplyOptions,
    ) -> Result<Outbound, Value> {
        let mut response = self.external(request).await?;
        response.check_workflow_images();
        match response {
            ExternalReply::Workflow { reply, checkpoints } => {
                submission_result(*reply, inline, self, receipt, checkpoints).await
            }
            ExternalReply::Result(state) => {
                self.result_reply(state, request_id, inline, receipt).await
            }
            _ => Err(error(-32000, "Expected a request result")),
        }
    }

    async fn result_reply(
        &self,
        state: RequestState,
        request_id: RequestId,
        inline: bool,
        receipt: ReplyOptions,
    ) -> Result<Outbound, Value> {
        match state {
            RequestState::Submitted(reply) => {
                submission_result(*reply, inline, self, receipt, Vec::new()).await
            }
            state => Ok(tool_result(
                json!({"request_id":request_id,"state":state}),
                matches!(state, RequestState::Refused(_)),
            )),
        }
    }
}

fn unavailable_result(request_id: RequestId) -> Outbound {
    let state = RequestState::Refused(control::RefusalCode::ResultUnavailable);
    tool_result(json!({"request_id":request_id,"state":state}), true)
}

async fn submission_result(
    reply: SubmitReply,
    return_observation: bool,
    session: &ClientSession<'_>,
    options: ReplyOptions,
    checkpoints: Vec<(u8, HostObservation)>,
) -> Result<Outbound, Value> {
    let image_error = |data: &mut Value| {
        if let Some(error) = &reply.observation_error {
            data["observation_error"] = json!(error.message);
            data["retryable"] = json!(false);
        }
    };
    let data = match reply.outcome {
        SubmissionOutcome::Applied {
            receipt,
            verification,
        } => {
            let mut data = match &verification {
                Assessment::NotRequested => json!({"status":"executed"}),
                Assessment::Evidence(verdict) => {
                    json!({"status":"verified", "verdict":verdict, "elapsed_ms":receipt.execution_ms})
                }
                Assessment::Unavailable(reason) => {
                    json!({"status":"applied_unverified","reason":reason,"retryable":false})
                }
            };
            if !options.require_owned_view
                || session.views.lock().unwrap().last.as_ref().map(|v| v.id)
                    == Some(receipt.observation_id)
            {
                data["observation_id"] = json!(receipt.observation_id);
            }
            data["timings"] = json!({
                "queued_ms":receipt.queued_ms,
                "grounding_ms":receipt.grounding_ms,
                "execution_ms":receipt.execution_ms
            });
            if return_observation {
                image_error(&mut data);
                let mut output = session
                    .mutation_images(
                        data,
                        false,
                        Vec::new(),
                        reply.observation,
                        true,
                        verification == Assessment::NotRequested,
                    )
                    .await;
                // A single action is already settled by its Owner. A following
                // protected-entry check must remain live behind a stalled writer.
                output.delivered();
                return Ok(output);
            }
            data
        }
        SubmissionOutcome::Planned(plan) => {
            let mut data = json!(plan);
            data["status"] = json!("planned");
            data["executed"] = json!(false);
            data
        }
        SubmissionOutcome::Block(outcome) => {
            let planned = matches!(outcome, control::BlockOutcome::Planned { .. });
            let aborted = matches!(outcome, control::BlockOutcome::Aborted { .. });
            let mut data = control::ResultMsg::Block(outcome).wire_payload();
            if planned {
                data["executed"] = json!(false);
                return Ok(tool_result(data, false));
            }
            if return_observation || !checkpoints.is_empty() {
                image_error(&mut data);
                return Ok(session
                    .mutation_images(
                        data,
                        aborted,
                        checkpoints,
                        reply.observation.filter(|_| return_observation),
                        return_observation,
                        false,
                    )
                    .await);
            }
            return Ok(tool_result(data, aborted));
        }
        // Older IPC v2 daemons can report a review. Return the receipt once.
        SubmissionOutcome::Reviewing(id) => {
            let mut data = json!({"status":"reviewing","review_id":id});
            if let Some(progress) = reply.review_progress {
                data["review_progress"] = json!(progress);
            }
            data
        }
        SubmissionOutcome::Rejected(rejection) => {
            return match rejection {
                Rejection::Busy(owner) => Err(host_error(HostError::Busy(owner))),
                Rejection::Blocked(state) => Err(blocked(state)),
                Rejection::Nack {
                    reason,
                    current_generation,
                    current_revision,
                } => Ok(tool_result(
                    json!({"status":"nack","reason":reason,"current_generation":current_generation,"current_revision":current_revision}),
                    true,
                )),
                Rejection::Failed(reason) => Ok(tool_result(
                    control::ResultMsg::Failed(reason).wire_payload(),
                    true,
                )),
                Rejection::Invalid(message) => Err(error(-32602, message)),
            };
        }
    };
    Ok(tool_result(data, false))
}

impl ClientSession<'_> {
    async fn mutation_images(
        &self,
        mut data: Value,
        failed: bool,
        checkpoints: Vec<(u8, HostObservation)>,
        terminal: Option<HostObservation>,
        requested: bool,
        unverified: bool,
    ) -> Outbound {
        let mut receipt = data.clone();
        if unverified {
            receipt["status"] = json!("applied_unverified");
            receipt["verification"] = json!(Assessment::NotRequested);
        }
        let mut images = Vec::new();
        let mut permits = Vec::new();
        let mut metadata = Vec::new();
        for (ordinal, frame) in checkpoints {
            if let Ok((mut meta, image, bytes)) =
                encode_observation(frame, &self.image_budget).await
            {
                meta["step"] = json!(ordinal);
                metadata.push(meta);
                images.push(image);
                permits.push(bytes);
            }
        }
        if !metadata.is_empty() {
            data["checkpoints"] = Value::Array(metadata);
        }
        let mut post = None;
        if let Some(frame) = terminal {
            let id = frame.observation_id;
            let bounds = frame.bounds;
            if let Ok((meta, image, bytes)) = encode_observation(frame, &self.image_budget).await {
                post = Some(PostView {
                    views: self.views.clone(),
                    previous: self.views.lock().unwrap().last.as_ref().map(|last| last.id),
                    bounds,
                    id,
                });
                data["observation"] = meta;
                if let Some(window) = data["observation"].get("active_window").cloned() {
                    data["active_window"] = window;
                }
                images.push(image);
                permits.push(bytes);
            }
        }
        if requested && data.get("observation").is_none() {
            if unverified {
                data = receipt.clone();
            }
            if data.get("observation_error").is_none() {
                data["observation_error"] = json!(
                    "Post-action observation unavailable. Call desktop_observe again without repeating the action."
                );
            }
            data["retryable"] = json!(false);
        }
        if images.is_empty() {
            return tool_result(data, failed);
        }
        Outbound {
            rpc: None,
            value: image_content(&data, images, failed),
            image: Some(ImageReply::Mutation {
                data: receipt,
                failed,
                terminal: post,
                _bytes: permits,
            }),
        }
    }
}

// One delivered baseline per client plus bounded references for retries.
// Never retain a screenshot or borrow another recipient's history.
#[derive(Default)]
struct ClientViews {
    last: Option<SentView>,
    sources: VecDeque<(RequestId, ObservationRef)>,
}

struct SemanticSelection {
    hint: uuid::Uuid,
    sampled_mono_us: u64,
    ids: Vec<u32>,
}

struct SentView {
    bounds: crate::desktop::Rect,
    source: Option<ObservationRef>,
    id: u64,
    token: Option<ObserveToken>,
    cropped: bool,
    correlation: Option<ViewCorrelation>,
}

struct ViewCorrelation {
    hint: uuid::Uuid,
    generation: u64,
    scene: u64,
    topology: u64,
    window: WindowIdentity,
}

async fn encode_observation(
    observation: HostObservation,
    budget: &Arc<Semaphore>,
) -> Result<(Value, String, OwnedSemaphorePermit), Value> {
    let image = observation.image;
    // Reserve before allocating Base64. Only ordinary image production can
    // wait here, so Release, Stop, result lookups and cancellation stay live.
    let size = base64::encoded_len(image.len(), true)
        .filter(|&size| size <= MAX_QUEUED_BASE64)
        .ok_or_else(|| error(-32603, "Image exceeds the output limit"))?;
    let bytes = budget
        .clone()
        .acquire_many_owned(size as u32)
        .await
        .map_err(|_| error(-32603, "Image encoder unavailable"))?;
    let ((width, height), data) = tokio::task::spawn_blocking(move || {
        let dimensions = ImageReader::with_format(std::io::Cursor::new(&image), ImageFormat::Jpeg)
            .into_dimensions()?;
        Ok::<_, image::ImageError>((dimensions, STANDARD.encode(image)))
    })
    .await
    .map_err(|_| error(-32603, "Image encoder unavailable"))?
    .map_err(|err| error(-32603, err.to_string()))?;
    let meta = json!({
        "bounds": observation.bounds,
        "monitors": observation.monitors,
        "active_window": observation.active_window,
        "pointer": observation.pointer,
        "width": width,
        "height": height,
        "observation_id": observation.observation_id,
    });
    #[cfg(any(all(test, unix), target_os = "macos"))]
    let meta = {
        let mut meta = meta;
        if let Some(ocr) = observation.ocr {
            meta["ocr"] = json!(ocr);
        }
        meta
    };
    Ok((meta, data, bytes))
}

fn image_result(meta: &Value, data: String) -> Value {
    image_content(meta, [data], false)
}

fn image_content(meta: &Value, images: impl IntoIterator<Item = String>, failed: bool) -> Value {
    // Keep metadata in the first text item so clients also display the JPEG.
    let mut result = json!({"content":[{"type":"text","text":meta.to_string()}],"isError":failed});
    for data in images {
        let mut image = json!({"type":"image","mimeType":"image/jpeg"});
        image["data"] = Value::String(data);
        result["content"].as_array_mut().unwrap().push(image);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{ExternalHost, local::test_host};

    fn tool(id: u64, name: &str, args: Value) -> Value {
        json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name, "arguments":args}})
    }

    fn editor() -> crate::desktop::WindowInfo {
        crate::desktop::WindowInfo {
            id: "draft".into(),
            title: "Multiline editor".into(),
            app: Some("Editor".into()),
            editable: Some(true),
            bounds: Some(Rect {
                x: -40,
                y: -10,
                width: 80,
                height: 60,
            }),
        }
    }

    #[tokio::test]
    async fn candidate_read_is_pixel_free_and_a_reused_id_needs_the_current_view_and_sample() {
        use crate::desktop::semantic::{
            EntryEvidence, SemanticNode, SemanticProvider, SnapshotLimits,
        };
        struct Tree(Instant);
        impl SemanticProvider for Tree {
            fn snapshot<'a>(
                &'a self,
                binding: crate::surface::SurfaceBindingRef,
                topology_revision: u64,
                _: &'a [String],
                _: SnapshotLimits,
            ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
                Box::pin(async move {
                    let button = |id, name: &str| SemanticNode {
                        id,
                        role: "button".into(),
                        parent: None,
                        name: Some(name.into()),
                        protected: false,
                        bounds: Some(Rect {
                            x: -25,
                            y: 3,
                            width: 12,
                            height: 6,
                        }),
                    };
                    Ok(SemanticSnapshot {
                        binding,
                        sampled_mono_us: self.0.elapsed().as_micros() as u64,
                        topology_revision,
                        window: WindowIdentity::from(&editor()),
                        nodes: vec![
                            SemanticNode {
                                protected: true,
                                ..button(1, "private")
                            },
                            SemanticNode {
                                parent: Some(1),
                                ..button(2, "Save child")
                            },
                            button(7, "Save"),
                            button(14, "Save as"),
                        ],
                        truncated: false,
                    })
                })
            }
            fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
                unreachable!()
            }
        }
        let (host, desktop) = test_host().await;
        desktop.set_active_window(Some(editor()));
        let ExternalReply::Registered(caps) =
            host.request(ExternalRequest::RegisterClient).await.unwrap()
        else {
            panic!("registration");
        };
        let access = host
            .control()
            .observation_access(caps.client_scope)
            .await
            .unwrap();
        // The desktop supplies focused-entry evidence for the initial image.
        // Only the subsequent semantic reads should traverse this tree.
        let host = host
            .with_desktop(Some(desktop.clone()))
            .with_semantic_provider(Arc::new(Tree(access.clock_origin)));
        let dispatcher = Dispatcher::new(&host);
        let image = dispatcher
            .dispatch(tool(1, "desktop_observe", json!({})))
            .await
            .unwrap();
        let meta: Value =
            serde_json::from_str(image["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let read = |name| {
            dispatcher.dispatch(tool(
                2,
                "desktop_observe",
                json!({
                    "include_image":false, "task_reference":name
                }),
            ))
        };
        let propose = |hint: Value, time: Value, id: u32| {
            dispatcher.dispatch(tool(3, "desktop_act", json!({
            "view_correlation":hint, "sampled_mono_us":time, "action":{"move":{"target":{"node":id}}}
        })))
        };
        let first = read("Save").await.unwrap();
        let data = &first["result"]["structuredContent"];
        let hint = data["view_correlation"].clone();
        assert!(hint.is_string());
        assert_eq!(hint, meta["view_correlation"]);
        assert_eq!(data["ambiguous"], true);
        assert_eq!(data["candidates"].as_array().unwrap().len(), 2);
        assert!(!first.to_string().contains("private"));
        let old = data["sampled_mono_us"].clone();
        assert_eq!(
            propose(hint.clone(), old.clone(), 14).await.unwrap()["error"]["code"],
            -32602
        );
        let second = read("Save as").await.unwrap();
        let data = &second["result"]["structuredContent"];
        assert_eq!(data["ambiguous"], false);
        assert_eq!(data["candidates"][0]["id"], 14);
        let sample = data["sampled_mono_us"].clone();
        for (link, time, id) in [
            (hint.clone(), old, 14),
            (json!(uuid::Uuid::new_v4()), sample.clone(), 14),
            (hint.clone(), sample.clone(), 7),
        ] {
            assert_eq!(
                propose(link, time, id).await.unwrap()["error"]["code"],
                -32602
            );
        }
        assert_eq!(desktop.observations().len(), 1);
        assert_eq!(host.jpeg_encodes(), 1);
        assert!(desktop.recorded().is_empty());
        let result = propose(hint, sample, 14).await.unwrap();
        assert_eq!(result["result"]["isError"], false, "{result}");
        assert_eq!(desktop.recorded().len(), 1);
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn retired_receipt_option_does_not_enable_approvals() {
        let (host, desktop) = test_host().await;
        desktop.set_active_window(Some(editor()));
        let dispatcher = Dispatcher::new(&host);
        let hello = dispatcher
            .dispatch(
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "capabilities":{"experimental":{"review_receipt_v1":true}}
                }}),
            )
            .await
            .unwrap();
        assert!(
            hello["result"]["capabilities"]
                .get("experimental")
                .is_none()
        );
        dispatcher
            .dispatch(tool(2, "desktop_observe", json!({})))
            .await
            .unwrap();
        for request in [
            tool(
                3,
                "desktop_act",
                json!({"request_id":"1","action":{"key":{"chord":["Enter"]}}}),
            ),
            tool(4, "session_status", json!({"get_result":"1"})),
        ] {
            let result = dispatcher.dispatch(request).await.unwrap();
            assert_eq!(result["result"]["isError"], false, "{result}");
            assert!(!contains_key(&result, "review_metadata"));
        }
        assert_eq!(desktop.recorded().len(), 1);
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn headless_enter_in_an_editable_window_dispatches_once() {
        use crate::models::routing::{RoutingConfig, build_models};
        let desktop = Arc::new(crate::desktop::FakeDesktop::new());
        desktop.set_active_window(Some(editor()));
        let control = control::start_control(
            control::ControlConfig::default(),
            desktop.clone(),
            Arc::new(crate::overlay::NoopOverlay::new()),
            None,
            build_models(&RoutingConfig::default()).unwrap(),
        )
        .await
        .unwrap();
        let host = LocalHost::new(control);
        let dispatcher = Dispatcher::new(&host);
        let result = dispatcher
            .dispatch(tool(
                1,
                "desktop_act",
                json!({
                    "action":{"key":{"chord":["Enter"]}}
                }),
            ))
            .await
            .unwrap();
        let receipt = &result["result"]["structuredContent"];
        assert_eq!(result["result"]["isError"], false, "{result}");
        assert!(receipt.get("review_metadata").is_none());
        assert_eq!(desktop.recorded().len(), 1);
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ocr_metadata_is_optional_and_travels_with_one_image_through_ipc() {
        let (host, _) = test_host().await;
        let mut frame = host.observe(Default::default(), None).await.unwrap();
        let budget = Arc::new(Semaphore::new(MAX_QUEUED_BASE64));
        let (meta, _, _) = encode_observation(frame.clone(), &budget).await.unwrap();
        assert!(meta.get("ocr").is_none());
        let rows = json!({
            "source": "ocr", "truncated": false,
            "rows": [{"text": "sample", "bounds": {"x":1,"y":2,"width":3,"height":4}}]
        });
        frame.ocr = Some(serde_json::from_value(rows.clone()).unwrap());
        let wire = rmp_serde::to_vec_named(&frame).unwrap();
        let (meta, image, _) = encode_observation(rmp_serde::from_slice(&wire).unwrap(), &budget)
            .await
            .unwrap();
        assert_eq!(meta["ocr"], rows);
        assert_eq!(STANDARD.decode(image).unwrap(), frame.image);
        assert!(!format!("{:?}", frame.ocr).contains("sample"));
    }

    #[tokio::test]
    async fn view_coordinate_action_and_get_result_dispatch_only_once() {
        let (host, desktop) = test_host().await;
        let dispatcher = Dispatcher::new(&host);
        let response = dispatcher
            .dispatch(tool(
                1,
                "desktop_observe",
                json!({
                    "roi":{"x":-15,"y":5,"width":30,"height":10},"max_size":[15,5]
                }),
            ))
            .await
            .unwrap();
        let meta: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let act = tool(
            2,
            "desktop_act",
            json!({
                "request_id":"1", "coordinates":{"view_normalized":meta["viewport"]["view_id"]},
                "action":{"move":{"target":{"point":{"x":0.0,"y":0.0}}}}, "post_action":"client_managed"
            }),
        );
        let applied = dispatcher.dispatch(act.clone()).await.unwrap();
        assert_eq!(applied["result"]["isError"], false, "{applied}");
        let next = dispatcher
            .dispatch(tool(4, "desktop_observe", json!({})))
            .await
            .unwrap();
        assert_eq!(next["result"]["isError"], false);
        assert_eq!(dispatcher.dispatch(act).await.unwrap(), applied);
        let lookup = dispatcher
            .dispatch(tool(3, "session_status", json!({"get_result":"1"})))
            .await
            .unwrap();
        assert_eq!(lookup["result"], applied["result"]);
        let recorded = desktop.recorded();
        let [crate::desktop::Primitive::Move { point }] = recorded.as_slice() else {
            panic!("{recorded:?}")
        };
        assert_eq!(
            point.to_pixel(desktop.observations()[0].bounds).unwrap(),
            (-15, 5)
        );
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn uncertain_workflow_returns_only_its_terminating_frame_once() {
        let (host, desktop) = test_host().await;
        desktop.set_active_window(Some(crate::desktop::WindowInfo {
            id: "editor".into(),
            app: Some("Editor".into()),
            title: String::new(),
            editable: None,
            bounds: Some(Rect {
                x: -40,
                y: -10,
                width: 80,
                height: 60,
            }),
        }));
        let dispatcher = Dispatcher::new(&host);
        dispatcher
            .dispatch(tool(1, "desktop_observe", json!({})))
            .await
            .unwrap();
        let args = json!({
            "request_id":"1","workflow":{"steps":[
                {"wait":{"ms":0}},
                {"click":{"target":{"point":{"x":0.25,"y":0.5}},"button":"left","count":1}},
                {"type_text":{"text":"tail"}}
            ], "checkpoints":[1]}, "return_observation":true
        });
        let result = dispatcher
            .dispatch(tool(2, "desktop_act", args.clone()))
            .await
            .unwrap();
        let data: Value = serde_json::from_str(
            result["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("{result}")),
        )
        .unwrap();
        assert_eq!(data["outcome"]["status"], "aborted", "{data}");
        assert_eq!(data["outcome"]["completed_steps"], 2, "{data}");
        assert_eq!(
            result["result"]["content"].as_array().unwrap().len(),
            2,
            "{data}"
        );
        let frames = desktop.observations();
        let terminal = frames.last().unwrap();
        assert_eq!(
            data["observation"]["observation_id"], terminal.observation_id,
            "{data}"
        );
        assert!(terminal.pointer.unwrap().point.x > 0.2);
        assert!(data.get("checkpoints").is_none());
        let retry = dispatcher
            .dispatch(tool(3, "desktop_act", args))
            .await
            .unwrap();
        assert_eq!(retry["result"]["content"].as_array().unwrap().len(), 1);
        assert_eq!(desktop.observations().len(), frames.len());
        assert_eq!(desktop.recorded().len(), 1);
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn first_point_click_owns_its_post_frame_in_both_modes() {
        for mode in ["automatic", "client_managed"] {
            let (host, desktop) = test_host().await;
            let dispatcher = Dispatcher::new(&host);
            let reply = dispatcher.dispatch(tool(1, "desktop_act", json!({
                "action":{"click":{"target":{"point":{"x":0.25,"y":0.5}},"button":"left","count":1}},
                "return_observation":true,"post_action":mode
            }))).await.unwrap();
            assert_eq!(reply["result"]["content"][1]["type"], "image", "{reply}");
            let data: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            let id = data["observation"]["observation_id"].as_u64().unwrap();
            assert_eq!(desktop.observations().len(), 2);
            assert_eq!(host.status().await.unwrap().observation_id, Some(id));
            let session = dispatcher.current(Scope::Legacy).await.unwrap();
            assert_eq!(session.views.lock().unwrap().last.as_ref().unwrap().id, id);
            let ExternalReply::Registered(other) =
                host.request(ExternalRequest::RegisterClient).await.unwrap()
            else {
                panic!()
            };
            assert!(
                host.control()
                    .delivered_view(other.client_scope, id, None)
                    .await
                    .is_err()
            );
            dispatcher.retire().await;
            host.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn semantic_selectors_reject_before_ipc_and_unsupported_reads_preserve_the_crop() {
        struct NoRequests;
        impl DaemonIpc for NoRequests {
            fn request(
                &self,
                _: crate::daemon::IpcRequest,
            ) -> futures::future::BoxFuture<'_, io::Result<crate::daemon::IpcResponse>>
            {
                panic!("invalid selector reached the daemon")
            }
        }
        let ipc = IpcHost::new(Arc::new(NoRequests));
        let roi = json!({"x":-10,"y":0,"width":20,"height":20});
        for mut args in [
            json!({"roi":roi}),
            json!({"max_size":[10,10]}),
            json!({"monitor_id":"left"}),
            json!({"since_observation_id":1}),
        ] {
            args["include_image"] = false.into();
            let reply = Dispatcher::new(&ipc)
                .dispatch(tool(1, "desktop_observe", args))
                .await
                .unwrap();
            assert_eq!(reply["error"]["code"], -32602);
        }
        let (host, driver) = test_host().await;
        let dispatcher = Dispatcher::new(&host);
        let status = dispatcher
            .dispatch(tool(1, "session_status", json!({})))
            .await
            .unwrap();
        let ops = &status["result"]["structuredContent"]["host_capabilities"]["operations"];
        assert!(ops["semantic_only"].is_boolean());
        let image = dispatcher
            .dispatch(tool(2, "desktop_observe", json!({"roi":roi})))
            .await
            .unwrap();
        let meta: Value =
            serde_json::from_str(image["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["viewport"]["delivered_raster"], json!([20, 20]));
        if ops["semantic_only"] == false {
            let result = dispatcher
                .dispatch(tool(3, "desktop_observe", json!({"include_image": false})))
                .await
                .unwrap();
            assert_eq!(result["error"]["code"], -32000);
        }
        let act = dispatcher.dispatch(tool(4, "desktop_act", json!({
            "action":{"move":{"target":{"point":{"x":0.1,"y":0.1}}}}, "return_observation":true
        }))).await.unwrap();
        assert_eq!(act["error"]["code"], -32602);
        let guidance = act["error"]["message"].as_str().unwrap();
        assert!(guidance.contains("desktop_observe without roi"));
        assert!(guidance.contains("omit return_observation"));
        assert!(guidance.contains("desktop_observe with roi"));
        let workflow = dispatcher
            .dispatch(tool(
                5,
                "desktop_act",
                json!({
                    "workflow":{"steps":[{"move":{"target":{"point":{"x":0.1,"y":0.1}}}}]},
                    "request_id":"5","return_observation":false
                }),
            ))
            .await
            .unwrap();
        assert_eq!(workflow["error"]["code"], -32602);
        let guidance = workflow["error"]["message"].as_str().unwrap();
        assert!(guidance.contains("desktop_observe without roi"));
        assert!(guidance.contains("Another crop"));
        assert_eq!(driver.observations().len(), 1);
        assert!(driver.recorded().is_empty());
        dispatcher.retire().await;
        host.stop().await.unwrap();
    }

    #[tokio::test]
    async fn disconnect_cancels_a_live_hold_without_draining_replies() {
        struct FailingReader;
        impl io::AsyncRead for FailingReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
            }
        }
        for (read_error, broken_writer) in [(false, false), (true, false), (false, true)] {
            let (host, driver) = test_host().await;
            let (mut input, reader) = io::duplex(8192);
            let reader: Box<dyn io::AsyncRead + Send + Unpin> = if read_error {
                Box::new(io::AsyncReadExt::chain(reader, FailingReader))
            } else {
                Box::new(reader)
            };
            let (writer, output) = io::duplex(8192);
            let task = tokio::spawn(serve_rw(
                host.control().clone(),
                BufReader::new(reader),
                writer,
            ));
            let mut replies = BufReader::new(output).lines();
            for call in [
                tool(
                    1,
                    "desktop_act",
                    json!({"action":{"begin_turn":{}}, "request_id":"1"}),
                ),
                tool(2, "desktop_observe", json!({})),
            ] {
                write_response(&mut input, call, None).await.unwrap();
                let reply = replies.next_line().await.unwrap().unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&reply).unwrap()["result"]["isError"],
                    false
                );
            }
            write_response(&mut input, tool(3, "desktop_act", json!({
                "request_id":"2", "action":{"hold":{"duration_ms":10000,"inputs":{"keys":{"keys":["a"]}}}}
            })), None).await.unwrap();
            timeout(Duration::from_millis(500), async {
                while driver.held_keys().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let disconnected = Instant::now();
            if broken_writer {
                drop(replies);
                write_response(
                    &mut input,
                    tool(4, "session_status", json!({"get_result":"2"})),
                    None,
                )
                .await
                .unwrap();
            } else {
                input.shutdown().await.unwrap();
            }
            tokio::time::timeout_at(disconnected + control::STOP_DEADLINE, async {
                while !driver.held_keys().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("disconnect must release the live Hold");
            let result = timeout(Duration::from_millis(250), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.is_err(), read_error || broken_writer);
            assert!(driver.held_keys().is_empty());
            assert_eq!(host.status().await.unwrap().state, SessionState::Paused);
            host.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn lookup_and_release_pass_an_unfinished_hold_on_the_same_pipe() {
        use tokio::time::{Duration, timeout};

        let (host, driver) = test_host().await;
        let (client, server) = io::duplex(8192);
        let (read, write) = io::split(server);
        let task = tokio::spawn(serve_rw(
            host.control().clone(),
            BufReader::new(read),
            write,
        ));
        let (read, mut write) = io::split(client);
        let mut lines = BufReader::new(read).lines();
        let command = Duration::from_millis(500);
        let read = async |lines: &mut io::Lines<BufReader<io::ReadHalf<io::DuplexStream>>>,
                          budget| {
            let line = timeout(budget, lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        write_response(
            &mut write,
            tool(
                1,
                "desktop_act",
                json!({"action":{"begin_turn":{}}, "request_id":"1"}),
            ),
            None,
        )
        .await
        .unwrap();
        let begin = read(&mut lines, command).await;
        assert!(
            begin["result"]["structuredContent"]["state"]["begun"].is_object(),
            "{begin}"
        );
        write_response(&mut write, tool(2, "desktop_observe", json!({})), None)
            .await
            .unwrap();
        // Capture has three bounded protection probes before the Hold starts.
        let image = read(&mut lines, Duration::from_secs(2)).await;
        assert_eq!(image["result"]["isError"], false);
        write_response(&mut write, tool(3, "desktop_act", json!({
            "request_id":"2", "action":{"hold":{"duration_ms":10000,"inputs":{"keys":{"keys":["a"]}}}}
        })), None).await.unwrap();
        timeout(Duration::from_millis(500), async {
            while driver.held_keys().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        write_response(
            &mut write,
            tool(4, "session_status", json!({"get_result":"2"})),
            None,
        )
        .await
        .unwrap();
        let state = read(&mut lines, command).await;
        assert_eq!(state["id"], 4, "{state}");
        let step = &state["result"]["structuredContent"]["state"]["in_flight"];
        assert!(step["proposal_id"].is_string(), "{state}");
        write_response(
            &mut write,
            tool(
                5,
                "desktop_act",
                json!({
                    "request_id":"3","action":{"release":{"step":step}}
                }),
            ),
            None,
        )
        .await
        .unwrap();
        let release = read(&mut lines, command).await;
        assert_eq!(
            release["result"]["structuredContent"]["state"], "completed",
            "{release}"
        );
        assert_eq!(read(&mut lines, command).await["id"], 3);
        assert!(driver.held_keys().is_empty());
        write.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
        host.stop().await.unwrap();
    }

    fn contains_key(value: &Value, needle: &str) -> bool {
        match value {
            Value::Object(map) => {
                map.contains_key(needle) || map.values().any(|entry| contains_key(entry, needle))
            }
            Value::Array(items) => items.iter().any(|entry| contains_key(entry, needle)),
            _ => false,
        }
    }

    #[test]
    fn immediate_and_timed_blocks_share_strict_step_fields() {
        let steps = json!([{"type_text":{"text":"first"}},{"wait":{"ms":10}}]);
        let timed = json!({"steps":steps, "timing":[
            {"expiry_ms":60}, {"offset_ms":40, "expiry_ms":80}
        ]});
        assert!(act_params(json!({"update":{"block":steps}})).is_ok());
        assert!(act_params(json!({"update":{"block":timed}})).is_ok());
        let invalid = json!([{"move":{"target":{"point":{"x":0.2,"y":0.4,"unknown":1}}}}]);
        assert!(act_params(json!({"update":{"block":invalid}})).is_err());
        assert!(
            act_params(json!({"update":{"block":{
                "steps":invalid, "timing":[{"expiry_ms":60}]
            }}}))
            .is_err()
        );
    }

    #[tokio::test]
    async fn every_advertised_action_example_parses() {
        let (host, _) = test_host().await;
        let dispatcher = Dispatcher::new(&host);
        for scope in [Scope::Legacy, Scope::Stateless(None)] {
            let list = dispatcher
                .method("tools/list", json!({}), scope)
                .await
                .unwrap();
            let act = &list.value["tools"][1];
            assert_eq!(act["name"], "desktop_act");
            let examples = act["inputSchema"]["examples"].as_array().unwrap();
            assert!(!examples.is_empty());
            for example in examples {
                let mut call = tool(1, "desktop_act", example.clone());
                if matches!(scope, Scope::Stateless(_)) {
                    call["params"]["_meta"] = json!({
                        "io.modelcontextprotocol/protocolVersion":"2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities":{}
                    });
                }
                let selected = Protocol::default().select(&mut call).unwrap();
                assert_eq!(
                    selected.handle().is_some(),
                    matches!(scope, Scope::Stateless(_))
                );
                act_params(call["params"]["arguments"].take())
                    .unwrap_or_else(|error| panic!("{example}: {error}"));
            }
        }
        host.stop().await.unwrap();
        let actions = &tools()[1]["inputSchema"]["properties"]["action"]["properties"];
        let duration = &actions["hold"]["properties"]["duration_ms"];
        assert_eq!(duration["minimum"], 1);
        assert_eq!(duration["maximum"], 10_000);
        assert!(actions.get("renew_hold").is_none());
    }

    #[test]
    fn tool_schemas_require_one_submission_and_keep_action_wire_compatibility() {
        let list = tools();
        assert!(contains_key(list, "oneOf"));
        assert_eq!(list[1]["inputSchema"]["oneOf"].as_array().unwrap().len(), 3);
        let act = list
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "desktop_act")
            .unwrap();
        let action = &act["inputSchema"]["properties"]["action"];
        assert_eq!(action["type"], "object");
        let props = action["properties"].as_object().unwrap();
        for key in [
            "text", "key", "click", "move", "drag", "scroll", "inspect", "wait", "circle", "box",
            "arrow", "label",
        ] {
            assert!(props.contains_key(key), "missing action schema key {key}");
        }
        assert_eq!(props["click"]["properties"]["button"]["type"], "string");
        assert!(
            params::<Act>(json!({
                "action": {
                    "click": {
                        "target": {"point": {"x": 0.5, "y": 0.5}},
                        "button": "left",
                        "count": 1
                    }
                }
            }))
            .is_ok()
        );
        assert!(
            params::<Act>(json!({
                "action": {
                    "circle": {"center": {"x": 0.25, "y": 0.25}, "radius_px": 10.0}
                }
            }))
            .is_ok()
        );
        assert!(params::<Act>(json!({"action": "stop"})).is_ok());
        assert!(params::<Act>(json!({"action": "clear"})).is_ok());
    }

    #[test]
    fn capture_arguments_preserve_monitor_and_resolution() {
        let capture = capture_params(json!({"monitor_id":"right", "max_size":[640, 360]})).unwrap();
        assert_eq!(capture.monitor_id.as_deref(), Some("right"));
        assert_eq!(capture.max_size, Some((640, 360)));
    }

    #[test]
    fn semantic_update_accepts_the_frozen_wire_format_and_rejects_a_remote_confirmation() {
        let update = json!({"semantic_action":{
            "intent":"focus_window", "target":"Notes", "expected_effect":"Notes has focus"
        }});
        let args: Act = params(json!({"update":update})).unwrap();
        assert!(
            matches!(args.update, Some(Update::SemanticAction { target, .. }) if target == "Notes")
        );
        assert!(params::<Act>(json!({"update":update, "confirm":true})).is_err());
    }
}

#[tokio::test]
async fn retiring_an_aborted_image_keeps_the_error_and_receipt() {
    let budget = Arc::new(Semaphore::new(10));
    let data = json!({"status":"block","outcome":{"status":"aborted","completed_steps":1,"planned_steps":2}});
    let mut output = Outbound {
        rpc: None,
        value: json!({"id":4,"jsonrpc":"2.0","result":image_content(&data, ["jpeg".to_owned()], true)}),
        image: Some(ImageReply::Mutation {
            data: data.clone(),
            failed: true,
            terminal: None,
            _bytes: vec![budget.clone().acquire_many_owned(10).await.unwrap()],
        }),
    };
    output.retire_image();
    assert_eq!(output.value["result"]["isError"], true);
    assert_eq!(
        output.value["result"]["structuredContent"]["outcome"],
        data["outcome"]
    );
    assert!(!output.value.to_string().contains("jpeg"));
    assert_eq!(budget.available_permits(), 10);
}

#[tokio::test]
async fn only_a_flushed_terminal_image_moves_the_client_baseline() {
    let (host, _) = crate::host::local::test_host().await;
    let budget = Arc::new(Semaphore::new(MAX_QUEUED_BASE64));
    let client = ClientSession::new(&host, String::new(), budget.clone());
    let terminal = host.observe(Default::default(), None).await.unwrap();
    let id = terminal.observation_id;
    for retired in [true, false] {
        let mut output = client
            .mutation_images(
                json!({"status":"block"}),
                false,
                Vec::new(),
                Some(terminal.clone()),
                true,
                false,
            )
            .await;
        output.value = json!({"jsonrpc":"2.0","id":1,"result":output.value});
        assert!(client.views.lock().unwrap().last.is_none());
        if retired {
            output.retire_image();
        }
        let (wire, _) = write_response(Vec::new(), output, None).await.unwrap();
        let reply: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(
            reply["result"]["content"].as_array().unwrap().len(),
            if retired { 1 } else { 2 }
        );
        assert_eq!(
            client.views.lock().unwrap().last.as_ref().map(|v| v.id),
            (!retired).then_some(id)
        );
        assert_eq!(budget.available_permits(), MAX_QUEUED_BASE64);
    }
}
