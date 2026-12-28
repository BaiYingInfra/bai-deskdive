//! Latencies are monotonic wall time in milliseconds. Skips have no timing
//! and failure counts never depend on whether a duration could be measured.
//! Grounding accuracy includes explicit misses. Transport and protocol errors
//! count as failures but have no scorable prediction. For verification, a
//! successful call and the verdict it returned are counted separately.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::{StreamExt, stream};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use thiserror::Error;

use crate::control::{
    Action, ControlTimelineEvent, ControlTimelineSink, Envelope, GrantOwner, HeldInputState,
    SessionState, StepRef, Update,
};
use crate::desktop::{CaptureRequest, DesktopBackend, DesktopError, NormPoint, Observation, Rect};
use crate::host::{Assessment, Host, HostError, IpcHost, LocalHost, SubmissionOutcome};
use crate::models::{
    Brain, BrainEvent, BrainInput, Check, Ctx, Input, ModelBundle, ModelError, Motor, MotorEvent,
    MotorGoal, MotorStatus, OsPredicate, PlaybackPrecision, Target, Verdict, Verify,
    motor::{cancellable, telemetry},
    verify,
};

#[derive(Debug, Error)]
pub enum BenchError {
    #[error("Benchmarks are unavailable")]
    Unavailable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Csv(#[from] csv::Error),
    #[error(transparent)]
    Desktop(#[from] DesktopError),
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Host(#[from] HostError),
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Passed,
    Failed,
    Unavailable,
    Skipped,
}

/// Install the sink on one ControlRuntime per measured session and phase.
pub struct ControlTimeline {
    profile: String,
    warm: bool,
    events: Arc<Mutex<Vec<ControlTimelineEvent>>>,
}

impl ControlTimeline {
    pub fn new(profile: impl Into<String>, warm: bool) -> Self {
        Self {
            profile: profile.into(),
            warm,
            events: Arc::default(),
        }
    }

    pub fn sink(&self) -> ControlTimelineSink {
        let events = self.events.clone();
        Arc::new(move |event| events.lock().unwrap().push(event))
    }

    fn report(&self, samples: &mut Vec<Sample>) {
        let events = std::mem::take(&mut *self.events.lock().unwrap());
        for mut row in timeline_samples(&events) {
            row.profile.clone_from(&self.profile);
            samples.push(row.phase(self.warm));
        }
    }
}

fn missing_control_samples(samples: &mut Vec<Sample>) {
    for (metric, reason) in [
        ("ttfa", "Missing utterance end or first playback"),
        ("takeover_release", "No takeover recorded"),
        (
            "frame_to_action",
            "Missing capture, dispatch or first effect",
        ),
        ("mid_action_redirection", "Missing committed redirection"),
        ("frame_counters", "Missing measured frame interval"),
    ] {
        if !samples.iter().any(|s| s.metric == metric) {
            samples.push(Sample::unavailable(metric, reason));
        }
    }
}

fn timeline_samples(events: &[ControlTimelineEvent]) -> Vec<Sample> {
    use ControlTimelineEvent::*;
    let mut rows = Vec::new();
    let mut speech = Vec::new();
    let mut playback = Vec::new();
    let mut captures = HashMap::new();
    let mut actions = HashMap::new();
    for event in events {
        match *event {
            UtteranceEnded { at_ns } => speech.push(at_ns),
            FirstPlayback { at_ns, precision } => playback.push((at_ns, precision)),
            ObservationCaptured {
                observation_id,
                started_ns,
            } => {
                captures
                    .entry(observation_id)
                    .and_modify(|t| *t = None)
                    .or_insert(Some(started_ns));
            }
            ActionDispatched {
                ref step,
                observation_id,
                at_ns,
            }
            | FirstEffect {
                ref step,
                observation_id,
                at_ns,
            } => {
                let (id, dispatch, effect, conflict) =
                    actions
                        .entry(step)
                        .or_insert((observation_id, None, None, false));
                let slot = if matches!(event, ActionDispatched { .. }) {
                    dispatch
                } else {
                    effect
                };
                *conflict |= *id != observation_id || slot.replace(at_ns).is_some();
            }
            RedirectionCommitted {
                at_ns,
                old_effect_ended_ns,
                replacement_effect_ns,
                stale_effects,
            } => {
                let mut row =
                    Sample::interval("mid_action_redirection", Some(at_ns), replacement_effect_ns);
                row.details["redirect_ns"] = json!(at_ns);
                row.details["old_effect_end_ns"] = json!(old_effect_ended_ns);
                row.details["new_effect_ns"] = json!(replacement_effect_ns);
                row.details["stale_effect_count"] = json!(stale_effects);
                if stale_effects != 0 {
                    row.reject(Status::Failed, "Stale effect after redirection");
                } else if let (Some(old), Some(new)) = (old_effect_ended_ns, replacement_effect_ns)
                {
                    if !(at_ns..=new).contains(&old) {
                        row.reject(Status::Failed, "Inconsistent old effect end");
                    }
                } else {
                    row.reject(Status::Unavailable, "Missing old or replacement effect");
                }
                rows.push(row);
            }
            FrameCounters {
                interval_ns,
                captured,
                uploaded,
                coalesced,
                congestion_drops,
                echo_suppressed,
            } => {
                let mut row = Sample::untimed(
                    "frame_counters",
                    Status::Passed,
                    json!({
                        "interval_ns": interval_ns, "captured": captured, "uploaded": uploaded,
                        "coalesced": coalesced, "congestion_drops": congestion_drops, "echo_suppressed": echo_suppressed
                    }),
                );
                if interval_ns == 0 {
                    row.reject(Status::Failed, "Empty frame interval");
                } else {
                    let seconds = Duration::from_nanos(interval_ns).as_secs_f64();
                    row.details["local_capture_fps"] = json!(captured as f64 / seconds);
                    row.details["actual_upload_fps"] = json!(uploaded as f64 / seconds);
                }
                rows.push(row);
            }
            TakeoverReleased {
                input_at_ns,
                released_at_ns,
                held_after,
            } => {
                let elapsed = released_at_ns.checked_sub(input_at_ns);
                let known = held_after.is_some();
                let mut row = ControlMeasurement::TakeoverRelease {
                    release_elapsed_us: elapsed.map(|ns| ns / 1_000),
                    held_after,
                    state: if known {
                        HeldInputState::Known
                    } else {
                        HeldInputState::Unknown
                    },
                    unresolved: known.then_some(0),
                }
                .sample();
                row.details["input_at_ns"] = json!(input_at_ns);
                row.details["released_at_ns"] = json!(released_at_ns);
                row.latency_ms = elapsed.map(|ns| ms(Duration::from_nanos(ns)));
                if elapsed.is_some_and(|ns| ns > 100_000_000) {
                    row.status = Status::Failed;
                    row.details["reason"] = json!("Takeover release exceeded 100 ms");
                }
                rows.push(row);
            }
        }
    }
    // Playback carries no turn ID. Only pair unambiguous utterance intervals.
    speech.sort_unstable();
    playback.sort_by_key(|p| p.0);
    let mut playback = playback.into_iter().peekable();
    for (i, &start) in speech.iter().enumerate() {
        while let Some((end, precision)) = playback.next_if(|(end, _)| *end < start) {
            rows.push(unpaired_playback(end, precision));
        }
        let next = speech.get(i + 1).copied();
        let in_turn = |(end, _): &(u64, PlaybackPrecision)| next.is_none_or(|t| *end < t);
        let Some((end, precision)) = playback.next_if(in_turn) else {
            let mut row = Sample::unavailable("ttfa", "Missing first playback");
            row.details["utterance_end_ns"] = json!(start);
            rows.push(row);
            continue;
        };
        let mut row = Sample::interval("ttfa", Some(start), Some(end));
        row.details["utterance_end_ns"] = json!(start);
        row.details["first_render_ns"] = json!(end);
        row.details["playback_precision"] = json!(precision);
        if playback.peek().is_some_and(in_turn) {
            row.reject(Status::Failed, "Ambiguous playback interval");
            while playback.next_if(in_turn).is_some() {}
        } else if precision == PlaybackPrecision::Unknown {
            row.reject(Status::Unavailable, "Unknown playback precision");
        }
        rows.push(row);
    }
    for (end, precision) in playback {
        rows.push(unpaired_playback(end, precision));
    }
    for (step, (id, dispatch, effect, conflict)) in actions {
        let capture = captures.get(&id).copied().flatten();
        let mut row = Sample::interval("frame_to_action", capture, effect);
        row.observation_id = Some(id);
        row.details["step_ref"] = json!(step);
        row.details["capture_ns"] = json!(capture);
        row.details["dispatch_ns"] = json!(dispatch);
        row.details["first_effect_ns"] = json!(effect);
        if conflict || captures.get(&id) == Some(&None) {
            row.reject(Status::Failed, "Conflicting observation or step evidence");
        } else if let (Some(start), Some(sent), Some(end)) = (capture, dispatch, effect) {
            if sent == end {
                row.reject(Status::Unavailable, "No distinct effect observation");
            } else if !(start..=end).contains(&sent) {
                row.reject(
                    Status::Failed,
                    "Dispatch outside capture and effect interval",
                );
            }
        } else {
            row.reject(
                Status::Unavailable,
                "Missing capture, dispatch or first effect",
            );
        }
        rows.push(row);
    }
    missing_control_samples(&mut rows);
    rows
}

fn unpaired_playback(end: u64, precision: PlaybackPrecision) -> Sample {
    let mut row = Sample::unavailable("ttfa", "Missing utterance end");
    row.details["first_render_ns"] = json!(end);
    row.details["playback_precision"] = json!(precision);
    row
}

/// Measurements from a single control run, using one monotonic clock.
pub struct ControlSample {
    pub profile: String,
    pub warm: bool,
    pub measurement: ControlMeasurement,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum ControlMeasurement {
    ObservationCadence {
        captured: u64,
        offered: u64,
        delivered: u64,
        skipped: u64,
        window_ms: f64,
        max_gap_ms: f64,
    },
    ObservationFreshness {
        #[serde(skip)]
        observation_id: u64,
        scene_revision: Option<u64>,
        frame_age_ms: f64,
    },
    TakeoverRelease {
        release_elapsed_us: Option<u64>,
        held_after: Option<usize>,
        state: HeldInputState,
        unresolved: Option<usize>,
    },
    Ttfa {
        utterance_end_us: u64,
        first_render_us: Option<u64>,
        playback_precision: PlaybackPrecision,
    },
    FrameToAction {
        capture_us: u64,
        first_effect_us: u64,
        step_ref: StepRef,
    },
    MidActionRedirection {
        redirect_us: u64,
        old_effect_end_us: u64,
        new_effect_us: u64,
        stale_effect_count: u64,
    },
    Liveness {
        max_progress_gap_ms: f64,
        stall_count: u64,
        recovery_ms: Option<f64>,
    },
}

impl ControlMeasurement {
    fn sample(&self) -> Sample {
        let delta = |end: u64, start| end.checked_sub(start).map(|us| us as f64 / 1000.);
        let mut observation_id = None;
        let (metric, latency, failed) = match *self {
            Self::ObservationCadence {
                captured,
                offered,
                delivered,
                skipped,
                window_ms,
                max_gap_ms,
            } => (
                "observation_cadence",
                Some(max_gap_ms),
                delivered > offered
                    || offered > captured
                    || skipped > captured
                    || !window_ms.is_finite()
                    || max_gap_ms > window_ms,
            ),
            Self::ObservationFreshness {
                observation_id: id,
                frame_age_ms,
                ..
            } => {
                observation_id = Some(id);
                ("observation_freshness", Some(frame_age_ms), false)
            }
            Self::TakeoverRelease {
                release_elapsed_us,
                held_after,
                state,
                unresolved,
            } => (
                "takeover_release",
                release_elapsed_us.map(|us| us as f64 / 1_000.),
                !matches!(release_elapsed_us, Some(..=100_000))
                    || held_after != Some(0)
                    || state != HeldInputState::Known
                    || unresolved != Some(0),
            ),
            Self::Ttfa {
                utterance_end_us,
                first_render_us,
                playback_precision,
            } => {
                let render =
                    first_render_us.filter(|_| playback_precision != PlaybackPrecision::Unknown);
                (
                    "ttfa",
                    render.and_then(|end| delta(end, utterance_end_us)),
                    render.is_some_and(|end| end < utterance_end_us),
                )
            }
            Self::FrameToAction {
                capture_us,
                first_effect_us,
                ..
            } => (
                "frame_to_action",
                delta(first_effect_us, capture_us),
                first_effect_us < capture_us,
            ),
            Self::MidActionRedirection {
                redirect_us,
                old_effect_end_us,
                new_effect_us,
                stale_effect_count,
            } => (
                "mid_action_redirection",
                delta(new_effect_us, redirect_us),
                !(redirect_us..=new_effect_us).contains(&old_effect_end_us)
                    || stale_effect_count != 0,
            ),
            Self::Liveness {
                max_progress_gap_ms,
                stall_count,
                ..
            } => ("liveness", Some(max_progress_gap_ms), stall_count != 0),
        };
        let latency_ms = latency.filter(|value| value.is_finite() && *value >= 0.);
        let status = if failed || latency.is_some() && latency_ms.is_none() {
            Status::Failed
        } else if latency_ms.is_none() {
            Status::Unavailable
        } else {
            Status::Passed
        };
        let mut details = json!(self);
        if status != Status::Passed {
            details["reason"] = json!(match self {
                Self::TakeoverRelease {
                    release_elapsed_us: None,
                    ..
                } => "Missing release time",
                Self::TakeoverRelease {
                    release_elapsed_us: Some(us),
                    ..
                } if *us > 100_000 => "Takeover release exceeded 100 ms",
                Self::TakeoverRelease { .. } => "Input release not confirmed",
                Self::Ttfa {
                    playback_precision: PlaybackPrecision::Unknown,
                    ..
                } => "Unknown playback precision",
                Self::Ttfa {
                    first_render_us: None,
                    ..
                } => "Missing first playback",
                Self::MidActionRedirection {
                    stale_effect_count, ..
                } if *stale_effect_count > 0 => "Stale effect after redirection",
                _ => "Inconsistent control measurement",
            });
        }
        Sample {
            metric,
            status,
            latency_ms,
            observation_id,
            profile: String::new(),
            error_px: None,
            cache: None,
            details,
        }
    }
}

#[derive(Serialize)]
struct Sample {
    metric: &'static str,
    profile: String,
    status: Status,
    latency_ms: Option<f64>,
    observation_id: Option<u64>,
    error_px: Option<f64>,
    cache: Option<&'static str>,
    #[serde(flatten)]
    details: Value,
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

impl Sample {
    fn phase(mut self, warm: bool) -> Self {
        self.details["phase"] = json!(if warm { "warm" } else { "cold" });
        self
    }

    fn timed(metric: &'static str, elapsed: Duration) -> Self {
        Self {
            metric,
            profile: String::new(),
            status: Status::Passed,
            latency_ms: Some(ms(elapsed)),
            observation_id: None,
            error_px: None,
            cache: None,
            details: json!({}),
        }
    }

    fn unavailable(metric: &'static str, reason: &str) -> Self {
        Self::untimed(metric, Status::Unavailable, json!({"reason": reason}))
    }

    fn reject(&mut self, status: Status, reason: &str) {
        self.status = status;
        self.latency_ms = None;
        self.details["reason"] = json!(reason);
    }

    fn interval(metric: &'static str, start: Option<u64>, end: Option<u64>) -> Self {
        let Some((start, end)) = start.zip(end) else {
            return Self::unavailable(metric, "Missing start or end event");
        };
        match end.checked_sub(start) {
            Some(ns) => Self::timed(metric, Duration::from_nanos(ns)),
            None => Self::untimed(
                metric,
                Status::Failed,
                json!({"reason":"End precedes start"}),
            ),
        }
    }

    fn skipped(metric: &'static str, reason: &str) -> Self {
        Self::untimed(metric, Status::Skipped, json!({"reason":reason}))
    }

    fn untimed(metric: &'static str, status: Status, details: Value) -> Self {
        Self {
            metric,
            profile: String::new(),
            status,
            latency_ms: None,
            observation_id: None,
            error_px: None,
            cache: None,
            details,
        }
    }

    fn error(metric: &'static str, error: ModelError, elapsed: Duration) -> Self {
        let category = match error {
            ModelError::Unavailable(_) => return Self::skipped(metric, "Model unavailable"),
            ModelError::Unsupported(_) => {
                return Self::skipped(metric, "Unsupported exchange operation");
            }
            ModelError::Config(_) | ModelError::MissingEnv { .. } => "configuration",
            ModelError::Transport(_) | ModelError::Http { .. } | ModelError::Io { .. } => {
                "transport"
            }
            ModelError::Protocol(_) | ModelError::Rpc { .. } => "protocol",
            ModelError::NoProgress(_) => "no_progress",
            ModelError::DeadlineExceeded => "deadline",
            ModelError::Cancelled => "cancelled",
        };
        let mut sample = Self::skipped(metric, category);
        sample.status = Status::Failed;
        sample.details["attempt_ms"] = json!(ms(elapsed));
        sample
    }
}

#[derive(Serialize)]
struct Summary<'a> {
    metric: &'a str,
    profile: &'a str,
    cache: Option<&'a str>,
    phase: Option<&'a str>,
    count: usize,
    // Valid elapsed intervals, including measured releases that missed the deadline.
    delta_count: Option<usize>,
    passed: usize,
    failed: usize,
    skipped: usize,
    unavailable: usize,
    reason: Option<&'a str>,
    local_capture_fps: Option<f64>,
    actual_upload_fps: Option<f64>,
    coalesced: Option<u64>,
    congestion_drops: Option<u64>,
    echo_suppressed: Option<u64>,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    max_ms: Option<f64>,
    server_p50_ms: Option<f64>,
    server_p95_ms: Option<f64>,
    mean_error_px: Option<f64>,
    accuracy: Option<f64>,
    confirmed: usize,
    contradicted: usize,
    uncertain: usize,
}

fn percentiles(mut values: Vec<f64>) -> (Option<f64>, Option<f64>) {
    values.sort_by(f64::total_cmp);
    // Nearest rank always returns an observed value.
    let rank = |p: usize| {
        let rank = (values.len() * p).div_ceil(100);
        rank.checked_sub(1).map(|i| values[i])
    };
    (rank(50), rank(95))
}

fn summarize(samples: &[Sample]) -> Vec<Summary<'_>> {
    let mut groups = BTreeMap::new();
    for sample in samples {
        groups
            .entry((
                sample.metric,
                sample.profile.as_str(),
                sample.cache,
                sample.details["phase"].as_str(),
            ))
            .or_insert_with(Vec::new)
            .push(sample);
    }
    groups
        .into_iter()
        .map(|((metric, profile, cache, phase), group)| {
            let times: Vec<_> = group
                .iter()
                .filter(|s| s.status == Status::Passed || metric == "takeover_release")
                .filter_map(|s| s.latency_ms)
                .collect();
            let measured = times.len();
            let counter = |name: &str| {
                if metric != "frame_counters" {
                    return None;
                }
                group
                    .iter()
                    .filter(|s| s.status == Status::Passed)
                    .filter_map(|s| s.details[name].as_u64())
                    .reduce(u64::saturating_add)
            };
            let fps = |name| Some(counter(name)? as f64 * 1e9 / counter("interval_ns")? as f64);
            let max_ms = times.iter().copied().reduce(f64::max);
            let (p50_ms, p95_ms) = percentiles(times);
            let (server_p50_ms, server_p95_ms) = percentiles(
                group
                    .iter()
                    .filter(|s| s.status == Status::Passed)
                    .filter_map(|s| {
                        s.details["server_latency_ms"]
                            .as_f64()
                            .or_else(|| s.details["inference_ms"].as_f64())
                    })
                    .collect(),
            );
            let count = |status| group.iter().filter(|s| s.status == status).count();
            let verdict = |v: &str| group.iter().filter(|s| s.details["verdict"] == v).count();
            let passed = count(Status::Passed);
            let failed = count(Status::Failed);
            let predictions = group.iter().filter(|s| s.latency_ms.is_some()).count();
            let errors: Vec<_> = group.iter().filter_map(|s| s.error_px).collect();
            Summary {
                metric,
                profile,
                cache,
                phase,
                count: if metric == "frame_counters" {
                    passed
                } else {
                    measured
                },
                delta_count: matches!(
                    metric,
                    "ttfa" | "takeover_release" | "frame_to_action" | "mid_action_redirection"
                )
                .then(|| group.iter().filter(|s| s.latency_ms.is_some()).count()),
                passed,
                failed,
                skipped: count(Status::Skipped),
                unavailable: count(Status::Unavailable),
                reason: group.iter().find_map(|s| s.details["reason"].as_str()),
                local_capture_fps: fps("captured"),
                actual_upload_fps: fps("uploaded"),
                coalesced: counter("coalesced"),
                congestion_drops: counter("congestion_drops"),
                echo_suppressed: counter("echo_suppressed"),
                p50_ms,
                p95_ms,
                max_ms,
                server_p50_ms,
                server_p95_ms,
                mean_error_px: (!errors.is_empty())
                    .then(|| errors.iter().sum::<f64>() / errors.len() as f64),
                accuracy: (metric == "grounding" && predictions > 0)
                    .then_some(passed as f64 / predictions as f64),
                confirmed: verdict("confirmed"),
                contradicted: verdict("contradicted"),
                uncertain: verdict("uncertain"),
            }
        })
        .collect()
}

/// The CLI streams this same report to stdout for `bench --json`.
pub const SUMMARY_JSON: &str = "summary.json";

fn write_reports(output: &Path, samples: &[Sample]) -> Result<(), BenchError> {
    let mut lines = BufWriter::new(File::create(output.join("samples.jsonl"))?);
    for sample in samples {
        serde_json::to_writer(&mut lines, sample)?;
        writeln!(lines)?;
    }
    lines.flush()?;
    let summary = summarize(samples);
    let mut csv = csv::Writer::from_path(output.join("summary.csv"))?;
    for row in &summary {
        csv.serialize(row)?;
    }
    csv.flush()?;
    let mut json = BufWriter::new(File::create(output.join(SUMMARY_JSON))?);
    serde_json::to_writer_pretty(&mut json, &summary)?;
    json.flush()?;
    Ok(())
}

fn context() -> Ctx {
    Ctx {
        budget: None,
        task_kind: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: uuid::Uuid::new_v4().to_string(),
        generation_id: 1,
        deadline: tokio::time::Instant::now() + Duration::from_secs(30),
        cancellation_token: CancellationToken::new(),
    }
}

fn focus_check(before: &Observation, after: &Observation) -> Check {
    Check {
        target_roi: None,
        before: before.clone(),
        after: after.clone(),
        expected_effect: "Did the focused window change?".into(),
        stop_condition: None,
        predicate: Some(OsPredicate::FocusChanged),
    }
}

async fn model_call<T>(
    call: impl AsyncFnOnce(Ctx) -> Result<T, ModelError>,
) -> (Result<T, ModelError>, Duration, telemetry::Trace) {
    let ctx = context();
    let _cancel = ctx.cancellation_token.clone().drop_guard();
    let start = Instant::now();
    let (result, trace) = telemetry::measure(cancellable(&ctx, call(ctx.clone()))).await;
    (result, start.elapsed(), trace)
}

async fn measure_verify(metric: &'static str, verifier: &dyn Verify, check: Check) -> Sample {
    let id = check.after.observation_id;
    let (result, elapsed, trace) = model_call(async |ctx| verifier.assess(ctx, check).await).await;
    let metric = match trace.adapter {
        Some("systemone") => "verify_systemone",
        Some("cloud-verify") => "verify_cloud",
        _ => metric,
    };
    let mut sample = match result {
        Ok(verdict) => {
            let mut sample = Sample::timed(metric, elapsed);
            let label = match verdict {
                Verdict::Confirmed { .. } => "confirmed",
                Verdict::Contradicted { .. } => "contradicted",
                Verdict::Uncertain { .. } => "uncertain",
            };
            sample.details = json!({"verdict":label,"server_latency_ms":trace.server_latency_ms});
            sample
        }
        Err(err) => Sample::error(metric, err, elapsed),
    };
    sample.profile = trace.model.unwrap_or_default();
    sample.observation_id = Some(id);
    sample
}

async fn brain_ttft(brain: &dyn Brain) -> [Sample; 2] {
    let mut progressed = false;
    let mut last_progress = tokio::time::Instant::now();
    let mut max_gap = Duration::ZERO;
    let mut waiting = None;
    let mut recovery = None;
    let (result, elapsed, _) = model_call(async |ctx| {
        let input = stream::iter([BrainInput::Text("Reply with the single word ready.".into())]);
        let mut output = brain.open(ctx, input.boxed());
        while let Some(event) = output.next().await {
            let text = match event? {
                BrainEvent::TextDelta(text) if !text.is_empty() => true,
                BrainEvent::Audio(pcm) if !pcm.is_empty() => false,
                BrainEvent::Update { .. } => false,
                BrainEvent::WaitingOnModel { elapsed_ms } => {
                    waiting.get_or_insert_with(tokio::time::Instant::now);
                    max_gap = max_gap.max(Duration::from_millis(elapsed_ms));
                    continue;
                }
                BrainEvent::TaskFinish(finish) => !finish.summary.trim().is_empty(),
                BrainEvent::UtteranceComplete => break,
                BrainEvent::Interrupted => return Err(ModelError::Cancelled),
                _ => continue,
            };
            let now = tokio::time::Instant::now();
            progressed = true;
            max_gap = max_gap.max(now.duration_since(last_progress));
            last_progress = now;
            if let Some(since) = waiting.take() {
                recovery = Some(ms(now.duration_since(since)));
            }
            if text {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await;
    let stalled = matches!(result, Err(ModelError::NoProgress(_)));
    let ttft = match result {
        Ok(true) => Sample::timed("brain_ttft", elapsed),
        Ok(false) => Sample::skipped("brain_ttft", "No text token"),
        Err(err) => Sample::error("brain_ttft", err, elapsed),
    };
    let liveness = if !stalled && (!progressed || waiting.is_some()) {
        Sample::unavailable("liveness", "No model progress observed")
    } else {
        ControlMeasurement::Liveness {
            max_progress_gap_ms: ms(max_gap.max(last_progress.elapsed())),
            stall_count: u64::from(stalled),
            recovery_ms: recovery,
        }
        .sample()
        .phase(false)
    };
    [ttft, liveness]
}

/// Ground truth for a known target on the captured desktop.
pub struct GroundingCase {
    pub query: String,
    pub expected: NormPoint,
    pub tolerance_px: f64,
}

/// Optionally compare several resolved profiles on the same screenshots.
/// Empty lists select the routed motor and the in-memory calibration targets.
#[derive(Default)]
pub struct BenchOptions<'a> {
    pub grounders: &'a [(&'a str, &'a dyn Motor)],
    pub targets: &'a [GroundingCase],
}

impl BenchOptions<'_> {
    fn validate(&self) -> Result<(), ModelError> {
        let mut profiles = BTreeSet::new();
        for (name, _) in self.grounders {
            if name.trim().is_empty() || !profiles.insert(name) {
                return Err(ModelError::Config(
                    "Grounder labels must be nonempty and unique".into(),
                ));
            }
        }
        for case in self.targets {
            if case.query.trim().is_empty()
                || !(0.0..=1.).contains(&case.expected.x)
                || !(0.0..=1.).contains(&case.expected.y)
                || !case.tolerance_px.is_finite()
                || case.tolerance_px < 0.
            {
                return Err(ModelError::Config(
                    "Invalid grounding benchmark target".into(),
                ));
            }
        }
        Ok(())
    }
}

fn pixel_error(bounds: Rect, actual: NormPoint, expected: NormPoint) -> f64 {
    let dx = (actual.x - expected.x) * f64::from(bounds.width.saturating_sub(1));
    let dy = (actual.y - expected.y) * f64::from(bounds.height.saturating_sub(1));
    dx.hypot(dy)
}

// Paint only a private copy. The model gets a visual target, never its label coordinates.
fn calibration(mut obs: Observation, x: f64, y: f64) -> (Observation, GroundingCase) {
    let frame = std::sync::Arc::make_mut(&mut obs.frame);
    let (w, h) = frame.dimensions();
    let cx = (x * f64::from(w - 1)).round() as u32;
    let cy = (y * f64::from(h - 1)).round() as u32;
    let r = (w.min(h) / 24).clamp(1, 16);
    for yy in cy.saturating_sub(r)..=(cy + r).min(h - 1) {
        for xx in cx.saturating_sub(r)..=(cx + r).min(w - 1) {
            let border = xx.abs_diff(cx) == r || yy.abs_diff(cy) == r;
            let color = if border {
                [0, 0, 0, 255]
            } else {
                [255, 0, 255, 255]
            };
            frame.put_pixel(xx, yy, image::Rgba(color));
        }
    }
    let case = GroundingCase {
        query: "Center of the bright magenta square with a black border".into(),
        expected: NormPoint {
            x: f64::from(cx) / f64::from(w - 1),
            y: f64::from(cy) / f64::from(h - 1),
        },
        tolerance_px: f64::from(r) * f64::from(obs.bounds.width - 1) / f64::from(w - 1),
    };
    (obs, case)
}

async fn ground(name: &str, motor: &dyn Motor, obs: Observation, target: &GroundingCase) -> Sample {
    let goal = MotorGoal::Locate {
        query: Target::Query(target.query.clone()),
    };
    let id = obs.observation_id;
    let input = stream::iter([obs.clone()]).boxed();
    let (result, elapsed, trace) = model_call(async |ctx| {
        let mut output = motor.run(ctx, goal, input);
        match output.next().await.transpose()? {
            Some(MotorEvent::Target {
                observation_id,
                point,
                ..
            }) if observation_id == id
                && (0.0..=1.).contains(&point.x)
                && (0.0..=1.).contains(&point.y) =>
            {
                Ok(Some(point))
            }
            Some(MotorEvent::Finished {
                status: MotorStatus::TargetNotFound,
            }) => Ok(None),
            _ => Err(ModelError::Protocol("Missing or stale target".into())),
        }
    })
    .await;
    if trace.adapter == Some("direct") {
        return Sample::skipped("grounding", "Direct motor has no visual grounder");
    }
    let mut sample = match result {
        Ok(predicted) => {
            let mut sample = Sample::timed("grounding", elapsed);
            sample.error_px = predicted.map(|p| pixel_error(obs.bounds, p, target.expected));
            if !sample
                .error_px
                .is_some_and(|error| error <= target.tolerance_px)
            {
                sample.status = Status::Failed;
            }
            sample.details = json!({
                "expected":target.expected, "predicted":predicted, "tolerance_px":target.tolerance_px,
                "width":obs.bounds.width, "height":obs.bounds.height,
            });
            sample
        }
        Err(err) => Sample::error("grounding", err, elapsed),
    };
    if let Some(latency) = trace.server_latency_ms {
        sample.details["server_latency_ms"] = json!(latency);
    }
    sample.profile = if name.is_empty() {
        trace.model.unwrap_or_else(|| "active".into())
    } else {
        name.into()
    };
    sample.observation_id = Some(id);
    sample
}

async fn measure_grounder(
    samples: &mut Vec<Sample>,
    obs: &Observation,
    name: &str,
    motor: &dyn Motor,
    cases: &[GroundingCase],
) {
    if obs.bounds.width.min(obs.bounds.height) < 2 || obs.frame.width().min(obs.frame.height()) < 2
    {
        samples.push(Sample::skipped("grounding", "Image is too small"));
        return;
    }
    let markers = [(0.25, 0.2), (0.5, 0.5), (0.75, 0.8)];
    let count = if cases.is_empty() {
        markers.len()
    } else {
        cases.len()
    };
    for i in 0..count {
        let mut sample = if cases.is_empty() {
            let (frame, case) = calibration(obs.clone(), markers[i].0, markers[i].1);
            ground(name, motor, frame, &case).await
        } else {
            ground(name, motor, obs.clone(), &cases[i]).await
        };
        sample.details["case"] = json!(i + 1);
        sample.details["stimulus"] = json!(if cases.is_empty() {
            "marker"
        } else {
            "desktop"
        });
        let skip = sample.status == Status::Skipped;
        samples.push(sample);
        if skip {
            break;
        }
    }
}

async fn measure_vla(
    samples: &mut Vec<Sample>,
    motor: &dyn Motor,
    frames: Input<Observation>,
) -> u64 {
    let goal = MotorGoal::Move {
        query: Target::Query("Move to the middle of the screen".into()),
    };
    // A motor may consume several more frames before returning a burst.
    // Keep only the timestamps, keyed by the burst's source observation.
    let captures = Arc::new(Mutex::new(BTreeMap::new()));
    let incoming = Arc::clone(&captures);
    let frames = frames
        .inspect(move |frame| {
            incoming
                .lock()
                .unwrap()
                .insert(frame.observation_id, frame.captured_at);
        })
        .boxed();
    let (result, elapsed, trace) = model_call(async |ctx| {
        let mut output = motor.run(ctx, goal, frames);
        while let Some(event) = output.next().await {
            match event? {
                MotorEvent::Samples {
                    observation_id,
                    timed_pointer_states,
                } => {
                    let ready = tokio::time::Instant::now();
                    let captured = captures.lock().unwrap().get(&observation_id).copied();
                    if let Some(age) = captured
                        .filter(|t| *t != *crate::surface::frame::UNKNOWN_CAPTURE)
                        .and_then(|t| ready.checked_duration_since(t))
                    {
                        let age_ms = ms(age);
                        telemetry::record(|trace| {
                            trace.vla_frame_age_ms.push(age_ms);
                            if let Some(first) = timed_pointer_states.first() {
                                // Negative lag means the actuator still has time to wait.
                                trace
                                    .vla_first_row_ready_lag_ms
                                    .push(age_ms - ms(first.offset));
                            }
                        });
                    }
                }
                MotorEvent::Finished {
                    status: MotorStatus::Cancelled,
                } => return Err(ModelError::Cancelled),
                MotorEvent::Finished { status } => return Ok(status),
                _ => return Err(ModelError::Protocol("Expected a VLA burst".into())),
            }
        }
        Err(ModelError::Protocol("Missing VLA completion".into()))
    })
    .await;
    let profile = trace.model.unwrap_or_else(|| "active".into());
    let mut handshake = match trace.handshake {
        Some(time) => Sample::timed("vla_handshake", time),
        None => Sample::skipped("vla_handshake", "No completed handshake reported"),
    };
    handshake.profile = profile.clone();
    samples.push(handshake);
    if trace.steps.is_empty() {
        samples.push(Sample::skipped("vla_step", "No action timings reported"));
    }
    for step in trace.steps {
        let mut sample = Sample::timed("vla_step", step.elapsed);
        sample.profile = profile.clone();
        sample.observation_id = Some(step.observation_id);
        // Frame decode hits can occur on cold vision steps. Only compare
        // the worker's ordered global-pair and fovea embedding hit flags.
        sample.cache = step.cache.map(|c| match (c.global_hit, c.fovea_hit) {
            (false, false) => "cold",
            (true, true) => "exact",
            (true, false) => "global_only",
            (false, true) => "fovea_only",
        });
        sample.details = json!({
            "old_frame_id":step.old_frame_id, "read_frame_id":step.frame_id,
            "first_frame_id":step.first_frame_id, "inference_ms":step.inference_ms,
            "step_status":step.status, "worker_cache":step.cache,
        });
        samples.push(sample);
    }
    let mut session = match result {
        Ok(status) => {
            let mut sample = Sample::timed("vla_session", elapsed);
            if status != MotorStatus::Completed {
                sample.status = Status::Failed;
            }
            sample
        }
        Err(err) => Sample::error("vla_session", err, elapsed),
    };
    session.profile = profile;
    let mean = |values: &[f64]| {
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    };
    session.details["mean_frame_age_ms"] = json!(mean(&trace.vla_frame_age_ms));
    session.details["max_frame_age_ms"] =
        json!(trace.vla_frame_age_ms.iter().copied().reduce(f64::max));
    session.details["mean_first_row_ready_lag_ms"] = json!(mean(&trace.vla_first_row_ready_lag_ms));
    samples.push(session);
    trace.delivered_frames
}

// DeskDive's local OS-GUI-20 script. Exercise the full control path in five
// regions without typing, clicking or launching applications.
fn gui_tasks() -> impl Iterator<Item = (&'static str, Action)> {
    [
        (0.25, 0.25),
        (0.75, 0.25),
        (0.75, 0.75),
        (0.25, 0.75),
        (0.5, 0.5),
    ]
    .into_iter()
    .flat_map(|(x, y)| {
        let point = NormPoint { x, y };
        [
            (
                "inspect",
                Action::Inspect {
                    target: Some(Target::Point(point)),
                },
            ),
            (
                "move",
                Action::Move {
                    target: Target::Point(point),
                },
            ),
            (
                "circle",
                Action::Circle {
                    center: point,
                    radius_px: 12.,
                },
            ),
            ("clear", Action::Clear),
        ]
    })
}

/// Only the Host can publish an action frame and admit an OS-GUI-20 proposal.
pub enum BenchSession<'a> {
    Observe(CaptureRequest),
    Local(&'a LocalHost),
    Attached(&'a IpcHost, CaptureRequest),
}

impl BenchSession<'_> {
    /// IPC v2 has JPEGs without the source timestamp. Raw timing samples need
    /// a native read. On Windows the GDI reader synchronizes with the local HUD
    /// and rejects overlap with another process's unprotected windows.
    pub async fn capture(&self, desktop: &dyn DesktopBackend) -> Result<Observation, BenchError> {
        match self {
            Self::Local(host) => Ok(host.capture(CaptureRequest::default(), None).await?),
            Self::Observe(request) | Self::Attached(_, request) => {
                Ok(desktop.observe(request.clone()).await?)
            }
        }
    }
}

async fn gui_task(
    host: &dyn Host,
    session: &BenchSession<'_>,
    generation: u64,
    action: Action,
) -> Result<(u64, u64, bool, Duration), BenchError> {
    let request = match session {
        BenchSession::Attached(_, request) => request.clone(),
        _ => CaptureRequest::default(),
    };
    let before = host.observe(request.clone(), None).await?;
    let status = host.status().await?;
    if status.generation_id != generation
        || !matches!(
            status.state,
            SessionState::Ready | SessionState::Listening | SessionState::Running
        )
    {
        return Err(HostError::Blocked(status.state).into());
    }
    let envelope = Envelope {
        session_id: status.session_id,
        generation_id: generation,
        seq: status.next_seq,
        command_id: format!("bench-{}", status.next_seq),
        observation_id: Some(before.observation_id),
        scene_revision: status.scene_revision,
    };
    let target = match &action {
        Action::Move {
            target: Target::Point(p),
        } => Some(*p),
        _ => None,
    };
    let read_only = matches!(action, Action::Inspect { .. });
    let submitted = Instant::now();
    let result = host
        .submit(Some(GrantOwner::Cli), envelope, Update::Ready(action))
        .await?;
    let command_elapsed = submitted.elapsed();
    let (executed, receipt_obs) = match &result {
        SubmissionOutcome::Applied {
            receipt,
            verification: Assessment::NotRequested | Assessment::Evidence(Verdict::Confirmed { .. }),
        } => (true, Some(receipt.observation_id)),
        _ => (false, None),
    };
    let passed = if !executed {
        false
    } else if let Some(target) = target {
        // The owner can hide its own shared layer for both pointer samples.
        let after = host.observe(request, None).await?;
        after.bounds == before.bounds
            && after
                .pointer
                .is_some_and(|p| pixel_error(after.bounds, p.point, target) <= 1.)
    } else if read_only {
        let after = host.status().await?;
        after.generation_id == generation
            && receipt_obs.is_some_and(|id| id >= before.observation_id)
    } else {
        let after = host.status().await?;
        after.generation_id == generation && after.scene_revision > status.scene_revision
    };
    Ok((
        before.observation_id,
        status.scene_revision,
        passed,
        command_elapsed,
    ))
}

async fn measure_gui(
    samples: &mut Vec<Sample>,
    session: &BenchSession<'_>,
) -> Result<(), BenchError> {
    let host: &dyn Host = match session {
        BenchSession::Local(host) => *host,
        BenchSession::Attached(host, _) => *host,
        BenchSession::Observe(_) => {
            samples.push(Sample::skipped("os_gui_20", "No control session"));
            return Ok(());
        }
    };
    let mut generation = Some(host.status().await?.generation_id);
    for (index, (name, action)) in gui_tasks().enumerate() {
        let mut sample = if let Some(id) = generation {
            let start = Instant::now();
            let result = gui_task(host, session, id, action).await;
            let mut result_sample = Sample::timed("os_gui_20", start.elapsed());
            match result {
                Ok((obs, revision, passed, command_elapsed)) => {
                    result_sample.observation_id = Some(obs);
                    result_sample.details["scene_revision"] = json!(revision);
                    result_sample.details["command_to_completion_ms"] = json!(ms(command_elapsed));
                    if !passed {
                        result_sample.status = Status::Failed;
                    }
                }
                Err(e) => {
                    result_sample.status = Status::Failed;
                    result_sample.details = json!({"reason": e.to_string()});
                    generation = None;
                }
            }
            result_sample
        } else {
            Sample::skipped("os_gui_20", "Control session unavailable")
        };
        sample.details["case"] = json!(index + 1);
        sample.details["task"] = json!(name);
        samples.push(sample);
    }
    Ok(())
}

struct CaptureWindow {
    references: Vec<Observation>,
    captured: u64,
    offered: u64,
    elapsed: Duration,
    max_gap: Option<Duration>,
}

// Start inference on the first observation. Keep only the four reference
// frames used by the offline checks, even for large virtual desktops.
async fn capture(
    samples: &mut Vec<Sample>,
    desktop: &dyn DesktopBackend,
    session: &BenchSession<'_>,
    tx: Option<mpsc::Sender<Observation>>,
) -> Result<CaptureWindow, BenchError> {
    let mut references = Vec::with_capacity(4);
    let mut previous = None;
    let started = tokio::time::Instant::now();
    let mut max_gap = Some(Duration::ZERO);
    let mut offered = 0;
    const CAPTURES: u64 = 20;
    for index in 0..CAPTURES {
        let start = Instant::now();
        let frame = session.capture(desktop).await?;
        let mut sample = Sample::timed("capture", start.elapsed());
        sample.observation_id = Some(frame.observation_id);
        let frame_age_ms = tokio::time::Instant::now()
            .checked_duration_since(frame.captured_at)
            .filter(|_| frame.captured_at != *crate::surface::frame::UNKNOWN_CAPTURE)
            .map(ms);
        let scene_revision = match session {
            BenchSession::Local(host) => host
                .status()
                .await
                .ok()
                .filter(|s| s.observation_id == Some(frame.observation_id))
                .map(|s| s.scene_revision),
            _ => None,
        };
        sample.details = json!({"width":frame.frame.width(),"height":frame.frame.height(),
            "scene_revision":scene_revision,"frame_age_ms":frame_age_ms});
        samples.push(sample);
        let freshness = if let Some(frame_age_ms) = frame_age_ms {
            ControlMeasurement::ObservationFreshness {
                observation_id: frame.observation_id,
                scene_revision,
                frame_age_ms,
            }
            .sample()
        } else {
            let mut row = Sample::unavailable("observation_freshness", "Unknown capture clock");
            row.observation_id = Some(frame.observation_id);
            row
        };
        samples.push(freshness.phase(index != 0));
        if let Some(before) = previous.replace(frame.clone()) {
            max_gap = max_gap.and_then(|gap| {
                if frame_age_ms.is_none()
                    || before.captured_at == *crate::surface::frame::UNKNOWN_CAPTURE
                {
                    return None;
                }
                Some(
                    gap.max(
                        frame
                            .captured_at
                            .checked_duration_since(before.captured_at)?,
                    ),
                )
            });
            samples.push(
                measure_verify("verify_os", &verify::Os(None), focus_check(&before, &frame)).await,
            );
        }
        if references.len() < 4 {
            references.push(frame.clone());
        }
        if let Some(tx) = &tx {
            // A worker may finish its goal before all capture samples are measured.
            offered += u64::from(tx.send(frame).await.is_ok());
        }
    }
    Ok(CaptureWindow {
        references,
        captured: CAPTURES,
        offered,
        elapsed: started.elapsed(),
        max_gap,
    })
}

/// A host opts into the OS-GUI-20 script, which moves the
/// pointer and changes the HUD. Offline measurements never apply input.
pub async fn run_benchmarks(
    output: &Path,
    desktop: &dyn DesktopBackend,
    models: &ModelBundle,
    session: Option<BenchSession<'_>>,
) -> Result<(), BenchError> {
    run_benchmarks_with(output, desktop, models, session, BenchOptions::default()).await
}

pub async fn run_benchmarks_with(
    output: &Path,
    desktop: &dyn DesktopBackend,
    models: &ModelBundle,
    session: Option<BenchSession<'_>>,
    options: BenchOptions<'_>,
) -> Result<(), BenchError> {
    run_benchmarks_with_control(output, desktop, models, session, options, &[]).await
}

/// Include measured playback and actuation events without injecting extra input.
pub async fn run_benchmarks_with_control(
    output: &Path,
    desktop: &dyn DesktopBackend,
    models: &ModelBundle,
    session: Option<BenchSession<'_>>,
    options: BenchOptions<'_>,
    control: &[ControlSample],
) -> Result<(), BenchError> {
    run_measured(output, desktop, models, session, options, control, &[]).await
}

/// Report the events delivered to each phase's ControlRuntime sink.
pub async fn run_benchmarks_with_timeline(
    output: &Path,
    desktop: &dyn DesktopBackend,
    models: &ModelBundle,
    session: Option<BenchSession<'_>>,
    options: BenchOptions<'_>,
    timelines: &[ControlTimeline],
) -> Result<(), BenchError> {
    run_measured(output, desktop, models, session, options, &[], timelines).await
}

async fn run_measured(
    output: &Path,
    desktop: &dyn DesktopBackend,
    models: &ModelBundle,
    session: Option<BenchSession<'_>>,
    options: BenchOptions<'_>,
    control: &[ControlSample],
    timelines: &[ControlTimeline],
) -> Result<(), BenchError> {
    options.validate()?;
    let session = session.unwrap_or_else(|| BenchSession::Observe(CaptureRequest::default()));
    fs::create_dir_all(output)?;
    let mut samples = Vec::new();
    let (window, delivered) = if models.capabilities.continuous_motor {
        let (tx, mut rx) = mpsc::channel(1);
        let mut vla = Vec::new();
        let input = stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed();
        let (frames, delivered) = tokio::join!(
            capture(&mut samples, desktop, &session, Some(tx)),
            measure_vla(&mut vla, &*models.motor, input)
        );
        samples.extend(vla);
        (frames?, delivered)
    } else {
        samples.push(Sample::skipped(
            "vla_handshake",
            "Continuous motor not selected",
        ));
        samples.push(Sample::skipped("vla_step", "Continuous motor not selected"));
        (capture(&mut samples, desktop, &session, None).await?, 0)
    };
    samples.push(if let Some(gap) = window.max_gap {
        ControlMeasurement::ObservationCadence {
            captured: window.captured,
            offered: window.offered,
            delivered,
            skipped: window.captured - window.offered,
            window_ms: ms(window.elapsed),
            max_gap_ms: ms(gap),
        }
        .sample()
    } else {
        Sample::unavailable(
            "observation_cadence",
            "Missing or inconsistent capture clock",
        )
    });
    let frames = window.references;
    if models.capabilities.visual_verification {
        for pair in frames.windows(2).take(3) {
            let mut check = focus_check(&pair[0], &pair[1]);
            check.predicate = None;
            samples.push(measure_verify("verify_visual", &*models.verify, check).await);
        }
    } else {
        samples.push(Sample::skipped(
            "verify_visual",
            "Visual verification not selected",
        ));
    }
    if options.grounders.is_empty() {
        if !models.capabilities.continuous_motor {
            measure_grounder(
                &mut samples,
                &frames[0],
                "",
                &*models.motor,
                options.targets,
            )
            .await;
        } else {
            samples.push(Sample::skipped("grounding", "No visual grounder selected"));
        }
    } else {
        for &(name, motor) in options.grounders {
            measure_grounder(&mut samples, &frames[0], name, motor, options.targets).await;
        }
    }
    samples.extend(brain_ttft(&*models.brain).await);
    measure_gui(&mut samples, &session).await?;
    for timing in control {
        let mut sample = timing.measurement.sample().phase(timing.warm);
        sample.profile.clone_from(&timing.profile);
        samples.push(sample);
    }
    for timeline in timelines {
        timeline.report(&mut samples);
    }
    missing_control_samples(&mut samples);
    write_reports(output, &samples)
}

#[cfg(test)]
#[path = "bench/cuda.rs"]
mod live;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Output, TimedPointerState};

    #[tokio::test]
    async fn liveness_unavailable_on_transport_failure_before_progress() {
        struct Offline;
        impl Brain for Offline {
            fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
                stream::iter([Err(ModelError::Transport("offline".into()))]).boxed()
            }
        }
        let [_, sample] = brain_ttft(&Offline).await;
        assert!(sample.status == Status::Unavailable);
        assert!(sample.details.get("stall_count").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn liveness_ignores_empty_output_and_wait_cues_until_progress_resumes() {
        struct Delayed;
        impl Brain for Delayed {
            fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
                stream::iter([
                    BrainEvent::TextDelta(String::new()),
                    BrainEvent::WaitingOnModel { elapsed_ms: 2000 },
                    BrainEvent::Audio(Vec::new()),
                    BrainEvent::TextDelta("ready".into()),
                ])
                .then(|event| async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    Ok(event)
                })
                .boxed()
            }
        }
        let [_, sample] = brain_ttft(&Delayed).await;
        assert_eq!(sample.details["max_progress_gap_ms"], 4000.);
        assert_eq!(sample.details["stall_count"], 0);
        assert_eq!(sample.details["recovery_ms"], 2000.);
    }

    fn step() -> StepRef {
        StepRef {
            origin: crate::control::ProposalOrigin {
                session_id: "session".into(),
                epoch: crate::control::ExecutionEpoch(1),
                generation_id: 2,
                turn_id: 3,
            },
            proposal_id: 4,
            step_index: 1,
        }
    }

    #[test]
    fn task_seam_missing_or_coincident_effect_and_skips_never_pass() {
        use ControlTimelineEvent::*;
        let mut rows = timeline_samples(&[
            ObservationCaptured {
                observation_id: 4,
                started_ns: 10,
            },
            ActionDispatched {
                observation_id: 4,
                step: step(),
                at_ns: 20,
            },
            FirstEffect {
                observation_id: 4,
                step: step(),
                at_ns: 20,
            },
        ]);
        rows.push(Sample::skipped("frame_to_action", "Unavailable"));
        let summaries = summarize(&rows);
        let action = summaries
            .iter()
            .find(|r| r.metric == "frame_to_action")
            .unwrap();
        assert_eq!(
            (
                action.passed,
                action.count,
                action.unavailable,
                action.skipped
            ),
            (0, 0, 1, 1)
        );
    }

    #[tokio::test]
    async fn reordered_timeline_preserves_source_ids_precision_and_actual_rates() {
        use ControlTimelineEvent::*;
        let timeline = ControlTimeline::new("local", true);
        let sink = timeline.sink();
        sink(FirstPlayback {
            at_ns: 42_000_000,
            precision: PlaybackPrecision::Confirmed,
        });
        sink(FirstEffect {
            step: step(),
            observation_id: 9,
            at_ns: 26_000_000,
        });
        sink(ObservationCaptured {
            observation_id: 9,
            started_ns: 1_000_000,
        });
        sink(ActionDispatched {
            step: step(),
            observation_id: 9,
            at_ns: 20_000_000,
        });
        sink(UtteranceEnded { at_ns: 2_000_000 });
        sink(RedirectionCommitted {
            at_ns: 40_000_000,
            old_effect_ended_ns: Some(41_000_000),
            replacement_effect_ns: Some(58_000_000),
            stale_effects: 0,
        });
        sink(FrameCounters {
            interval_ns: 2_000_000_000,
            captured: 30,
            uploaded: 2,
            coalesced: 27,
            congestion_drops: 1,
            echo_suppressed: 3,
        });
        let dir = tempfile::tempdir().unwrap();
        run_benchmarks_with_timeline(
            dir.path(),
            &crate::desktop::FakeDesktop::new(),
            &crate::models::routing::build_models(&Default::default()).unwrap(),
            None,
            BenchOptions::default(),
            &[timeline],
        )
        .await
        .unwrap();
        let rows: Vec<Value> = fs::read_to_string(dir.path().join("samples.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let row = |metric| {
            rows.iter()
                .find(|r| r["metric"] == metric && r["profile"] == "local" && r["phase"] == "warm")
                .unwrap()
        };
        assert_eq!(row("ttfa")["latency_ms"], 40.);
        assert_eq!(row("ttfa")["playback_precision"], "confirmed");
        assert_eq!(row("frame_to_action")["latency_ms"], 25.);
        assert_eq!(row("frame_to_action")["observation_id"], 9);
        assert_eq!(row("frame_to_action")["step_ref"], json!(step()));
        assert_eq!(row("mid_action_redirection")["latency_ms"], 18.);
        let rates = row("frame_counters");
        assert_eq!(rates["local_capture_fps"], 15.);
        assert_eq!(rates["actual_upload_fps"], 1.);
        assert_eq!(rates["coalesced"], 27);
        assert_eq!(rates["congestion_drops"], 1);
        assert_eq!(rates["echo_suppressed"], 3);
        let summary: Vec<Value> =
            serde_json::from_slice(&fs::read(dir.path().join(SUMMARY_JSON)).unwrap()).unwrap();
        let counters = summary
            .iter()
            .find(|s| s["metric"] == "frame_counters")
            .unwrap();
        assert_eq!(counters["local_capture_fps"], 15.);
        assert_eq!(counters["actual_upload_fps"], 1.);
        assert_eq!(counters["echo_suppressed"], 3);
    }

    #[test]
    fn missing_conflicting_or_stale_events_cannot_pass() {
        use ControlTimelineEvent::*;
        for events in [
            vec![],
            vec![
                UtteranceEnded { at_ns: 1 },
                FirstPlayback {
                    at_ns: 2,
                    precision: PlaybackPrecision::Unknown,
                },
                ObservationCaptured {
                    observation_id: 1,
                    started_ns: 1,
                },
                ActionDispatched {
                    step: step(),
                    observation_id: 1,
                    at_ns: 2,
                },
                FirstEffect {
                    step: step(),
                    observation_id: 2,
                    at_ns: 3,
                },
                RedirectionCommitted {
                    at_ns: 1,
                    old_effect_ended_ns: Some(2),
                    replacement_effect_ns: Some(3),
                    stale_effects: 1,
                },
                FrameCounters {
                    interval_ns: 0,
                    captured: 0,
                    uploaded: 0,
                    coalesced: 0,
                    congestion_drops: 0,
                    echo_suppressed: 0,
                },
            ],
            vec![
                UtteranceEnded { at_ns: 2 },
                FirstPlayback {
                    at_ns: 1,
                    precision: PlaybackPrecision::Confirmed,
                },
                ObservationCaptured {
                    observation_id: 1,
                    started_ns: 1,
                },
                ActionDispatched {
                    step: step(),
                    observation_id: 1,
                    at_ns: 3,
                },
                FirstEffect {
                    step: step(),
                    observation_id: 1,
                    at_ns: 2,
                },
                RedirectionCommitted {
                    at_ns: 1,
                    old_effect_ended_ns: None,
                    replacement_effect_ns: Some(3),
                    stale_effects: 0,
                },
            ],
        ] {
            let rows = timeline_samples(&events);
            let orphan = matches!(events.first(), Some(UtteranceEnded { at_ns: 2 }));
            assert_eq!(rows.len(), 5 + usize::from(orphan));
            for row in summarize(&rows) {
                assert_eq!(
                    row.failed + row.unavailable,
                    1 + usize::from(orphan && row.metric == "ttfa")
                );
                assert_eq!(row.count + row.passed + row.skipped, 0);
                assert!(row.p50_ms.is_none() && row.reason.is_some());
            }
        }
    }

    #[test]
    fn release_reports_keep_late_times_and_never_infer_clear_from_unknown() {
        use ControlTimelineEvent::TakeoverReleased;
        let event = |released_at_ns, held_after| TakeoverReleased {
            input_at_ns: 1_000,
            released_at_ns,
            held_after,
        };
        let rows = timeline_samples(&[
            event(100_001_000, Some(0)),
            event(100_001_001, Some(0)),
            event(5_000, None),
            event(6_000, Some(1)),
            event(999, Some(0)),
        ]);
        let release: Vec<_> = rows
            .iter()
            .filter(|row| row.metric == "takeover_release")
            .collect();
        assert!(release[0].status == Status::Passed);
        assert_eq!(release[0].details["release_elapsed_us"], 100_000);
        assert_eq!(release[0].details["state"], "known");
        assert_eq!(release[0].details["held_after"], 0);
        assert!(release[1..].iter().all(|row| row.status == Status::Failed));
        assert_eq!(release[2].details["state"], "unknown");
        assert!(release[2].details["held_after"].is_null());
        assert_eq!(release[3].details["state"], "known");
        assert_eq!(release[3].details["held_after"], 1);
        assert!(release[4].details["release_elapsed_us"].is_null());
        let summary = summarize(&rows)
            .into_iter()
            .find(|r| r.metric == "takeover_release")
            .unwrap();
        assert_eq!(
            (summary.passed, summary.failed, summary.delta_count),
            (1, 4, Some(4))
        );
        assert!(summary.max_ms.unwrap() > 100.);
        for (state, unresolved) in [
            (HeldInputState::ReleasePending, Some(0)),
            (HeldInputState::Unknown, Some(0)),
            (HeldInputState::Known, Some(1)),
            (HeldInputState::Known, None),
        ] {
            let row = ControlMeasurement::TakeoverRelease {
                release_elapsed_us: Some(10),
                held_after: Some(0),
                state,
                unresolved,
            }
            .sample();
            assert!(row.status == Status::Failed);
        }
    }

    #[test]
    fn unpaired_playback_cannot_hide_a_later_first_render() {
        use ControlTimelineEvent::*;
        let render = |at_ns| FirstPlayback {
            at_ns,
            precision: PlaybackPrecision::Confirmed,
        };
        let rows = timeline_samples(&[render(1), UtteranceEnded { at_ns: 2 }, render(3_000_002)]);
        let summaries = summarize(&rows);
        let audio = summaries.iter().find(|r| r.metric == "ttfa").unwrap();
        assert_eq!(
            (audio.delta_count, audio.unavailable, audio.max_ms),
            (Some(1), 1, Some(3.))
        );
        let release = summaries
            .iter()
            .find(|r| r.metric == "takeover_release")
            .unwrap();
        assert_eq!(
            (release.delta_count, release.unavailable, release.max_ms),
            (Some(0), 1, None)
        );
    }

    #[test]
    fn invalid_or_unobserved_audio_timing_never_becomes_zero_latency() {
        for (first_render_us, playback_precision, failed) in [
            (Some(900), PlaybackPrecision::Confirmed, true),
            (Some(1100), PlaybackPrecision::Unknown, false),
            (None, PlaybackPrecision::Estimated, false),
        ] {
            let sample = ControlMeasurement::Ttfa {
                utterance_end_us: 1000,
                first_render_us,
                playback_precision,
            }
            .sample();
            assert!(sample.latency_ms.is_none());
            assert_eq!(sample.status == Status::Failed, failed);
            assert_eq!(sample.status == Status::Unavailable, !failed);
            assert!(sample.details["reason"].is_string());
        }
    }

    #[tokio::test]
    async fn control_reports_split_warm_and_cold_preserve_timing_sources_and_count_stale_effects() {
        let desktop = crate::desktop::FakeDesktop::new();
        let models = crate::models::routing::build_models(&Default::default()).unwrap();
        let output = tempfile::tempdir().unwrap();
        let step_ref = step();
        let timing = |warm, measurement| ControlSample {
            profile: "test".into(),
            warm,
            measurement,
        };
        let audio = |warm, render, precision| {
            timing(
                warm,
                ControlMeasurement::Ttfa {
                    utterance_end_us: 20_000,
                    first_render_us: render,
                    playback_precision: precision,
                },
            )
        };
        let samples = [
            audio(false, Some(270_000), PlaybackPrecision::Confirmed),
            audio(true, Some(30_000), PlaybackPrecision::Confirmed),
            audio(true, Some(45_500), PlaybackPrecision::Estimated),
            audio(true, None, PlaybackPrecision::Unknown),
            timing(
                true,
                ControlMeasurement::FrameToAction {
                    capture_us: 1_000,
                    first_effect_us: 12_000,
                    step_ref,
                },
            ),
            timing(
                true,
                ControlMeasurement::MidActionRedirection {
                    redirect_us: 21_000,
                    old_effect_end_us: 22_000,
                    new_effect_us: 27_000,
                    stale_effect_count: 1,
                },
            ),
            timing(
                true,
                ControlMeasurement::Liveness {
                    max_progress_gap_ms: 8_100.,
                    stall_count: 1,
                    recovery_ms: Some(120.),
                },
            ),
            timing(
                true,
                ControlMeasurement::ObservationFreshness {
                    observation_id: 8,
                    scene_revision: Some(123),
                    frame_age_ms: 14.5,
                },
            ),
            timing(
                true,
                ControlMeasurement::ObservationCadence {
                    captured: 30,
                    offered: 25,
                    delivered: 20,
                    skipped: 10,
                    window_ms: 2_000.,
                    max_gap_ms: 140.,
                },
            ),
        ];
        run_benchmarks_with_control(
            output.path(),
            &desktop,
            &models,
            None,
            BenchOptions::default(),
            &samples,
        )
        .await
        .unwrap();
        let summary: Vec<Value> =
            serde_json::from_slice(&fs::read(output.path().join(SUMMARY_JSON)).unwrap()).unwrap();
        let ttfa = |phase| {
            summary
                .iter()
                .find(|s| s["metric"] == "ttfa" && s["phase"] == phase)
                .unwrap()
        };
        assert_eq!(ttfa("cold")["max_ms"], 250.);
        assert_eq!(ttfa("warm")["p50_ms"], 10.);
        assert_eq!(ttfa("warm")["p95_ms"], 25.5);
        assert_eq!(ttfa("warm")["max_ms"], 25.5);
        assert_eq!(ttfa("warm")["count"], 2);
        assert_eq!(ttfa("warm")["unavailable"], 1);
        let samples: Vec<Value> = fs::read_to_string(output.path().join("samples.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let row = |metric| {
            samples
                .iter()
                .find(|s| s["profile"] == "test" && s["metric"] == metric)
                .unwrap()
        };
        assert_eq!(row("frame_to_action")["latency_ms"], 11.);
        assert_eq!(row("frame_to_action")["step_ref"]["step_index"], 1);
        assert_eq!(row("mid_action_redirection")["latency_ms"], 6.);
        assert_eq!(row("mid_action_redirection")["status"], "failed");
        assert_eq!(row("liveness")["recovery_ms"], 120.);
        assert_eq!(row("observation_freshness")["observation_id"], 8);
        assert_eq!(row("observation_freshness")["scene_revision"], 123);
        assert_eq!(row("observation_cadence")["delivered"], 20);
        let local = samples
            .iter()
            .find(|s| s["metric"] == "observation_cadence" && s["profile"] != "test")
            .unwrap();
        assert_eq!(local["captured"], 20);
        assert_eq!(local["offered"], 0);
        assert_eq!(local["delivered"], 0);
        assert!(local["window_ms"].is_number() && local["max_gap_ms"].is_number());
        assert!(
            samples
                .iter()
                .any(|s| s["metric"] == "observation_freshness"
                    && s["profile"] != "test"
                    && s["frame_age_ms"].is_number())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn vla_preserves_signed_ready_lag_for_each_source_frame() {
        struct MotorWithLookahead;

        impl Motor for MotorWithLookahead {
            fn run(
                &self,
                _: Ctx,
                _: MotorGoal,
                mut frames: Input<Observation>,
            ) -> Output<MotorEvent> {
                stream::once(async move {
                    let first = frames.next().await.unwrap();
                    let second = frames.next().await.unwrap();
                    stream::iter([
                        Ok(MotorEvent::Samples {
                            observation_id: first.observation_id,
                            timed_pointer_states: vec![TimedPointerState {
                                offset: Duration::from_millis(50),
                                state: first.pointer.unwrap(),
                            }],
                        }),
                        Ok(MotorEvent::Samples {
                            observation_id: second.observation_id,
                            timed_pointer_states: vec![],
                        }),
                        Ok(MotorEvent::Finished {
                            status: MotorStatus::Completed,
                        }),
                    ])
                })
                .flatten()
                .boxed()
            }
        }

        let desktop = crate::desktop::FakeDesktop::new();
        let first = desktop.observe(CaptureRequest::default()).await.unwrap();
        tokio::time::advance(Duration::from_millis(20)).await;
        let second = desktop.observe(CaptureRequest::default()).await.unwrap();
        tokio::time::advance(Duration::from_millis(10)).await;
        let frames = stream::iter([first, second]).boxed();
        let mut samples = Vec::new();
        measure_vla(&mut samples, &MotorWithLookahead, frames).await;
        let session = samples.iter().find(|s| s.metric == "vla_session").unwrap();
        assert_eq!(session.details["mean_frame_age_ms"], 20.);
        assert_eq!(session.details["max_frame_age_ms"], 30.);
        assert_eq!(session.details["mean_first_row_ready_lag_ms"], -20.);
    }

    #[test]
    fn os_gui_20_contains_five_observe_move_annotate_and_clear_sequences() {
        let tasks: Vec<_> = gui_tasks().collect();
        assert_eq!(tasks.len(), 20);
        for sequence in tasks.as_chunks::<4>().0 {
            assert!(matches!(sequence[0].1, Action::Inspect { target: Some(_) }));
            assert!(matches!(sequence[1].1, Action::Move { .. }));
            assert!(matches!(sequence[2].1, Action::Circle { .. }));
            assert!(matches!(sequence[3].1, Action::Clear));
        }
    }
}
