//! Translate grounded targets into backend primitives on their source frame.
use crate::desktop::Primitive;
use crate::models::{
    Input, Output,
    motor::{self, telemetry},
};
use crate::models::{
    MotorEvent, MotorGoal, MotorStatus, RerankInput, RerankVerdict, TimedPointerState,
};
use futures::{StreamExt, future::BoxFuture, stream};
use std::{collections::VecDeque, sync::Mutex};
use tokio::sync::mpsc;
use tokio::time::sleep_until;
use tokio_util::sync::CancellationToken;

use super::{work::Work, *};

pub(super) fn goal(action: Action) -> Result<MotorGoal, ControlError> {
    let goal = match action {
        Action::Move { target } => MotorGoal::Move { query: target },
        Action::Click {
            target,
            button,
            count,
        } if count != 0 => MotorGoal::Click {
            query: target,
            button,
            count,
        },
        Action::Drag { from, to } => MotorGoal::Drag { from, to },
        Action::Scroll { target, delta } => MotorGoal::Scroll { target, delta },
        Action::Inspect {
            target: Some(query),
        } => MotorGoal::Locate { query },
        _ => {
            return Err(ControlError::InvalidRequest(
                "Invalid pointer action".into(),
            ));
        }
    };
    let valid = |target: &Target| match target {
        Target::Node(_) => true,
        Target::Point(point) => canvas::point(*point),
        Target::Query(query) => !query.trim().is_empty(),
    };
    if !match &goal {
        MotorGoal::Drag { from, to } => valid(from) && valid(to),
        MotorGoal::Click { query, .. }
        | MotorGoal::Move { query }
        | MotorGoal::Locate { query }
        | MotorGoal::Scroll { target: query, .. } => valid(query),
    } {
        return Err(ControlError::InvalidRequest("Invalid target".into()));
    }
    Ok(goal)
}

pub(super) const FRAME_PERIOD: Duration = Duration::from_nanos(33_333_333);
const EXPIRE_TOLERANCE: Duration = Duration::from_millis(120);
// Keep the burst's window and capture identity without retaining 16 rasters.
type FrameTimes = Mutex<VecDeque<Observation>>;

// Charge the slot when capacity becomes available, before starting capture.
// If capture overruns this next beat, one sample is immediately eligible.
fn next_beat(origin: Instant, now: Instant, period: Duration) -> Instant {
    let phase = now.duration_since(origin).as_nanos() % period.as_nanos();
    now + (period - Duration::from_nanos(phase as u64))
}

fn sample_metadata(frame: &Observation) -> Observation {
    Observation {
        frame: Default::default(),
        ..frame.clone()
    }
}

pub(super) fn needs_continuous_samples(goal: &MotorGoal) -> bool {
    match goal {
        MotorGoal::Move { query } => !motor::is_explicit(query),
        MotorGoal::Click {
            query,
            button,
            count,
        } => {
            *button != MouseButton::Middle
                && (*count == 1 || crate::desktop::SUPPORTS_SAMPLED_MULTI_CLICK)
                && !motor::is_explicit(query)
        }
        MotorGoal::Drag { from, to } => !motor::is_explicit(from) && !motor::is_explicit(to),
        _ => false,
    }
}

/// Keep verification in virtual desktop pixels, even on a reduced capture.
pub(super) fn target_roi(screen: Rect, start: HudTarget, end: Option<HudTarget>) -> Option<Rect> {
    let area = |target: HudTarget| -> Option<Rect> {
        let (x, y) = target.point;
        NormPoint::from_pixel(screen, x, y).ok()?;
        if let Some(bounds) = target.bounds {
            NormPoint::from_pixel(bounds, x, y).ok()?;
            return Some(bounds);
        }
        Some(if end.is_some() {
            Rect {
                x,
                y,
                width: 1,
                height: 1,
            }
        } else {
            Rect {
                x: x.saturating_sub(80),
                y: y.saturating_sub(60),
                width: 160,
                height: 120,
            }
        })
    };
    let a = area(start)?;
    let b = end.map_or(Some(a), area)?;
    let left = a.x.min(b.x).max(screen.x);
    let top = a.y.min(b.y).max(screen.y);
    let right = |r: Rect| i64::from(r.x) + i64::from(r.width);
    let bottom = |r: Rect| i64::from(r.y) + i64::from(r.height);
    let width = right(a).max(right(b)).min(right(screen)) - i64::from(left);
    let height = bottom(a).max(bottom(b)).min(bottom(screen)) - i64::from(top);
    (width > 0 && height > 0).then_some(Rect {
        x: left,
        y: top,
        width: width as u32,
        height: height as u32,
    })
}

// Candidate lists are ordered. A terminal miss can precede *all* drag
// output, even if only the second endpoint failed to resolve.
fn target_not_found(
    goal: &MotorGoal,
    locate_as: Option<&'static str>,
    empty_at: Option<usize>,
    observation: u64,
) -> ModelError {
    let kind = |target: &Target| match target {
        Target::Query(_) => "query",
        Target::Node(_) => "node",
        Target::Point(_) => "point",
    };
    let (op, target) = match goal {
        MotorGoal::Move { query } => ("move", kind(query)),
        MotorGoal::Click { query, .. } => ("click", kind(query)),
        MotorGoal::Scroll { target, .. } => ("scroll", kind(target)),
        MotorGoal::Locate { query } => (locate_as.unwrap_or("locate"), kind(query)),
        MotorGoal::Drag { from, to } => match empty_at {
            Some(0) => ("drag.from", kind(from)),
            Some(1) => ("drag.to", kind(to)),
            _ if kind(from) == kind(to) => ("drag", kind(from)),
            _ => ("drag", "mixed"),
        },
    };
    let reason = if empty_at.is_some() { "empty" } else { "miss" };
    ModelError::Protocol(format!(
        "Target not found ({op}/{target}, {reason}, obs={observation})."
    ))
}

