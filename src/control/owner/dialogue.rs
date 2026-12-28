//! A Brain stream stays open across tool calls.
use futures::{FutureExt, stream};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
};
use tokio::sync::Notify;

use super::*;
use crate::frame::TransmittedObservations;
use crate::models::{
    AddressabilityVerdict, BrainVisual, CapabilityRole, ConnectionId, OutputId, PlaybackKey,
    ResponseBinding, SPEECH_STOP,
    brain::{
        self, PromptEpoch,
        history::{EpochId, SessionMemory},
    },
    exchange::{ExchangeContext, ExchangeSnapshot},
};

const DEFERRED_LIMIT: usize = 256;
const MAX_TOTAL_QUEUED: usize = 32;
const MAX_PENDING_FEEDBACK: usize = 64;
const MAX_PENDING_AUDIO: usize = 64;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ToolCall {
    pub exchange: Option<ExchangeRef>,
    pub command_id: String,
    pub origin: ProposalOrigin,
}

pub(super) struct Destination {
    pub external: bool,
    pub exchange: Option<ExchangeRef>,
    pub origin: ProposalOrigin,
    pub caller: Option<Reply<Submission>>,
    pub options: SubmitOptions,
    pub still: bool,
    pub discovery: bool,
    pub source: Option<Box<Observation>>,
    pub post_frame: Option<Box<Observation>>,
    pub inline: Option<Box<crate::host::HostObservation>>,
    pub tool: Option<String>,
    pub grant: Option<GrantLease>,
    pub command_reply: Option<Reply<()>>,
    pub queued: Duration,
}

impl Destination {
    pub(super) fn new(origin: ProposalOrigin) -> Self {
        Self {
            origin,
            external: false,
            exchange: None,
            caller: None,
            options: SubmitOptions::default(),
            still: false,
            discovery: false,
            source: None,
            post_frame: None,
            inline: None,
            tool: None,
            grant: None,
            command_reply: None,
            queued: Duration::ZERO,
        }
    }

    pub(super) fn local(&self) -> bool {
        self.caller.is_some() || self.external
    }

    pub(super) fn active_tool(&self) -> Option<ToolCall> {
        self.tool.as_ref().map(|id| ToolCall {
            command_id: id.clone(),
            exchange: self.exchange,
            origin: self.origin.clone(),
        })
    }
}

pub(super) enum AddressOutcome {
    Command,
    Uncertain,
    NotAddressed,
    CheckFailed,
    CheckTimedOut,
}

pub(super) enum VoiceInput {
    Raw(Option<Result<SpeechEvent, ModelError>>),
    Decided {
        origin: ProvisionalOrigin,
        destination_generation: u64,
        text: String,
        outcome: AddressOutcome,
    },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DialogueError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error("{0}")]
    Limit(&'static str),
}

pub(super) enum TurnWork {
    Dialogue(Result<BrainStep, DialogueError>),
    Playback(Result<(), AudioError>),
    Job(Box<Work>, Completion),
    Speech(VoiceInput),
}

pub(super) async fn next_work(
    dialogue: &mut Option<Dialogue>,
    playback: &mut Option<BoxFuture<'static, Result<(), AudioError>>>,
    job: &mut Option<Job>,
    speech: &mut Option<Microphone>,
    status: &ControlStatus,
) -> TurnWork {
    let has_job = job.is_some();
    let busy = has_job || playback.is_some();
    let has_dialogue = dialogue.is_some();
    let (speech_ready, audio_sink) = {
        let active = dialogue.as_ref().filter(|brain| !brain.dormant);
        // Allow onset during a client capture, but keep PCM queued while
        // the waking prompt captures its own first frame.
        let ready = speech.is_some()
            && (!has_job || active.is_some() || (has_dialogue && status.state == Listening));
        (
            ready,
            active
                .filter(|_| playback.is_some() && ready)
                .map(|brain| brain.input.clone()),
        )
    };
    let poll_dialogue = async {
        dialogue
            .as_mut()
            .unwrap()
            .next_event(has_job, busy, status)
            .await
    };
    let poll_speech = async {
        let mic = speech.as_mut().unwrap();
        mic.next_event(audio_sink).await
    };
    if busy {
        tokio::select! {
            biased;
            // Urgent withdrawals and errors must preempt busy work.
            event = poll_dialogue, if has_dialogue => TurnWork::Dialogue(event),
            result = async { playback.as_mut().unwrap().await }, if playback.is_some() => {
                TurnWork::Playback(result)
            }
            (mut work, completion) = async { job.as_mut().unwrap().await }, if job.is_some() => {
                if let Completion::Submitted(reply, _, _) = &completion
                    && reply.local() && reply.options.return_observation
                {
                    // The first action may have started without a client baseline.
                    work.client_frame = true;
                }
                TurnWork::Job(Box::new(work), completion)
            }
            event = poll_speech, if speech_ready => TurnWork::Speech(event),
        }
    } else {
        tokio::select! {
            biased;
            // While idle, queued user speech wins over an ordinary Brain completion.
            event = poll_speech, if speech_ready => TurnWork::Speech(event),
            event = poll_dialogue, if has_dialogue => TurnWork::Dialogue(event),
        }
    }
}

