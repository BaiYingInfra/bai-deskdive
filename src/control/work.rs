//! One in-flight operation. Only the owner polls this future, so cancellation
//! never leaves a detached task able to inject input into a later generation.
use std::future::Future;
use tokio_util::sync::CancellationToken;

use crate::{
    desktop::{FocusMatch, Primitive, TextEntryEvidence, focus::pick_focus_window},
    models::{Check, Ctx, Decider, Motor, MotorGoal, OsPredicate, Verify, motor::telemetry},
};

use super::owner::session::Location;
use super::*;

fn unchanged_after_click(before: &Observation, after: &Observation) -> bool {
    before.bounds == after.bounds
        && before.active_window.as_ref().map(|w| &w.id)
            == after.active_window.as_ref().map(|w| &w.id)
        && before.frame == after.frame
}

/// Fast stride-4 scan checking whether pixels outside a 48 px ripple radius
/// around `click_point` changed materially (ignoring tiny blinking-caret diffs).
fn significant_change_outside_ripple(
    before: &Observation,
    after: &Observation,
    click_point: Option<NormPoint>,
) -> bool {
    if before.bounds != after.bounds
        || before.active_window.as_ref().map(|w| &w.id)
            != after.active_window.as_ref().map(|w| &w.id)
        || before.frame.dimensions() != after.frame.dimensions()
    {
        return true;
    }
    let w = before.frame.width();
    let h = before.frame.height();
    let center = click_point.map(|p| {
        (
            (p.x.clamp(0.0, 1.0) * f64::from(w.saturating_sub(1))).round() as i64,
            (p.y.clamp(0.0, 1.0) * f64::from(h.saturating_sub(1))).round() as i64,
        )
    });
    let a = before.frame.as_raw();
    let b = after.frame.as_raw();
    let mut changed_samples = 0usize;
    let step = if w * h > 256 * 256 { 4usize } else { 1usize };
    let min_samples = if step == 1 { 1usize } else { 32usize };
    let mut y = 0usize;
    while y < h as usize {
        let mut x = 0usize;
        while x < w as usize {
            if let Some((cx, cy)) = center {
                let dx = x as i64 - cx;
                let dy = y as i64 - cy;
                if dx * dx + dy * dy <= 48 * 48 {
                    x += step;
                    continue;
                }
            }
            let idx = (y * w as usize + x) * 4;
            if a[idx].abs_diff(b[idx]) >= 12
                || a[idx + 1].abs_diff(b[idx + 1]) >= 12
                || a[idx + 2].abs_diff(b[idx + 2]) >= 12
            {
                changed_samples += 1;
                if changed_samples >= min_samples {
                    return true;
                }
            }
            x += step;
        }
        y += step;
    }
    false
}

pub(super) struct SemanticBinding {
    pub source: crate::host::observation::SemanticSource,
    pub sample: crate::desktop::SemanticSnapshot,
    pub geometry: Option<crate::desktop::WindowGeometry>,
    pub monitors: Vec<crate::desktop::MonitorInfo>,
}

impl Update {
    pub(crate) fn node_ids(&self) -> impl Iterator<Item = u64> {
        let targets = match self {
            Self::Ready(
                Action::Move { target }
                | Action::Click { target, .. }
                | Action::Scroll { target, .. }
                | Action::Inspect {
                    target: Some(target),
                },
            ) => [Some(target), None],
            Self::Ready(Action::Drag { from, to }) => [Some(from), Some(to)],
            _ => [None, None],
        };
        targets.into_iter().filter_map(|target| match target {
            Some(Target::Node(id)) => Some(*id),
            _ => None,
        })
    }
}

pub(super) struct Work {
    pub ctx: Ctx,
    pub attempt: Option<Arc<execution::Attempt>>,
    pub binding: SurfaceBinding,
    pub topology: u64,
    pub semantic: Option<Arc<SemanticBinding>>,
    pub policy: Arc<execution::Policy>,
    #[allow(dead_code)]
    pub pacing: ActionPacing,
    pub options: SubmitOptions,
    pub entry: Option<TextEntryEvidence>,
    pub desktop: Arc<dyn DesktopBackend>,
    pub verify: Arc<dyn Verify>,
    pub motor: Arc<dyn Motor>,
    pub decider: Arc<dyn Decider>,
    pub decider_calls_saved: u64,
    pub continuous: bool,
    pub marker: Option<OverlayShape>,
    pub location: Option<Location>,
    pub overlay: Arc<dyn Overlay>,
    pub capture_request: CaptureRequest,
    pub office_target: Option<crate::desktop::WindowIdentity>,
    pub capture_failed: std::sync::atomic::AtomicBool,
    /// Client captures return to their own slot and never become Brain feedback.
    pub client_frame: bool,
    pub last: Option<Observation>,
}

impl Workflow {
    /// Compute once at acceptance. Owner carries this same instant in the
    /// context (including waits) and in each actuating attempt through dispatch.
    pub fn deadline(accepted_at: Instant, turn: Instant, grant: Option<Instant>) -> Instant {
        let limit = accepted_at + Duration::from_secs(block::WORKFLOW_DEADLINE_SECS);
        limit.min(turn).min(grant.unwrap_or(turn))
    }
}

impl Work {
    // Owner builds fresh work for admission and verification. A new model timeout
    // cannot extend the original grant or the accepted workflow.
    fn deadline(&self) -> Instant {
        self.attempt
            .as_ref()
            .map_or(self.ctx.deadline, |a| a.deadline.min(self.ctx.deadline))
    }

    /// Node numbers are local to a traversal. They are never motor queries.
    pub(super) fn node_location(
        &self,
        id: u64,
        screen: Rect,
    ) -> Result<(NormPoint, Rect), RefusalCode> {
        let binding = self.semantic.as_ref().ok_or(RefusalCode::StaleContext)?;
        let node = binding
            .sample
            .nodes
            .iter()
            .find(|n| u64::from(n.id) == id)
            .ok_or(RefusalCode::StaleTarget)?;
        if node.protected {
            return Err(RefusalCode::ProtectedEntry);
        }
        let bounds = node.bounds.ok_or(RefusalCode::StaleTarget)?;
        let center =
            crate::models::motor::center(bounds, screen).map_err(|_| RefusalCode::StaleTarget)?;
        Ok((center, bounds))
    }