impl Work {
    pub async fn drive(
        &mut self,
        before: &Observation,
        goal: MotorGoal,
    ) -> Result<(Receipt, Option<Rect>), ControlError> {
        let started_at = Instant::now();
        let id = before.observation_id;
        let targets = if let MotorGoal::Locate {
            query: Target::Node(id),
        } = &goal
        {
            let (point, bounds) = self
                .node_location(*id, before.bounds)
                .map_err(DesktopError::Preflight)?;
            vec![(point, Some(bounds))]
        } else if self.continuous && needs_continuous_samples(&goal) {
            match self.stream_motion(before, &goal).await? {
                StreamOutcome::Receipt(receipt, roi) => return Ok((receipt, roi)),
                StreamOutcome::Targets(targets) => targets,
            }
        } else if !self.continuous || matches!(goal, MotorGoal::Locate { .. }) {
            self.targets(before, goal.clone(), false, None).await?
        } else {
            let mut list = Vec::with_capacity(2);
            match &goal {
                MotorGoal::Drag { from, to } => {
                    list.push(self.endpoint(before, from, "drag.from").await?);
                    list.push(self.endpoint(before, to, "drag.to").await?);
                }
                MotorGoal::Move { query } => list.push(self.endpoint(before, query, "move").await?),
                MotorGoal::Click { query, .. } => {
                    list.push(self.endpoint(before, query, "click").await?)
                }
                MotorGoal::Scroll { target, .. } => {
                    list.push(self.endpoint(before, target, "scroll").await?)
                }
                MotorGoal::Locate { .. } => unreachable!(),
            }
            list
        };
        let &(point, bounds) = targets
            .first()
            .ok_or_else(|| ModelError::Protocol("Missing motor target".into()))?;
        let end = targets.get(1).map(|t| t.0);
        let primitive = match goal {
            MotorGoal::Locate { .. } => {
                self.record_pointer(before, None, point)?;
                self.marker = Some(match bounds {
                    Some(bounds) => OverlayShape::Box { bounds },
                    None => OverlayShape::Circle {
                        center: point,
                        radius_px: 12.,
                    },
                });
                let receipt = Receipt {
                    observation_id: id,
                    started_at,
                    completed_at: Instant::now(),
                };
                return Ok((receipt, None));
            }
            MotorGoal::Move { .. } => Primitive::Move { point },
            MotorGoal::Click { button, count, .. } => Primitive::Click {
                point,
                button,
                count,
            },
            MotorGoal::Scroll { delta, .. } => Primitive::Scroll {
                target: point,
                delta,
            },
            MotorGoal::Drag { from, .. } => {
                let (from, to) = match (end, from) {
                    (Some(to), _) => (point, to),
                    (None, Target::Point(from)) => (from, point),
                    _ => {
                        return Err(ModelError::Protocol("Drag needs both endpoints".into()).into());
                    }
                };
                Primitive::Drag {
                    from,
                    to,
                    button: MouseButton::Left,
                }
            }
        };
        let target = |point: NormPoint, bounds| {
            point
                .to_pixel(before.bounds)
                .map(|point| HudTarget { point, bounds })
        };
        let roi = match primitive {
            Primitive::Click { .. } | Primitive::Scroll { .. } => {
                target_roi(before.bounds, target(point, bounds)?, None)
            }
            Primitive::Drag { from, to, .. } => {
                let (a, b) = targets.get(1).map_or((None, bounds), |t| (bounds, t.1));
                target_roi(before.bounds, target(from, a)?, Some(target(to, b)?))
            }
            _ => None,
        };
        let receipt = self.apply(before, primitive).await?;
        Ok((receipt, roi))
    }

    pub(super) async fn locate(
        &self,
        frame: &Observation,
        source: Rect,
        target: &Target,
        operation: &'static str,
    ) -> Result<HudTarget, ControlError> {
        if let Target::Node(id) = target {
            let (center, bounds) = self
                .node_location(*id, source)
                .map_err(DesktopError::Preflight)?;
            return Ok(HudTarget {
                point: center.to_pixel(source)?,
                bounds: Some(bounds),
            });
        }
        let (point, bounds, screen) =
            if let Some((point, bounds)) = motor::resolve_explicit(target, source)? {
                (point, bounds, source)
            } else {
                let targets = self
                    .targets(
                        frame,
                        MotorGoal::Locate {
                            query: target.clone(),
                        },
                        true,
                        Some(operation),
                    )
                    .await?;
                let [(point, bounds)] = targets.as_slice() else {
                    return Err(ModelError::Protocol("Expected one motor target".into()).into());
                };
                (*point, *bounds, frame.bounds)
            };
        let point = point.to_pixel(screen)?;
        if let Some(r) = bounds
            && (!r.contains(point.0, point.1)
                || !frame.bounds.contains(r.x, r.y)
                || r.width > frame.bounds.width - frame.bounds.x.abs_diff(r.x)
                || r.height > frame.bounds.height - frame.bounds.y.abs_diff(r.y))
        {
            return Err(ModelError::Protocol("Invalid target bounds".into()).into());
        }
        Ok(HudTarget { point, bounds })
    }

    async fn endpoint(
        &self,
        before: &Observation,
        target: &Target,
        operation: &'static str,
    ) -> Result<(NormPoint, Option<Rect>), ControlError> {
        if let Some(location) = motor::resolve_explicit(target, before.bounds)? {
            return Ok(location);
        }
        self.targets(
            before,
            MotorGoal::Locate {
                query: target.clone(),
            },
            false,
            Some(operation),
        )
        .await?
        .first()
        .copied()
        .ok_or_else(|| ModelError::Protocol("Missing motor target".into()).into())
    }