pub(super) struct StreamOrigin {
    proposal: ProposalOrigin,
    exchange: ExchangeRef,
}

// Event is the dominant hot-path variant; avoid a per-event heap allocation.
#[allow(clippy::large_enum_variant)]
pub(super) enum BrainStep {
    Cancelled,
    Disconnected,
    ToolDelta,
    CorrectionReset(oneshot::Sender<()>),
    Event(BrainEvent, StreamOrigin),
}

impl BrainStep {
    fn envelope(&self) -> Option<(&Envelope, u64)> {
        match self {
            Self::Event(BrainEvent::Update { envelope, .. }, origin) => {
                Some((envelope, origin.exchange.stream_turn))
            }
            _ => None,
        }
    }
}

struct Playing {
    turn: u64,
    key: PlaybackKey,
    submitted: usize,
}

pub(super) struct Dialogue {
    pub(super) projection: tokio::sync::watch::Sender<ExchangeSnapshot>,
    tool_delta: Option<tokio::sync::watch::Receiver<u64>>,
    correction_reset: mpsc::Receiver<oneshot::Sender<()>>,
    playing: Option<Playing>,
    pub(super) frames: TransmittedObservations,
    baseline: Option<crate::models::FrameDelivery>,
    offered: VecDeque<(Observation, u64)>,
    acknowledged: Option<(Observation, u64, u64)>,
    motion: crate::frame::FrameGate,
    pub(super) epoch: Option<PromptEpoch>,
    memory_reload: Option<Arc<crate::config::EpochSnapshot>>,
    events: stream::Peekable<stream::Fuse<Output<BrainEvent>>>,
    deferred: VecDeque<BrainStep>,
    pending_feedback: VecDeque<BrainInput>,
    unread_feedback: Arc<AtomicUsize>,
    feedback_drained: Arc<Notify>,
    pending_audio: VecDeque<Vec<i16>>,
    forwarding_drops: u64,
    pub(super) paint: Option<oneshot::Receiver<(PointingCue, bool)>>,
    finishing: u64,
    eof: bool,
    stream_generation: u64,
    committed: ProposalOrigin,
    pub(super) exchange: ExchangeRef,
    pub deadline: Option<Instant>,
    pub dormant: bool,
    pub still_enabled: bool,
    pub input: mpsc::Sender<BrainInput>,
    _cancel: tokio_util::sync::DropGuard,
}

impl Dialogue {
    /// Update only subscribed adapters. Audio and motion ticks reuse the
    /// existing projection unless the Owner committed a change.
    pub(super) fn refresh_projection(
        &self,
        context: &crate::context::SessionContext,
        mode: TaskKind,
        heard_revision: u64,
    ) {
        if self.projection.receiver_count() == 0 {
            return;
        }
        self.projection.send_if_modified(|state| {
            let playback = self.playing.as_ref().map(|playing| playing.key);
            let deadline = self.deadline.filter(|_| !self.dormant);
            let changed =
                state.response.exchange != self.exchange || state.response.origin != self.committed;
            let project = state.handover.context_revision != context.context_revision
                || state.handover.snapshot.task_kind != mode;
            if !changed
                && !project
                && state.playback == playback
                && state.deadline == deadline
                && state.heard_revision == heard_revision
            {
                return false;
            }
            if changed {
                state.response.exchange = self.exchange;
                state.response.origin.clone_from(&self.committed);
                state.tool = None;
            }
            if project {
                state.handover = Arc::new(context.handover(CapabilityRole::Brain, mode));
            }
            state.heard_revision = heard_revision;
            state.deadline = deadline;
            state.playback = playback;
            true
        });
    }

    fn flush_memory(&mut self) {
        if let Some(epoch) = self.epoch
            && let Some(replacement) = self.memory_reload.take()
        {
            let rotation = crate::models::brain::EpochRotation {
                connection_id: epoch.connection_id,
                prompt_epoch: epoch.prompt_epoch,
                reason: crate::models::brain::history::EpochRotationReason::MemoryReloaded,
            };
            self.pending_feedback.push_back(BrainInput::FlushEpoch {
                rotation,
                replacement,
            });
            self.flush_input();
        }
    }