    /// MCP checks the recipient's opaque view_correlation. Recheck the
    /// underlying proposal and source again at dispatch.
    fn check_view_correlation(
        &self,
        binding: &Arc<SemanticBinding>,
        frame: &Observation,
    ) -> Result<(), RefusalCode> {
        use RefusalCode::StaleContext;
        let sample = &binding.sample;
        let access = &binding.source.access;
        if self.binding.kind != SurfaceKind::Native
            || access.session_id != self.ctx.session_id
            || access.generation_id != self.ctx.generation_id
            || access.binding != self.binding
            || self.desktop.binding() != self.binding
            || sample.binding != self.binding.reference
            || access.topology_revision != self.topology
            || sample.topology_revision != self.topology
            || frame.observation_id == 0
            || frame.monitors != binding.monitors
        {
            return Err(StaleContext);
        }
        if let Some(attempt) = &self.attempt {
            if attempt
                .resolved
                .get()
                .is_some_and(|pin| pin.bounds != frame.bounds)
            {
                return Err(RefusalCode::StaleTarget);
            }
            let source = attempt
                .progress
                .lock()
                .unwrap()
                .evidence
                .proposed_from
                .ok_or(RefusalCode::StaleTarget)?;
            let id = source.observation_id.get();
            if !attempt
                .semantic
                .as_ref()
                .is_some_and(|pinned| Arc::ptr_eq(pinned, binding))
                || source.surface_id != sample.binding.surface_id
                || self.desktop.source_revision(id)
                    != self.desktop.source_revision(frame.observation_id)
                || self.desktop.layout_revision(id)
                    != self.desktop.layout_revision(frame.observation_id)
            {
                return Err(StaleContext);
            }
        }
        Ok(())
    }

    /// Re-sample off the input loop before dispatch.
    /// The press edge still uses only the ordinary lightweight native preflight.
    pub(super) async fn check_nodes(
        &self,
        update: &Update,
        frame: &Observation,
    ) -> Result<(), RefusalCode> {
        use RefusalCode::{ProtectedEntry, StaleContext, StaleTarget};
        let binding = self.semantic.as_ref().ok_or(StaleContext)?;
        self.check_view_correlation(binding, frame)?;
        let sample = &binding.sample;
        let access = &binding.source.access;
        let window = binding.geometry.ok_or(StaleTarget)?;
        if sample.window.id.trim().is_empty()
            || self.desktop.window_identity(frame).as_ref() != Some(&sample.window)
            || execution::window_geometry(self.desktop.as_ref(), frame) != Some(window)
        {
            return Err(StaleTarget);
        }
        let now = || access.clock_origin.elapsed().as_micros() as u64;
        let started = now();
        let live = self
            .wait(binding.source.snapshot())
            .await
            .map_err(|_| StaleContext)?;
        if live.binding != sample.binding || live.topology_revision != sample.topology_revision {
            return Err(StaleContext);
        }
        if sample.sampled_mono_us > started
            || live.sampled_mono_us <= sample.sampled_mono_us
            || !(started..=now()).contains(&live.sampled_mono_us)
            || live.window != sample.window
        {
            return Err(StaleTarget);
        }
        for id in update.node_ids() {
            let (center, bounds) = self.node_location(id, frame.bounds)?;
            // The coordinator admits only parent-first trees with unique IDs.
            // Compare the entire path, without rejecting unrelated sibling edits.
            let mut current = Some(id);
            while let Some(node_id) = current {
                let node = live
                    .nodes
                    .iter()
                    .find(|n| u64::from(n.id) == node_id)
                    .ok_or(StaleTarget)?;
                if node.protected {
                    return Err(ProtectedEntry);
                }
                if !sample.nodes.contains(node) {
                    return Err(StaleTarget);
                }
                current = node.parent.map(u64::from);
            }
            let visible = window.visible_frame_bounds.unwrap_or(window.outer_bounds);
            crate::models::motor::center(bounds, visible).map_err(|_| StaleTarget)?;
            let point = center.to_pixel(frame.bounds).map_err(|_| StaleTarget)?;
            if (!frame.monitors.is_empty()
                && !frame
                    .monitors
                    .iter()
                    .any(|m| m.bounds.contains(point.0, point.1)))
                || self.hit_window(point, &sample.window).await?.as_ref() != Some(&sample.window)
            {
                return Err(StaleTarget);
            }
        }
        self.check_view_correlation(binding, frame)?;
        Ok(())
    }

    // A short advisory call may expire independently of the enclosing action.
    pub(super) async fn decide<T>(
        &self,
        start: impl FnOnce(&dyn Decider, Ctx) -> crate::models::decider::Decision<T>,
    ) -> Result<T, ModelError> {
        let deadline = self
            .deadline()
            .min(Instant::now() + Duration::from_millis(2500));
        let token = self.ctx.cancellation_token.child_token();
        let _cancel = token.clone().drop_guard();
        let ctx = Ctx {
            deadline,
            cancellation_token: token,
            ..self.ctx.clone()
        };
        tokio::select! {
            biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(ModelError::DeadlineExceeded),
            result = start(self.decider.as_ref(), ctx) => result,
        }
    }

    pub async fn wait<T, E: Into<ControlError>>(
        &self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, ControlError> {
        tokio::select! {
            biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled.into()),
            _ = tokio::time::sleep_until(self.deadline()) => {
                self.ctx.cancellation_token.cancel();
                Err(ModelError::DeadlineExceeded.into())
            }
            result = future => result.map_err(Into::into),
        }
    }

    pub(super) async fn capture_raw(
        &self,
        request: CaptureRequest,
        stop: Option<&CancellationToken>,
    ) -> Result<Observation, ControlError> {
        let result = self.observe(request, stop).await;
        self.capture_failed
            .store(result.is_err(), std::sync::atomic::Ordering::Relaxed);
        result
    }

    async fn observe(
        &self,
        request: CaptureRequest,
        stop: Option<&CancellationToken>,
    ) -> Result<Observation, ControlError> {
        if stop.is_some_and(CancellationToken::is_cancelled)
            || self.ctx.cancellation_token.is_cancelled()
        {
            return Err(ModelError::Cancelled.into());
        }
        if Instant::now() >= self.deadline() {
            self.ctx.cancellation_token.cancel();
            return Err(ModelError::DeadlineExceeded.into());
        }
        let observe = async {
            self.wait(self.overlay.hide_for_capture()).await?;
            self.wait(self.desktop.observe(request)).await
        };
        let result = match stop {
            Some(local) => tokio::select! {
                biased;
                _ = local.cancelled() => Err(ModelError::Cancelled.into()),
                frame = observe => frame,
            },
            None => observe.await,
        };
        // Local playback completion must drain restoration without cancelling the command.
        let restored = self.overlay.restore_after_capture().await;
        match result {
            Ok(observation) => {
                restored?;
                if Instant::now() >= self.deadline() {
                    self.ctx.cancellation_token.cancel();
                    return Err(ModelError::DeadlineExceeded.into());
                }
                self.policy.regions.bind(&observation.monitors);
                Ok(observation)
            }
            Err(ControlError::Model(ModelError::Cancelled))
                if stop.is_some_and(CancellationToken::is_cancelled)
                    && !self.ctx.cancellation_token.is_cancelled() =>
            {
                restored?;
                Err(ModelError::Cancelled.into())
            }
            Err(err) => Err(err),
        }
    }

    pub async fn release_all(&self) -> Result<(), ControlError> {
        let started = Instant::now();
        let result = self.desktop.release_all_inputs().await;
        telemetry::record_release(started.elapsed());
        Ok(result?)
    }