    async fn targets(
        &self,
        before: &Observation,
        goal: MotorGoal,
        for_preview: bool,
        locate_as: Option<&'static str>,
    ) -> Result<Vec<(NormPoint, Option<Rect>)>, ControlError> {
        let continuous_locate =
            for_preview && self.continuous && matches!(goal, MotorGoal::Locate { .. });
        let frames = stream::iter([before.clone()]).boxed();
        let mut events = self.motor.run(self.ctx.clone(), goal.clone(), frames);
        let mut targets = Vec::new();
        while let Some(event) = self
            .next_event(&mut events, before, &goal, targets.len(), locate_as)
            .await?
        {
            let (observation_id, point, bounds) = match event {
                MotorEvent::Target {
                    observation_id,
                    point,
                    bounds,
                } => (observation_id, point, bounds),
                // A continuous provider may encode one stationary target as
                // samples. Extract only its location. Never play these rows.
                MotorEvent::Samples {
                    observation_id,
                    timed_pointer_states: rows,
                } if continuous_locate => {
                    let Some(first) = rows.first() else {
                        return Err(ModelError::Protocol("Empty location".into()).into());
                    };
                    let point = first.state.point;
                    if rows.iter().any(|row| row.state.point != point) {
                        return Err(ModelError::Protocol("Ambiguous location".into()).into());
                    }
                    (observation_id, point, None)
                }
                _ => return Err(ModelError::Protocol("Locate cannot actuate input".into()).into()),
            };
            if observation_id != before.observation_id {
                return Err(DesktopError::StaleObservation(observation_id).into());
            }
            if !canvas::point(point) {
                return Err(ModelError::Protocol("Invalid motor point".into()).into());
            }
            targets.push((point, bounds));
        }
        if matches!(goal, MotorGoal::Drag { .. }) && self.desktop.binding() != self.binding {
            return Err(DesktopError::Preflight(RefusalCode::SurfaceRevoked).into());
        }
        Ok(targets)
    }

    async fn next_event(
        &self,
        events: &mut Output<MotorEvent>,
        frame: &Observation,
        goal: &MotorGoal,
        endpoint: usize,
        locate_as: Option<&'static str>,
    ) -> Result<Option<MotorEvent>, ControlError> {
        match self.wait(async { events.next().await.transpose() }).await? {
            Some(MotorEvent::Candidates {
                observation_id,
                candidates,
            }) => {
                if observation_id != frame.observation_id {
                    return Err(DesktopError::StaleObservation(observation_id).into());
                }
                let target = match goal {
                    MotorGoal::Move { query }
                    | MotorGoal::Click { query, .. }
                    | MotorGoal::Locate { query }
                    | MotorGoal::Scroll { target: query, .. } => query,
                    MotorGoal::Drag { from, to } => {
                        if endpoint == 0 {
                            from
                        } else {
                            to
                        }
                    }
                };
                let Target::Query(query) = target else {
                    return Err(
                        ModelError::Protocol("Candidates require a target query".into()).into(),
                    );
                };
                let index = match candidates.len() {
                    0 => {
                        return Err(target_not_found(
                            goal,
                            locate_as,
                            Some(endpoint),
                            observation_id,
                        )
                        .into());
                    }
                    _ => {
                        let input = RerankInput::grounded(query, frame, &candidates);
                        match self
                            .decide(|decider, ctx| decider.rerank_candidates(ctx, input))
                            .await?
                        {
                            RerankVerdict::Selected { index } => index,
                            RerankVerdict::Uncertain => {
                                return Err(
                                    ModelError::Protocol("Ambiguous motor target".into()).into()
                                );
                            }
                        }
                    }
                };
                let candidate = candidates
                    .get(index)
                    .ok_or_else(|| ModelError::Protocol("Invalid candidate index".into()))?;
                Ok(Some(MotorEvent::Target {
                    observation_id,
                    point: candidate.point,
                    bounds: candidate.bounds,
                }))
            }
            Some(MotorEvent::Finished { status }) => match status {
                MotorStatus::Completed => Ok(None),
                MotorStatus::TargetNotFound => {
                    Err(target_not_found(goal, locate_as, None, frame.observation_id).into())
                }
                MotorStatus::Cancelled => Err(ModelError::Cancelled.into()),
            },
            event => Ok(event),
        }
    }

    async fn stream_motion(
        &mut self,
        before: &Observation,
        goal: &MotorGoal,
    ) -> Result<StreamOutcome, ControlError> {
        let frames_at = Mutex::new(VecDeque::from([sample_metadata(before)]));
        let latest = Mutex::new(None);
        let stop = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(1);
        let frames = stream::iter([before.clone()])
            .chain(stream::poll_fn(move |cx| rx.poll_recv(cx)))
            .boxed();
        let mut trajectory = Trajectory::default();
        let mut released = false;
        // Keep both futures in this block so an early capture error drops the
        // motor stream and any in-flight input before cleanup takes the backend lock.
        let result = {
            let producer = self.produce(before, &frames_at, &latest, tx, &stop);
            let playback = <dyn DesktopBackend>::with_sample_timing(
                self.play(before, goal, frames, &frames_at),
            );
            tokio::pin!(producer, playback);
            tokio::select! {
                biased;
                result = &mut producer => match result {
                    Ok(()) => {
                        let (res, traj) = playback.await;
                        trajectory = traj;
                        res
                    }
                    Err(err) => Err(err),
                },
                (result, traj) = &mut playback => {
                    trajectory = traj;
                    if result.is_err() || trajectory.buttons.contains(&true) {
                        released = true;
                        if let Err(release_err) = self.release_all().await {
                            stop.cancel();
                            let _ = producer.await;
                            return Err(release_err);
                        }
                    }
                    stop.cancel();
                    match (result, producer.await) {
                        (Ok(targets), Ok(())) => Ok(targets),
                        (Err(err), _) | (Ok(_), Err(err)) => Err(err),
                    }
                }
            }
        };
        if !released && (result.is_err() || trajectory.buttons.contains(&true)) {
            self.release_all().await?;
        }
        if let Some(frame) = latest.into_inner().unwrap() {
            self.last = Some(frame);
        }
        let targets = result?;
        if !targets.is_empty() {
            return Ok(StreamOutcome::Targets(targets));
        }
        let receipt = trajectory
            .receipt
            .ok_or_else(|| ModelError::Protocol("Missing motor samples".into()))?;
        let target = |point: NormPoint| {
            point.to_pixel(before.bounds).ok().map(|point| HudTarget {
                point,
                bounds: None,
            })
        };
        let roi = trajectory.press_anchor.and_then(target).and_then(|start| {
            target_roi(
                before.bounds,
                start,
                trajectory.drag_release.and_then(target),
            )
        });
        if let Some(to) = trajectory.drag_release {
            self.record_pointer(before, trajectory.press_anchor, to)?;
        } else if let Some(point) = trajectory.press_anchor.or(trajectory.last_point) {
            self.record_pointer(before, None, point)?;
        }
        Ok(StreamOutcome::Receipt(receipt, roi))
    }