    fn origin(&self) -> StreamOrigin {
        StreamOrigin {
            proposal: self.committed.clone(),
            exchange: self.exchange,
        }
    }

    fn accepts_update(
        &self,
        envelope: &mut Envelope,
        update: &Update,
        status: &ControlStatus,
    ) -> bool {
        let current = envelope.session_id == self.committed.session_id
            && envelope.generation_id == self.committed.generation_id;
        // A new stream gets the ordinary stale-input Nack. An old response
        // on a reused stream owns no feedback on the replacement turn.
        if self.committed.generation_id == self.stream_generation {
            return current || !matches!(update, Update::Cancelled(_));
        }
        // InteractiveWire validates its active ResponseBinding before emitting
        // a tool. Only bare inspect and wait may recover a missing scene.
        // After capture only interruption controls can still recover without a frame.
        let can_rebind = match update {
            Update::Ready(Action::Inspect { target: None } | Action::Wait(_)) => {
                status.observation_id.is_none()
            }
            Update::Ready(Action::Stop) | Update::Cancelled(_) => status
                .observation_id
                .and_then(|id| self.frames.visible_id(id, status.scene_revision))
                .is_none(),
            _ => false,
        };
        let state = self.projection.borrow();
        if can_rebind
            && envelope.session_id == self.committed.session_id
            && (current || envelope.generation_id == self.stream_generation)
            && envelope.observation_id.is_none()
            && envelope.scene_revision == 0
            && self.epoch.is_some()
            && self.projection.receiver_count() > 0
            && state.deadline.is_some()
            && state.response.exchange == self.exchange
            && state.response.origin == self.committed
        {
            envelope.generation_id = state.response.origin.generation_id;
            envelope.scene_revision = status.scene_revision;
            return true;
        }
        current
    }

    fn full(&self) -> bool {
        self.deferred.len() >= DEFERRED_LIMIT
            || self.pending_feedback.len() >= MAX_PENDING_FEEDBACK
            || self
                .deferred
                .iter()
                .filter(|step| step.envelope().is_some())
                .count()
                >= MAX_TOTAL_QUEUED
    }

    fn prune(&mut self, envelope: &Envelope) -> bool {
        let before = self.deferred.len();
        self.deferred.retain(|entry| {
            !entry.envelope().is_some_and(|(queued, _)| {
                queued.command_id == envelope.command_id
                    && (queued.session_id == envelope.session_id
                        && queued.generation_id == envelope.generation_id
                        && queued.scene_revision == envelope.scene_revision
                        && (queued.observation_id.is_none()
                            || envelope.observation_id.is_none()
                            || queued.observation_id == envelope.observation_id))
            })
        });
        self.deferred.len() < before
    }

    fn advance_finished_turns(&mut self) {
        for _ in 0..std::mem::take(&mut self.finishing) {
            self.exchange.stream_turn += 1;
        }
    }

    fn end_stream(&mut self) -> BrainStep {
        self.eof = true;
        self.pending_audio.clear();
        BrainStep::Disconnected
    }