    pub async fn capture_bounds(
        &self,
        request: &CaptureRequest,
    ) -> Option<Result<(Option<String>, Rect), ControlError>> {
        self.desktop
            .capture_bounds(request)
            .await
            .map(|result| result.map_err(ControlError::from))
    }

    pub async fn capture(&mut self, request: CaptureRequest) -> Result<Observation, ControlError> {
        let observation = self.capture_raw(request.clone(), None).await?;
        self.capture_request = request;
        self.last = Some(observation.clone());
        Ok(observation)
    }

    pub async fn before(&mut self) -> Result<Observation, ControlError> {
        match &self.last {
            Some(value) => Ok(value.clone()),
            None => self.capture(self.capture_request.clone()).await,
        }
    }

    // A failed refresh after an input cannot leave its original frame current.
    pub async fn after(&mut self, receipt: Receipt) -> Result<Observation, ResultMsg> {
        // Wait has no actuation attempt. It already captured the result
        // frame after the timer elapsed, so hand that same frame to the caller.
        if self.attempt.is_none()
            && let Some(frame) = &self.last
            && frame.observation_id == receipt.observation_id
            && frame.captured_at >= receipt.completed_at
        {
            return Ok(frame.clone());
        }
        self.last = None;
        let capture = || async {
            self.capture_raw(self.capture_request.clone(), None)
                .await
                .map_err(|err| ResultMsg::AppliedUnverified {
                    receipt,
                    reason: format!("Action executed. Capture failed: {err}"),
                })
        };
        let mut frame = capture().await?;
        // A capture already in flight at dispatch cannot verify the action.
        // Allow one more sample, with no change to idle capture cadence.
        if frame.captured_at < receipt.completed_at && self.attempt.is_some() {
            frame = capture().await?;
        }
        if frame.captured_at < receipt.completed_at {
            self.capture_failed
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(ResultMsg::AppliedUnverified {
                receipt,
                reason: "Action executed. No fresh observation available.".into(),
            });
        }
        self.last = Some(frame.clone());
        Ok(frame)
    }

    pub(super) async fn apply_now(
        &self,
        frame: &Observation,
        primitive: Primitive,
    ) -> Result<Receipt, ControlError> {
        if self.ctx.cancellation_token.is_cancelled() {
            return Err(DesktopError::Cancelled.into());
        }
        if self.ctx.task_kind != TaskKind::Run {
            return Err(ControlError::InvalidRequest(
                "Desktop input disabled".into(),
            ));
        }
        self.apply_edge(frame, primitive, None, self.deadline())
            .await
    }

    pub(super) async fn evaluate_at_dispatch(
        &self,
        frame: &Observation,
        step: ResolvedStep,
    ) -> Result<(), ControlError> {
        let pin = ResolvedAction {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step,
        };
        self.evaluate(frame, &pin).await?;
        Ok(())
    }

    pub(super) async fn apply_edge(
        &self,
        frame: &Observation,
        primitive: Primitive,
        press: Option<NormPoint>,
        deadline: Instant,
    ) -> Result<Receipt, ControlError> {
        use DispatchDisposition::*;
        let a = self.attempt.as_ref().ok_or(ControlError::Unavailable)?;
        if a.effect != Effect::DesktopInput || self.binding.kind != SurfaceKind::Native {
            return Err(a.refuse(RefusalCode::InputUnavailable));
        }
        let id = frame.observation_id;
        let deadline = deadline.min(a.deadline).min(self.ctx.deadline);
        let release = matches!(primitive, Primitive::Release { .. });
        let sampled_move =
            <dyn DesktopBackend>::sample_timing() && matches!(primitive, Primitive::Move { .. });
        let target = |point: NormPoint| -> Result<ResolvedTarget, DesktopError> {
            Ok(ResolvedTarget {
                point: point.to_pixel(frame.bounds)?,
                bounds: None,
            })
        };
        let anchor = match &primitive {
            Primitive::Move { point }
            | Primitive::Click { point, .. }
            | Primitive::Scroll { target: point, .. }
            | Primitive::Drag { from: point, .. } => Some(target(*point)?.point),
            Primitive::Draw { strokes, .. } => strokes
                .first()
                .and_then(|s| s.first())
                .map(|p| target(*p).map(|t| t.point))
                .transpose()?,
            Primitive::Press { .. } => {
                Some(target(press.ok_or(DesktopError::StaleObservation(id))?)?.point)
            }
            _ => None,
        };
        if a.bound.get().is_none() && !release {
            let step = match &primitive {
                Primitive::Move { point } => ResolvedStep::Move(target(*point)?),
                Primitive::Click {
                    point,
                    button,
                    count,
                } => ResolvedStep::Click {
                    target: target(*point)?,
                    button: *button,
                    count: *count,
                },
                Primitive::Drag { from, to, .. } => ResolvedStep::Drag {
                    from: target(*from)?,
                    to: target(*to)?,
                },
                Primitive::Draw { strokes, .. } => {
                    let (Some(first), Some(last)) = (
                        strokes.first().and_then(|s| s.first()),
                        strokes.last().and_then(|s| s.last()),
                    ) else {
                        return Err(a.refuse(RefusalCode::StaleContext));
                    };
                    ResolvedStep::Drag {
                        from: target(*first)?,
                        to: target(*last)?,
                    }
                }
                Primitive::Scroll { target: p, delta } => ResolvedStep::Scroll {
                    target: target(*p)?,
                    delta: *delta,
                },
                Primitive::Key { chord } => ResolvedStep::Key {
                    chord: chord.clone(),
                },
                Primitive::Text(text) => ResolvedStep::Text(text.clone()),
                _ => return Err(a.refuse(RefusalCode::StaleContext)),
            };
            self.evaluate_at_dispatch(frame, step).await?;
        }
        // Held travel is checked by the trajectory. A wheel edge is a
        // separate effect, even when it shares a row with button up.
        let pin =
            if release || (sampled_move && a.progress.lock().unwrap().dispatch != NotDispatched) {
                None
            } else if let Primitive::Scroll {
                target: point,
                delta,
            } = &primitive
                && <dyn DesktopBackend>::sample_timing()
            {
                Some((
                    tokio::time::timeout_at(
                        deadline,
                        self.sampled_scroll(frame, target(*point)?, *delta),
                    )
                    .await
                    .map_err(|_| a.refuse(RefusalCode::StaleTarget))??,
                    None,
                ))
            } else {
                // The first approach sample can precede the pickup point.
                let anchor = if sampled_move {
                    a.bound
                        .get()
                        .expect("bound trajectory")
                        .request()
                        .target
                        .anchor
                } else {
                    anchor
                };
                Some(self.preflight_edge(frame, anchor).await?)
            };
        if !release && (Instant::now() >= deadline || self.ctx.cancellation_token.is_cancelled()) {
            return Err(DesktopError::Cancelled.into());
        }
        let sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let action = self.desktop.apply_paced(
            id,
            primitive,
            self.pacing,
            self.ctx.cancellation_token.clone(),
        );
        let action = <dyn DesktopBackend>::with_regions(&self.policy.regions, action);
        let result = if let Some((pin, destination)) = pin {
            let foreground = pin.evidence.foreground.clone();
            let dispatch = <dyn DesktopBackend>::with_target_detail(
                pin,
                destination,
                deadline,
                sent.clone(),
                a.elevated.clone(),
                action,
            );
            self.wait(
                self.policy
                    .track_entry(self.binding.reference, foreground, dispatch),
            )
            .await
        } else if sampled_move {
            // Keep the trajectory deadline in force after the actuator lock.
            // Sampled motion uses only Action::check, with no hit or focus probe.
            let bound = a.bound.get().expect("preflighted trajectory");
            self.wait(<dyn DesktopBackend>::with_target(
                bound.request().target.clone(),
                deadline,
                sent.clone(),
                action,
            ))
            .await
        } else {
            self.wait(action).await
        };
        a.record_edge(id, &result, sent.load(std::sync::atomic::Ordering::Relaxed));
        result
    }

