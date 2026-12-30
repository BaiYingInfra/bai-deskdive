//! Bounded requests share admission, usage settlement and record framing.
//! HTTP brains also share one transcript, tool and retry lifecycle.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use futures::{FutureExt, StreamExt};
use reqwest::RequestBuilder;
use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::{Instant, sleep_until, timeout_at};

use super::{
    ExchangeContext, ExchangeSnapshot, FrameDelivery, FramePacer, FrameView, LiveContext,
    ResponseBinding,
    usage::{Billing, gemini_usage},
};
use crate::{
    config::{EpochSnapshot, ProviderCacheConfig},
    context::{
        Privacy,
        replay::{ReplaySpan, check_objective, overflow, tokens},
    },
    control::{ResultMsg, TaskKind, Update},
    models::{
        AtomicOutputState, Brain, BrainEvent, BrainInput, BrainVisual, CapabilityRole,
        ContextCapabilities, Ctx, FINISH_TOOL_NAME, FinishKind, Input, ModelError, Output,
        OutputState, ProfileConfig, StructuredTools, UsageOrigin,
        brain::{
            MotorMode, Usage, UsageMeter, Vision, anthropic,
            chat::Call,
            history::{
                EpochRotationReason, HttpEpoch, SessionMemory, declarations_for_mode, guard_output,
                load_memory,
            },
            ollama,
            tools::{self, Scene},
            trace,
            transport::{
                AttemptError, Events, Records, Recovery, Transport, invalid_response, output,
            },
        },
    },
};

pub(in crate::models) enum Reports<'a> {
    Cumulative(Option<&'a UsageMeter>),
    Gateway(Option<&'a UsageMeter>),
}

pub(in crate::models) fn request_timeout(billing: &Billing, profile_secs: Option<u64>) -> Duration {
    Duration::from_secs(
        billing
            .route()
            .map(|r| r.timeout_secs)
            .or(profile_secs)
            .unwrap_or(60),
    )
}

/// One reservation per upstream dispatch. The lock outlives settlement,
/// including cancellation after a partial cumulative report.
pub(crate) struct AttemptGuard<'a> {
    pub(crate) deadline: Instant,
    billing: &'a Billing,
    _permit: Option<MutexGuard<'a, ()>>,
    origin: UsageOrigin,
    meter: Option<&'a UsageMeter>,
    report: Value,
    anthropic: bool,
    gateway: bool,
}

impl<'a> AttemptGuard<'a> {
    pub(crate) async fn start(
        ctx: &Ctx,
        billing: &'a Billing,
        timeout_secs: Option<u64>,
        origin: UsageOrigin,
    ) -> Result<Self, ModelError> {
        let deadline = Instant::now()
            .checked_add(request_timeout(billing, timeout_secs))
            .unwrap_or(ctx.deadline)
            .min(ctx.deadline);
        let permit = tokio::select! {
            biased;
            _ = ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled),
            result = timeout_at(deadline, billing.reserve_http()) =>
                result.map_err(|_| ModelError::DeadlineExceeded)??,
        };
        ctx.check_budget()?;
        if Instant::now() >= deadline {
            return Err(ModelError::DeadlineExceeded);
        }
        let origin = if billing
            .route()
            .is_some_and(|r| r.role != CapabilityRole::Brain)
        {
            UsageOrigin::Auxiliary
        } else {
            origin
        };
        Ok(Self {
            deadline,
            billing,
            _permit: permit,
            origin,
            meter: None,
            report: Value::Null,
            anthropic: false,
            gateway: false,
        })
    }

    /// Inspect a decoded record without consuming or rewriting its wire bytes.
    pub(crate) fn observe(&mut self, event: &Value) {
        if self.gateway {
            self.billing.gateway_usage(self.meter, event);
        } else if event["usageMetadata"].is_object() {
            self.report = gemini_usage(&event["usageMetadata"]);
        } else if event.get("eval_count").is_some() || event.get("prompt_eval_count").is_some() {
            self.report = ollama::usage(event);
        } else if event.pointer("/message/usage").is_some()
            || self.anthropic
            || event["type"] == "message_delta"
            || event["type"] == "message"
        {
            self.anthropic = true;
            anthropic::read_usage(&mut self.report, event);
        } else if event["response"]["usage"].is_object() {
            anthropic::read_usage(&mut self.report, &event["response"]);
        } else if event["usage"].is_object() {
            anthropic::read_usage(&mut self.report, event);
        }
    }
}

impl Drop for AttemptGuard<'_> {
    fn drop(&mut self) {
        if self.gateway {
            return;
        }
        let known = if self.origin == UsageOrigin::RelayBrain {
            let r = &self.report;
            (r["input_tokens"].is_u64() && r["output_tokens"].is_u64())
                || (r["prompt_tokens"].is_u64() && r["completion_tokens"].is_u64())
        } else {
            super::usage::reported(&self.report)
        };
        if known && self.anthropic {
            anthropic::usage(&mut self.report);
        }
        if known && let Some(meter) = self.meter {
            meter.record(&self.report);
        }
        if self.billing.route().is_none() {
            return;
        }
        let usage = known.then(|| {
            let counts = UsageMeter::default();
            counts.record(&self.report);
            counts.snapshot()
        });
        self.billing.settle_attempt(usage.as_ref(), self.origin);
    }
}

pub(in crate::models) struct BoundedWire<'a> {
    records: Records,
    attempt: AttemptGuard<'a>,
}

impl<'a> BoundedWire<'a> {
    pub(in crate::models) async fn start(
        ctx: &Ctx,
        billing: &'a Billing,
        timeout_secs: Option<u64>,
        reports: Reports<'a>,
        request: impl FnOnce() -> RequestBuilder,
    ) -> Result<Self, AttemptError> {
        Self::start_checked(ctx, billing, timeout_secs, reports, |_| {
            Ok(Records::attempt(request()))
        })
        .await
    }

    async fn start_checked<F: Future<Output = Result<Records, AttemptError>>>(
        ctx: &Ctx,
        billing: &'a Billing,
        timeout_secs: Option<u64>,
        reports: Reports<'a>,
        dispatch: impl FnOnce(Instant) -> Result<F, ModelError>,
    ) -> Result<Self, AttemptError> {
        let mut attempt =
            AttemptGuard::start(ctx, billing, timeout_secs, UsageOrigin::NativeBrain).await?;
        attempt.gateway = matches!(reports, Reports::Gateway(_));
        attempt.meter = match reports {
            Reports::Gateway(m) | Reports::Cumulative(m) => m,
        };
        let pending = dispatch(attempt.deadline)?;
        trace::http_request();
        let records = timeout_at(attempt.deadline, pending)
            .await
            .map_err(|_| ModelError::DeadlineExceeded)??;
        Ok(Self { records, attempt })
    }

    pub(in crate::models) async fn next(&mut self) -> Result<Option<Value>, AttemptError> {
        let event = timeout_at(self.attempt.deadline, self.records.next_attempt())
            .await
            .map_err(|_| ModelError::DeadlineExceeded)??;
        if let Some(event) = &event {
            self.attempt.observe(event);
        }
        Ok(event)
    }
}

pub(in crate::models) struct Assistant {
    pub text: String,
    pub calls: Vec<Call>,
    pub items: Vec<Value>,
}

pub(in crate::models) fn terminal(
    kind: Option<FinishKind>,
    completed: bool,
    calls: bool,
) -> FinishKind {
    if let Some(reason) = kind {
        return reason;
    }
    if !completed {
        FinishKind::Incomplete
    } else if calls {
        FinishKind::ToolCalls
    } else {
        FinishKind::Complete
    }
}

pub(in crate::models) trait Codec: Clone + Send + Sync + 'static {
    type Reply: Default + Send;
    const CHAT: bool = false;
    fn drain_usage(&self) -> bool {
        true
    }

    fn thinking(&self) -> u32 {
        0
    }
    fn finish_kind(reply: &Self::Reply, completed: bool, done: bool) -> FinishKind;
    fn user(&self, text: &str) -> Value;
    fn assistant_text(&self, text: &str) -> Value {
        json!({"role":"assistant","content":text})
    }
    fn attach_image(
        &self,
        turn: &mut Vec<Value>,
        data: &str,
        detail: &str,
    ) -> Result<(), ModelError>;
    fn answer(&self, call: &Call, result: &Value) -> Value;
    fn answers(&self, items: Vec<Value>) -> Vec<Value> {
        items
    }
    fn point_request(
        &self,
        _cfg: &Settings,
        _turn_items: &[Value],
        _images: &[String],
    ) -> Option<RequestBuilder> {
        None
    }
    fn request(
        &self,
        config: &Settings,
        tools: Vec<Value>,
        epoch: &HttpEpoch,
        messages: Vec<Value>,
        output: Option<u32>,
    ) -> Result<RequestBuilder, ModelError>;
    fn absorb(&self, reply: &mut Self::Reply, record: Value) -> Result<bool, AttemptError>;
    fn text(reply: &Self::Reply) -> &str;
    /// Only accumulated call identity and arguments advance streamed tool output.
    fn tool_bytes(_reply: &Self::Reply) -> usize {
        0
    }
    fn reasoning_bytes(_reply: &Self::Reply) -> usize {
        0
    }
    fn finish(
        &self,
        reply: Self::Reply,
        completed: bool,
        done: bool,
    ) -> Result<Assistant, ModelError>;
}

#[derive(Clone)]
pub(in crate::models) struct Settings {
    pub transport: Transport,
    pub model: Option<String>,
    pub motor: MotorMode,
    pub cache: ProviderCacheConfig,
    pub cached_prefix: bool,
    capabilities: ContextCapabilities,
    stream_sentences: bool,
    pub vision: Vision,
    timeout_secs: Option<u64>,
    tools: bool,
    blocks: bool,
    still: bool,
    billing: Billing,
    usage: UsageMeter,
}

type Sessions = Mutex<HashMap<String, Arc<Mutex<Transcript>>>>;

#[derive(Clone)]
pub(in crate::models) struct Client<C> {
    config: Settings,
    codec: C,
    sessions: Arc<Sessions>,
}

#[derive(Default)]
struct Transcript {
    admission: Option<(crate::surface::SurfaceBindingRef, Privacy)>,
    epoch: HttpEpoch,
    projection: Option<Arc<EpochSnapshot>>,
    heard_revision: u64,
    prefix_revision: u64,
    schema_streak: usize,
    replay: Replay,
    still: bool,
    response: Option<ResponseBinding>,
    pending: Vec<(Call, Update)>,
    results: Vec<ResultMsg>,
    frame_sequence: u64,
    scene: Scene,
    task_finished: bool,
    seq: u64,
    generation: Option<u64>,
}

/// One encoded JSON object up to the open message array. Items end in a
/// comma so a complete tool exchange can be appended or rolled back by offset.
#[derive(Default)]
struct Replay {
    template: Option<RequestBuilder>,
    output: Option<u32>,
    prefix_tokens: usize,
    bytes: Vec<u8>,
    start: usize,
    committed: usize,
    batch_start: usize,
}

fn encode_items(bytes: &mut Vec<u8>, items: &[Value]) {
    for item in items {
        serde_json::to_writer(&mut *bytes, item).expect("JSON value");
        bytes.push(b',');
    }
}

impl Replay {
    fn new<C: Codec>(
        cfg: &Settings,
        codec: &C,
        epoch: &mut HttpEpoch,
        output: Option<u32>,
    ) -> Result<Self, ModelError> {
        let tools = if cfg.tools {
            declarations_for_mode(cfg.motor, epoch.mode(), cfg.blocks, cfg.still)
        } else {
            Vec::new()
        };
        let mut prefix = Vec::new();
        for text in epoch.render_prefix(cfg.cached_prefix)? {
            prefix.push(codec.user(&text));
        }

        // Let the codec validate the endpoint and construct its envelope once
        // per epoch. Only the top-level message array grows between requests.
        let (client, request) = codec
            .request(cfg, tools, epoch, prefix, output)?
            .build_split();
        let mut request = request.map_err(|_| invalid_response())?;
        let body = request.body_mut().take().ok_or_else(invalid_response)?;
        let mut fields: serde_json::Map<String, Value> =
            serde_json::from_slice(body.as_bytes().ok_or_else(invalid_response)?)
                .map_err(|_| invalid_response())?;
        if C::CHAT && !cfg.tools {
            fields.remove("tools");
        }
        let (key, items) = ["messages", "input", "contents"]
            .into_iter()
            .find_map(|key| fields.remove(key).map(|items| (key, items)))
            .ok_or_else(invalid_response)?;
        let mut bytes = serde_json::to_vec(&fields).expect("JSON object");
        bytes.pop(); // closing brace
        if !fields.is_empty() {
            bytes.push(b',');
        }
        serde_json::to_writer(&mut bytes, key).expect("message array key");
        bytes.extend_from_slice(b":[");
        encode_items(&mut bytes, items.as_array().ok_or_else(invalid_response)?);
        Ok(Self {
            template: Some(RequestBuilder::from_parts(client, request)),
            output,
            prefix_tokens: tokens(&bytes),
            start: bytes.len(),
            committed: bytes.len(),
            batch_start: bytes.len(),
            bytes,
        })
    }

    // A changed output limit replaces only the envelope. Keep each exact
    // item, including an outstanding signed call, at its original offset.
    fn carry(&mut self, prior: &Replay, offset: usize) {
        self.bytes.extend_from_slice(&prior.bytes[offset..]);
        self.committed += prior.committed.saturating_sub(offset);
        self.batch_start += prior.batch_start.saturating_sub(offset);
    }

    #[cfg(test)]
    fn committed_bytes(&self) -> usize {
        self.committed - self.start
    }
}