    pub async fn next_event(
        &mut self,
        has_job: bool,
        busy: bool,
        status: &ControlStatus,
    ) -> Result<BrainStep, DialogueError> {
        loop {
            let has_deferred_audio = self
                .deferred
                .iter()
                .any(|step| matches!(step, BrainStep::Event(BrainEvent::Audio(_), _)));
            let can_drain = (!has_job && !self.deferred.is_empty())
                || matches!(
                    self.deferred.front(),
                    Some(BrainStep::Event(BrainEvent::Audio(_), _))
                );
            // Give a self-waking transport another poll before dispatching a
            // queued action. A withdrawal may be waiting behind a cooperative yield.
            let incoming = tokio::select! {
                biased;
                changed = async { self.tool_delta.as_mut().unwrap().changed().await },
                    if !self.eof && self.tool_delta.is_some() =>
                {
                    if changed.is_ok() {
                        return Ok(BrainStep::ToolDelta);
                    }
                    self.tool_delta = None;
                    continue;
                }
                event = self.events.next(), if !self.eof && !self.full() => event,
                // Drain the rejected attempt's text before reopening speech.
                Some(ack) = self.correction_reset.recv(), if !self.eof && self.deferred.is_empty() => {
                    return Ok(BrainStep::CorrectionReset(ack));
                }
                _ = tokio::task::yield_now(), if can_drain => {
                    if !tokio::task::coop::has_budget_remaining() {
                        continue;
                    }
                    return Ok(self.deferred.pop_front().unwrap());
                }
                else => return std::future::pending().await,
            };
            let Some(event) = incoming else {
                return Ok(self.end_stream());
            };
            let mut event = match event {
                Ok(event) => event,
                Err(ModelError::Cancelled) => return Ok(BrainStep::Cancelled),
                Err(error) => return Err(error.into()),
            };
            if self.dormant {
                match event {
                    BrainEvent::BarrierReady(_)
                    | BrainEvent::EpochStarted { .. }
                    | BrainEvent::FrameDelivery { .. }
                    | BrainEvent::FrameReceipt { .. }
                    | BrainEvent::Update {
                        update: Update::Ready(Action::Stop),
                        ..
                    } => {}
                    // No turn owns this call. Retire the adapter with its pending ID.
                    BrainEvent::Update { .. } => return Ok(self.end_stream()),
                    BrainEvent::UtteranceComplete | BrainEvent::Interrupted => {
                        self.exchange.stream_turn += 1;
                        continue;
                    }
                    _ => continue,
                }
            }
            // A retained socket can still deliver a retired generation's
            // tools. Drop them before queueing, cancellation or feedback.
            if let BrainEvent::Update { envelope, update } = &mut event
                && !self.accepts_update(envelope, update, status)
            {
                continue;
            }
            match &event {
                BrainEvent::Interrupted
                | BrainEvent::EpochStarted { .. }
                | BrainEvent::BarrierReady(_)
                | BrainEvent::FrameDelivery { .. }
                | BrainEvent::FrameReceipt { .. }
                | BrainEvent::Update {
                    update: Update::Cancelled(_),
                    ..
                }
                | BrainEvent::UtteranceComplete
                | BrainEvent::ToolWithdrawn { .. } => {}
                _ => {
                    // Count empty turns too, keeping the old authority until
                    // the next turn starts so late withdrawals still match.
                    self.advance_finished_turns();
                    if matches!(event, BrainEvent::TaskFinish(_))
                        && (has_job || self.deferred.iter().any(|s| s.envelope().is_some()))
                    {
                        return Err(ModelError::Protocol("finish must be standalone".into()).into());
                    }
                    let defer = match event {
                        BrainEvent::Update {
                            update: Update::Ready(Action::Stop),
                            ..
                        } => false,
                        // Commit the terminal summary before a socket can close
                        // during playback. Pending tool batches were refused above.
                        BrainEvent::TaskFinish(_) => false,
                        BrainEvent::Update { .. }
                        | BrainEvent::TextDelta(_)
                        | BrainEvent::InputTranscript(_) => busy || !self.deferred.is_empty(),
                        BrainEvent::Audio(_) => has_deferred_audio,
                        BrainEvent::UtteranceComplete
                        | BrainEvent::EpochStarted { .. }
                        | BrainEvent::BarrierReady(_)
                        | BrainEvent::FrameDelivery { .. }
                        | BrainEvent::FrameReceipt { .. }
                        | BrainEvent::WaitingOnModel { .. }
                        | BrainEvent::Interrupted
                        | BrainEvent::ToolWithdrawn { .. } => false,
                    };
                    if defer {
                        self.deferred
                            .push_back(BrainStep::Event(event, self.origin()));
                        continue;
                    }
                }
            }
            return Ok(BrainStep::Event(event, self.origin()));
        }
    }

    pub fn backlogged(&self) -> Option<mpsc::Sender<BrainInput>> {
        (!self.eof && (!self.pending_feedback.is_empty() || !self.pending_audio.is_empty()))
            .then(|| self.input.clone())
    }

    pub fn feedback_wakeup(&self) -> Option<impl Future<Output = ()> + use<>> {
        if self.finishing == 0 || self.feedback_consumed() {
            return None;
        }
        let drained = self.feedback_drained.clone();
        let input = self.input.clone();
        Some(async move {
            tokio::select! {
                _ = drained.notified() => {}
                _ = input.closed() => {}
            }
        })
    }

    pub fn flush_input(&mut self) {
        while let Ok(slot) = self.input.try_reserve() {
            if let Some(item) = self.pending_feedback.pop_front() {
                if feedback(&item) {
                    self.unread_feedback.fetch_add(1, Ordering::Release);
                }
                slot.send(item);
            } else if let Some(pcm) = self.pending_audio.pop_front() {
                slot.send(BrainInput::Audio(pcm));
            } else {
                break;
            }
        }
        if self.input.is_closed() {
            self.pending_feedback.clear();
            self.pending_audio.clear();
        }
    }