    pub(super) fn record_pointer(
        &mut self,
        frame: &Observation,
        from: Option<NormPoint>,
        to: NormPoint,
    ) -> Result<(), DesktopError> {
        self.location = Some(Location::new(
            frame,
            from.map(|point| point.to_pixel(frame.bounds)).transpose()?,
            to.to_pixel(frame.bounds)?,
        )?);
        Ok(())
    }

    pub async fn apply(
        &mut self,
        frame: &Observation,
        primitive: Primitive,
    ) -> Result<Receipt, ControlError> {
        match primitive {
            Primitive::Move { point }
            | Primitive::Click { point, .. }
            | Primitive::Scroll { target: point, .. } => self.record_pointer(frame, None, point)?,
            Primitive::Drag { from, to, .. } => self.record_pointer(frame, Some(from), to)?,
            Primitive::Draw { ref strokes, .. } => {
                if let (Some(first), Some(last)) = (
                    strokes.first().and_then(|s| s.first()),
                    strokes.last().and_then(|s| s.last()),
                ) {
                    self.record_pointer(frame, Some(*first), *last)?;
                }
            }
            _ => {}
        }
        // Even a backend returning immediately must give pending takeover events
        // a chance to preempt the next primitive in a burst.
        tokio::task::yield_now().await;
        #[cfg(windows)]
        if matches!(primitive, Primitive::Text(_))
            && let Some(attempt) = &self.attempt
        {
            return crate::desktop::win32::TEXT_STEP
                .scope(attempt.step.clone(), self.apply_now(frame, primitive))
                .await;
        }
        #[cfg(target_os = "macos")]
        if let Some(focus @ TextEntryEvidence::UnknownFocus { .. }) = self.entry.take() {
            let apply = self.apply_now(frame, primitive);
            return crate::desktop::macos::protected::with_reviewed_focus(focus, apply).await;
        }
        self.apply_now(frame, primitive).await
    }

    pub(super) async fn resolve(
        &self,
        update: &Update,
        frame: &Observation,
        source: Rect,
    ) -> Result<ResolvedAction, ControlError> {
        let step = match update {
            Update::StillExport => ResolvedStep::StillExport,
            Update::Ready(Action::Move { target }) => {
                ResolvedStep::Move(self.locate(frame, source, target, "move").await?)
            }
            Update::Ready(Action::Click {
                target,
                button,
                count,
            }) => ResolvedStep::Click {
                target: self.locate(frame, source, target, "click").await?,
                button: *button,
                count: *count,
            },
            Update::Ready(Action::Scroll { target, delta }) => ResolvedStep::Scroll {
                target: self.locate(frame, source, target, "scroll").await?,
                delta: *delta,
            },
            Update::Ready(Action::Drag { from, to }) => ResolvedStep::Drag {
                from: self.locate(frame, source, from, "drag.from").await?,
                to: self.locate(frame, source, to, "drag.to").await?,
            },
            Update::Ready(Action::Draw { strokes }) => {
                let (Some(first), Some(last)) = (
                    strokes.first().and_then(|s| s.first()),
                    strokes.last().and_then(|s| s.last()),
                ) else {
                    return Err(ControlError::InvalidRequest("empty draw strokes".into()));
                };
                ResolvedStep::Drag {
                    from: ResolvedTarget {
                        point: first.to_pixel(frame.bounds)?,
                        bounds: None,
                    },
                    to: ResolvedTarget {
                        point: last.to_pixel(frame.bounds)?,
                        bounds: None,
                    },
                }
            }
            Update::Ready(Action::Key { chord }) => ResolvedStep::Key {
                chord: chord.clone(),
            },
            Update::Ready(Action::Text(text)) => ResolvedStep::Text(text.clone()),
            Update::SemanticAction { intent, target, .. } => {
                match intent.to_ascii_lowercase().as_str() {
                    "open_url" => ResolvedStep::OpenUrl(target.clone()),
                    "launch_app" => {
                        ResolvedStep::LaunchApp(native::resolve_launch(self, target).await?)
                    }
                    "focus_window" => ResolvedStep::FocusWindow(target.clone()),
                    "clipboard_paste" if target.is_empty() => ResolvedStep::Key {
                        chord: self.desktop.paste_chord(),
                    },
                    "clipboard_paste" => ResolvedStep::Text(target.clone()),
                    "click" => ResolvedStep::Click {
                        target: self
                            .locate(frame, source, &Target::Query(target.clone()), "click")
                            .await?,
                        button: MouseButton::Left,
                        count: 1,
                    },
                    _ => {
                        return Err(ControlError::InvalidRequest(
                            "Unsupported semantic action; use focus_window, launch_app, open_url, or clipboard_paste".into(),
                        ));
                    }
                }
            }
            Update::Block(_) => {
                return Err(ControlError::InvalidRequest(
                    "Action block resolution pending scheduler integration".into(),
                ));
            }
            _ => {
                return Err(ControlError::InvalidRequest(
                    "Unsupported desktop action".into(),
                ));
            }
        };
        Ok(ResolvedAction {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step,
        })
    }