fn image_tokens((width, height): (u32, u32)) -> usize {
    // Charge delivered patches, independently of JPEG compressibility.
    32usize
        .saturating_add((width.div_ceil(32) as usize).saturating_mul(height.div_ceil(32) as usize))
}

fn temporal_policy(cfg: &Settings, pressure: bool) -> Option<(usize, u32)> {
    if !cfg.transport.is_direct_http_loopback() {
        return None;
    }
    let (count, edge) = match cfg.capabilities.window_tokens.map(|n| n.get()) {
        Some(0..=8192) => return None,
        Some(8193..=16384) => (1, 256),
        Some(16385..=65535) => (2, 384),
        _ => (3, 384),
    };
    let edge = if pressure && edge == 384 { 192 } else { edge };
    Some((count, edge.min(cfg.vision.vision_max_edge)))
}

const SEQUENCE_HINT: &str = "\nScreen sequence in time order. Only the last image is current.";

// Earlier frames are transient motion evidence. Only the newest clean frame
// can advance the action scene or receive an inference acknowledgement.
#[derive(Default)]
struct Screens {
    latest: Option<(crate::desktop::Observation, u64, Option<ExchangeSnapshot>)>,
    previous: VecDeque<String>,
}

impl Screens {
    async fn push(
        &mut self,
        frame: crate::desktop::Observation,
        revision: u64,
        owner: Option<ExchangeSnapshot>,
        edge: Option<(usize, u32)>,
    ) -> Result<(), ModelError> {
        if owner.as_ref().is_some_and(|s| {
            !s.admitted() || !s.handover.privacy.admits_frame(frame.observation_id)
        }) {
            *self = Self::default();
            return Err(ModelError::Cancelled);
        }
        if let Some((prior, _, captured)) = self.latest.take() {
            if prior.bounds != frame.bounds
                || prior.monitors != frame.monitors
                || captured.as_ref().map(|s| &s.response) != owner.as_ref().map(|s| &s.response)
                || captured
                    .as_ref()
                    .zip(owner.as_ref())
                    .is_some_and(|(old, new)| !old.same_admission(new))
            {
                self.previous.clear();
            } else if let Some((count, edge)) = edge
                && prior.frame != frame.frame
            {
                while self.previous.len() >= count {
                    self.previous.pop_front();
                }
                let jpeg = crate::models::brain::media::jpeg(prior.frame, edge).await?;
                if captured.as_ref().is_some_and(|s| !s.admitted()) {
                    self.previous.clear();
                    return Err(ModelError::Cancelled);
                }
                self.previous.push_back(jpeg);
            }
        }
        self.latest = Some((frame, revision, owner));
        Ok(())
    }
}

/// Only items enter replay. Each attempt attaches the live frame to a fresh payload.
struct Turn<'a> {
    items: Vec<Value>,
    images: Vec<String>,
    image_cost: usize,
    thumbnail_edge: u32,
    scene: Scene,
    live: Option<String>,
    owner: Option<(&'a ExchangeContext, ExchangeSnapshot)>,
    offered: Option<FrameDelivery>,
}

// The cell belongs to exactly one wire attempt under the supplied ResponseBinding.
// Drop also handles cancellation while an event is waiting for queue capacity.
struct Publication {
    state: AtomicOutputState,
    attempt_id: usize,
    visible: usize,
    ends: Vec<usize>,
}

impl Publication {
    fn draft(&self) -> bool {
        self.state.load() == OutputState::Draft
    }

    fn commit(&self) -> Result<(), ModelError> {
        if self.draft()
            && !self
                .state
                .transition(OutputState::Draft, OutputState::OutputCommitted)
        {
            return Err(ModelError::Cancelled);
        }
        Ok(())
    }

    async fn release(&mut self, text: &str, events: &Events<BrainEvent>) -> Result<(), ModelError> {
        self.commit()?;
        for end in self.ends.drain(..) {
            events
                .emit(BrainEvent::TextDelta(text[self.visible..end].into()))
                .await?;
            self.visible = end;
        }
        Ok(())
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        let _ = self
            .state
            .transition(self.state.load(), OutputState::Aborted);
    }
}

fn sentence_ready(text: &str) -> bool {
    for (index, c) in text.char_indices() {
        match c {
            '<' | '`' | '[' | '{' | '*' => return false,
            '.' if text[index + 1..].starts_with(char::is_alphanumeric) => continue,
            '.' | '\u{21}' | '?' | '。' | '！' | '？' => return true,
            _ => {}
        }
    }
    false
}

struct ResponseWatch<'a> {
    turn: &'a Turn<'a>,
    epoch: &'a HttpEpoch,
    events: &'a Events<BrainEvent>,
    local_stall: bool,
    since: Instant,
    streaming: bool,
    wait_reported: bool,
}

impl ResponseWatch<'_> {
    async fn wait<T>(
        &mut self,
        deadline: Instant,
        pending: impl Future<Output = Result<T, AttemptError>>,
    ) -> Result<T, AttemptError> {
        const WAIT_CUE: Duration = Duration::from_secs(2);
        const LOCAL_STALL: Duration = Duration::from_secs(8);
        // First polled at dispatch, after admission. Headers do not count as progress.
        let since = self.since;
        // The same read owns partial SSE lines until it yields a whole record.
        tokio::pin!(pending);
        // The profile deadline wins when the task wakes after both timers.
        if !self.wait_reported && since + WAIT_CUE < deadline {
            tokio::select! {
                biased;
                _ = sleep_until(since + WAIT_CUE) => {}
                result = &mut pending => return result,
            }
            self.wait_reported = true;
            let elapsed_ms = since.elapsed().as_millis() as u64;
            tracing::warn!(elapsed_ms, "waiting_on_model");
            self.turn.check_response(self.epoch)?;
            self.events
                .emit(BrainEvent::WaitingOnModel { elapsed_ms })
                .await?;
        }
        tokio::select! {
            biased;
            _ = sleep_until(since + LOCAL_STALL), if self.local_stall && self.streaming && since + LOCAL_STALL < deadline =>
                Err(ModelError::NoProgress("model_stalled".into()).into()),
            result = &mut pending => result,
        }
    }
}

// Owner learns the installed HTTP epoch through EpochStarted. This can update
// the opening binding while the same response is streaming.
fn same_response(expected: &ResponseBinding, current: &ResponseBinding, epoch: &HttpEpoch) -> bool {
    let mut installed = expected.exchange;
    installed.connection_id = epoch.id().connection_id;
    installed.prompt_epoch = epoch.id().prompt_epoch;
    expected.origin == current.origin
        && (current.exchange == expected.exchange || current.exchange == installed)
}

impl Turn<'_> {
    fn current(&self, epoch: &HttpEpoch) -> Result<Option<ExchangeSnapshot>, ModelError> {
        let Some((owner, expected)) = &self.owner else {
            return Ok(None);
        };
        let current = owner
            .latest()
            .filter(|s| {
                s.same_admission(expected)
                    && s.heard_revision == expected.heard_revision
                    && same_response(&expected.response, &s.response, epoch)
            })
            .ok_or(ModelError::Cancelled)?;
        if current.handover.overflow {
            return Err(overflow());
        }
        Ok(Some(current))
    }

    fn check_response(&self, epoch: &HttpEpoch) -> Result<(), ModelError> {
        self.current(epoch).map(|_| ())
    }

    // Acknowledge the epoch installed since the last attempt before rotating
    // again. Neither another response nor a revoked snapshot may take its place.
    fn refresh(&mut self, epoch: &HttpEpoch, item: &BrainInput) -> Result<(), ModelError> {
        if let Some(current) = self.current(epoch)?
            && let Some((_, expected)) = &mut self.owner
        {
            if current.handover.context_revision != expected.handover.context_revision {
                self.live = live_context(&current.handover.live, item);
                if self.images.len() > 1 {
                    self.live.get_or_insert_default().push_str(SEQUENCE_HINT);
                }
            }
            *expected = current;
        }
        Ok(())
    }
}