    async fn produce(
        &self,
        before: &Observation,
        times: &FrameTimes,
        latest: &Mutex<Option<Observation>>,
        tx: mpsc::Sender<Observation>,
        stop: &CancellationToken,
    ) -> Result<(), ControlError> {
        let mut next = before.captured_at + FRAME_PERIOD;
        loop {
            let slot = tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(()),
                _ = self.ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled.into()),
                _ = sleep_until(self.ctx.deadline) => {
                    self.ctx.cancellation_token.cancel();
                    return Err(ModelError::DeadlineExceeded.into());
                }
                permit = async {
                    sleep_until(next).await;
                    tx.reserve().await
                } => match permit {
                    Ok(slot) => slot,
                    Err(_) => return Ok(()),
                },
            };
            next = next_beat(before.captured_at, Instant::now(), FRAME_PERIOD);
            let frame = match self
                .capture_raw(self.capture_request.clone(), Some(stop))
                .await
            {
                Err(ControlError::Model(ModelError::Cancelled))
                    if stop.is_cancelled() && !self.ctx.cancellation_token.is_cancelled() =>
                {
                    return Ok(());
                }
                result => result?,
            };
            if frame.bounds != before.bounds || frame.monitors != before.monitors {
                return Err(DesktopError::StaleObservation(before.observation_id).into());
            }
            if stop.is_cancelled() {
                return Ok(());
            }
            if self.ctx.cancellation_token.is_cancelled() {
                return Err(ModelError::Cancelled.into());
            }
            if Instant::now() >= self.ctx.deadline {
                self.ctx.cancellation_token.cancel();
                return Err(ModelError::DeadlineExceeded.into());
            }
            {
                let mut times = times.lock().unwrap();
                if times.back().is_some_and(|prev| {
                    frame.observation_id <= prev.observation_id
                        || frame.captured_at < prev.captured_at
                }) {
                    return Err(DesktopError::StaleObservation(frame.observation_id).into());
                }
                if times.len() == 16 {
                    times.pop_front();
                }
                times.push_back(sample_metadata(&frame));
            }
            *latest.lock().unwrap() = Some(frame.clone());
            slot.send(frame);
        }
    }

    async fn play(
        &self,
        before: &Observation,
        goal: &MotorGoal,
        frames: Input<Observation>,
        times: &FrameTimes,
    ) -> (
        Result<Vec<(NormPoint, Option<Rect>)>, ControlError>,
        Trajectory,
    ) {
        let mut trajectory = Trajectory::default();
        // Keep playback off the Owner stack with one allocation per trajectory.
        let result = Box::pin(self.play_inner(before, goal, frames, times, &mut trajectory)).await;
        (result, trajectory)
    }

    async fn play_inner(
        &self,
        before: &Observation,
        goal: &MotorGoal,
        frames: Input<Observation>,
        times: &FrameTimes,
        trajectory: &mut Trajectory,
    ) -> Result<Vec<(NormPoint, Option<Rect>)>, ControlError> {
        let mut events = self.motor.run(self.ctx.clone(), goal.clone(), frames);
        let mut targets = Vec::new();
        let mut approach = Vec::new();
        loop {
            let next = if matches!(goal, MotorGoal::Click { .. })
                && trajectory.completed_clicks > 0
                && !trajectory.buttons.contains(&true)
                && let Some(press_at) = trajectory.last_press_at
            {
                let limit = press_at + Duration::from_millis(300);
                tokio::select! {
                    biased;
                    _ = sleep_until(limit) => {
                        return Err(ModelError::Protocol("Click interval exceeded".into()).into());
                    }
                    event = self.next_event(&mut events, before, goal, targets.len(), None) => event?,
                }
            } else {
                self.next_event(&mut events, before, goal, targets.len(), None)
                    .await?
            };
            let Some(event) = next else {
                break;
            };
            match event {
                MotorEvent::Target {
                    observation_id: id,
                    point,
                    bounds,
                } => {
                    if trajectory.saw_samples {
                        return Err(ModelError::Protocol("Expected motor samples".into()).into());
                    }
                    if id != before.observation_id {
                        return Err(DesktopError::StaleObservation(id).into());
                    }
                    if !canvas::point(point) {
                        return Err(ModelError::Protocol("Invalid motor point".into()).into());
                    }
                    targets.push((point, bounds));
                }
                MotorEvent::Samples {
                    observation_id: id,
                    timed_pointer_states,
                } => {
                    if !targets.is_empty() {
                        return Err(ModelError::Protocol("Expected motor samples".into()).into());
                    }
                    trajectory.saw_samples = true;
                    let frame = times
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|frame| {
                            frame.observation_id == id && id >= trajectory.last_sample_obs_id
                        })
                        .cloned()
                        .ok_or(DesktopError::StaleObservation(id))?;
                    trajectory.last_sample_obs_id = id;
                    preflight(goal, frame.captured_at, &timed_pointer_states)?;
                    let outcome = if matches!(goal, MotorGoal::Drag { .. }) {
                        let burst = (frame, timed_pointer_states);
                        trajectory
                            .apply_drag(self, goal, &mut approach, burst)
                            .await?
                    } else {
                        if let MotorGoal::Click { button, count, .. } = goal
                            && trajectory.press_anchor.is_none()
                        {
                            // Bind the click itself before emitting approach rows.
                            // A move alone cannot authorize a later button down.
                            let Some(press) = timed_pointer_states
                                .iter()
                                .find(|row| row.state.left || row.state.right)
                            else {
                                approach.push((frame, timed_pointer_states));
                                continue;
                            };
                            let target = ResolvedTarget {
                                point: press.state.point.to_pixel(frame.bounds)?,
                                bounds: None,
                            };
                            self.evaluate_at_dispatch(
                                &frame,
                                ResolvedStep::Click {
                                    target,
                                    button: *button,
                                    count: *count,
                                },
                            )
                            .await?;
                            for (earlier, rows) in approach.drain(..) {
                                trajectory.apply(self, goal, &earlier, &rows).await?;
                            }
                        }
                        trajectory
                            .apply(self, goal, &frame, &timed_pointer_states)
                            .await?
                    };
                    if let ApplyOutcome::Complete = outcome {
                        return Ok(Vec::new());
                    }
                }
                MotorEvent::Candidates { .. } | MotorEvent::Finished { .. } => unreachable!(),
            }
        }
        if !targets.is_empty() {
            return Ok(targets);
        }
        if let MotorGoal::Click { count, .. } = goal
            && trajectory.completed_clicks < *count
        {
            return Err(ModelError::Protocol("Incomplete click trajectory".into()).into());
        }
        if matches!(goal, MotorGoal::Drag { .. }) {
            return Err(ModelError::Protocol("Incomplete drag trajectory".into()).into());
        }
        Ok(Vec::new())
    }
}