    async fn drive_fresh(
        &mut self,
        before: &mut Observation,
        goal: MotorGoal,
        pin: Option<&ResolvedAction>,
    ) -> Result<(Receipt, Option<Rect>), ControlError> {
        if let Some(pin) = pin {
            let point = |(x, y)| NormPoint::from_pixel(before.bounds, x, y);
            let primitive = match pin.step {
                ResolvedStep::Move(target) => Primitive::Move {
                    point: point(target.point)?,
                },
                ResolvedStep::Click {
                    target,
                    button,
                    count,
                } => Primitive::Click {
                    point: point(target.point)?,
                    button,
                    count,
                },
                ResolvedStep::Scroll { target, delta } => Primitive::Scroll {
                    target: point(target.point)?,
                    delta,
                },
                ResolvedStep::Drag { from, to } => Primitive::Drag {
                    from: point(from.point)?,
                    to: point(to.point)?,
                    button: MouseButton::Left,
                },
                _ => {
                    return Err(DesktopError::Preflight(RefusalCode::StaleTarget).into());
                }
            };
            let roi = match pin.step {
                ResolvedStep::Click { target, .. } | ResolvedStep::Scroll { target, .. } => {
                    motion::target_roi(before.bounds, target, None)
                }
                ResolvedStep::Drag { from, to } => {
                    motion::target_roi(before.bounds, from, Some(to))
                }
                _ => None,
            };
            let receipt = self.apply(before, primitive).await?;
            return Ok((receipt, roi));
        }
        if self.continuous
            && motion::needs_continuous_samples(&goal)
            && before.captured_at.elapsed() >= motion::FRAME_PERIOD
        {
            *before = self.capture(self.capture_request.clone()).await?;
        }
        self.drive(before, goal).await
    }

    /// Refresh the live foreground observation whenever `before` appears to
    /// match the requested window (whether `before` came from cache or from
    /// before async `list_windows()`), updating `Owner`'s progress baseline so
    /// subsequent activation compares live pre-activation against post-activation.
    async fn confirm_already_focused(
        &mut self,
        before: &mut Observation,
        before_out: Option<&mut Observation>,
        started_at: Instant,
        matches: impl Fn(&Observation) -> bool,
    ) -> Result<Option<ResultMsg>, ControlError> {
        if !matches(before) {
            return Ok(None);
        }
        *before = self.capture(self.capture_request.clone()).await?;
        if let Some(baseline) = before_out {
            *baseline = before.clone();
        }
        Ok(matches(before).then(|| {
            self.attempt
                .as_ref()
                .unwrap()
                .mark(before.observation_id, DispatchDisposition::AlreadySatisfied);
            ResultMsg::Verified(Evidence {
                observation_id: before.observation_id,
                verdict: Verdict::Confirmed {
                    reason: "Window already focused".into(),
                },
                elapsed: started_at.elapsed(),
            })
        }))
    }