    fn send_audio(&mut self, pcm: Vec<i16>) {
        if self.pending_audio.len() == MAX_PENDING_AUDIO {
            self.pending_audio.pop_front();
            self.forwarding_drops = self.forwarding_drops.saturating_add(1);
            tracing::warn!(target: "deskdive::control", stage = "forwarding",
                dropped = self.forwarding_drops, "audio_queue_drop");
        }
        self.pending_audio.push_back(pcm);
        self.flush_input();
    }

    pub(super) fn replan(&mut self, origin: ProposalOrigin, revision: u64) {
        self.committed = origin;
        self.deferred.clear();
        self.clear_delivery();
        self.frames = TransmittedObservations::default();
        self.frames.begin_epoch(None, revision);
    }

    pub(super) fn offer(&mut self, frame: &Observation, revision: u64) {
        self.frames.offer(frame, revision);
        // Keep the encoder's in-flight frame and the latest queued offers.
        if self.offered.len() == 3 {
            self.offered.remove(1);
        }
        self.offered.push_back((frame.clone(), revision));
    }

    fn acknowledge(&mut self, delivery: crate::frame::FrameDelivery, revision: u64) -> usize {
        use crate::frame::FrameDelivery::*;
        let id = match delivery {
            Sent(id)
            | Unchanged {
                observation_id: id, ..
            } => id,
        };
        let Some(index) = self
            .offered
            .iter()
            .position(|(f, r)| *r == revision && f.observation_id == id)
        else {
            return 0;
        };
        let (frame, _) = self.offered.drain(..=index).next_back().unwrap();
        self.frames.offer(&frame, revision);
        self.frames.acknowledge(delivery);
        let Some(visible) = self.frames.visible_id(id, revision) else {
            return 0;
        };
        let avoided = if matches!(delivery, Unchanged { .. }) {
            frame.frame.as_raw().len()
        } else {
            0
        };
        self.acknowledged = Some((frame, revision, visible));
        avoided
    }

    pub(super) fn model_frame<'a>(
        &'a self,
        latest: &'a Observation,
        revision: u64,
    ) -> Option<(&'a Observation, u64)> {
        if let Some(id) = self.frames.visible_id(latest.observation_id, revision) {
            return Some((latest, id));
        }
        let (frame, scene, visible) = self.acknowledged.as_ref()?;
        if *scene != revision
            || frame.bounds != latest.bounds
            || frame.monitors != latest.monitors
            || frame.frame.dimensions() != latest.frame.dimensions()
        {
            return None;
        }
        Some((frame, *visible))
    }

    pub(super) fn clear_delivery(&mut self) {
        self.offered.clear();
        self.acknowledged = None;
        self.motion = Default::default();
    }

    pub(super) fn moving(&mut self, frame: &Observation) -> bool {
        let decision = self.motion.observe(frame);
        self.motion.mark_sent(frame.observation_id);
        decision.reason == crate::frame::FrameReason::ContentChanged
    }

    pub(super) fn connected(&self) -> bool {
        !self.eof && !self.input.is_closed()
    }

    pub(super) fn can_point(&self, observation_id: u64, revision: u64) -> bool {
        self.epoch.is_some()
            && self.connected()
            && !self.dormant
            && self.finishing == 0
            && self.frames.visible_id(observation_id, revision).is_some()
    }

    pub(super) fn enqueue(
        &mut self,
        input: BrainInput,
        latest: Option<&Observation>,
        revision: u64,
    ) {
        // Keep both edges of a short hold, coalescing only queued movement.
        if let BrainInput::Pointing {
            epoch,
            cue,
            scene_revision,
            ..
        } = &input
            && cue.point.is_some()
            && let Some(BrainInput::Pointing {
                epoch: last_epoch,
                cue: last,
                scene_revision: last_revision,
                ..
            }) = self.pending_feedback.back_mut()
            && last_epoch == epoch
            && last_revision == scene_revision
            && last.observation_id == cue.observation_id
            && last.point.is_some()
        {
            *last = *cue;
        } else {
            self.pending_feedback.push_back(input);
        }
        if let Some(observation) = latest {
            self.offer(observation, revision);
            let visual = BrainVisual {
                source: observation,
                scene_revision: revision,
            };
            self.pending_feedback.push_back(visual.observation());
        }
        self.flush_input();
    }

    fn feedback_consumed(&self) -> bool {
        !self.connected() || self.unread_feedback.load(Ordering::Acquire) == 0
    }

    fn idle(&self) -> bool {
        self.deferred.is_empty()
            && (!self.connected() || self.pending_feedback.is_empty())
            && self.feedback_consumed()
    }

    // Idle speech has priority. If the previous stream is already finished,
    // apply the onset gate to this PCM instead of sending it to a retiring turn.
    fn finished_now(&mut self) -> bool {
        if self.dormant || !self.idle() {
            return false;
        }
        if self.finishing > 0 {
            return true;
        }
        match std::pin::Pin::new(&mut self.events).peek().now_or_never() {
            Some(None) => return false,
            Some(Some(Ok(BrainEvent::UtteranceComplete))) => {
                let _ = self.events.next().now_or_never();
            }
            _ => return false,
        }
        true
    }
}