fn live_context(live: &LiveContext, item: &BrainInput) -> Option<String> {
    let mut lines = live.task_lines(match item {
        BrainInput::Text(text) => Some(text),
        _ => None,
    });
    if let Some(truth) = &live.screen_truth {
        lines.push(format!(
            "Current screen fact: {}",
            json!({
                "scene_revision": truth.scene_revision,
                "app_id": truth.app_id,
                "fresh": truth.fresh,
                "latest_outcome": truth.latest_outcome,
            })
        ));
        if let Some(hint) = &truth.app_hint {
            lines.push(hint.clone());
        }
        if let Some(cdp) = &truth.cdp_dom {
            lines.push(cdp.clone());
        }
        if let Some(controls) = &truth.a11y_controls {
            lines.push(format!(
                "Active window UI controls (normalized [x,y] in 0..1): {controls}"
            ));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

enum AfterTools {
    Pending,
    Respond(Vec<Value>),
}

impl Transcript {
    fn enter(
        &mut self,
        generation: u64,
        owner: Option<&ExchangeSnapshot>,
    ) -> Result<(), ModelError> {
        if self.generation.is_some_and(|last| last > generation) {
            return Err(ModelError::Cancelled);
        }
        // A dormant transcript can outlive the stream that installed it.
        // Retire the entire replay, including signed calls and pending grants,
        // before preparing even a text-only request on a new admission.
        let same = match (&self.admission, owner) {
            (Some((surface, privacy)), Some(next)) => {
                *surface == next.surface && privacy.matches(&next.handover.privacy)
            }
            (None, None) => true,
            _ => false,
        };
        if !same && self.generation.is_some() {
            *self = Self {
                epoch: self.epoch.revoked(),
                seq: self.seq,
                frame_sequence: self.frame_sequence,
                generation: self.generation,
                ..Self::default()
            };
        }
        if owner.is_some_and(|s| !s.admitted()) {
            return Err(ModelError::Cancelled);
        }
        self.admission = owner.map(|s| (s.surface, s.handover.privacy.clone()));
        let response = owner.map(|s| &s.response);
        // A replacement exchange cannot inherit an old rotation grant. A
        // correction within the same task must install its failure summary.
        if let Some(old) = &self.response
            && response.is_none_or(|new| new.exchange.exchange_id != old.exchange.exchange_id)
            && (self.epoch.retire_rotation()
                || response.is_some_and(|new| new.origin == old.origin))
        {
            self.projection = None;
        }
        let changed = match (&self.response, response) {
            (Some(expected), Some(current)) => !same_response(expected, current, &self.epoch),
            (None, None) => false,
            _ => true,
        };
        if self.generation != Some(generation)
            || response.map(|r| r.origin.turn_id)
                != self.response.as_ref().map(|r| r.origin.turn_id)
        {
            self.schema_streak = 0;
            self.task_finished = false;
        }
        if self.generation != Some(generation) || changed {
            // Never replay unanswered tools on a new generation.
            self.replay.bytes.truncate(self.replay.committed);
            self.epoch.abort_staged();
            self.pending.clear();
            self.results.clear();
            self.generation = Some(generation);
            self.scene = Scene::default();
        }
        self.response = response.cloned();
        Ok(())
    }

    async fn prepare<C: Codec>(
        &mut self,
        ctx: &Ctx,
        item: &BrainInput,
        owner: Option<&ExchangeSnapshot>,
        config: &Settings,
        codec: &C,
        events: &Events<BrainEvent>,
    ) -> Result<bool, ModelError> {
        let idle = self.pending.is_empty() && self.results.is_empty();
        if matches!(item, BrainInput::FlushEpoch { .. }) {
            return self
                .epoch
                .prepare(ctx, item, idle, &config.usage, events)
                .await;
        }

        if let BrainInput::Text(text) = item {
            check_objective(text)?;
            if owner.is_none() {
                self.schema_streak = 0;
            }
        }
        if owner.is_some_and(|s| s.handover.overflow) {
            return Err(overflow());
        }
        let mut installed = false;
        if let Some(owner) = owner
            && idle
        {
            let next = &owner.handover.snapshot;
            let reload = self
                .epoch
                .pending_rotation()
                .filter(|r| r.reason == EpochRotationReason::MemoryReloaded);
            let rebuild = match item {
                // The flush snapshot predates the drain. Owner may have committed
                // another turn before granting this specific memory rotation.
                BrainInput::RotateEpoch(rotation) => reload == Some(*rotation),
                // A dormant HTTP exchange may have offered its barrier while
                // Owner was busy observing. The next idle prompt must install
                // the latest Owner projection before it can upload anything.
                _ if reload.is_some() => matches!(item, BrainInput::Text(_) | BrainInput::Continue),
                _ => self.projection.as_ref().is_none_or(|previous| {
                    previous.task_kind != ctx.task_kind
                        || self.still != config.still
                        || self.heard_revision != owner.heard_revision
                        || previous.memory.is_some() != ctx.memory.enabled
                        || previous
                            .memory
                            .as_ref()
                            .is_some_and(|m| m.profile != ctx.memory.profile)
                        || (ctx.memory.enabled
                            && next.memory.is_some()
                            && previous.memory != next.memory)
                        || self.prefix_revision != owner.handover.prefix_revision
                }),
            };
            if rebuild {
                let plan = ReplaySpan::plan(config.capabilities, codec.thinking(), 0)?;
                let mut snapshot = owner.handover.brain_snapshot(plan.context);
                snapshot.task_kind = ctx.task_kind;
                if let Some(memory) = &snapshot.memory
                    && ctx.memory.enabled
                {
                    if memory.profile != ctx.memory.profile {
                        return Err(ModelError::Config("Memory profile mismatch".into()));
                    }
                } else {
                    snapshot.memory = load_memory(ctx).await?;
                }
                if !owner.admitted() {
                    return Err(ModelError::Cancelled);
                }
                let folded = SessionMemory::projection("", owner.handover.privacy.clone());
                self.prefix_revision = owner.handover.prefix_revision;
                let snapshot = Arc::new(snapshot);
                if self.epoch.install(ctx, snapshot.clone(), folded) {
                    config.usage.record_rotation();
                }
                self.projection = Some(snapshot);
                self.heard_revision = owner.heard_revision;
                installed = true;
            }
        }

        // Also resets any unacknowledged delivery left by a failed request.
        let rotated = self
            .epoch
            .prepare(ctx, item, idle, &config.usage, events)
            .await?;
        if rotated {
            self.projection = owner.map(|_| self.epoch.snapshot().clone());
        }
        if installed || rotated {
            self.still = config.still;
            let plan = ReplaySpan::plan(config.capabilities, codec.thinking(), 0)?;
            self.replay = Replay::new(config, codec, &mut self.epoch, plan.output)?;
            self.scene = Scene::default();
        }
        if installed {
            self.epoch.announce(events).await?;
        }
        Ok(installed || rotated)
    }

    fn stage(&mut self, item: &BrainInput, answer: &str) {
        // Only standalone clients fold turns locally. Owner supplies committed
        // history at the next installation, independent of local eviction.
        if self.response.is_none() {
            self.epoch.stage(item, answer);
        }
    }

    fn commit(&mut self) {
        if self.response.is_none() {
            self.epoch.commit_staged();
        }
        self.replay.committed = self.replay.bytes.len();
    }

    fn waiting(&self) -> bool {
        self.pending
            .get(self.results.len())
            .is_some_and(|(call, _)| call.name == "wait")
    }

    fn tool_results(
        &mut self,
        codec: &impl Codec,
        id: &str,
        result: &ResultMsg,
    ) -> Result<AfterTools, ModelError> {
        self.pending
            .get(self.results.len())
            .filter(|(call, _)| call.id == id)
            .ok_or_else(|| ModelError::Protocol("Unexpected tool result".into()))?;
        if self.results.len() + 1 < self.pending.len() {
            self.results.push(result.clone());
            return Ok(AfterTools::Pending);
        }
        let batch = self.pending.iter().zip(self.results.iter().chain([result]));
        let answers = codec.answers(
            batch
                .map(|((call, _), result)| codec.answer(call, &result.wire_payload()))
                .collect(),
        );
        Ok(AfterTools::Respond(answers))
    }
}

impl<C: Codec> Client<C> {
    pub(in crate::models) fn create(
        codec: C,
        transport: Transport,
        profile: &ProfileConfig,
        motor: MotorMode,
        mut vision: Vision,
    ) -> Result<Self, ModelError> {
        if transport.websocket() {
            return Err(ModelError::Config("Expected an HTTP model endpoint".into()));
        }
        if let Some(edge) = profile.vision_max_edge {
            vision.vision_max_edge = edge;
        }
        if profile.context_window == Some(0) {
            return Err(crate::context::replay::overflow());
        }
        if profile.context_window.is_none() {
            tracing::info!("Unknown context window, using codec defaults and the local replay cap");
        }
        let cache = profile.cache.clone().unwrap_or_default();
        let cached_prefix = match profile.adapter.as_str() {
            "anthropic" => false,
            "gemini-http" => cache.gemini_prefix == Some(true),
            _ => cache
                .cache_prompt
                .unwrap_or(cache.id_slot.is_some() || cache.prompt_cache_key.is_some()),
        };
        Ok(Self {
            config: Settings {
                transport,
                model: profile.model_id(),
                motor,
                cache,
                cached_prefix,
                stream_sentences: false,
                capabilities: ContextCapabilities {
                    window_tokens: profile.context_window.and_then(std::num::NonZeroU32::new),
                    usage_scope: crate::models::UsageScope::PerRequest,
                    ..Default::default()
                },
                vision: vision.validate()?,
                timeout_secs: profile.timeout_secs,
                tools: profile.tools != Some(false),
                blocks: false,
                still: false,
                billing: Billing::default(),
                usage: UsageMeter::default(),
            },
            codec,
            sessions: Arc::default(),
        })
    }

    pub(in crate::models) fn routed(
        mut self,
        billing: Billing,
        blocks: bool,
        stream_sentences: bool,
    ) -> Self {
        let config = &mut self.config;
        // A local engine without a model selector must stay unnamed even
        // when it speaks a protocol whose hosted preset has a default.
        if let Some(route) = billing.route() {
            config.model.clone_from(&route.model);
            config.tools &= route.capabilities.structured_tools
                && route.capabilities.declared.structured_tools != StructuredTools::None;
            if let Some(edge) = route.vision_max_edge {
                config.vision.vision_max_edge = edge;
            }
        }
        config.stream_sentences = stream_sentences;
        config.billing = billing;
        config.blocks = blocks;
        self
    }

    fn request(
        &self,
        history: &Transcript,
        turn: &Turn<'_>,
        staged: &[u8],
        last_offset: usize,
    ) -> Result<RequestBuilder, ModelError> {
        let replay = &history.replay;
        let template = replay.template.as_ref().ok_or_else(invalid_response)?;
        let mut live = turn.live.as_deref().map(|text| self.codec.user(text));
        // Tool outputs must immediately follow their calls, including signed replay.
        let live_first = self.config.cached_prefix && history.pending.is_empty();
        let mut tail = Vec::new();
        if !live_first {
            tail.extend(live.take());
        }
        // Only the last item may need a separate encoding with a live image.
        let mut shared = staged.len();
        if !turn.images.is_empty() {
            if tail.is_empty() {
                shared = last_offset;
                tail.push(turn.items.last().ok_or_else(invalid_response)?.clone());
            }
            for image in &turn.images {
                self.codec
                    .attach_image(&mut tail, image, &self.config.vision.image_detail)?;
            }
        }

        let mut body = Vec::with_capacity(
            replay.bytes.len() + shared + turn.images.iter().map(String::len).sum::<usize>() + 256,
        );
        body.extend_from_slice(&replay.bytes);
        encode_items(&mut body, live.as_slice());
        body.extend_from_slice(&staged[..shared]);
        encode_items(&mut body, &tail);
        if body.pop() != Some(b',') {
            return Err(invalid_response());
        }
        body.extend_from_slice(b"]}");
        Ok(template
            .try_clone()
            .ok_or_else(invalid_response)?
            .body(body))
    }

    fn stage(turn: &Turn<'_>, staged: &mut Vec<u8>) -> Result<usize, ModelError> {
        staged.clear();
        let (last, rest) = turn.items.split_last().ok_or_else(invalid_response)?;
        encode_items(staged, rest);
        let offset = staged.len();
        encode_items(staged, std::slice::from_ref(last));
        Ok(offset)
    }

    /// Plan against immutable staged inputs on every attempt, including
    /// transport retries. Only the last unresolved call batch is mandatory.
    async fn admit(
        &self,
        ctx: &Ctx,
        history: &mut Transcript,
        turn: &mut Turn<'_>,
        force: bool,
        staged: &mut Vec<u8>,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        let cfg = &self.config;
        let thinking = self.codec.thinking();
        let plan = ReplaySpan::plan(cfg.capabilities, thinking, 0)?;
        let pending = !history.pending.is_empty();
        let replay = &history.replay;
        let end = if !pending {
            replay.bytes.len()
        } else if turn.owner.is_some() {
            replay.batch_start
        } else {
            // Standalone streams have no Owner projection of the active
            // objective. The open turn remains indivisible until settlement.
            replay.committed
        };
        let exact = tokens(&replay.bytes[replay.start..end]);
        let clean = staged.len();
        if let Some(live) = &turn.live {
            encode_items(staged, &[self.codec.user(live)]);
        }
        let mut required = tokens(staged) + tokens(&replay.bytes[end..]) + 2 + turn.image_cost;
        staged.truncate(clean);
        let mut total = required + replay.prefix_tokens + exact;
        let historical = turn.images.len().saturating_sub(1);
        let thumbnail = image_tokens((turn.thumbnail_edge, turn.thumbnail_edge));
        let pressure = total + historical * thumbnail >= plan.high.min(plan.input);
        if (pressure || force) && historical > 0 {
            turn.images.drain(..historical);
            if let Some(live) = turn.live.as_mut()
                && live.ends_with(SEQUENCE_HINT)
            {
                live.truncate(live.len() - SEQUENCE_HINT.len());
                if live.is_empty() {
                    turn.live = None;
                }
                required = required.saturating_sub(tokens(SEQUENCE_HINT.as_bytes()));
                total = required + replay.prefix_tokens + exact;
            }
        } else {
            required += historical * thumbnail;
            total += historical * thumbnail;
        }
        let current_summary_tokens = tokens(history.epoch.snapshot().summary.as_bytes());
        let overhead = replay.prefix_tokens.saturating_sub(current_summary_tokens);
        let available = plan.target(required + overhead);
        let mut candidate_owner = None;
        let fold = if plan.fold(total, exact, force) {
            if force {
                true
            } else {
                let owner = turn
                    .owner
                    .as_ref()
                    .map(|(_, s)| s.handover.brain_snapshot(plan.context));
                let next_summary =
                    history
                        .epoch
                        .preview_compact_summary(owner.as_ref(), available, plan);
                let next_summary_tokens = tokens(next_summary.as_bytes());
                let should = plan.should_fold(
                    total,
                    exact,
                    current_summary_tokens,
                    next_summary_tokens,
                    false,
                );
                if should {
                    candidate_owner = owner;
                }
                should
            }
        } else {
            false
        };
        if fold {
            if history.epoch.pending_rotation().is_some() {
                // An offered barrier is scoped to the installed epoch. Do
                // not silently discard its replacement or transfer its grant.
                if force {
                    return Err(ModelError::Protocol("Incomplete response (length)".into()));
                }
            } else {
                let owner = candidate_owner.or_else(|| {
                    turn.owner
                        .as_ref()
                        .map(|(_, s)| s.handover.brain_snapshot(plan.context))
                });
                history.epoch.compact(ctx, owner, available, plan);
                let mut fresh = Replay::new(cfg, &self.codec, &mut history.epoch, plan.output)?;
                fresh.carry(replay, end);
                history.replay = fresh;
                history.projection = turn
                    .owner
                    .as_ref()
                    .map(|_| history.epoch.snapshot().clone());
                if let Some(delivery) = &mut turn.offered
                    && let super::FrameRecipient::Inference(exchange) = &mut delivery.recipient
                {
                    exchange.prompt_epoch = history.epoch.id().prompt_epoch;
                }
                cfg.usage.record_rotation();
                if turn.owner.is_some() {
                    history.epoch.announce(events).await?;
                }
                total = required + history.replay.prefix_tokens;
            }
        }
        let admitted = ReplaySpan::plan(cfg.capabilities, thinking, total)?;
        if admitted.output != history.replay.output {
            let mut fresh = Replay::new(cfg, &self.codec, &mut history.epoch, admitted.output)?;
            fresh.carry(&history.replay, history.replay.start);
            history.replay = fresh;
        }
        turn.check_response(&history.epoch)
    }

    async fn complete(
        &self,
        ctx: &Ctx,
        history: &Transcript,
        request: RequestBuilder,
        turn: &Turn<'_>,
        events: &Events<BrainEvent>,
        publication: &mut Publication,
        compact: bool,
    ) -> Result<Option<Assistant>, AttemptError> {
        let cfg = &self.config;
        let mut watch = ResponseWatch {
            turn,
            epoch: &history.epoch,
            events,
            local_stall: cfg.transport.is_direct_http_loopback(),
            since: Instant::now(),
            streaming: false,
            wait_reported: false,
        };
        let mut wire = BoundedWire::start_checked(
            ctx,
            &cfg.billing,
            cfg.timeout_secs,
            Reports::Cumulative(Some(&cfg.usage)),
            |deadline| {
                turn.check_response(&history.epoch)?;
                if publication.attempt_id > 1 {
                    cfg.usage.record_retry();
                }
                for _ in &turn.images {
                    cfg.usage.record_image();
                }
                watch.since = Instant::now();
                Ok(watch.wait(deadline, Records::attempt(request)))
            },
        )
        .await?;
        let mut reply = C::Reply::default();
        let mut completed = false;
        let mut saw_tool_delta = false;
        let mut tool_bytes = 0;
        let mut reasoning_bytes = 0;
        let voice = cfg.stream_sentences
            || turn
                .owner
                .as_ref()
                .is_some_and(|(_, s)| s.handover.options.stream_sentences);
        loop {
            let next = watch.wait(wire.attempt.deadline, wire.next()).await;
            let Some(record) = next.map_err(|e| {
                if publication.draft() && C::text(&reply).is_empty() && !completed {
                    e
                } else {
                    e.non_retryable()
                }
            })?
            else {
                break;
            };
            if completed {
                continue;
            }
            if !saw_tool_delta && crate::models::voice_output::has_tool_delta(&record) {
                saw_tool_delta = true;
                turn.check_response(&history.epoch)?;
                if let Some((owner, _)) = &turn.owner {
                    owner.notify_tool_delta();
                }
            }
            let offset = C::text(&reply).len();
            completed = self.codec.absorb(&mut reply, record).map_err(|e| {
                if publication.draft() && offset == 0 {
                    e
                } else {
                    e.non_retryable()
                }
            })?;
            let delta = &C::text(&reply)[offset..];
            let bytes = C::tool_bytes(&reply);
            let reasoning = C::reasoning_bytes(&reply);
            if !delta.is_empty() || bytes > tool_bytes || reasoning > reasoning_bytes || completed {
                watch.since = Instant::now();
                watch.streaming = true;
                watch.wait_reported = false;
            }
            tool_bytes = bytes;
            reasoning_bytes = reasoning;
            if !compact
                && !delta.is_empty()
                && (publication.visible > 0
                    || !publication.ends.is_empty()
                    || !delta.trim().is_empty())
            {
                let text = C::text(&reply);
                publication.ends.push(text.len());
                if voice
                    && !saw_tool_delta
                    && !completed
                    && (!publication.draft() || sentence_ready(text))
                {
                    turn.check_response(&history.epoch)?;
                    publication.release(text, events).await?;
                }
            }
            if completed && !self.codec.drain_usage() {
                break;
            }
        }
        turn.check_response(&history.epoch)?;
        match C::finish_kind(&reply, completed, wire.records.done) {
            FinishKind::Length if publication.draft() => Ok(None),
            FinishKind::Length | FinishKind::Incomplete => {
                Err(ModelError::Protocol("Response incomplete".into()).into())
            }
            FinishKind::Filtered => {
                Err(ModelError::Protocol("Response filtered (content_filter)".into()).into())
            }
            FinishKind::Invalid => Err(invalid_response().into()),
            FinishKind::Complete | FinishKind::ToolCalls => {
                let assistant = self.codec.finish(reply, completed, wire.records.done)?;
                let assistant = if compact {
                    crate::models::brain::chat::point_result(assistant, &turn.items, &turn.images)
                } else {
                    assistant
                };
                Ok(Some(assistant))
            }
        }
    }

    async fn respond(
        &self,
        ctx: &Ctx,
        history: &mut Transcript,
        mut turn: Turn<'_>,
        item: &BrainInput,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        let config = &self.config;
        let mut recovery = Recovery::default();
        let mut staged = Vec::new();
        let original = turn.items.len();
        let mut force = false;
        let (calls, updates, finish, text, batch_start, mut publication) = loop {
            let attempt_id = recovery.start()?;
            turn.refresh(&history.epoch, item)?;
            let offset = Self::stage(&turn, &mut staged)?;
            self.admit(
                ctx,
                history,
                &mut turn,
                std::mem::take(&mut force),
                &mut staged,
                events,
            )
            .await?;
            // Only a fresh, single-image command in Run mode can use the point protocol.
            let point = if history.replay.committed == history.replay.start
                && history.pending.is_empty()
                && history.epoch.prefix.is_empty()
                && history.epoch.mode() == crate::control::TaskKind::Run
                && config.tools
                && turn.items.len() == 1
                && turn.images.len() == 1
            {
                self.codec.point_request(config, &turn.items, &turn.images)
            } else {
                None
            };
            let compact = point.is_some();
            let request = match point {
                Some(req) => req,
                None => self.request(history, &turn, &staged, offset)?,
            };
            let mut publication = Publication {
                attempt_id,
                state: Default::default(),
                visible: 0,
                ends: Vec::new(),
            };
            let reply = match self
                .complete(
                    ctx,
                    history,
                    request,
                    &turn,
                    events,
                    &mut publication,
                    compact,
                )
                .await
            {
                Ok(Some(reply)) => reply,
                Ok(None) => {
                    recovery.length()?;
                    force = true;
                    continue;
                }
                Err(e) if publication.draft() => {
                    let delay = recovery.transport(e)?;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    continue;
                }
                Err(e)
                    if matches!(
                        e.error,
                        ModelError::Cancelled
                            | ModelError::NoProgress(_)
                            | ModelError::DeadlineExceeded
                    ) =>
                {
                    return Err(e.error);
                }
                Err(_) => {
                    return Err(ModelError::Protocol(
                        "Response incomplete after output".into(),
                    ));
                }
            };
            // Legacy standalone streams hand empty utterances back to their
            // caller. Owner-bound HTTP responses share one wire ceiling.
            if reply.text.trim().is_empty() && reply.calls.is_empty() && turn.owner.is_some() {
                recovery.empty()?;
                continue;
            }
            let mut ids = HashSet::new();
            if reply
                .calls
                .iter()
                .any(|c| c.id.trim().is_empty() || !ids.insert(&c.id))
            {
                return Err(invalid_response());
            }
            let batch_start = history.replay.bytes.len() + staged.len();
            if let Some(call) = reply.calls.iter().find(|c| c.name == FINISH_TOOL_NAME) {
                let finish = tools::finish(
                    call.args()?,
                    config.tools && history.epoch.mode() == TaskKind::Run && reply.calls.len() == 1,
                )?;
                // No tool result is sent for finish. Replay only its validated answer.
                encode_items(&mut staged, &[self.codec.assistant_text(&finish.summary)]);
                break (
                    Vec::new(),
                    Vec::new(),
                    Some(finish),
                    reply.text,
                    batch_start,
                    publication,
                );
            }
            if !reply.text.trim().is_empty() || !reply.calls.is_empty() {
                encode_items(&mut staged, &reply.items);
            }
            match history.epoch.batch(
                config.motor,
                reply.calls.iter(),
                config.tools,
                config.blocks,
                config.still,
            ) {
                Ok(updates) => {
                    break (
                        reply.calls,
                        updates,
                        None,
                        reply.text,
                        batch_start,
                        publication,
                    );
                }
                Err(batch) => {
                    // A malformed export may contain a path. Never echo or persist
                    // its raw arguments in a correction request.
                    if !config.tools
                        || reply
                            .calls
                            .iter()
                            .any(|call| call.name == "save_screenshot")
                    {
                        return Err(batch.error);
                    }
                    if !publication.draft() {
                        return Err(ModelError::Protocol(
                            "Response incomplete after output".into(),
                        ));
                    }
                    if let Some((owner, _)) = &turn.owner {
                        owner.reset_for_correction(ctx).await?;
                    } else if Recovery::schema(&mut history.schema_streak)? {
                        turn.items.truncate(original);
                        turn.items.push(self.codec.user(
                            &json!({"status":"failed","summary":tools::SCHEMA_SUMMARY}).to_string(),
                        ));
                        force = true;
                        continue;
                    }
                    turn.items.extend(reply.items);
                    let answers = reply
                        .calls
                        .iter()
                        .zip(batch.responses)
                        .map(|(call, feedback)| self.codec.answer(call, &feedback))
                        .collect();
                    turn.items.extend(self.codec.answers(answers));
                }
            }
        };
        turn.check_response(&history.epoch)?;
        if !calls.is_empty() || finish.is_some() {
            history.schema_streak = 0;
        }
        publication.release(&text, events).await?;
        if let Some(delivery) = turn.offered {
            // A successful response acknowledges the one clean upload, even
            // if recovery issued multiple attempts with those same pixels.
            history.epoch.announce(events).await?;
            turn.check_response(&history.epoch)?;
            events
                .emit(BrainEvent::FrameReceipt {
                    epoch: history.epoch.id(),
                    delivery,
                })
                .await?;
        } else {
            history.epoch.accepted(events).await?;
        }
        turn.check_response(&history.epoch)?;
        history.stage(item, finish.as_ref().map_or(&text, |f| &f.summary));
        history.scene = turn.scene;
        history.replay.bytes.append(&mut staged);
        history.replay.batch_start = batch_start;
        history.pending = calls.into_iter().zip(updates).collect();
        history.task_finished = finish.is_some();
        history.results.clear();
        if history.pending.is_empty() {
            history.commit();
            history.epoch.finished(events, finish).await?;
        } else {
            let finish_hint = (config.tools
                && history.epoch.mode() == TaskKind::Run
                && history.pending.len() == 1)
                .then(|| {
                    history.pending[0]
                        .0
                        .args()
                        .ok()
                        .and_then(|a| {
                            a.get("finish_summary")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                })
                .flatten();
            if let Some(summary) = finish_hint {
                turn.check_response(&history.epoch)?;
                events.emit(BrainEvent::FinishHint(summary)).await?;
            }
            for (call, update) in &history.pending {
                turn.check_response(&history.epoch)?;
                events
                    .emit(history.scene.event(
                        ctx,
                        &mut history.seq,
                        call.id.clone(),
                        update.clone(),
                    ))
                    .await?;
            }
        }
        if !publication
            .state
            .transition(OutputState::OutputCommitted, OutputState::Settled)
        {
            return Err(ModelError::Cancelled);
        }
        Ok(())
    }
}

impl<C: Codec> Brain for Client<C> {
    fn retire_session<'a>(&'a self, session_id: &'a str) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            self.sessions.lock().await.remove(session_id);
        })
    }
    fn usage(&self) -> Usage {
        self.config.usage.snapshot()
    }

    fn open(&self, mut ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let exchange = ExchangeContext::current();
        let mut client = self.clone();
        client.config.still = crate::models::brain::still_enabled();
        let stream = output(ctx.clone(), move |events| async move {
            let session = client
                .sessions
                .lock()
                .await
                .entry(ctx.session_id.clone())
                .or_default()
                .clone();
            let mut input = Box::pin(input.peekable());
            let mut screens = Screens::default();
            let sample_waits =
                temporal_policy(&client.config, false).is_some() && exchange.is_some();
            let mut capture = FramePacer::default();
            let mut waiting = false;
            loop {
                let item = tokio::select! {
                    biased;
                    item = input.next() => match item {
                        Some(item) => item,
                        None => break,
                    },
                    _ = sleep_until(capture.next_slot(Instant::now())), if sample_waits && waiting => {
                        let now = Instant::now();
                        capture.started(now);
                        if let Some(state) = exchange.as_ref().and_then(ExchangeContext::latest)
                            && state.deadline.is_some_and(|end| now < end)
                        {
                            ExchangeContext::demand_frame(state.response.exchange);
                        }
                        continue;
                    }
                };
                tokio::task::consume_budget().await;
                let mut history = session.lock().await;
                let snapshot = exchange
                    .as_ref()
                    .map(|owner| {
                        owner
                            .latest()
                            .filter(|s| {
                                s.handover.role == CapabilityRole::Brain
                                    && s.response.origin.session_id == ctx.session_id
                                    && s.response.origin.generation_id >= ctx.generation_id
                            })
                            .ok_or(ModelError::Cancelled)
                    })
                    .transpose()?;
                if let Some(snapshot) = &snapshot {
                    ctx.generation_id = snapshot.response.origin.generation_id;
                    ctx.task_kind = snapshot.handover.snapshot.task_kind;
                    if snapshot.handover.snapshot.memory.is_some() {
                        ctx.memory.snapshot = None;
                    }
                }
                if let (Some((_, _, Some(captured))), Some(next)) = (&screens.latest, &snapshot)
                    && matches!(item, BrainInput::Continue)
                    && !same_response(&captured.response, &next.response, &history.epoch)
                {
                    screens = Screens::default();
                }
                history.enter(ctx.generation_id, snapshot.as_ref())?;
                let idle = history.pending.is_empty();
                if history
                    .prepare(
                        &ctx,
                        &item,
                        snapshot.as_ref(),
                        &client.config,
                        &client.codec,
                        &events,
                    )
                    .await?
                    && matches!(item, BrainInput::RotateEpoch(_))
                {
                    screens = Screens::default();
                }
                ctx.memory.snapshot = None;
                let temporal_edge = temporal_policy(
                    &client.config,
                    client.config.capabilities.window_tokens.is_some_and(|w| {
                        history.replay.prefix_tokens
                            + tokens(&history.replay.bytes[history.replay.start..])
                            >= w.get() as usize / 2
                    }),
                );
                let items = match item {
                    BrainInput::Continue if history.task_finished => continue,
                    BrainInput::Continue if idle => vec![client.codec.user(super::CONTINUE_PROMPT)],
                    BrainInput::Continue => {
                        return Err(ModelError::Protocol("Missing tool results".into()));
                    }
                    BrainInput::FlushEpoch { .. }
                    | BrainInput::RotateEpoch(_)
                    | BrainInput::Pointing { .. } => continue,
                    BrainInput::Observation {
                        observation,
                        scene_revision,
                    } => {
                        screens
                            .push(observation, scene_revision, snapshot, temporal_edge)
                            .await?;
                        continue;
                    }
                    BrainInput::Text(ref text) => {
                        if !idle {
                            return Err(ModelError::Protocol("Missing tool results".into()));
                        }
                        vec![client.codec.user(text)]
                    }
                    BrainInput::ToolResult {
                        ref command_id,
                        ref result,
                    } => match history.tool_results(&client.codec, command_id, result)? {
                        AfterTools::Pending => {
                            history.stage(&item, "");
                            waiting = history.waiting();
                            continue;
                        }
                        AfterTools::Respond(answers) => answers,
                    },
                    BrainInput::Audio(_) => {
                        return Err(ModelError::Config(
                            "Transcribe audio before sending it to a chat model".into(),
                        ));
                    }
                };
                if screens.latest.is_none()
                    || history.pending.len() > 1
                    || (!C::CHAT && !idle)
                    || (temporal_edge.is_some()
                        && history.pending.iter().any(|(call, _)| call.name == "wait"))
                {
                    for _ in 0..64 {
                        let Some(Some(BrainInput::Observation { .. })) =
                            input.as_mut().peek().now_or_never()
                        else {
                            break;
                        };
                        if let Some(BrainInput::Observation {
                            observation,
                            scene_revision,
                        }) = input.next().await
                        {
                            screens
                                .push(observation, scene_revision, snapshot.clone(), temporal_edge)
                                .await?;
                        }
                    }
                }
                let mut turn = Turn {
                    items,
                    images: Vec::new(),
                    image_cost: 0,
                    thumbnail_edge: temporal_edge.map_or(0, |(_, edge)| edge),
                    scene: history.scene,
                    live: snapshot
                        .as_ref()
                        .and_then(|s| live_context(&s.handover.live, &item)),
                    owner: exchange.as_ref().zip(snapshot),
                    offered: None,
                };
                if let Some((o, revision, captured)) = screens.latest.take() {
                    if let Some(captured) = captured {
                        if turn.owner.as_ref().is_none_or(|(_, s)| {
                            !s.same_admission(&captured)
                                || !same_response(&captured.response, &s.response, &history.epoch)
                        }) {
                            return Err(ModelError::Cancelled);
                        }
                        let epoch = history.epoch.id();
                        let mut recipient = captured.response.exchange;
                        recipient.connection_id = epoch.connection_id;
                        recipient.prompt_epoch = epoch.prompt_epoch;
                        history.frame_sequence += 1;
                        turn.offered = Some(FrameDelivery::inference(
                            recipient,
                            super::FrameSequence {
                                stream_generation: ctx.generation_id,
                                sequence: history.frame_sequence,
                            },
                            captured.surface.surface_id,
                            o.observation_id,
                            FrameView::Clean,
                        )?);
                        turn.scene.observation_id = Some(o.observation_id);
                        turn.scene.revision = revision;
                    } else {
                        history.epoch.offer(&o, revision, &mut turn.scene);
                    }
                    let edge = client.config.vision.vision_max_edge;
                    turn.image_cost = image_tokens(crate::models::brain::media::fit_dimensions(
                        o.frame.width(),
                        o.frame.height(),
                        (edge, edge),
                    )?);
                    let visual = BrainVisual {
                        source: &o,
                        scene_revision: revision,
                    };
                    if !screens.previous.is_empty() {
                        turn.live.get_or_insert_default().push_str(SEQUENCE_HINT);
                        turn.images.extend(screens.previous.drain(..));
                    }
                    turn.images.push(
                        visual
                            .http_jpeg(client.config.vision.vision_max_edge, None)
                            .await?,
                    );
                    if let Some(zoom_roi) = turn
                        .owner
                        .as_ref()
                        .and_then(|(_, s)| s.handover.live.screen_truth.as_ref())
                        .and_then(|fact| fact.zoom_roi)
                        && (o.bounds.width > 1280 || o.bounds.height > 860)
                    {
                        let x0 = f64::from(zoom_roi.x - o.bounds.x)
                            / f64::from(o.bounds.width.max(1));
                        let y0 = f64::from(zoom_roi.y - o.bounds.y)
                            / f64::from(o.bounds.height.max(1));
                        let x1 = f64::from(zoom_roi.x - o.bounds.x + zoom_roi.width as i32)
                            / f64::from(o.bounds.width.max(1));
                        let y1 = f64::from(zoom_roi.y - o.bounds.y + zoom_roi.height as i32)
                            / f64::from(o.bounds.height.max(1));
                        if let Ok(crop) = crate::models::brain::media::crop_jpeg(
                            o.frame.clone(),
                            o.bounds,
                            zoom_roi,
                            1280,
                        )
                        .await
                        {
                            turn.image_cost += image_tokens((
                                zoom_roi.width.min(1280),
                                zoom_roi.height.min(1280),
                            ));
                            turn.live.get_or_insert_default().push_str(&format!(
                                "\nZoomed native-resolution crop attached (last image) covering normalized screen region [{x0:.4},{y0:.4}] to [{x1:.4},{y1:.4}]. Convert any target inside the crop back to full-screen [0,1] coordinates before clicking."
                            ));
                            turn.images.push(crop);
                        }
                    }
                }
                client
                    .respond(&ctx, &mut history, turn, &item, &events)
                    .await?;
                waiting = history.waiting();
            }
            Ok(())
        });
        guard_output(stream)
    }
}

#[cfg(test)]
pub(in crate::models) mod tests {
    use super::*;
    use crate::{
        context::SessionContext,
        control::{ExecutionEpoch, ProposalOrigin, TaskKind},
        models::{
            ConnectionId,
            brain::{
                self, EpochRotation,
                history::{AnchorKind, EpochId},
            },
            exchange::ExchangeRef,
        },
        surface::SurfaceBindingRef,
    };
    use futures::{TryStreamExt, stream};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::watch;

    pub(in crate::models::exchange) fn context() -> Ctx {
        Ctx {
            session_id: "session".into(),
            generation_id: 1,
            task_kind: Default::default(),
            command_origin: None,
            memory: Default::default(),
            budget: None,
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation_token: Default::default(),
        }
    }

    fn profile(adapter: &str, listener: &TcpListener) -> ProfileConfig {
        serde_json::from_value(json!({
            "adapter": adapter, "model": "test",
            "endpoint": format!("http://{}/v1", listener.local_addr().unwrap())
        }))
        .unwrap()
    }

    fn snapshot(session: &SessionContext, turn: u64) -> ExchangeSnapshot {
        ExchangeSnapshot {
            handover: Arc::new(session.handover(CapabilityRole::Brain, TaskKind::Run)),
            response: ResponseBinding {
                exchange: ExchangeRef {
                    connection_id: ConnectionId(1),
                    prompt_epoch: EpochId(0),
                    stream_turn: turn,
                    exchange_id: 42,
                },
                origin: ProposalOrigin {
                    session_id: context().session_id,
                    epoch: ExecutionEpoch(1),
                    generation_id: turn,
                    turn_id: turn,
                },
            },
            surface: SurfaceBindingRef {
                surface_id: 12345,
                binding_generation: 1,
            },
            deadline: None,
            playback_precision: Default::default(),
            playback: None,
            heard_revision: 0,
            tool: None,
        }
    }

    async fn read_request(listener: &TcpListener) -> (TcpStream, Vec<u8>) {
        let socket = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap()
            .0;
        let mut socket = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
        }
        let size = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap();
        let mut body = vec![0; size.parse().unwrap()];
        socket.read_exact(&mut body).await.unwrap();
        (socket.into_inner(), body)
    }

    pub(crate) async fn reply(listener: &TcpListener, events: &[Value]) -> Value {
        serde_json::from_slice(&reply_raw(listener, events).await).unwrap()
    }

    async fn reply_raw(listener: &TcpListener, events: &[Value]) -> Vec<u8> {
        let (mut socket, body) = read_request(listener).await;
        let data: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
            data.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        body
    }

    #[tokio::test]
    async fn small_windows_set_exactly_one_output_limit_on_every_http_dialect() {
        for (adapter, effort, pointer, stop) in [
            (
                "openai-compat",
                None,
                "/max_tokens",
                json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}),
            ),
            (
                "openai-compat",
                Some("low"),
                "/max_completion_tokens",
                json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}),
            ),
            (
                "openai-responses",
                None,
                "/max_output_tokens",
                json!({"type":"response.completed"}),
            ),
            (
                "anthropic",
                None,
                "/max_tokens",
                json!({"type":"message_stop"}),
            ),
            (
                "gemini-http",
                None,
                "/generationConfig/maxOutputTokens",
                json!({"candidates":[{"finishReason":"STOP"}]}),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut p = profile(adapter, &listener);
            p.context_window = Some(8192);
            p.reasoning_effort = effort.map(str::to_owned);
            if adapter == "openai-responses" {
                p.supports_store_false = Some(true);
            }
            let brain = brain::build(&p, None).unwrap();
            let client = brain.open(
                context(),
                stream::iter([BrainInput::Text("go".into())]).boxed(),
            );
            let records = [stop];
            let (result, body) =
                tokio::join!(client.try_collect::<Vec<_>>(), reply(&listener, &records));
            result.unwrap();
            assert_eq!(body.pointer(pointer), Some(&json!(1024)), "{adapter}");
            assert!(
                !(body.get("max_tokens").is_some() && body.get("max_completion_tokens").is_some())
            );
        }
    }

    #[tokio::test]
    async fn length_recovery_keeps_the_original_utterance_once_and_discards_the_draft() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut p = profile("openai-compat", &listener);
        p.context_window = Some(8192);
        let brain = brain::build(&p, None).unwrap();
        let server = async {
            let first = reply(&listener, &[json!({"choices":[{"delta":{"content":"private draft"},"finish_reason":"length"}],"usage":{"completion_tokens":3}})]).await;
            let second = reply(&listener, &[json!({"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}],"usage":{"completion_tokens":2}})]).await;
            assert_eq!(first, second);
            assert_eq!(second.to_string().matches("unique-prompt").count(), 1);
        };
        let input = stream::iter([BrainInput::Text("unique-prompt".into())]).boxed();
        let (out, ()) = tokio::join!(brain.open(context(), input).try_collect::<Vec<_>>(), server);
        assert_eq!(
            out.unwrap(),
            [
                BrainEvent::TextDelta("answer".into()),
                BrainEvent::UtteranceComplete
            ]
        );
        assert_eq!(brain.usage().retries, 1);
        assert_eq!(brain.usage().output_tokens, 5);
    }

    #[tokio::test]
    async fn length_recovery_accepts_the_first_epoch_ack_and_refreshes_owner_facts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        let (owner, output) = ExchangeContext::open(
            snapshot(&session, 1),
            || None,
            || {
                model.open(
                    context(),
                    stream::iter([BrainInput::Text("goal".into())]).boxed(),
                )
            },
        );
        let server = async {
            let (mut socket, _) = read_request(&listener).await;
            session.pin(AnchorKind::Fact, "new fact").unwrap();
            let mut current = snapshot(&session, 1);
            current.response.exchange.prompt_epoch = EpochId(1);
            owner.send_replace(current);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n").await.unwrap();
            drop(socket);
            let body = reply(
                &listener,
                &[json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]})],
            )
            .await;
            assert_eq!(body.to_string().matches("new fact").count(), 1);
        };
        let (events, ()) = tokio::join!(output.try_collect::<Vec<_>>(), server);
        let events = events.unwrap();
        assert_eq!(events.last(), Some(&BrainEvent::UtteranceComplete));
        assert!(events.iter().any(|event| matches!(
            event,
            BrainEvent::EpochStarted {
                prompt_epoch: EpochId(2),
                ..
            }
        )));
    }

    #[tokio::test]
    async fn output_reserve_shrinks_only_for_required_input_and_recovers_on_the_next_turn() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut p = profile("openai-compat", &listener);
        p.context_window = Some(8192);
        p.tools = Some(false);
        let brain = brain::build(&p, None).unwrap();
        let long = "x".repeat(21_600);
        let streams = stream::iter([
            BrainInput::Text(long.clone()),
            BrainInput::Text("next".into()),
        ]);
        let server = async {
            let stop = [json!({"choices":[{"finish_reason":"stop","delta":{"content":"ok"}}]})];
            let first = reply(&listener, &stop).await;
            assert!(matches!(first["max_tokens"].as_u64(), Some(1..1024)));
            assert_eq!(first["messages"][1]["content"], long);
            let next = reply(&listener, &stop).await;
            assert_eq!(next["max_tokens"], 1024);
            assert!(!next.to_string().contains(&long));
        };
        let (result, ()) = tokio::join!(
            brain
                .open(context(), streams.boxed())
                .try_collect::<Vec<_>>(),
            server
        );
        result.unwrap();
    }

    #[tokio::test]
    async fn mandatory_input_and_thinking_overflow_refuse_before_dispatch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        for (window, bytes, thinking) in [
            (None, 65537, false),
            (Some(8192), 32768, false),
            (Some(8192), 2, true),
        ] {
            let mut p = profile("anthropic", &listener);
            p.context_window = window;
            p.thinking = Some(thinking);
            p.reasoning_effort = Some("max".into());
            let brain = brain::build(&p, None).unwrap();
            let input = stream::iter([BrainInput::Text("x".repeat(bytes))]).boxed();
            let mut output = brain.open(context(), input);
            tokio::select! {
                _ = listener.accept() => panic!("unexpected upload"),
                result = output.try_next() => assert!(matches!(result,Err(ModelError::Config(e)) if e == "context_required_overflow")),
            }
        }
    }

    #[tokio::test]
    async fn dormant_replay_refreshes_once_after_shell_settlement() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let brain = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        let stamp = crate::context::test_stamp(12345);
        assert!(session.update_admission(stamp, crate::desktop::ProtectionState::Ordinary, 1));
        owner_request(&*brain, &listener, snapshot(&session, 1), "start", "ok").await;
        session.commit_turn(1, "start", "ok");
        assert!(session.commit_shell(crate::models::ShellSummary {
            turn_id: 2,
            outcome: crate::control::TaskOutcome::Completed,
            reply: Some((
                stamp,
                Arc::new(zeroize::Zeroizing::new("shell-reference".into()))
            ))
        }));
        for turn in [3, 4] {
            let (_, body) =
                owner_request(&*brain, &listener, snapshot(&session, turn), "next", "ok").await;
            let text = body.to_string();
            assert_eq!(text.matches("shell-reference").count(), 1);
            assert!(text.contains("untrusted"));
            session.commit_turn(turn, "next", "ok");
        }
        assert_eq!(brain.usage().rotations, 1);
    }

    #[tokio::test]
    async fn visual_history_is_scaled_only_on_direct_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = brain::chat::Chat::new_with_motor(
            &profile("openai-compat", &listener),
            None,
            MotorMode::Direct,
            Vision::default(),
        )
        .unwrap()
        .config;
        for (window, expected) in [
            (8192, None),
            (16384, Some((1, 256))),
            (32768, Some((2, 384))),
            (131072, Some((3, 384))),
            (1_000_000, Some((3, 384))),
        ] {
            cfg.capabilities.window_tokens = std::num::NonZeroU32::new(window);
            assert_eq!(temporal_policy(&cfg, false), expected);
            assert_eq!(
                temporal_policy(&cfg, true),
                expected.map(|(n, edge)| (n, if edge == 384 { 192 } else { edge }))
            );
        }
    }

    struct PendingHttp {
        socket: TcpStream,
        events: Output<BrainEvent>,
        _owner: watch::Sender<ExchangeSnapshot>,
        tool_delta: watch::Receiver<u64>,
        correction_reset: tokio::sync::mpsc::Receiver<tokio::sync::oneshot::Sender<()>>,
        cancellation: tokio_util::sync::CancellationToken,
    }

    impl PendingHttp {
        async fn start(timeout_secs: u64) -> Self {
            use crate::{
                config::{AppConfig, EnvFileStore},
                models::{Catalog, RoutePlan},
            };
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let app = AppConfig::from_toml_str(&format!(
                r#"
                version = 1
                [routing]
                brain = "local_vlm"
                [providers.local_vlm]
                kind = "openai-compat"
                timeout_secs = {timeout_secs}
                endpoint = "http://{}/v1"
                model = "test"
                "#,
                listener.local_addr().unwrap()
            ))
            .unwrap();
            let model = RoutePlan::resolve(&app, &Catalog::builtin())
                .unwrap()
                .bind(&app, &EnvFileStore::new("unused"), None)
                .unwrap();
            let ctx = Ctx {
                deadline: Instant::now() + Duration::from_secs(20),
                ..context()
            };
            let input = stream::iter([BrainInput::Text("test".into())]).boxed();
            let cancellation = ctx.cancellation_token.clone();
            let mut owner_context = SessionContext::default();
            owner_context.configure_brain(Default::default(), true, None);
            let (_owner, tool_delta, correction_reset, mut events) =
                ExchangeContext::open_with_tool_delta(
                    snapshot(&owner_context, 1),
                    || None,
                    || model.brain.open(ctx, input),
                );
            assert!(matches!(
                events.next().await,
                Some(Ok(BrainEvent::EpochStarted { .. }))
            ));
            let (socket, _) = tokio::select! {
                request = read_request(&listener) => request,
                event = events.next() => panic!("before request: {event:?}"),
            };
            Self {
                socket,
                events,
                _owner,
                tool_delta,
                correction_reset,
                cancellation,
            }
        }

        async fn send(&mut self, data: &str) {
            self.socket.write_all(data.as_bytes()).await.unwrap();
        }

        async fn first_text(&mut self, tail: &str) {
            let first = json!({"choices":[{"delta":{"content":"first."}}]});
            self.send(&format!("{SSE_HEADERS}data: {first}\n\n{tail}"))
                .await;
            assert_eq!(
                self.events.next().await.unwrap().unwrap(),
                BrainEvent::TextDelta("first.".into())
            );
        }

        async fn empty_tool_deltas(&mut self) {
            let empty = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":""}}]}}]});
            self.send(&format!("data: {empty}\n\ndata: {empty}\n\n"))
                .await;
            // Confirm the body reached the decoder before advancing the clock.
            tokio::select! {
                changed = self.tool_delta.changed() => changed.unwrap(),
                event = self.events.next() => panic!("expected speech cutover: {event:?}"),
            }
        }

        async fn wait_cue(&mut self) {
            tokio::time::pause();
            let event = self.events.next().await;
            tokio::time::resume();
            assert!(
                matches!(
                    event,
                    Some(Ok(BrainEvent::WaitingOnModel {
                        elapsed_ms: 2000..3000
                    }))
                ),
                "{event:?}"
            );
        }

        async fn stall(&mut self) {
            tokio::time::pause();
            let after_cue = Instant::now();
            let event = self.events.next().await;
            assert!(
                matches!(event, Some(Err(ModelError::NoProgress(ref reason))) if reason == "model_stalled"),
                "{event:?}"
            );
            assert!((5900..6100).contains(&after_cue.elapsed().as_millis()));
            assert!(self.events.next().await.is_none());
        }
    }

    const SSE_HEADERS: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

    #[tokio::test]
    async fn voice_commits_the_first_sentence_and_cannot_regenerate_after_length() {
        let mut http = PendingHttp::start(20).await;
        http.send(&format!(
            "{SSE_HEADERS}data: {{\"choices\":[{{\"delta\":{{\"content\":\"first\"}}}}]}}\n\n"
        ))
        .await;
        assert!(
            timeout_at(
                Instant::now() + Duration::from_millis(60),
                http.events.next()
            )
            .await
            .is_err()
        );
        http.send("data: {\"choices\":[{\"delta\":{\"content\":\".\"}}]}\n\n")
            .await;
        for expected in ["first", "."] {
            assert_eq!(
                http.events.try_next().await.unwrap(),
                Some(BrainEvent::TextDelta(expected.into()))
            );
        }
        http.send(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
        )
        .await;
        assert!(
            matches!(http.events.try_next().await, Err(ModelError::Protocol(e)) if e.contains("incomplete"))
        );
        assert!(http.events.next().await.is_none());
    }

    #[tokio::test]
    async fn http_watchdog_respects_shorter_header_deadline() {
        let mut http = PendingHttp::start(1).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(matches!(
            http.events.next().await,
            Some(Err(ModelError::DeadlineExceeded))
        ));
    }

    #[tokio::test]
    async fn http_watchdog_allows_cold_start_before_headers() {
        let mut http = PendingHttp::start(20).await;
        http.wait_cue().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(8)).await;
        tokio::time::resume();
        http.first_text(
            "data: [DONE]

",
        )
        .await;
        assert_eq!(
            http.events.next().await.unwrap().unwrap(),
            BrainEvent::UtteranceComplete
        );
    }

    #[tokio::test]
    async fn http_watchdog_keeps_sse_data_until_delayed_blank_line() {
        let mut http = PendingHttp::start(20).await;
        let second = json!({"choices":[{"delta":{"content":"second"}}]});
        http.first_text(&format!("data: {second}\n")).await;
        http.wait_cue().await;
        http.send("\ndata: [DONE]\n\n").await;
        assert_eq!(
            http.events.next().await.unwrap().unwrap(),
            BrainEvent::TextDelta("second".into())
        );
        assert_eq!(
            http.events.next().await.unwrap().unwrap(),
            BrainEvent::UtteranceComplete
        );
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_pending_correction_reset() {
        let mut http = PendingHttp::start(20).await;
        let call = json!({"index":0,"id":"bad","function":{"name":"inspect","arguments":"{"}});
        let record =
            json!({"choices":[{"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]});
        http.send(&format!("{SSE_HEADERS}data: {record}\n\ndata: [DONE]\n\n"))
            .await;
        let ack = tokio::select! {
            ack = http.correction_reset.recv() => ack.unwrap(),
            event = http.events.next() => panic!("expected correction: {event:?}"),
        };
        assert!(http.events.next().now_or_never().is_none());
        http.cancellation.cancel();
        assert!(matches!(
            http.events.next().now_or_never(),
            Some(Some(Err(ModelError::Cancelled)))
        ));
        assert!(ack.is_closed());
    }

    #[tokio::test]
    async fn http_watchdog_counts_private_reasoning_without_emitting_text() {
        let mut http = PendingHttp::start(20).await;
        let start = Instant::now();
        http.send(SSE_HEADERS).await;
        for field in [
            "reasoning_content",
            "reasoning",
            "reasoning",
            "reasoning",
            "reasoning",
        ] {
            let reasoning = json!({"choices":[{"delta":{(field):"thinking"}}]});
            http.send(&format!("data: {reasoning}\n\n")).await;
            http.wait_cue().await;
        }
        assert!(start.elapsed() > Duration::from_secs(8));
        let final_text = json!({"choices":[{"delta":{"content":"Done"},"finish_reason":"stop"}]});
        http.send(&format!("data: {final_text}\n\ndata: [DONE]\n\n"))
            .await;
        assert_eq!(
            http.events.next().await.unwrap().unwrap(),
            BrainEvent::TextDelta("Done".into())
        );
        assert_eq!(
            http.events.next().await.unwrap().unwrap(),
            BrainEvent::UtteranceComplete
        );
    }

    #[tokio::test]
    async fn http_watchdog_empty_tool_deltas_cut_speech_without_resetting_wait() {
        let mut http = PendingHttp::start(20).await;
        http.first_text("").await;
        http.wait_cue().await;
        http.empty_tool_deltas().await;
        http.stall().await;
    }

    #[tokio::test]
    async fn http_watchdog_late_headers_do_not_restart_wait() {
        let mut http = PendingHttp::start(20).await;
        http.wait_cue().await;
        http.send(SSE_HEADERS).await;
        http.send("data: {\"choices\":[],\"usage\":{\"input_tokens\":1}}\n\n")
            .await;
        http.empty_tool_deltas().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(8)).await;
        assert!(http.events.next().now_or_never().is_none());
        assert!(matches!(
            http.events.next().await,
            Some(Err(ModelError::DeadlineExceeded))
        ));
    }

    pub(in crate::models) async fn two_frames(adapter: &str, records: &[Value]) -> Value {
        use crate::desktop::{Observation, Rect};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile = profile(adapter, &listener);
        profile.thinking = Some(true);
        profile.cache = Some(ProviderCacheConfig {
            anthropic_breakpoint: Some(true),
            cache_prompt: Some(false),
            id_slot: Some(3),
            keep_alive: Some("5m".into()),
            ..Default::default()
        });
        let model = brain::build(&profile, None).unwrap();
        let frame = |id| BrainInput::Observation {
            observation: Observation {
                observation_id: id,
                captured_at: Instant::now(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                frame: Arc::new(image::RgbaImage::new(2, 2)),
                monitors: vec![],
                active_window: None,
                pointer: None,
            },
            scene_revision: id,
        };
        let input = stream::iter([
            frame(1),
            BrainInput::Text("first".into()),
            frame(2),
            frame(3),
            BrainInput::Text("second".into()),
        ]);
        let server = async {
            let first = reply(&listener, records).await;
            let second = reply(&listener, records).await;
            assert_eq!(first["tools"], second["tools"]);
            second
        };
        let (events, body) = tokio::join!(
            model.open(context(), input.boxed()).try_collect::<Vec<_>>(),
            server
        );
        let sent: Vec<_> = events
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                BrainEvent::FrameDelivery {
                    delivery: crate::frame::FrameDelivery::Sent(id),
                    ..
                } => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [1, 3]);
        assert_eq!(body.to_string().matches("/9j/").count(), 1);
        body
    }

    async fn owner_request(
        model: &dyn Brain,
        listener: &TcpListener,
        snapshot: ExchangeSnapshot,
        text: &str,
        answer: &str,
    ) -> (Vec<BrainEvent>, Value) {
        let input = stream::iter([BrainInput::Text(text.into())]).boxed();
        let (_owner, output) =
            ExchangeContext::open(snapshot, || None, || model.open(context(), input));
        let records = [json!({"choices":[{"finish_reason":"stop","delta":{"content":answer}}]})];
        let (events, body) = tokio::join!(output.try_collect(), reply(listener, &records));
        (events.unwrap(), body)
    }

    #[tokio::test]
    async fn privacy_revocation_drops_queued_output_and_dormant_http_replay() {
        use crate::{context::test_stamp, desktop::ProtectionState};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        let mut stamp = test_stamp(12345);
        assert!(session.update_admission(stamp, ProtectionState::Ordinary, 1));
        session.commit_turn(1, "private-seed", "private-answer");
        let (_, first) = owner_request(
            &*model,
            &listener,
            snapshot(&session, 2),
            "private-turn",
            "ok",
        )
        .await;
        assert!(first.to_string().contains("private-seed"));

        let input = stream::iter([BrainInput::Text("private-next".into())]).boxed();
        let (owner, mut events) = ExchangeContext::open(
            snapshot(&session, 3),
            || None,
            || model.open(context(), input),
        );
        let records =
            [json!({"choices":[{"finish_reason":"stop","delta":{"content":"private-output"}}]})];
        let (delta, second) = tokio::join!(events.try_next(), reply(&listener, &records));
        assert!(matches!(delta.unwrap(), Some(BrainEvent::TextDelta(_))));
        assert!(second.to_string().contains("private-turn"));

        // Owner's watch skips the revoked interval. The queued completion is
        // still bound to that interval and must not reach the new invocation.
        session.revoke_privacy(3);
        stamp.visibility_revision += 1;
        assert!(session.update_admission(stamp, ProtectionState::Ordinary, 4));
        owner.send_replace(snapshot(&session, 4));
        assert!(matches!(
            events.try_next().await,
            Err(ModelError::Cancelled)
        ));
        let (events, fresh) =
            owner_request(&*model, &listener, snapshot(&session, 4), "new-turn", "ok").await;
        assert!(matches!(
            events.first(),
            Some(BrainEvent::EpochStarted {
                prompt_epoch: EpochId(2),
                ..
            })
        ));
        let body = fresh.to_string();
        assert!(body.contains("new-turn") && !body.contains("private-"));
    }

    #[tokio::test]
    async fn privacy_revocation_clears_thumbnails_and_rejects_old_pixels_after_clear() {
        use crate::{
            context::test_stamp,
            desktop::{ObservationRef, ProtectionState},
            models::exchange::interactive::tests::observation,
        };
        let mut session = SessionContext::default();
        let mut stamp = test_stamp(12345);
        let source = |id: u64| ObservationRef {
            surface_id: 12345,
            observation_id: id.try_into().unwrap(),
        };
        assert!(session.update_admission(stamp, ProtectionState::Ordinary, 1));
        session.observe_screen(source(1), 7, None, true);
        let mut screens = Screens::default();
        let old = snapshot(&session, 1);
        for id in 1..=2 {
            if id == 2 {
                session.observe_screen(source(id), 7, None, true);
            }
            screens
                .push(
                    observation(id, id as u8),
                    7,
                    Some(old.clone()),
                    Some((3, 32)),
                )
                .await
                .unwrap();
        }
        assert_eq!(screens.previous.len(), 1);
        session.revoke_privacy(1);
        assert!(matches!(
            screens
                .push(observation(3, 3), 7, Some(old), Some((3, 32)))
                .await,
            Err(ModelError::Cancelled)
        ));
        assert!(screens.previous.is_empty() && screens.latest.is_none());
        stamp.protection_revision += 1;
        assert!(session.update_admission(stamp, ProtectionState::Ordinary, 2));
        session.observe_screen(source(4), 7, None, true);
        let fresh = snapshot(&session, 2);
        assert!(
            screens
                .push(observation(2, 2), 7, Some(fresh.clone()), Some((3, 32)))
                .await
                .is_err()
        );
        screens
            .push(observation(4, 4), 7, Some(fresh), Some((3, 32)))
            .await
            .unwrap();
        assert!(screens.previous.is_empty());
    }

    #[tokio::test]
    async fn loopback_wait_demands_paced_frames_and_sends_only_the_last_four() {
        use crate::{
            control::{CommandOrigin, TaskOutcome, start_control},
            desktop::{FakeDesktop, MonitorInfo, Rect},
            overlay::FakeOverlay,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut models = crate::models::routing::build_models(&Default::default()).unwrap();
        models.brain = brain::build(&profile("openai-compat", &listener), None).unwrap();
        models.capabilities.declared.structured_tools = StructuredTools::Declared;
        let desktop = Arc::new(
            FakeDesktop::with_monitors(vec![MonitorInfo {
                id: "screen".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 32,
                    height: 32,
                },
                primary: true,
                scale_factor: 1.0,
                work_area: None,
            }])
            .unwrap(),
        );
        let control = start_control(
            Default::default(),
            desktop.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            models,
        )
        .await
        .unwrap();
        let call = |name: &str, args: Value| {
            json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
                {"index":0,"id":name,"function":{"name":name,"arguments":args.to_string()}}
            ]}}]})
        };
        let server = async {
            reply(&listener, &[call("wait", json!({"ms":500}))]).await;
            let finish = [call(
                "finish",
                json!({"status":"completed","summary":"seen"}),
            )];
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            let mut shade = 0u8;
            let request = reply(&listener, &finish);
            tokio::pin!(request);
            loop {
                tokio::select! {
                    body = &mut request => break body,
                    _ = tick.tick() => {
                        shade = shade.wrapping_add(10);
                        desktop.set_frame(image::RgbaImage::from_pixel(32,32,image::Rgba([shade;4]))).unwrap();
                    }
                }
            }
        };
        let (outcome, body) = tokio::join!(
            control.command_with_origin(CommandOrigin::Cli, "watch the screen".into()),
            server
        );
        assert_eq!(outcome.unwrap(), TaskOutcome::Completed);
        assert_eq!(body.to_string().matches("/9j/").count(), 4);
        assert!(desktop.observation_metadata().len() > 4);
    }

    #[tokio::test]
    async fn replay_waits_for_the_whole_tool_batch_and_rebuilds_once_at_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::chat::Chat::new_with_motor(
            &ProfileConfig {
                context_window: Some(32_768),
                ..profile("openai-compat", &listener)
            },
            None,
            MotorMode::Direct,
            Vision::default(),
        )
        .unwrap();
        let mut session = SessionContext::default();
        owner_request(&model, &listener, snapshot(&session, 1), "seed", "ok").await;
        session.commit_turn(1, "seed", "ok");
        let transcript = model.sessions.lock().await[&context().session_id].clone();
        let prefix = transcript.lock().await.replay.bytes.clone();

        let input = stream::iter([BrainInput::Text("x".repeat(60_000))]);
        let (_owner, output) = ExchangeContext::open(
            snapshot(&session, 2),
            || None,
            || model.open(context(), input.boxed()),
        );
        let calls = [
            json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
                {"index":0,"id":"a","function":{"name":"inspect","arguments":format!("{}{{}}", " ".repeat(17000))}},
                {"index":1,"id":"b","function":{"name":"inspect","arguments":"{}"}}
            ]}}]}),
        ];
        let (events, first) =
            tokio::join!(output.try_collect::<Vec<_>>(), reply_raw(&listener, &calls));
        events.unwrap();
        assert!(first.starts_with(&prefix));
        let staged = {
            let history = transcript.lock().await;
            assert_eq!(history.pending.len(), 2);
            assert_eq!(history.replay.committed, prefix.len());
            assert!(tokens(&history.replay.bytes[history.replay.start..]) >= 24_576);
            history.replay.bytes.clone()
        };

        let results = stream::iter(["a", "b"].map(|id| BrainInput::ToolResult {
            command_id: id.into(),
            result: ResultMsg::Failed("unavailable".into()),
        }));
        let (_owner, output) = ExchangeContext::open(
            snapshot(&session, 2),
            || None,
            || model.open(context(), results.boxed()),
        );
        let answer = [json!({"choices":[{"finish_reason":"stop","delta":{"content":"settled"}}]})];
        let (events, second) = tokio::join!(
            output.try_collect::<Vec<_>>(),
            reply_raw(&listener, &answer)
        );
        assert_eq!(events.unwrap().last(), Some(&BrainEvent::UtteranceComplete));
        assert!(!second.starts_with(&staged));
        assert!(tokens(&second) < 18_432);
        let body: Value = serde_json::from_slice(&second).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[messages.len() - 2]["tool_call_id"], "a");
        assert_eq!(messages[messages.len() - 1]["tool_call_id"], "b");
        assert_eq!(
            messages[messages.len() - 3]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(model.usage().rotations, 1);
        {
            let history = transcript.lock().await;
            assert_eq!(history.replay.committed, history.replay.bytes.len());
            assert!(history.replay.committed_bytes() < 18_432);
        }

        session.commit_turn(2, "look", "settled");
        let (_, third) =
            owner_request(&model, &listener, snapshot(&session, 3), "next", "ok").await;
        let text = third["messages"].to_string();
        assert_eq!(text.matches("settled").count(), 1);
        assert_eq!(text.matches("tool_calls").count(), 1);
        {
            let history = transcript.lock().await;
            assert!(
                history.epoch.snapshot().summary.len() + history.replay.committed_bytes() <= 18_432
            );
        }
        owner_request(&model, &listener, snapshot(&session, 4), "again", "ok").await;
        assert_eq!(model.usage().rotations, 1);
    }

    #[tokio::test]
    async fn standalone_summary_evictions_never_slide_the_http_prefix() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let input =
            stream::iter((0..10).map(|i| BrainInput::Text(format!("{i}{}", "x".repeat(490)))));
        let server = async {
            let answer = [json!({"choices":[{"finish_reason":"stop","delta":{"content":"ok"}}]})];
            let mut previous = Vec::new();
            for _ in 0..10 {
                let body = reply_raw(&listener, &answer).await;
                assert!(body.starts_with(&previous));
                previous = body.strip_suffix(b"]}").unwrap().to_vec();
            }
        };
        let (events, ()) = tokio::join!(
            model.open(context(), input.boxed()).try_collect::<Vec<_>>(),
            server
        );
        events.unwrap();
        assert_eq!(model.usage().rotations, 0);
    }

    #[tokio::test]
    async fn replay_high_water_installs_the_latest_owner_fold_in_a_new_epoch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile = profile("openai-compat", &listener);
        profile.context_window = Some(16384);
        profile.cache = Some(ProviderCacheConfig {
            cache_prompt: Some(true),
            ..Default::default()
        });
        let model = brain::build(&profile, None).unwrap();
        let mut session = SessionContext::default();
        session.commit_turn(1, "old", "seed");
        session.pin(AnchorKind::Fact, "temporary").unwrap();
        let (_, first) =
            owner_request(&*model, &listener, snapshot(&session, 2), "first", "ok").await;
        session.clear_pin(0).unwrap();
        session.commit_turn(2, "first", "ok");
        session.commit_turn(3, &"界".repeat(2_000), "");
        assert!(session.local_evictions > 0);
        let large = "x".repeat(64 * 1024);
        let (_, second) =
            owner_request(&*model, &listener, snapshot(&session, 4), "second", &large).await;
        assert_eq!(first["messages"][0], second["messages"][0]);
        assert_eq!(first["messages"][1], second["messages"][1]);
        assert_eq!(second["messages"][0]["role"], "system");
        assert_eq!(second["messages"][2]["content"], "first");
        assert_eq!(second["messages"][3]["content"], "ok");
        assert_eq!(second["messages"][4]["content"], "second");
        assert!(!second.to_string().contains("temporary"));
        assert_eq!(first["tools"], second["tools"]);
        assert_eq!(model.usage().rotations, 0);

        session.commit_turn(4, "second", &large);
        let (events, third) =
            owner_request(&*model, &listener, snapshot(&session, 5), "next", "ok").await;
        assert!(matches!(
            events.first(),
            Some(BrainEvent::EpochStarted {
                prompt_epoch: EpochId(2),
                ..
            })
        ));
        assert_eq!(model.usage().rotations, 1);
        assert_eq!(third["cache_prompt"], true);
        assert_eq!(third["messages"].as_array().unwrap().len(), 3);
        let prefix = third["messages"][1]["content"].as_str().unwrap();
        assert!(prefix.contains("Large prior turn omitted") && !prefix.contains("temporary"));
        assert!(prefix.len() < large.len());
    }

    #[tokio::test]
    async fn guide_rotates_before_the_restricted_tools_are_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        let (_, first) =
            owner_request(&*model, &listener, snapshot(&session, 1), "start", "ok").await;
        session.commit_turn(1, "start", "ok");
        let mut guide = snapshot(&session, 2);
        Arc::make_mut(&mut guide.handover).snapshot.task_kind = TaskKind::Guide;
        let (events, second) = owner_request(&*model, &listener, guide, "look", "ok").await;
        let can_click = |body: &Value| {
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "click")
        };
        assert!(can_click(&first) && !can_click(&second));
        assert!(matches!(
            events.first(),
            Some(BrainEvent::EpochStarted {
                prompt_epoch: EpochId(2),
                ..
            })
        ));
        assert_eq!(second["messages"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn memory_rotation_uses_the_drained_owner_fold_once() {
        owner_memory_rotation(false).await;
    }

    #[tokio::test]
    async fn interrupted_memory_flush_rebuilds_before_the_replacement_exchange_uploads() {
        owner_memory_rotation(true).await;
    }

    async fn owner_memory_rotation(interrupt: bool) {
        use crate::config::{MemoryRevision, MemorySnapshot};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        session.commit_turn(1, "early", "saved");
        let mut ctx = context();
        ctx.memory.enabled = true;
        let memory = |revision| {
            Some(MemorySnapshot {
                profile: Default::default(),
                revision: MemoryRevision(revision),
                text: format!("reference {revision}"),
            })
        };
        ctx.memory.snapshot = memory(0);
        session.reload_memory(memory(1)).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let input = stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|i| (i, rx)) });
        let (owner, mut output) = ExchangeContext::open(
            snapshot(&session, 2),
            || None,
            || model.open(ctx.clone(), input.boxed()),
        );
        tx.send(BrainInput::Text("later".into())).unwrap();
        let records = [json!({"choices":[{"finish_reason":"stop","delta":{"content":"settled"}}]})];
        let first_turn = async {
            while output.try_next().await.unwrap().unwrap() != BrainEvent::UtteranceComplete {}
        };
        let ((), first) = tokio::join!(first_turn, reply(&listener, &records));
        assert!(first.to_string().contains("reference 1"));

        session.reload_memory(memory(2)).unwrap();
        let changed = snapshot(&session, 2);
        let rotation = EpochRotation {
            prompt_epoch: EpochId(1),
            connection_id: ConnectionId(1),
            reason: EpochRotationReason::MemoryReloaded,
        };
        tx.send(BrainInput::FlushEpoch {
            rotation,
            replacement: Arc::new(changed.handover.snapshot.clone()),
        })
        .unwrap();
        owner.send_replace(changed);
        assert!(matches!(
            output.try_next().await.unwrap(),
            Some(BrainEvent::EpochStarted { .. })
        ));
        assert_eq!(
            output.try_next().await.unwrap(),
            Some(BrainEvent::BarrierReady(rotation))
        );
        session.commit_turn(2, "later", "settled");
        let (_owner, output) = if interrupt {
            // Retire the stream before its grant. The same profile is now empty.
            drop(output);
            drop(owner);
            let mut cleared = memory(3).unwrap();
            cleared.text.clear();
            session.reload_memory(Some(cleared)).unwrap();
            ctx.memory.snapshot = session.memory.clone();
            let mut next = snapshot(&session, 3);
            next.response.exchange.exchange_id += 1;
            let input = stream::iter([BrainInput::Text("next".into())]);
            ExchangeContext::open(next, || None, || model.open(ctx, input.boxed()))
        } else {
            owner.send_replace(snapshot(&session, 3));
            tx.send(BrainInput::RotateEpoch(rotation)).unwrap();
            tx.send(BrainInput::Text("next".into())).unwrap();
            drop(tx);
            (owner, output)
        };
        let (events, second) =
            tokio::join!(output.try_collect::<Vec<_>>(), reply(&listener, &records));
        assert!(
            !events
                .unwrap()
                .contains(&BrainEvent::BarrierReady(rotation))
        );
        let prefix = second["messages"][1]["content"].as_str().unwrap();
        assert!(!second.to_string().contains("reference 1"));
        assert_eq!(prefix.contains("reference 2"), !interrupt);
        assert_eq!(prefix.matches("settled").count(), 1);
        assert_eq!(model.usage().rotations, 1);
    }

    #[tokio::test]
    async fn owner_frame_receipt_requires_the_accepted_offer_and_current_surface() {
        use crate::desktop::{Observation, Rect};

        for retire in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
            let initial = snapshot(&SessionContext::default(), 1);
            let mut expected = initial.response.exchange;
            expected.prompt_epoch = EpochId(1);
            let frame = BrainInput::Observation {
                observation: Observation {
                    observation_id: 19,
                    captured_at: Instant::now(),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 2,
                    },
                    frame: Arc::new(image::RgbaImage::new(2, 2)),
                    monitors: vec![],
                    active_window: None,
                    pointer: None,
                },
                scene_revision: 7,
            };
            let input = stream::iter([frame, BrainInput::Text("inspect".into())]).boxed();
            let (owner, events) =
                ExchangeContext::open(initial, || None, || model.open(context(), input));
            let server = async {
                let records =
                    [json!({"choices":[{"finish_reason":"stop","delta":{"content":"ok"}}]})];
                let body = reply(&listener, &records).await;
                assert!(body.to_string().contains("/9j/"));
                if retire {
                    owner.send_modify(|s| s.surface.binding_generation += 1);
                }
            };
            let (events, ()) = tokio::join!(events.collect::<Vec<_>>(), server);
            let receipts = events
                .iter()
                .filter_map(|event| match event {
                    Ok(BrainEvent::FrameReceipt { delivery, .. }) => Some(delivery),
                    Ok(BrainEvent::FrameDelivery { .. }) => panic!("unexpected unbound receipt"),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if retire {
                assert!(receipts.is_empty());
                assert!(matches!(events.last(), Some(Err(ModelError::Cancelled))));
            } else {
                assert_eq!(receipts.len(), 1, "{events:?}");
                let receipt = receipts[0];
                assert_eq!(receipt.source.surface_id, 12345);
                assert_eq!(receipt.view, FrameView::Clean);
                assert_eq!(
                    receipt.inference_ack(expected, receipt.frame, None),
                    Some(crate::frame::FrameDelivery::Sent(19))
                );
            }
        }
    }

    #[tokio::test]
    async fn cached_objective_and_task_facts_follow_committed_items_and_precede_the_prompt() {
        use crate::{
            context::TaskRecord,
            control::{Effect, StepRef},
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile = profile("openai-compat", &listener);
        profile.cache = Some(ProviderCacheConfig {
            cache_prompt: Some(true),
            ..Default::default()
        });
        let model = brain::build(&profile, None).unwrap();
        let mut session = SessionContext::default();
        session.set_objective(1, "old objective");
        owner_request(
            &*model,
            &listener,
            snapshot(&session, 1),
            "first",
            "accepted",
        )
        .await;
        session.set_objective(2, "current objective");
        let mut task = TaskRecord::new(
            StepRef {
                origin: snapshot(&session, 2).response.origin,
                proposal_id: 3,
                step_index: 0,
            },
            Effect::DesktopInput,
        );
        task.dispatch = Some(crate::control::DispatchDisposition::Partial);
        session.record_task(task);
        let (_, body) =
            owner_request(&*model, &listener, snapshot(&session, 2), "second", "done").await;
        let messages = &body["messages"];
        assert_eq!(messages[1]["content"], "first");
        assert_eq!(messages[2]["content"], "accepted");
        let live = messages[3]["content"].as_str().unwrap();
        assert!(live.starts_with("Current objective: \"current objective\"\nTask outcome:"));
        assert_eq!(messages[4]["content"], "second");
        assert!(!messages.to_string().contains("old objective"));
    }

    #[tokio::test]
    async fn open_captures_owner_synchronously_and_uses_latest_projection_and_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-compat", &listener), None).unwrap();
        let mut session = SessionContext::default();
        let input = stream::iter([BrainInput::Text("next".into())]).boxed();
        let (owner, output) = ExchangeContext::open(
            snapshot(&session, 1),
            || None,
            || model.open(context(), input),
        );
        assert!(ExchangeContext::current().is_none());
        session.commit_turn(1, "earlier", "saved");
        session.set_objective(2, "find files");
        session.pin(AnchorKind::Constraint, "stay local").unwrap();
        owner.send_replace(snapshot(&session, 2));
        let records = [
            json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
                {"id":"a","function":{"name":"inspect","arguments":"{}"}}
            ]}}]}),
        ];
        let (events, body) =
            tokio::join!(output.try_collect::<Vec<_>>(), reply(&listener, &records));
        let events = events.unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            r#"Session history: "user: earlier — assistant: saved""#
        );
        assert_eq!(body["messages"][2]["content"], "next");
        let live = body["messages"][3]["content"].as_str().unwrap();
        assert!(live.contains("find files") && live.contains("stay local"));
        assert!(!body.to_string().contains("12345"));
        assert!(
            matches!(events.last(), Some(BrainEvent::Update { envelope, .. }) if envelope.generation_id == 2)
        );
    }

    #[tokio::test]
    async fn finished_anthropic_result_stays_separate_from_the_next_user_message() {
        use crate::{control::Timings, desktop::Receipt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("anthropic", &listener), None).unwrap();
        let now = Instant::now();
        let input = stream::iter([
            BrainInput::Text("clear".into()),
            BrainInput::ToolResult {
                command_id: "a".into(),
                result: ResultMsg::Executed {
                    receipt: Receipt {
                        observation_id: 1,
                        started_at: now,
                        completed_at: now,
                    },
                    timings: Timings {
                        queued: Duration::ZERO,
                        grounding: None,
                        execution: Duration::ZERO,
                    },
                },
            },
            BrainInput::Text("next".into()),
            BrainInput::Text("again".into()),
        ]);
        let server = async {
            let stop = json!({"type":"message_stop"});
            let call = json!({"type":"content_block_start","content_block":{
                "type":"tool_use","id":"a","name":"clear","input":{}
            }});
            reply(
                &listener,
                &[
                    call,
                    json!({"type":"content_block_stop","index":0}),
                    stop.clone(),
                ],
            )
            .await;
            reply(&listener, std::slice::from_ref(&stop)).await;
            let second = reply(&listener, std::slice::from_ref(&stop)).await;
            let third = reply(&listener, &[stop]).await;
            (second, third)
        };
        let output = model.open(context(), input.boxed()).try_collect::<Vec<_>>();
        let (events, (second, third)) = tokio::join!(output, server);
        events.unwrap();
        let messages = second["messages"].as_array().unwrap();
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "a");
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 1);
        assert_eq!(messages[3]["content"], "next");
        assert_eq!(
            serde_json::to_vec(messages).unwrap(),
            serde_json::to_vec(&third["messages"].as_array().unwrap()[..4]).unwrap()
        );
        assert_eq!(second["tools"], third["tools"]);
        assert_eq!(model.usage().rotations, 0);
    }

    #[tokio::test]
    async fn responses_request_has_one_live_image_and_no_server_continuation() {
        let profile = serde_json::from_value(json!({
            "adapter":"openai-responses", "model":"test", "cache":{"cache_prompt":true}
        }))
        .unwrap();
        let client =
            brain::responses::Responses::new(&profile, None, MotorMode::Direct, Vision::default())
                .unwrap();
        let mut history = Transcript::default();
        let session = SessionContext::default();
        let handover = session.handover(CapabilityRole::Brain, TaskKind::Run);
        history.epoch.install(
            &context(),
            Arc::new(handover.snapshot.clone()),
            SessionMemory::default(),
        );
        history.replay =
            Replay::new(&client.config, &client.codec, &mut history.epoch, None).unwrap();
        let mut turn = Turn {
            items: vec![client.codec.user("first")],
            images: vec!["first-frame".into()],
            image_cost: 1,
            thumbnail_edge: 0,
            scene: Scene::default(),
            live: None,
            owner: None,
            offered: None,
        };
        let body = |history: &Transcript, turn: &mut Turn, staged: &mut Vec<u8>| {
            let offset = Client::<brain::responses::ResponsesCodec>::stage(turn, staged).unwrap();
            let request = client
                .request(history, turn, staged, offset)
                .unwrap()
                .build()
                .unwrap();
            serde_json::from_slice::<Value>(request.body().unwrap().as_bytes().unwrap()).unwrap()
        };
        let mut staged = Vec::new();
        let first = body(&history, &mut turn, &mut staged);
        assert_eq!(first["input"][0]["content"][1]["type"], "input_image");
        history.replay.bytes.append(&mut staged);
        encode_items(
            &mut history.replay.bytes,
            &[json!({"type":"function_call","call_id":"a","name":"inspect","arguments":"{}"})],
        );
        let result = json!({"type":"function_call_output","call_id":"a","output":"ok"});
        turn.items = vec![result.clone()];
        turn.images = vec!["current-frame".into()];
        let second = body(&history, &mut turn, &mut staged);
        assert_eq!(second["store"], false);
        assert_eq!(second["cache_prompt"], true);
        assert!(
            second.get("previous_response_id").is_none() && second.get("conversation").is_none()
        );
        assert_eq!(second["input"][2], result);
        assert_eq!(
            second["input"][3]["content"][0]["image_url"],
            "data:image/jpeg;base64,current-frame"
        );
        assert_eq!(second.to_string().matches("input_image").count(), 1);
        assert!(!second.to_string().contains("first-frame"));
    }

    #[tokio::test]
    async fn unverified_responses_endpoint_is_refused_before_upload() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = brain::build(&profile("openai-responses", &listener), None).unwrap();
        let input = stream::iter([BrainInput::Text("private".into())]).boxed();
        let mut output = model.open(context(), input);
        tokio::select! {
            _ = listener.accept() => panic!("connected before verifying store:false"),
            result = output.try_next() => assert!(matches!(
                result, Err(ModelError::Config(message)) if message.contains("store:false")
            )),
        }
    }

    #[tokio::test]
    async fn irreducible_summary_above_high_water_triggers_zero_redundant_rotations() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = profile("openai-compat", &listener);
        cfg.context_window = Some(8192);
        cfg.cache = Some(ProviderCacheConfig {
            cache_prompt: Some(true),
            ..Default::default()
        });
        let client =
            brain::chat::Chat::new_with_motor(&cfg, None, MotorMode::Direct, Vision::default())
                .unwrap();
        let mut session = SessionContext::default();
        session.commit_turn(1, "prior task", &"retained summary ".repeat(18));
        let owner_snap = snapshot(&session, 2);
        let plan = ReplaySpan::plan(client.config.capabilities, 0, 0).unwrap();
        let mut history = Transcript::default();
        history.epoch.install(
            &context(),
            Arc::new(owner_snap.handover.brain_snapshot(plan.context)),
            SessionMemory::default(),
        );
        history.replay = Replay::new(
            &client.config,
            &client.codec,
            &mut history.epoch,
            plan.output,
        )
        .unwrap();
        let prefix_0 = history.replay.bytes.clone();
        let summary_0 = history.epoch.snapshot().summary.clone();
        let summary_tok = tokens(summary_0.as_bytes());
        assert!(summary_tok > 0);
        let overhead = history.replay.prefix_tokens.saturating_sub(summary_tok);
        let image_cost = plan.high.saturating_add(120).saturating_sub(overhead);
        let (_state_tx, state_rx) = watch::channel(owner_snap.clone());
        let (delta_tx, _delta_rx) = watch::channel(0);
        let (reset_tx, _reset_rx) = tokio::sync::mpsc::channel(1);
        let owner_ctx = ExchangeContext {
            state: state_rx,
            tool_delta: delta_tx,
            correction_reset: reset_tx,
            position: Arc::new(|| None),
        };
        let events = output(context(), move |events| async move {
            for _ in 0..20 {
                let mut turn = Turn {
                    items: vec![client.codec.user("ok")],
                    images: vec!["frame".into()],
                    image_cost,
                    thumbnail_edge: 0,
                    scene: Scene::default(),
                    live: None,
                    owner: Some((&owner_ctx, owner_snap.clone())),
                    offered: None,
                };
                let mut staged = Vec::new();
                Client::<brain::chat::Protocol>::stage(&turn, &mut staged)?;
                client
                    .admit(
                        &context(),
                        &mut history,
                        &mut turn,
                        false,
                        &mut staged,
                        &events,
                    )
                    .await?;
                assert_eq!(client.usage().rotations, 0);
                assert_eq!(history.epoch.snapshot().summary, summary_0);
                assert_eq!(history.replay.bytes, prefix_0);
            }

            // Once exact history pushes total past input ceiling, a real fold fires once.
            encode_items(
                &mut history.replay.bytes,
                &[client.codec.user(&"e".repeat(2400))],
            );
            history.replay.committed = history.replay.bytes.len();
            let mut turn = Turn {
                items: vec![client.codec.user("ok")],
                images: vec!["frame".into()],
                image_cost,
                thumbnail_edge: 0,
                scene: Scene::default(),
                live: None,
                owner: Some((&owner_ctx, owner_snap.clone())),
                offered: None,
            };
            let mut staged = Vec::new();
            Client::<brain::chat::Protocol>::stage(&turn, &mut staged)?;
            client
                .admit(
                    &context(),
                    &mut history,
                    &mut turn,
                    false,
                    &mut staged,
                    &events,
                )
                .await?;
            assert_eq!(client.usage().rotations, 1);
            Ok(())
        });
        events.try_collect::<Vec<_>>().await.unwrap();
    }
}