    pub(super) async fn export_still(
        &self,
        settings: crate::config::ScreenshotSettings,
    ) -> ResultMsg {
        let save = async {
            let source = self
                .capture_raw(self.capture_request.clone(), None)
                .await
                .ok()?;
            if source.observation_id == 0
                || source.frame.len() > crate::desktop::FRAME_HISTORY_BYTES
            {
                return None;
            }
            let cancel = self.ctx.cancellation_token.clone();
            let pixels = source.frame.clone();
            let staged = tokio::task::spawn_blocking(move || {
                let mut png = std::io::Cursor::new(Vec::new());
                pixels.write_to(&mut png, image::ImageFormat::Png).ok()?;
                crate::screenshots::stage_png(&settings, png.get_ref(), &cancel).ok()
            })
            .await
            .ok()??;
            // Poll any queued cancellation before allowing publication.
            tokio::task::yield_now().await;
            if self.ctx.cancellation_token.is_cancelled() || Instant::now() >= self.deadline() {
                return None;
            }
            self.preflight(&source, None).await.ok()?;
            tokio::task::spawn_blocking(move || staged.commit())
                .await
                .ok()?
                .ok()?;
            self.attempt
                .as_ref()?
                .mark(source.observation_id, DispatchDisposition::Dispatched);
            Some(source.observation_id)
        }
        .await;
        save.map_or_else(
            || ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into()),
            |observation_id| ResultMsg::StillExported { observation_id },
        )
    }

    pub async fn execute(
        &mut self,
        update: Update,
        instant: bool,
        pin: Option<&ResolvedAction>,
        before_out: Option<&mut Observation>,
        raw_desktop: &dyn DesktopBackend,
        workflow_checkpoints: Option<&[u8]>,
    ) -> Result<ResultMsg, ControlError> {
        self.ctx.deadline = self.deadline();
        let result = telemetry::scope_motion(self.execute_inner(
            update,
            instant,
            pin,
            before_out,
            raw_desktop,
            workflow_checkpoints,
        ))
        .await;
        if result.is_err()
            && let Some(a) = &self.attempt
            && a.elevated.load(std::sync::atomic::Ordering::Relaxed)
        {
            let p = a.progress.lock().unwrap();
            if p.refusal == Some(RefusalCode::InputUnavailable)
                && p.dispatch == DispatchDisposition::NotDispatched
            {
                return Ok(ResultMsg::Failed(
                    a.refusal_detail(RefusalCode::InputUnavailable).into(),
                ));
            }
        }
        result
    }

    async fn before_native(
        &self,
        frame: &Observation,
        destination: Option<&str>,
        focus: Option<&str>,
    ) -> Result<(), ControlError> {
        let a = self.attempt.as_ref().unwrap();
        if a.bound.get().is_none()
            && let Some(query) = focus
        {
            // A focus lookup can refresh its baseline while enumerating windows.
            self.evaluate_at_dispatch(frame, ResolvedStep::FocusWindow(query.into()))
                .await?;
        }
        if self.binding.kind != SurfaceKind::Native
            || a.bound
                .get()
                .and_then(|b| b.request().destination.as_ref())
                .is_some_and(|w| Some(w.id.as_str()) != destination)
        {
            return Err(a.refuse(RefusalCode::StaleTarget));
        }
        self.preflight(frame, None).await?;
        a.mark(frame.observation_id, DispatchDisposition::Uncertain);
        Ok(())
    }

    async fn execute_inner(
        &mut self,
        update: Update,
        instant: bool,
        pin: Option<&ResolvedAction>,
        before_out: Option<&mut Observation>,
        raw_desktop: &dyn DesktopBackend,
        workflow_checkpoints: Option<&[u8]>,
    ) -> Result<ResultMsg, ControlError> {
        if self.ctx.cancellation_token.is_cancelled() {
            return Err(ModelError::Cancelled.into());
        }
        let click = matches!(update, Update::Ready(Action::Click { .. }))
            || matches!(
                &update,
                Update::SemanticAction { intent, .. }
                    if intent.eq_ignore_ascii_case("click")
                        || intent.eq_ignore_ascii_case("press_button")
            );
        if let Update::Ready(Action::Wait(delay)) = update {
            let started_at = Instant::now();
            let until = started_at
                .checked_add(delay)
                .ok_or_else(|| ControlError::InvalidRequest("Invalid wait".into()))?;
            self.wait(async {
                tokio::time::sleep_until(until).await;
                Ok::<_, ModelError>(())
            })
            .await?;
            let completed_at = Instant::now();
            let observation_id = if self.desktop.capabilities().capture {
                self.last = None;
                let frame = self.capture(self.capture_request.clone()).await?;
                if frame.captured_at < completed_at {
                    self.last = None;
                    return Err(DesktopError::StaleObservation(frame.observation_id).into());
                }
                frame.observation_id
            } else {
                0
            };
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at,
                },
                None,
            ));
        }
        if matches!(
            update,
            Update::Ready(Action::Inspect {
                target: Some(Target::Node(_))
            })
        ) {
            let frame = self.capture(self.capture_request.clone()).await?;
            if let Err(code) = self.check_nodes(&update, &frame).await {
                return Ok(ResultMsg::Failed(code.label().into()));
            }
        }
        if matches!(
            update,
            Update::Ready(Action::Inspect {
                target: None | Some(Target::Point(_))
            })
        ) {
            let started_at = Instant::now();
            let observation_id = self
                .capture(self.capture_request.clone())
                .await?
                .observation_id;
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                },
                None,
            ));
        }
        match gate::effect(&update) {
            gate::Effect::ReadOnly | gate::Effect::DesktopInput => {}
            gate::Effect::ExternalInput => {
                // The native worker has no external dispatch path.
                return Ok(ResultMsg::Failed("adapter_unavailable".into()));
            }
            gate::Effect::StillExport => {
                return Ok(ResultMsg::Failed(STILL_EXPORT_UNAVAILABLE.into()));
            }
        }
        let mut before = if instant && matches!(update, Update::Ready(Action::Key { .. })) {
            let fresh = if pin.is_some() {
                self.before().await?
            } else {
                self.capture(self.capture_request.clone()).await?
            };
            let scoped = self
                .office_target
                .as_ref()
                .and_then(|t| t.app.as_deref())
                .is_some_and(|app| match app.to_ascii_lowercase().as_str() {
                    "thunar" => update == instant::new_folder(),
                    "mousepad" => update == instant::select_document(),
                    "gnumeric" => update == instant::extend_row(),
                    _ => false,
                });
            let whiteboard_key = fresh.active_window.as_ref().is_some_and(|w| {
                instant::is_whiteboard_window(&w.title, w.app.as_deref())
                    && instant::is_whiteboard_key(&update)
            });
            if !scoped
                && !whiteboard_key
                && !instant::general_key(&update)
                && !instant::is_browser(fresh.active_window.as_ref())
            {
                return Ok(ResultMsg::Failed(
                    "Focused window is no longer a browser".into(),
                ));
            }
            fresh
        } else {
            self.before().await?
        };
        if let Some(target) = &self.office_target
            && self.desktop.window_identity(&before).as_ref() != Some(target)
        {
            return Ok(ResultMsg::Failed(
                "Office window changed before dispatch".into(),
            ));
        }
        let mut id = before.observation_id;
        let started_at = Instant::now();
        let mut predicate = None;
        let mut resolved_window_id: Option<String> = None;
        let mut grounded = false;
        let mut effect = String::new();
        let (receipt, target_roi) = match update {
            Update::SemanticAction {
                intent,
                target,
                expected_effect,
            } => {
                effect = expected_effect;
                match intent.to_ascii_lowercase().as_str() {
                    "press_button" => return self.press_button(&before).await,
                    "clipboard_paste" => {
                        let primitive = if target.is_empty() {
                            Primitive::Key {
                                chord: self.desktop.paste_chord(),
                            }
                        } else {
                            Primitive::Text(target)
                        };
                        (self.apply(&before, primitive).await?, None)
                    }
                    "focus_window" => {
                        native::validate_focus_target(&target)?;
                        if let Some(candidates) = self.wait(self.desktop.list_windows()).await? {
                            match pick_focus_window(&candidates, &target) {
                                FocusMatch::Unique(chosen) => {
                                    if let Some(confirmed) = self
                                        .confirm_already_focused(
                                            &mut before,
                                            before_out,
                                            started_at,
                                            |obs| {
                                                obs.active_window.as_ref().is_some_and(|active| {
                                                    active.id.eq_ignore_ascii_case(&chosen.id)
                                                })
                                            },
                                        )
                                        .await?
                                    {
                                        return Ok(confirmed);
                                    }
                                    id = before.observation_id;
                                    self.before_native(&before, Some(&chosen.id), Some(&target))
                                        .await?;
                                    let activated = self
                                        .wait(self.desktop.focus_window_by_id(&chosen.id))
                                        .await?;
                                    // A unique ID or app can still have a shared title.
                                    // Never retry by title if it loses that distinction.
                                    if !activated
                                        && matches!(
                                            pick_focus_window(&candidates, &chosen.title),
                                            FocusMatch::Unique(window) if window.id == chosen.id
                                        )
                                    {
                                        // The exact-ID check below reports the real
                                        // outcome, so a fallback that exits non-zero
                                        // (AppActivate sometimes does after it has
                                        // focused the window) must not end the step.
                                        // Cancellation and deadline errors still do.
                                        self.before_native(
                                            &before,
                                            Some(&chosen.id),
                                            Some(&target),
                                        )
                                        .await?;
                                        match self
                                            .wait(native::launch("focus_window", &chosen.title))
                                            .await
                                        {
                                            Ok(())
                                            | Err(ControlError::Desktop(DesktopError::Backend(
                                                _,
                                            ))) => {}
                                            Err(error) => return Err(error),
                                        }
                                    }
                                    resolved_window_id = Some(chosen.id.clone());
                                }
                                FocusMatch::Ambiguous(matches) => {
                                    return Ok(ResultMsg::Failed(
                                        crate::desktop::focus::format_ambiguous(&target, &matches),
                                    ));
                                }
                                FocusMatch::None => {
                                    return Err(DesktopError::Backend(format!(
                                        "focus_window failed: no window matches \"{target}\""
                                    ))
                                    .into());
                                }
                            }
                        } else {
                            if let Some(confirmed) = self
                                .confirm_already_focused(
                                    &mut before,
                                    before_out,
                                    started_at,
                                    |obs| native::focused(obs, &target),
                                )
                                .await?
                            {
                                return Ok(confirmed);
                            }
                            id = before.observation_id;
                            self.before_native(&before, None, Some(&target)).await?;
                            self.wait(native::launch("focus_window", &target)).await?;
                            predicate = Some(OsPredicate::WindowTitleContains(target));
                        }
                        self.attempt
                            .as_ref()
                            .unwrap()
                            .mark(id, DispatchDisposition::Dispatched);
                        let receipt = Receipt {
                            observation_id: id,
                            started_at,
                            completed_at: Instant::now(),
                        };
                        (receipt, None)
                    }
                    name @ ("open_url" | "launch_app") => {
                        let target = if name == "launch_app" {
                            let attempt = self.attempt.as_ref().expect("admitted step");
                            let Some(policy::PolicyAction::Native(ResolvedStep::LaunchApp(id))) =
                                attempt.bound.get().map(|b| &b.request().action)
                            else {
                                return Err(attempt.refuse(RefusalCode::StaleTarget));
                            };
                            id.clone()
                        } else {
                            target
                        };
                        self.before_native(&before, None, None).await?;
                        let dispatch = native::dispatch(self, name, &target).await?;
                        self.attempt.as_ref().unwrap().mark(id, dispatch);
                        if dispatch != DispatchDisposition::Dispatched {
                            return Ok(ResultMsg::Failed(format!("Native dispatch: {dispatch:?}")));
                        }
                        let receipt = Receipt {
                            observation_id: id,
                            started_at,
                            completed_at: Instant::now(),
                        };
                        #[cfg(windows)]
                        if name == "open_url" && self.policy.win32() {
                            let cancel = self.ctx.cancellation_token.clone();
                            return Ok(crate::desktop::win32::Launcher::reconcile_open_url(
                                &target,
                                receipt,
                                cancel,
                                |handler| async move {
                                    native::reconcile_foreground(self, &handler, receipt).await
                                },
                            )
                            .await);
                        }
                        if name == "launch_app" {
                            // A successful launcher reports dispatch. Focus is a
                            // separate operation on platforms without activation evidence.
                            if !self.policy.win32() {
                                return Ok(executed(receipt, None));
                            }
                            let result = native::reconcile_foreground(self, &target, receipt).await;
                            return Ok(match result {
                                Ok(evidence) => ResultMsg::Verified(evidence),
                                Err(error) => ResultMsg::AppliedUnverified {
                                    receipt,
                                    reason: format!(
                                        "Launch dispatched. Foreground unverified: {error}"
                                    ),
                                },
                            });
                        }
                        (receipt, None)
                    }
                    "click" => {
                        let goal = motion::goal(Action::Click {
                            target: Target::Query(target),
                            button: MouseButton::Left,
                            count: 1,
                        })?;
                        grounded = true;
                        self.drive_fresh(&mut before, goal, pin).await?
                    }
                    _ => return Ok(ResultMsg::Failed("Unsupported semantic action; use focus_window, launch_app, open_url, or clipboard_paste".into())),
                }
            }
            Update::Ready(Action::Key { chord }) => {
                (self.apply(&before, Primitive::Key { chord }).await?, None)
            }
            Update::Ready(Action::Text(text)) => {
                (self.apply(&before, Primitive::Text(text)).await?, None)
            }
            Update::Ready(Action::Draw { strokes }) => {
                effect = "The strokes were drawn on the canvas.".into();
                (
                    self.apply(
                        &before,
                        Primitive::Draw {
                            strokes,
                            button: MouseButton::Left,
                        },
                    )
                    .await?,
                    None,
                )
            }
            Update::Ready(Action::Scroll {
                target: Target::Point(target),
                delta,
            }) if instant && pin.is_none() => (
                self.apply(&before, Primitive::Scroll { target, delta })
                    .await?,
                None,
            ),
            Update::Ready(action) => {
                effect = match &action {
                    Action::Click { .. } => "The requested target was clicked.",
                    Action::Drag { .. } => "The item moved to its destination.",
                    Action::Scroll { .. } => "The target scrolled.",
                    _ => "",
                }
                .into();
                grounded = true;
                self.drive_fresh(&mut before, motion::goal(action)?, pin)
                    .await?
            }
            Update::Block(_) => {
                return Ok(ResultMsg::Failed(
                    "Action block execution pending scheduler integration".into(),
                ));
            }
            _ => return Ok(ResultMsg::Failed("Unsupported action".into())),
        };
        if (instant && !click)
            || effect.is_empty()
            || self.options.post_action == PostAction::ClientManaged
        {
            // Owner checks the latest motor sample against the caller's freshness requirements.
            let grounding =
                grounded.then(|| receipt.started_at.saturating_duration_since(started_at));
            return Ok(executed(receipt, grounding));
        }
        // Input delivery can precede the application's next paint. Never use the
        // pre-click frame if cancellation or a deadline interrupts the refresh.
        if click {
            self.last = None;
            let until = receipt.completed_at + Duration::from_millis(80);
            if let Err(err) = self
                .wait(async {
                    tokio::time::sleep_until(until).await;
                    Ok::<_, ModelError>(())
                })
                .await
            {
                return Ok(ResultMsg::AppliedUnverified {
                    receipt,
                    reason: format!("Click delivered. Refresh interrupted: {err}"),
                });
            }
        }
        if !instant && predicate.is_none() && self.verify.local_receipts() {
            let change = self
                .wait(crate::frame::receipt_change(
                    raw_desktop,
                    &self.capture_request,
                    &before,
                    receipt,
                    target_roi,
                    self.options,
                    workflow_checkpoints.unwrap_or_default(),
                ))
                .await;
            let reason = match change {
                Ok(None) => None,
                Ok(Some(change)) => Some(crate::models::verify::receipt_reason(change)),
                Err(error) => {
                    self.capture_failed
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    Some(format!("Action executed. Capture failed: {error}"))
                }
            };
            if let Some(reason) = reason {
                return Ok(ResultMsg::AppliedUnverified { receipt, reason });
            }
        }
        let mut after = match self.after(receipt).await {
            Ok(frame) => frame,
            Err(failure) => return Ok(failure),
        };
        // A slow application can still show the pre-click image after 80 ms,
        // or show only a ripple / blinking caret. Retry observation once, never
        // the input. Preserve cancellation and deadline.
        if click
            && !self.client_frame
            && !self.options.return_observation
            && (instant
                || unchanged_after_click(&before, &after)
                || !significant_change_outside_ripple(&before, &after, None))
        {
            tracing::debug!("waiting_for_click_repaint");
            self.last = None;
            if let Err(err) = self
                .wait(async {
                    tokio::time::sleep_until(receipt.completed_at + Duration::from_millis(180))
                        .await;
                    Ok::<_, ModelError>(())
                })
                .await
            {
                return Ok(ResultMsg::AppliedUnverified {
                    receipt,
                    reason: format!("Click delivered. Refresh interrupted: {err}"),
                });
            }
            after = match self.after(receipt).await {
                Ok(frame) => frame,
                Err(failure) => return Ok(failure),
            };
        }
        // The command requests delivery of one click, not an inferred application outcome.
        if instant && click {
            return Ok(executed(
                receipt,
                grounded.then(|| receipt.started_at.saturating_duration_since(started_at)),
            ));
        }
        let observation_id = after.observation_id;
        let check = Check {
            target_roi,
            before,
            after,
            expected_effect: effect,
            predicate,
            stop_condition: None,
        };
        let verdict = if let Some(expected_id) = resolved_window_id.as_deref() {
            native::verify_focused_window_id(&check.after, expected_id)
        } else if let Some(OsPredicate::WindowTitleContains(target)) = &check.predicate
            && native::focused(&check.after, target)
        {
            Verdict::Confirmed {
                reason: "Window focused".into(),
            }
        } else {
            let ctx = Ctx {
                deadline: self.deadline(),
                ..self.ctx.clone()
            };
            match self.wait(self.verify.assess(ctx, check)).await {
                Ok(verdict) => verdict,
                Err(error) => {
                    return Ok(ResultMsg::AppliedUnverified {
                        receipt,
                        reason: format!("Action executed. Verification failed: {error}"),
                    });
                }
            }
        };
        // A guarded workflow must stop at an uncertain step and return its own frame.
        if workflow_checkpoints.is_none()
            && let Verdict::Uncertain { reason } = verdict
        {
            // Preserve full-frame evidence even when the effect is ambiguous.
            if let Some(attempt) = &self.attempt
                && let Ok(observation_id) = observation_id.try_into()
            {
                attempt.progress.lock().unwrap().evidence.observed_after =
                    Some(crate::desktop::ObservationRef {
                        surface_id: self.binding.reference.surface_id,
                        observation_id,
                    });
            }
            return Ok(ResultMsg::AppliedUnverified { receipt, reason });
        }
        Ok(ResultMsg::Verified(Evidence {
            observation_id,
            verdict,
            elapsed: started_at.elapsed(),
        }))
    }
}

