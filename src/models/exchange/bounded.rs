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
    context::BudgetAction,
    control::{ResultMsg, TaskKind, Update},
    models::{
        Brain, BrainEvent, BrainInput, BrainVisual, CapabilityRole, Ctx, FINISH_TOOL_NAME, Input,
        ModelError, Output, ProfileConfig, StructuredTools,
        brain::{
            MotorMode, Usage, UsageMeter, Vision, anthropic,
            chat::Call,
            history::{
                EpochRotationReason, HttpEpoch, SessionMemory, declarations_for_mode, load_memory,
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

/// Provider counters are cumulative within one attempt. The last report
/// survives cancellation, invalid tools and rate-limited retries.
pub(in crate::models) struct BoundedWire<'a> {
    records: Records,
    deadline: Instant,
    billing: &'a Billing,
    _permit: Option<MutexGuard<'a, ()>>,
    reports: Reports<'a>,
    report: Value,
    anthropic: bool,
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
        // A fresh deadline covers admission, headers and the entire response body.
        let deadline = Instant::now()
            .checked_add(request_timeout(billing, timeout_secs))
            .unwrap_or(ctx.deadline);
        let (permit, records) = timeout_at(deadline, async {
            let permit = billing.reserve_http().await?;
            ctx.check_budget()?;
            let pending = dispatch(deadline)?;
            trace::http_request();
            Ok::<_, AttemptError>((permit, pending.await?))
        })
        .await
        .map_err(|_| ModelError::DeadlineExceeded)??;
        Ok(Self {
            records,
            deadline,
            billing,
            _permit: permit,
            reports,
            report: Value::Null,
            anthropic: false,
        })
    }

    pub(in crate::models) async fn next(&mut self) -> Result<Option<Value>, AttemptError> {
        let Some(mut event) = timeout_at(self.deadline, self.records.next_attempt())
            .await
            .map_err(|_| ModelError::DeadlineExceeded)??
        else {
            return Ok(None);
        };
        if let Reports::Gateway(meter) = self.reports {
            self.billing.gateway_usage(meter, &event);
        } else if event.get("usageMetadata").is_some() {
            self.report = gemini_usage(&event["usageMetadata"]);
        } else if event.get("eval_count").is_some() || event.get("prompt_eval_count").is_some() {
            self.report = ollama::usage(&event);
        } else if event.pointer("/message/usage").is_some() || self.anthropic {
            self.anthropic = true;
            anthropic::read_usage(&mut self.report, &event);
        } else if event["response"]["usage"].is_object() {
            self.report = event["response"]["usage"].take();
        } else if event["usage"].is_object() {
            self.report = event["usage"].take();
        }
        Ok(Some(event))
    }
}

impl Drop for BoundedWire<'_> {
    fn drop(&mut self) {
        if self.report.is_object() {
            if self.anthropic {
                anthropic::usage(&mut self.report);
            }
            if let Reports::Cumulative(Some(meter)) = self.reports {
                meter.record(&self.report);
            }
            self.billing.settle_usage(&self.report);
        }
    }
}

pub(in crate::models) struct Assistant {
    pub text: String,
    pub calls: Vec<Call>,
    pub items: Vec<Value>,
}

pub(in crate::models) trait Codec: Clone + Send + Sync + 'static {
    type Reply: Default + Send;
    const CHAT: bool = false;
    fn drain_usage(&self) -> bool {
        true
    }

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
    fn request(
        &self,
        config: &Settings,
        tools: Vec<Value>,
        epoch: &HttpEpoch,
        messages: Vec<Value>,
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
    vision: Vision,
    timeout_secs: Option<u64>,
    tools: bool,
    blocks: bool,
    still: bool,
    billing: Billing,
    usage: UsageMeter,
}

type Sessions = Mutex<HashMap<String, Arc<Mutex<Transcript>>>>;

// Exclude static instructions, tools, durable references and the live tail.
// A rebuild keeps just the rolling summary, even with four-byte characters.
const REPLAY_LOW_WATER: usize = 4 * SessionMemory::MAX_CHARS;
const REPLAY_HIGH_WATER: usize = 64 * 1024;

#[derive(Clone)]
pub(in crate::models) struct Client<C> {
    config: Settings,
    codec: C,
    sessions: Arc<Sessions>,
}