fn feedback(item: &BrainInput) -> bool {
    matches!(
        item,
        BrainInput::ToolResult { .. }
            | BrainInput::Observation { .. }
            | BrainInput::Pointing { .. }
    )
}

// Strip only the command and its separator. The payload is an original ASR
// slice, including repeated spaces, case, punctuation and trailing whitespace.
fn dictation(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let (verb, rest) = text.split_once(|c: char| c.is_whitespace() || matches!(c, ':' | '：'))?;
    if !["type", "dictate", "输入", "听写"]
        .iter()
        .any(|v| verb.eq_ignore_ascii_case(v))
    {
        return None;
    }
    let rest = if text[verb.len()..].starts_with([':', '：']) {
        rest.strip_prefix(' ').unwrap_or(rest)
    } else {
        rest
    };
    (!rest.is_empty()).then_some(rest)
}

impl ControlHandle {
    pub fn routes_to_shell(&self, origin: CommandOrigin, text: &str) -> bool {
        Self::shell_prompt(origin, text) && !self.aliases.matches(text)
    }

    pub fn shell_prompt(origin: CommandOrigin, text: &str) -> bool {
        origin.can_remember()
            && !gate::local_command(text)
            && RememberIntent::parse(text).is_none()
            && !(origin == CommandOrigin::CommittedSpeech && dictation(text).is_some())
            && instant::parse(text).is_none()
    }

    /// Preflight attached prompts before borrowing execution authority. The
    /// owner still checks origin, live focus and permissions for local commands.
    pub(crate) fn can_route_prompt(&self, origin: CommandOrigin, text: &str) -> bool {
        !self.brain_disabled
            || self.aliases.matches(text)
            || (origin.can_remember() && RememberIntent::parse(text).is_some())
            || (origin == CommandOrigin::CommittedSpeech && dictation(text).is_some())
            || instant::parse(text).is_some()
            || browser_candidate(text)
    }
}

// Only these local phrases need foreground evidence before we know whether
// a Brain is required. The actual shortcut still comes from parse_browser.
fn browser_candidate(text: &str) -> bool {
    if text.trim().chars().count() > 80 {
        return false;
    }
    let phrase = text
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let phrase = phrase.trim_end_matches(['.', '!', '。', '！']);
    matches!(phrase, "next tab" | "下一个标签页")
        || matches!(phrase, "previous tab" | "prev tab" | "上一个标签页")
        || matches!(phrase, "select all" | "全选")
        || matches!(
            phrase,
            "reload" | "refresh" | "刷新" | "刷新页面" | "重新加载"
        )
        || matches!(phrase, "back" | "go back" | "后退" | "返回上一页")
        || matches!(phrase, "forward" | "go forward" | "前进")
        || matches!(phrase, "find" | "查找" | "页内查找")
}

struct RememberIntent<'a>(&'a str);

impl<'a> RememberIntent<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let mut parts = text
            .trim_start()
            .splitn(2, |c: char| c.is_whitespace() || c == ':');
        parts
            .next()?
            .trim_start_matches('/')
            .eq_ignore_ascii_case("remember")
            .then(|| Self(parts.next().unwrap_or_default().trim()))
    }

    async fn persist(
        &self,
        origin: CommandOrigin,
        config: &crate::config::MemoryConfig,
    ) -> Result<crate::config::MemorySnapshot, ControlError> {
        if !origin.can_remember() || !config.enabled || self.0.is_empty() {
            return Err(ControlError::InvalidRequest(
                "Remember requires enabled memory and explicit local text".into(),
            ));
        }
        let profile = config.profile.clone();
        let note = self.0.to_owned();
        tokio::task::spawn_blocking(move || {
            let root = crate::config::default_config_dir().ok_or(std::io::ErrorKind::NotFound)?;
            let store = crate::config::MemoryStore::new(root, &profile)?;
            let mut snapshot = store.load()?;
            if !snapshot.text.is_empty() && !snapshot.text.ends_with('\n') {
                snapshot.text.push('\n');
            }
            snapshot.text.push_str(&note);
            store.replace(snapshot.revision, &snapshot.text)
        })
        .await
        .map_err(|_| ControlError::InvalidRequest("Memory writer unavailable".into()))?
        .map_err(|e| ControlError::InvalidRequest(e.to_string()))
    }
}