impl execution::Attempt {
    fn record_edge(&self, id: u64, result: &Result<Receipt, ControlError>, sent: bool) {
        use DispatchDisposition::*;
        match result {
            Ok(_) => self.mark(id, Dispatched),
            Err(ControlError::Desktop(DesktopError::Preflight(code))) => {
                self.refuse(*code);
                if sent {
                    self.mark(id, Partial);
                }
            }
            Err(ControlError::Desktop(DesktopError::Cancelled)) if sent => self.mark(id, Partial),
            Err(ControlError::Desktop(DesktopError::Backend(_))) => self.mark(id, Uncertain),
            Err(_) if sent => self.mark(id, Uncertain),
            Err(_) => {}
        }
    }
}

pub(super) fn executed(receipt: Receipt, grounding: Option<Duration>) -> ResultMsg {
    ResultMsg::Executed {
        timings: Timings {
            queued: Duration::ZERO,
            grounding,
            execution: receipt.completed_at.duration_since(receipt.started_at),
        },
        receipt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn workflow_deadline_is_absolute_across_admission_and_verification() {
        let accepted = Instant::now();
        let at = |seconds| accepted + Duration::from_secs(seconds);
        assert_eq!(Workflow::deadline(accepted, at(7), Some(at(8))), at(7));
        assert_eq!(Workflow::deadline(accepted, at(10), Some(at(8))), at(8));
        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(Workflow::deadline(accepted, at(50), None), at(12));
        assert_eq!(Workflow::deadline(accepted, at(50), Some(at(30))), at(12));
    }

    #[test]
    fn late_protection_or_editor_drift_preserves_refusal_and_any_landed_prefix() {
        use DispatchDisposition::{NotDispatched, Partial};
        for code in [
            RefusalCode::ProtectedEntry,
            RefusalCode::StaleTarget,
            RefusalCode::PreflightUnavailable,
        ] {
            for (sent, expected) in [(false, NotDispatched), (true, Partial)] {
                let attempt = execution::Attempt::new(
                    StepRef {
                        origin: ProposalOrigin {
                            session_id: "entry".into(),
                            epoch: ExecutionEpoch(1),
                            generation_id: 1,
                            turn_id: 1,
                        },
                        proposal_id: 1,
                        step_index: 0,
                    },
                    Effect::DesktopInput,
                    EvidenceRefs::default(),
                    Instant::now() + Duration::from_secs(1),
                );
                let error = DesktopError::Preflight(code);
                attempt.record_edge(1, &Err(error.into()), sent);
                let progress = attempt.progress.lock().unwrap();
                assert_eq!(progress.refusal, Some(code));
                assert_eq!(progress.dispatch, expected);
            }
        }
    }

    #[tokio::test]
    async fn prop_draw_primitive_dispatches_through_work_apply_without_stale_context() {
        use crate::models::routing::{RoutingConfig, build_models};
        let desktop = Arc::new(crate::desktop::FakeDesktop::new());
        let overlay = Arc::new(crate::overlay::FakeOverlay::new());
        let config = ControlConfig::default();
        let models = build_models(&RoutingConfig::default()).unwrap();
        let frame = desktop
            .observe(CaptureRequest::default())
            .await
            .unwrap();
        let attempt = Arc::new(execution::Attempt::new(
            StepRef {
                origin: ProposalOrigin {
                    session_id: "draw".into(),
                    epoch: ExecutionEpoch(1),
                    generation_id: 1,
                    turn_id: 1,
                },
                proposal_id: 1,
                step_index: 0,
            },
            Effect::DesktopInput,
            EvidenceRefs::default(),
            Instant::now() + Duration::from_secs(5),
        ));
        let binding = desktop.binding();
        let policy = Arc::new(execution::Policy::new(&config, desktop.as_ref()));
        let mut work = Work {
            ctx: Ctx {
                budget: None,
                memory: Default::default(),
                task_kind: TaskKind::Run,
                command_origin: Some(CommandOrigin::LocalText),
                session_id: "draw".into(),
                generation_id: 1,
                deadline: Instant::now() + Duration::from_secs(5),
                cancellation_token: CancellationToken::new(),
            },
            attempt: Some(attempt),
            binding,
            topology: 1,
            semantic: None,
            policy,
            pacing: ActionPacing::Fast,
            options: SubmitOptions::default(),
            entry: None,
            verify: models.verify,
            motor: models.motor,
            decider: models.decider,
            decider_calls_saved: 0,
            continuous: false,
            marker: None,
            location: None,
            desktop,
            overlay,
            capture_request: CaptureRequest::default(),
            office_target: None,
            capture_failed: Default::default(),
            client_frame: false,
            last: Some(frame.clone()),
        };
        let strokes = vec![vec![
            NormPoint { x: 0.2, y: 0.2 },
            NormPoint { x: 0.8, y: 0.2 },
            NormPoint { x: 0.8, y: 0.8 },
            NormPoint { x: 0.2, y: 0.2 },
        ]];
        let resolved = work
            .resolve(
                &Update::Ready(Action::Draw {
                    strokes: strokes.clone(),
                }),
                &frame,
                frame.bounds,
            )
            .await
            .expect("Action::Draw must resolve cleanly");
        assert!(matches!(resolved.step, ResolvedStep::Drag { .. }));
        let receipt = work
            .apply(
                &frame,
                Primitive::Draw {
                    strokes,
                    button: MouseButton::Left,
                },
            )
            .await
            .expect("Primitive::Draw must dispatch without StaleContext refusal");
        assert_eq!(receipt.observation_id, frame.observation_id);
    }
}

#[test]
fn prop_repaint_retry_only_for_identical_frames() {
    use crate::desktop::Rect;
    let frame = Observation {
        observation_id: 1,
        captured_at: Instant::now(),
        bounds: Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        },
        frame: Arc::new(image::RgbaImage::new(4, 4)),
        monitors: vec![],
        active_window: None,
        pointer: None,
    };
    for pixel in 0..64 {
        let mut next = frame.clone();
        next.observation_id += 1;
        assert!(unchanged_after_click(&frame, &next));
        Arc::make_mut(&mut next.frame).as_mut()[pixel] = 1;
        assert!(!unchanged_after_click(&frame, &next));
    }
}