#[derive(Default)]
struct Transcript {
    epoch: HttpEpoch,
    projection: Option<Arc<EpochSnapshot>>,
    heard_revision: u64,
    replay: Replay,
    still: bool,
    response: Option<ResponseBinding>,
    pending: Vec<(Call, Update)>,
    results: Vec<ResultMsg>,
    refused_batches: u8,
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
    fn new<C: Codec>(cfg: &Settings, codec: &C, epoch: &mut HttpEpoch) -> Result<Self, ModelError> {
        let tools = if cfg.tools {
            declarations_for_mode(cfg.motor, epoch.mode(), cfg.blocks, cfg.still)
        } else {
            Vec::new()
        };
        let mut prefix = Vec::new();
        for text in epoch.render_prefix(cfg.cached_prefix) {
            prefix.push(codec.user(&text));
        }

        // Let the codec validate the endpoint and construct its envelope once
        // per epoch. Only the top-level message array grows between requests.
        let (client, request) = codec.request(cfg, tools, epoch, prefix)?.build_split();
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
            start: bytes.len(),
            committed: bytes.len(),
            batch_start: bytes.len(),
            bytes,
        })
    }

    fn committed_bytes(&self) -> usize {
        self.committed - self.start
    }
}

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
        edge: Option<u32>,
    ) -> Result<(), ModelError> {
        if let Some((prior, _, captured)) = self.latest.take() {
            if prior.bounds != frame.bounds
                || prior.monitors != frame.monitors
                || captured.as_ref().map(|s| (&s.response, s.surface))
                    != owner.as_ref().map(|s| (&s.response, s.surface))
            {
                self.previous.clear();
            } else if let Some(edge) = edge
                && prior.frame != frame.frame
            {
                if self.previous.len() == 3 {
                    self.previous.pop_front();
                }
                self.previous.push_back(
                    crate::models::brain::media::jpeg(prior.frame, edge.min(384)).await?,
                );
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
    scene: Scene,
    live: Option<String>,
    owner: Option<(&'a ExchangeContext, &'a ExchangeSnapshot)>,
    offered: Option<FrameDelivery>,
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
    fn check_response(&self, epoch: &HttpEpoch) -> Result<(), ModelError> {
        if let Some((owner, expected)) = self.owner
            && !owner.latest().is_some_and(|current| {
                current.surface == expected.surface
                    && same_response(&expected.response, &current.response, epoch)
            })
        {
            return Err(ModelError::Cancelled);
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
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

enum AfterTools {
    Pending,
    Respond(Vec<Value>, u8),
}

impl Transcript {
    fn enter(
        &mut self,
        generation: u64,
        response: Option<&ResponseBinding>,
    ) -> Result<(), ModelError> {
        if self.generation.is_some_and(|last| last > generation) {
            return Err(ModelError::Cancelled);
        }
        // A replacement exchange cannot inherit an old rotation grant.
        if let Some(old) = &self.response
            && response.is_none_or(|new| new.exchange.exchange_id != old.exchange.exchange_id)
            && self.epoch.retire_rotation()
        {
            self.projection = None;
        }
        let changed = match (&self.response, response) {
            (Some(expected), Some(current)) => !same_response(expected, current, &self.epoch),
            (None, None) => false,
            _ => true,
        };
        if self.generation != Some(generation) || changed {
            // Never replay unanswered tools on a new generation.
            self.replay.bytes.truncate(self.replay.committed);
            self.epoch.abort_staged();
            self.pending.clear();
            self.results.clear();
            self.refused_batches = 0;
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
                .prepare(ctx, item, idle, false, &config.usage, events)
                .await;
        }

        // Keep the current signed call and every sibling result together.
        // Everything before that batch is foldable at its final receipt.
        let settling = matches!(item, BrainInput::ToolResult { command_id, .. }
            if self.results.len() + 1 == self.pending.len()
                && self.pending.last().is_some_and(|(call, _)| &call.id == command_id));
        let foldable = if settling {
            self.replay.batch_start - self.replay.start
        } else {
            self.replay.committed_bytes()
        };
        let compact = (settling
            || (idle && matches!(item, BrainInput::Text(_) | BrainInput::Continue)))
            && self.epoch.pending_rotation().is_none()
            && self.replay.template.is_some()
            && BudgetAction::per_request(
                self.epoch.snapshot().summary.len() + foldable,
                REPLAY_HIGH_WATER,
            ) == BudgetAction::RebuildPrompt;
        let idle = idle || compact;
        if settling && compact && owner.is_none() {
            self.epoch.commit_staged();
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
                        || compact
                }),
            };
            if rebuild {
                let mut snapshot = next.clone();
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
                let folded = SessionMemory::from_summary(&snapshot.summary);
                if snapshot.summary.len() > REPLAY_LOW_WATER {
                    snapshot.summary = folded.summary();
                }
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
            .prepare(
                ctx,
                item,
                idle,
                compact && owner.is_none(),
                &config.usage,
                events,
            )
            .await?;
        if rotated {
            self.projection = owner.map(|_| self.epoch.snapshot().clone());
        }
        if installed || rotated {
            self.still = config.still;
            let mut replay = Replay::new(config, codec, &mut self.epoch)?;
            if settling {
                replay
                    .bytes
                    .extend_from_slice(&self.replay.bytes[self.replay.batch_start..]);
            }
            self.replay = replay;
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
        // Stage the final output and streak together until the server accepts them.
        let batch = self.pending.iter().zip(self.results.iter().chain([result]));
        let mut refused_batches = self.refused_batches;
        ResultMsg::check_refused_batch(
            &mut refused_batches,
            batch.clone().map(|((_, update), result)| (update, result)),
        )?;
        let answers = codec.answers(
            batch
                .map(|((call, _), result)| codec.answer(call, &result.wire_payload()))
                .collect(),
        );
        Ok(AfterTools::Respond(answers, refused_batches))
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

    pub(in crate::models) fn routed(mut self, billing: Billing, blocks: bool) -> Self {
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
        config.billing = billing;
        config.blocks = blocks;
        self
    }

    fn request(
        &self,
        history: &Transcript,
        turn: &mut Turn<'_>,
        staged: &mut Vec<u8>,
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
        // Only the final item can differ on the wire. Save its clean encoding
        // before letting the codec attach the image to the owned value.
        let mut items = std::mem::take(&mut turn.items);
        if !turn.images.is_empty() && tail.is_empty() {
            tail.push(items.pop().ok_or_else(invalid_response)?);
        }
        encode_items(staged, &items);
        let shared = staged.len();
        if !turn.images.is_empty() {
            if live_first || turn.live.is_none() {
                encode_items(staged, &tail);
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

    async fn complete(
        &self,
        ctx: &Ctx,
        history: &Transcript,
        retry: bool,
        request: &RequestBuilder,
        turn: &Turn<'_>,
        events: &Events<BrainEvent>,
    ) -> Result<Assistant, AttemptError> {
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
                let request = request.try_clone().ok_or_else(invalid_response)?;
                if retry {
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
        let mut visible = 0;
        loop {
            let next = watch.wait(wire.deadline, wire.next()).await;
            let Some(record) = next.map_err(|e| {
                if C::text(&reply).is_empty() {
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
                if let Some((owner, _)) = turn.owner {
                    owner.notify_tool_delta();
                }
            }
            let offset = C::text(&reply).len();
            completed = self
                .codec
                .absorb(&mut reply, record)
                .map_err(|e| if offset == 0 { e } else { e.non_retryable() })?;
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
            if !delta.is_empty() && (visible > 0 || !delta.trim().is_empty()) {
                let delta = &C::text(&reply)[visible..];
                visible = C::text(&reply).len();
                turn.check_response(&history.epoch)?;
                events.emit(BrainEvent::TextDelta(delta.into())).await?;
            }
            if completed && !self.codec.drain_usage() {
                break;
            }
        }
        turn.check_response(&history.epoch)?;
        Ok(self.codec.finish(reply, completed, wire.records.done)?)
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
        let (calls, updates, finish, text, batch_start) = loop {
            let request = self.request(history, &mut turn, &mut staged)?;
            let reply = loop {
                match self
                    .complete(
                        ctx,
                        history,
                        recovery.attempts() > 0,
                        &request,
                        &turn,
                        events,
                    )
                    .await
                {
                    Ok(reply) => break reply,
                    Err(e) if e.limited => {
                        recovery.retry(e.error)?;
                        tokio::time::sleep(Duration::from_millis(100 * recovery.attempts() as u64))
                            .await;
                    }
                    Err(e) => return Err(e.error),
                }
            };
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
                Ok(updates) => break (reply.calls, updates, None, reply.text, batch_start),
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
                    recovery.retry(batch.error)?;
                    if let Some((owner, _)) = turn.owner {
                        tokio::select! {
                            biased;
                            _ = ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled),
                            result = owner.reset_for_correction() => result?,
                        }
                    }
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
        output(ctx.clone(), move |events| async move {
            let session = client
                .sessions
                .lock()
                .await
                .entry(ctx.session_id.clone())
                .or_default()
                .clone();
            let mut input = Box::pin(input.peekable());
            let mut screens = Screens::default();
            let temporal_edge = client
                .config
                .transport
                .is_direct_http_loopback()
                .then_some(client.config.vision.vision_max_edge);
            let sample_waits = temporal_edge.is_some() && exchange.is_some();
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
                history.enter(ctx.generation_id, snapshot.as_ref().map(|s| &s.response))?;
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
                let (items, refused_batches) = match item {
                    BrainInput::Continue if history.task_finished => continue,
                    BrainInput::Continue if idle => (
                        vec![client.codec.user(super::CONTINUE_PROMPT)],
                        history.refused_batches,
                    ),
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
                        (vec![client.codec.user(text)], 0)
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
                        AfterTools::Respond(answers, streak) => (answers, streak),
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
                    scene: history.scene,
                    live: snapshot
                        .as_ref()
                        .and_then(|s| live_context(&s.handover.live, &item)),
                    owner: exchange.as_ref().zip(snapshot.as_ref()),
                    offered: None,
                };
                if let Some((o, revision, captured)) = screens.latest.take() {
                    if let Some(captured) = captured {
                        if snapshot.as_ref().is_none_or(|s| {
                            s.surface != captured.surface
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
                    let visual = BrainVisual {
                        source: &o,
                        scene_revision: revision,
                    };
                    if !screens.previous.is_empty() {
                        turn.live.get_or_insert_default().push_str(
                            "\nScreen sequence in time order. Only the last image is current.",
                        );
                        turn.images.extend(screens.previous.drain(..));
                    }
                    turn.images.push(
                        visual
                            .http_jpeg(client.config.vision.vision_max_edge, None)
                            .await?,
                    );
                }
                client
                    .respond(&ctx, &mut history, turn, &item, &events)
                    .await?;
                waiting = history.waiting();
                history.refused_batches = refused_batches;
            }
            Ok(())
        })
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

    fn context() -> Ctx {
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
            let (_owner, tool_delta, correction_reset, mut events) =
                ExchangeContext::open_with_tool_delta(
                    snapshot(&SessionContext::default(), 1),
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
            let first = json!({"choices":[{"delta":{"content":"first"}}]});
            self.send(&format!("{SSE_HEADERS}data: {first}\n\n{tail}"))
                .await;
            assert_eq!(
                self.events.next().await.unwrap().unwrap(),
                BrainEvent::TextDelta("first".into())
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
            &profile("openai-compat", &listener),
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

        let input = stream::iter([BrainInput::Text("界".repeat(REPLAY_HIGH_WATER / 3))]);
        let (_owner, output) = ExchangeContext::open(
            snapshot(&session, 2),
            || None,
            || model.open(context(), input.boxed()),
        );
        let calls = [
            json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
                {"index":0,"id":"a","function":{"name":"inspect","arguments":"{}"}},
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
            assert!(history.replay.bytes.len() - history.replay.start >= REPLAY_HIGH_WATER);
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
        assert!(second.len() < REPLAY_HIGH_WATER);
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
            assert!(history.replay.committed_bytes() < REPLAY_LOW_WATER);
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
                history.epoch.snapshot().summary.len() + history.replay.committed_bytes()
                    <= REPLAY_LOW_WATER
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
            for i in 0..10 {
                let body = reply_raw(&listener, &answer).await;
                if i == SessionMemory::FOLD_EVENTS {
                    let folded: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(folded["messages"].as_array().unwrap().len(), 3);
                    assert!(
                        folded["messages"][1]["content"]
                            .as_str()
                            .unwrap()
                            .contains("7xxx")
                    );
                } else {
                    assert!(body.starts_with(&previous));
                }
                previous = body.strip_suffix(b"]}").unwrap().to_vec();
            }
        };
        let (events, ()) = tokio::join!(
            model.open(context(), input.boxed()).try_collect::<Vec<_>>(),
            server
        );
        events.unwrap();
        assert_eq!(model.usage().rotations, 1);
    }

    #[tokio::test]
    async fn replay_high_water_installs_the_latest_owner_fold_in_a_new_epoch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile = profile("openai-compat", &listener);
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
        assert!(prefix.contains("second") && !prefix.contains("old"));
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
        let records = [json!({"choices":[{"finish_reason":"stop","delta":{}}]})];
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
            Arc::new(handover.snapshot),
            SessionMemory::default(),
        );
        history.replay = Replay::new(&client.config, &client.codec, &mut history.epoch).unwrap();
        let mut turn = Turn {
            items: vec![client.codec.user("first")],
            images: vec!["first-frame".into()],
            scene: Scene::default(),
            live: None,
            owner: None,
            offered: None,
        };
        let body = |history: &Transcript, turn: &mut Turn, staged: &mut Vec<u8>| {
            let request = client
                .request(history, turn, staged)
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
}