fn addressed<'a>(config: &ControlConfig, text: &'a str) -> Option<&'a str> {
    if !config.wake_enabled {
        return Some(text);
    }
    crate::models::speech::keyword::strip_wake_word(text, &config.wake_words).map(|(_, rest)| rest)
}

struct AddressCheck {
    transcript: Option<String>,
    decision: BoxFuture<'static, VoiceInput>,
}

pub(super) struct Microphone {
    // One recognizer may outlive a turn. Never rebind a late ASR final to
    // the generation that replaced its onset.
    started_in: Option<u64>,
    // The interrupt changes the generation and leaves Owner listening for this final.
    interrupted_running: Option<u64>,
    check: Option<AddressCheck>,
    transcript: Option<TranscriptSink>,

    pub events: Output<SpeechEvent>,
    onset: SpeechOnset,
    _cancel: tokio_util::sync::DropGuard,
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.clear_check("interrupted");
    }
}

impl Microphone {
    fn ignored(&self, reason: &'static str, text: &str) {
        if let Some(emit) = &self.transcript {
            emit(TranscriptEntry::Ignored { reason, text });
        }
    }

    fn clear_check(&mut self, reason: &'static str) {
        if let Some(check) = self.check.take()
            && let Some(text) = check.transcript
        {
            self.ignored(reason, &text);
        }
    }

    pub(super) async fn next_event(
        &mut self,
        audio_sink: Option<mpsc::Sender<BrainInput>>,
    ) -> VoiceInput {
        if let Some(input) = audio_sink {
            // Leave room for the outstanding tool result and its frame.
            // A closed Brain channel is not microphone EOF.
            let _ = input.reserve_many(3).await;
        }
        if let Some(check) = &mut self.check {
            // A new utterance can supersede a slow decision.
            return tokio::select! {
                biased;
                event = self.events.next() => VoiceInput::Raw(event),
                decided = &mut check.decision => decided,
            };
        }
        VoiceInput::Raw(self.events.next().await)
    }
}

mod turn;

/// Measure 10 ms windows across capture packets. Trigger after 100 ms of
/// voiced speech, allowing up to 100 ms between syllables, and keep the
/// preceding 300 ms of pre-roll.
struct SpeechOnset {
    recent: VecDeque<i16>,
    voiced: usize,
    active_span: usize,
    gap: usize,
    window: OnsetWindow,
    quiet: usize,
    quiet_energy: u64,
    last_voiced_rms: f64,
    floor: f64,
}

#[derive(Default)]
struct OnsetWindow {
    samples: usize,
    hits: usize,
    energy: u64,
}

impl OnsetWindow {
    fn rms(&self) -> f64 {
        (self.energy as f64 / self.samples as f64).sqrt()
    }

    fn voiced(&self, threshold: f64) -> bool {
        self.hits >= 2 && self.rms() >= threshold
    }
}

impl Default for SpeechOnset {
    fn default() -> Self {
        Self {
            recent: VecDeque::new(),
            voiced: 0,
            active_span: 0,
            gap: 0,
            window: OnsetWindow::default(),
            quiet: 0,
            quiet_energy: 0,
            last_voiced_rms: 0.,
            floor: Self::MIN_FLOOR,
        }
    }
}

impl SpeechOnset {
    const WINDOW: usize = 160;
    const ONSET: usize = 1_600;
    const PREROLL: usize = 4_800;
    const MAX_GAP: usize = 1_600;
    const MIN_FLOOR: f64 = 100.0;
    const MAX_FLOOR: f64 = 360.0;

    fn threshold(&self) -> f64 {
        2.8 * self.floor
    }

    fn reset_candidate(&mut self) {
        self.voiced = 0;
        self.active_span = 0;
        self.gap = 0;
        self.window = OnsetWindow::default();
        self.quiet = 0;
        self.quiet_energy = 0;
        self.last_voiced_rms = 0.;
    }

    fn background(&mut self, rms: f64) {
        if rms < self.threshold() {
            let alpha = if rms > self.floor { 0.08 } else { 0.12 };
            self.floor =
                (self.floor + alpha * (rms - self.floor)).clamp(Self::MIN_FLOOR, Self::MAX_FLOOR);
        }
        self.reset_candidate();
    }

    fn credit(&mut self, window: OnsetWindow) {
        self.voiced = (self.voiced + window.samples).min(Self::ONSET);
        self.gap = 0;
        if window.samples >= 2 {
            self.last_voiced_rms = window.rms();
        }
    }