enum StreamOutcome {
    Receipt(Receipt, Option<Rect>),
    Targets(Vec<(NormPoint, Option<Rect>)>),
}

enum ApplyOutcome {
    Continue,
    Complete,
}

type Burst = (Observation, Vec<TimedPointerState>);

#[derive(Default)]
struct Trajectory {
    buttons: [bool; 2],
    receipt: Option<Receipt>,
    last_sample_obs_id: u64,
    completed_clicks: u8,
    press_anchor: Option<NormPoint>,
    last_point: Option<NormPoint>,
    last_press_at: Option<Instant>,
    saw_samples: bool,
    drag_release: Option<NormPoint>,
}

fn is_pure_move(row: &TimedPointerState, buttons: &[bool; 2]) -> bool {
    let s = row.state;
    [s.left, s.right] == *buttons && s.scroll == 0
}

fn preflight(
    goal: &MotorGoal,
    captured: Instant,
    rows: &[TimedPointerState],
) -> Result<(), ModelError> {
    if rows.windows(2).any(|pair| pair[0].offset > pair[1].offset) {
        return Err(ModelError::Protocol("Invalid trajectory samples".into()));
    }
    for row in rows {
        let s = row.state;
        if !canvas::point(s.point) || captured.checked_add(row.offset).is_none() {
            return Err(ModelError::Protocol("Invalid trajectory samples".into()));
        }
        let allowed = match goal {
            MotorGoal::Locate { .. } => {
                return Err(ModelError::Protocol("Locate cannot actuate input".into()));
            }
            MotorGoal::Move { .. } => !s.left && !s.right && s.scroll == 0,
            MotorGoal::Click {
                button: MouseButton::Left,
                ..
            } => !s.right && s.scroll == 0,
            MotorGoal::Click {
                button: MouseButton::Right,
                ..
            } => !s.left && s.scroll == 0,
            MotorGoal::Drag { .. } => !s.right,
            _ => false,
        };
        if !allowed {
            return Err(ModelError::Protocol(
                "Disallowed motor sample for goal".into(),
            ));
        }
    }
    Ok(())
}

fn expired_edge() -> ModelError {
    telemetry::record_expired_edge();
    ModelError::Protocol("Expired trajectory input".into())
}

fn check_expiry(drift: Duration) -> Result<(), ModelError> {
    if drift > EXPIRE_TOLERANCE {
        return Err(expired_edge());
    }
    Ok(())
}

fn superseded_move(
    rows: &[TimedPointerState],
    idx: usize,
    captured: Instant,
    buttons: &[bool; 2],
    now: Instant,
) -> bool {
    is_pure_move(&rows[idx], buttons)
        && rows
            .get(idx + 1)
            .is_some_and(|next| is_pure_move(next, buttons) && now >= captured + next.offset)
}

// Probe only during the lead time. The timer wins ties, and a late wake
// cannot turn an unfinished probe into authorization for a missed tick.
fn lookahead<'a, T: Send + 'a>(
    work: &'a Work,
    due: Instant,
    probe: impl Future<Output = Result<T, RefusalCode>> + Send + 'a,
) -> BoxFuture<'a, Result<Result<T, RefusalCode>, ControlError>> {
    Box::pin(async move {
        work.wait(async {
            let missing = Err(RefusalCode::PreflightUnavailable);
            if Instant::now() >= due {
                return Ok::<_, ControlError>(missing);
            }
            tokio::select! {
                biased;
                _ = sleep_until(due) => Ok(missing),
                result = probe => Ok(if Instant::now() < due { result } else { missing }),
            }
        })
        .await
    })
}