    fn finish_window(&mut self, threshold: f64) {
        let window = std::mem::take(&mut self.window);
        if window.voiced(threshold) {
            self.credit(window);
        } else if self.voiced > 0 {
            self.gap += Self::WINDOW;
            if self.gap > Self::MAX_GAP {
                self.reset_candidate();
            }
        } else {
            self.background(window.rms());
        }
    }

    fn measure(&mut self, sample: i16) {
        let threshold = self.threshold();
        let amplitude = sample.unsigned_abs();
        let hit = f64::from(amplitude) >= threshold;
        if self.active_span == 0 && hit {
            self.window = OnsetWindow::default();
            self.active_span = 1;
        } else if self.active_span != 0 {
            self.active_span += 1;
        }
        self.window.samples += 1;
        self.window.hits += usize::from(hit);
        self.window.energy += u64::from(amplitude).pow(2);
        if self.window.samples == Self::WINDOW {
            self.finish_window(threshold);
        } else if self.voiced > 0
            && self.voiced + self.window.samples >= Self::ONSET
            && self.window.voiced(threshold)
        {
            self.voiced = Self::ONSET;
        }
    }

    fn close_tail(&mut self) {
        let window = std::mem::take(&mut self.window);
        let sustained = self.voiced > 0
            && self.gap == 0
            && window.samples == 1
            && window.hits == 1
            && window.rms() <= 4.0 * self.last_voiced_rms;
        // A single hit can continue a syllable, but cannot finish onset.
        if window.voiced(self.threshold()) || (sustained && self.voiced + 1 < Self::ONSET) {
            self.credit(window);
        } else if self.voiced == 0 {
            self.reset_candidate();
        } else {
            self.gap += window.samples;
        }
    }

    fn observe(&mut self, sample: i16) {
        // Hold a trailing valley apart until we know whether it spans 10 ms.
        let threshold = self.threshold();
        if self.active_span != 0 && f64::from(sample.unsigned_abs()) < threshold {
            self.quiet += 1;
            self.quiet_energy += u64::from(sample.unsigned_abs()).pow(2);
            if self.voiced == 0 && self.window.samples + self.quiet == Self::WINDOW {
                let combined_rms =
                    ((self.window.energy + self.quiet_energy) as f64 / Self::WINDOW as f64).sqrt();
                if self.window.hits < 2 || combined_rms < threshold {
                    self.background(combined_rms);
                    return;
                }
            }
            if self.quiet == Self::WINDOW && self.window.samples > 0 {
                self.close_tail();
            }
            if self.quiet >= Self::WINDOW && self.gap + self.quiet > Self::MAX_GAP {
                self.reset_candidate();
            }
            return;
        }
        let quiet = std::mem::take(&mut self.quiet);
        self.quiet_energy = 0;
        if self.voiced > 0 && quiet >= Self::WINDOW {
            self.gap += quiet;
            self.active_span += quiet;
        } else {
            // Short valleys belong in the RMS measurement, including those
            // split across packets. The original samples are in the pre-roll.
            for offset in (1..=quiet).rev() {
                self.measure(self.recent[self.recent.len() - 1 - offset]);
                if self.voiced == Self::ONSET {
                    return;
                }
            }
        }
        self.measure(sample);
    }

    fn push(&mut self, pcm: Vec<i16>) -> Option<Vec<i16>> {
        let mut samples = pcm.into_iter();
        while let Some(sample) = samples.next() {
            self.recent.push_back(sample);
            self.observe(sample);
            // Replaying a short valley can complete onset before the current
            // sample. Return its tail before trimming any more pre-roll.
            if self.voiced == Self::ONSET {
                self.reset_candidate();
                return Some(self.recent.drain(..).chain(samples).collect());
            }
            let keep = Self::PREROLL + self.active_span + self.quiet;
            if self.recent.len() > keep {
                self.recent.drain(..self.recent.len() - keep);
            }
        }
        None
    }
}

#[cfg(test)]
mod speech_onset;

#[test]
fn chinese_reload_requires_browser_focus_like_refresh() {
    assert!(browser_candidate("重新加载。"));
    assert!(!browser_candidate("重新加载并提交"));
    let window = crate::desktop::WindowInfo {
        id: "1".into(),
        title: String::new(),
        app: Some("Firefox".into()),
        editable: None,
        bounds: None,
    };
    assert_eq!(
        instant::parse_browser("重新加载", Some(&window)),
        instant::parse_browser("refresh", Some(&window))
    );
    assert!(instant::parse_browser("重新加载", Some(&window)).is_some());
    assert!(instant::parse_browser("重新加载", None).is_none());
}