impl Trajectory {
    fn apply_drag<'a>(
        &'a mut self,
        work: &'a Work,
        goal: &'a MotorGoal,
        approach: &'a mut Vec<Burst>,
        (frame, rows): Burst,
    ) -> BoxFuture<'a, Result<ApplyOutcome, ControlError>> {
        Box::pin(async move {
            // Only approach rows need to wait for the pickup anchor. A closed-loop
            // Motor may wait for the press before producing another burst.
            let pickup = if self.press_anchor.is_none() {
                let Some(index) = rows.iter().position(|row| row.state.left) else {
                    approach.push((frame, rows));
                    return Ok(ApplyOutcome::Continue);
                };
                Some(index)
            } else {
                None
            };
            let target = |point: NormPoint| -> Result<HudTarget, DesktopError> {
                Ok(HudTarget {
                    point: point.to_pixel(frame.bounds)?,
                    bounds: None,
                })
            };
            let (start, held) = rows.split_at(pickup.map_or(0, |i| i + 1));
            let release = held.iter().position(|row| !row.state.left);
            if let Some(index) = pickup {
                let from = target(rows[index].state.point)?;
                let to = release.map_or(Ok(from), |i| target(held[i].state.point))?;
                Box::pin(work.evaluate_at_dispatch(&frame, ResolvedStep::Drag { from, to }))
                    .await?;
                for (earlier, rows) in approach.drain(..) {
                    self.apply(work, goal, &earlier, &rows).await?;
                }
                self.apply(work, goal, &frame, start).await?;
            }
            let Some(index) = release else {
                return self.apply(work, goal, &frame, held).await;
            };
            let (travel, drop_rows) = held.split_at(index);
            let release = drop_rows[0];
            let attempt = work.attempt.as_ref().expect("admitted drag");
            let due = frame.captured_at + held[0].offset;
            let arrival = frame.captured_at + release.offset;
            let to = target(release.state.point)?;
            let drop = lookahead(work, due, work.probe_drag(&frame, to, pickup.is_some())).await?;
            if Instant::now() >= due {
                tokio::task::yield_now().await;
                check_expiry(Instant::now().saturating_duration_since(due))?;
            }
            let drop = drop.map_err(|code| attempt.refuse_probe(code))?;
            if !drop.permitted() {
                // A denied destination vetoes the first held row. Do not publish
                // its decision if the trajectory is cancelled before that row.
                work.wait(async {
                    sleep_until(due).await;
                    Ok::<_, ModelError>(())
                })
                .await?;
                drop.accept(attempt)?;
            }

            let checkpoints = crate::desktop::TargetBinding::drag_checkpoints(arrival);
            let deadlines = checkpoints.map(|at| {
                // A checkpoint starting on a tick guards the next tick. The
                // coincident row still needs its own completed travel decision.
                let due = travel
                    .iter()
                    .map(|row| frame.captured_at + row.offset)
                    .find(|tick| *tick > at)
                    .unwrap_or(arrival);
                (at, due)
            });
            let mut checked = false;
            let mut travelled = false;
            let mut wheel = None;
            // Playback owns the release clock. Neither a checkpoint nor a wheel
            // probe can extend the hold, even if the last travel row stalls.
            {
                let mut travel = self.apply(work, goal, &frame, travel);
                let mut checks = Box::pin(
                    drop.destination
                        .check_drag_destination(work.desktop.as_ref(), deadlines),
                );
                let mut scroll =
                    work.probe_wheel(&frame, &drop, to, release.state.scroll, checkpoints[2]);
                work.wait(async {
                    while Instant::now() < arrival {
                        tokio::select! {
                            biased;
                            _ = sleep_until(arrival) => break,
                            result = &mut checks, if !checked => {
                                result.map_err(|_| attempt.refuse(RefusalCode::StaleTarget))?;
                                checked = Instant::now() < arrival;
                            }
                            result = &mut scroll, if release.state.scroll != 0 && wheel.is_none() => {
                                wheel = (Instant::now() < arrival).then_some(result);
                            }
                            result = &mut travel, if !travelled => {
                                result?;
                                travelled = true;
                            }
                        }
                    }
                    Ok::<_, ControlError>(())
                })
                .await?;
            }
            if !checked || !travelled {
                return Err(attempt.refuse(RefusalCode::StaleTarget));
            }
            work.consume_drag(&frame, to.point, drop, true)?;
            if release.state.scroll != 0 {
                attempt.stage_wheel(wheel.unwrap_or(Err(RefusalCode::PreflightUnavailable)));
            }
            self.apply(work, goal, &frame, drop_rows).await
        })
    }

    fn apply<'a>(
        &'a mut self,
        work: &'a Work,
        goal: &'a MotorGoal,
        frame: &'a Observation,
        rows: &'a [TimedPointerState],
    ) -> BoxFuture<'a, Result<ApplyOutcome, ControlError>> {
        Box::pin(async move {
            let captured = frame.captured_at;
            let click = matches!(goal, MotorGoal::Click { .. });
            let click_deadline = |completed_clicks: u8, last_press_at: Option<Instant>| {
                (click && completed_clicks > 0)
                    .then(|| last_press_at.map(|t| t + Duration::from_millis(300)))
                    .flatten()
            };
            for (idx, row) in rows.iter().enumerate() {
                let due = captured + row.offset;
                let mut now = Instant::now();
                if let Some(limit) = click_deadline(self.completed_clicks, self.last_press_at)
                    && now > limit
                    && !self.buttons.contains(&true)
                {
                    return Err(ModelError::Protocol("Click interval exceeded".into()).into());
                }
                let edge = !is_pure_move(row, &self.buttons);
                if superseded_move(rows, idx, captured, &self.buttons, now) {
                    telemetry::record_coalesced();
                    continue;
                }
                // Only the next held row is speculative. Coalescing or cancellation
                // drops the prepared result without touching the attempt.
                let authorization = if self.buttons[0]
                    && row.state.left
                    && matches!(goal, MotorGoal::Drag { .. })
                {
                    let to = HudTarget {
                        point: row.state.point.to_pixel(frame.bounds)?,
                        bounds: None,
                    };
                    Some(
                        lookahead(work, due, async move {
                            let sample = work.probe_drag(frame, to, false).await?;
                            let wheel = if row.state.scroll != 0 && sample.permitted() {
                                Some(
                                    work.probe_wheel(frame, &sample, to, row.state.scroll, now)
                                        .await,
                                )
                            } else {
                                None
                            };
                            Ok((sample, wheel))
                        })
                        .await?,
                    )
                } else {
                    None
                };
                if now < due {
                    if let Some(limit) = click_deadline(self.completed_clicks, self.last_press_at)
                        && due > limit
                        && !self.buttons.contains(&true)
                    {
                        work.wait(async {
                            sleep_until(limit).await;
                            Ok::<_, ModelError>(())
                        })
                        .await?;
                        return Err(ModelError::Protocol("Click interval exceeded".into()).into());
                    }
                    work.wait(async {
                        sleep_until(due).await;
                        Ok::<_, ModelError>(())
                    })
                    .await?;
                    now = Instant::now();
                    if superseded_move(rows, idx, captured, &self.buttons, now) {
                        telemetry::record_coalesced();
                        continue;
                    }
                }
                tokio::task::yield_now().await;
                now = Instant::now();
                if superseded_move(rows, idx, captured, &self.buttons, now) {
                    telemetry::record_coalesced();
                    continue;
                }
                if let Some(limit) = click_deadline(self.completed_clicks, self.last_press_at)
                    && now > limit
                    && !self.buttons.contains(&true)
                {
                    return Err(ModelError::Protocol("Click interval exceeded".into()).into());
                }
                if edge || self.buttons.contains(&true) {
                    check_expiry(now.saturating_duration_since(due))?;
                }
                let state = row.state;
                let point = if click && (state.left || state.right || self.buttons.contains(&true))
                {
                    self.press_anchor.unwrap_or(state.point)
                } else {
                    state.point
                };
                if let Some(authorization) = authorization {
                    let a = work.attempt.as_ref().expect("admitted drag");
                    let (sample, wheel) = authorization.map_err(|code| a.refuse_probe(code))?;
                    work.consume_drag(frame, point.to_pixel(frame.bounds)?, sample, false)?;
                    if let Some(wheel) = wheel {
                        a.stage_wheel(wheel);
                    }
                }
                // Test the segment actually emitted, including any skipped rows.
                // No platform probes belong on the playback clock.
                if !work.policy.regions.is_empty() {
                    let attempt = work.attempt.as_ref().expect("admitted motion");
                    let start = self
                        .last_point
                        .or_else(|| frame.pointer.map(|p| p.point))
                        .ok_or_else(|| attempt.deny(PolicyReason::BoundaryUnresolved))?;
                    work.policy
                        .regions
                        .check(
                            &frame.monitors,
                            start.to_pixel(frame.bounds)?,
                            point.to_pixel(frame.bounds)?,
                        )
                        .map_err(|reason| attempt.deny(reason))?;
                }
                let mut receipt =
                    Box::pin(work.apply_now(frame, Primitive::Move { point })).await?;
                self.last_point = Some(point);
                let started_at = self.receipt.unwrap_or(receipt).started_at;
                telemetry::record_schedule_drift(
                    receipt.started_at.saturating_duration_since(due),
                    false,
                );
                for ((held, pressed), button) in self
                    .buttons
                    .iter_mut()
                    .zip([state.left, state.right])
                    .zip([MouseButton::Left, MouseButton::Right])
                {
                    if *held == pressed {
                        continue;
                    }
                    tokio::task::yield_now().await;
                    let now = Instant::now();
                    check_expiry(now.saturating_duration_since(due))?;
                    if pressed {
                        // Multi-click bursts freeze the original point. Recheck
                        // the emitted pixel against the admitted pickup before
                        // apply_edge samples the live surface and hit window.
                        let attempt = work.attempt.as_ref().expect("admitted motion");
                        let anchor = point.to_pixel(frame.bounds)?;
                        if !attempt
                            .bound
                            .get()
                            .is_some_and(|bound| bound.request().target.anchor == Some(anchor))
                        {
                            return Err(attempt.refuse(RefusalCode::StaleTarget));
                        }
                        if click
                            && self.completed_clicks > 0
                            && self.last_press_at.is_none_or(|t| {
                                now.saturating_duration_since(t) > Duration::from_millis(300)
                            })
                        {
                            return Err(
                                ModelError::Protocol("Click interval exceeded".into()).into()
                            );
                        }
                        receipt = Box::pin(work.apply_edge(
                            frame,
                            Primitive::Press { button },
                            Some(point),
                            due + EXPIRE_TOLERANCE,
                        ))
                        .await?;
                        *held = true;
                        telemetry::record_schedule_drift(
                            receipt.started_at.saturating_duration_since(due),
                            true,
                        );
                        self.press_anchor = Some(point);
                        if click {
                            self.last_press_at = Some(now);
                        }
                    } else {
                        receipt =
                            Box::pin(work.apply_now(frame, Primitive::Release { button })).await?;
                        *held = false;
                        telemetry::record_schedule_drift(
                            receipt.started_at.saturating_duration_since(due),
                            true,
                        );
                        if matches!(goal, MotorGoal::Drag { .. }) && button == MouseButton::Left {
                            self.drag_release = Some(point);
                        }
                        if let MotorGoal::Click { count, .. } = goal {
                            self.completed_clicks += 1;
                            if self.completed_clicks >= *count {
                                self.receipt = Some(Receipt {
                                    started_at,
                                    ..receipt
                                });
                                return Ok(ApplyOutcome::Complete);
                            }
                        }
                    }
                }
                if state.scroll != 0 {
                    tokio::task::yield_now().await;
                    check_expiry(Instant::now().saturating_duration_since(due))?;
                    receipt = Box::pin(work.apply_edge(
                        frame,
                        Primitive::Scroll {
                            target: point,
                            delta: state.scroll,
                        },
                        None,
                        due + EXPIRE_TOLERANCE,
                    ))
                    .await?;
                    telemetry::record_schedule_drift(
                        receipt.started_at.saturating_duration_since(due),
                        true,
                    );
                }
                self.receipt = Some(Receipt {
                    started_at,
                    ..receipt
                });
                if self.drag_release.is_some() {
                    return Ok(ApplyOutcome::Complete);
                }
            }
            Ok(ApplyOutcome::Continue)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn receipt_only_uses_desktop_pixels_and_never_publishes_the_crop() {
        use crate::{
            desktop::FakeDesktop,
            frame::{RoiComparison, receipt_change},
        };
        let desktop = FakeDesktop::new();
        let request = CaptureRequest {
            max_size: Some((640, 360)),
            ..Default::default()
        };
        let before = desktop.observe(request.clone()).await.unwrap();
        let receipt = Receipt {
            observation_id: before.observation_id,
            started_at: Instant::now(),
            completed_at: Instant::now(),
        };
        let target = HudTarget {
            point: (400, 300),
            bounds: None,
        };
        let roi = target_roi(before.bounds, target, None).unwrap();
        assert_eq!(
            roi,
            Rect {
                x: 320,
                y: 240,
                width: 160,
                height: 120
            }
        );
        let sample = |roi, return_observation, checkpoints| {
            receipt_change(
                &desktop,
                &request,
                &before,
                receipt,
                roi,
                SubmitOptions {
                    return_observation,
                    ..Default::default()
                },
                checkpoints,
            )
        };
        assert_eq!(sample(Some(roi), true, &[]).await.unwrap(), None);
        assert_eq!(sample(Some(roi), false, &[2]).await.unwrap(), None);
        assert_eq!(sample(None, false, &[]).await.unwrap(), None);
        for invalid in [Rect { x: -1, ..roi }, Rect { width: 0, ..roi }] {
            assert_eq!(sample(Some(invalid), false, &[]).await.unwrap(), None);
        }
        let mut pixels = image::RgbaImage::new(1280, 720);
        let paint = image::RgbaImage::from_pixel(20, 20, image::Rgba([255; 4]));
        image::imageops::replace(&mut pixels, &paint, 1000, 20);
        desktop.set_frame(pixels.clone()).unwrap();
        assert_eq!(
            sample(Some(roi), false, &[]).await.unwrap(),
            Some(RoiComparison::Unchanged)
        );
        image::imageops::replace(&mut pixels, &paint, 400, 300);
        desktop.set_frame(pixels).unwrap();
        assert_eq!(
            sample(Some(roi), false, &[]).await.unwrap(),
            Some(RoiComparison::MeaningfulChange)
        );
        let history = desktop.observations();
        assert_eq!(history.len(), 1);
        assert!(Arc::ptr_eq(&history[0].frame, &before.frame));
        assert_eq!(
            desktop.observe(request).await.unwrap().observation_id,
            before.observation_id + 1
        );
    }

    #[test]
    fn receipt_roi_clips_at_signed_edges_but_rejects_offscreen_points_and_wrong_boxes() {
        let screen = Rect {
            x: -400,
            y: -200,
            width: 400,
            height: 300,
        };
        let start = HudTarget {
            point: (-400, -200),
            bounds: None,
        };
        assert_eq!(
            target_roi(screen, start, None),
            Some(Rect {
                width: 80,
                height: 60,
                ..screen
            })
        );
        let outside = HudTarget {
            point: (0, 0),
            bounds: None,
        };
        assert_eq!(target_roi(screen, outside, None), None);
        assert_eq!(target_roi(screen, start, Some(outside)), None);
        let wrong = HudTarget {
            bounds: Some(Rect { x: -390, ..screen }),
            ..start
        };
        assert_eq!(target_roi(screen, wrong, None), None);
    }

    #[test]
    fn slow_capture_and_backpressure_skip_old_beats_without_drift() {
        let origin = Instant::now();
        let at = |ms| origin + Duration::from_millis(ms);
        let next = |ms| next_beat(origin, at(ms), Duration::from_millis(33));
        assert!(next(0) <= at(40));
        assert_eq!(next(40), at(66));
        assert_eq!(next(110), at(132));
        assert_eq!(next(132), at(165));
    }

    #[test]
    fn target_misses_never_quote_private_targets_or_guess_a_drag_endpoint() {
        let private = Target::Query("AX title / OCR confidential".repeat(100));
        let goal = MotorGoal::Drag {
            from: private.clone(),
            to: private,
        };
        for (index, operation, reason) in [
            (Some(0), "drag.from", "empty"),
            (Some(1), "drag.to", "empty"),
            (None, "drag", "miss"),
        ] {
            let err = target_not_found(&goal, None, index, u64::MAX).to_string();
            assert_eq!(
                err,
                format!(
                    "Invalid model response: Target not found ({operation}/query, {reason}, obs={}).",
                    u64::MAX
                )
            );
            assert!(err.is_ascii() && err.len() <= 96);
        }
    }
}
