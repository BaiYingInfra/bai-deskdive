//! Only the owner may turn a physical hold into a conversational cue.
use super::*;
use crate::desktop::F8Edge;
use crate::models::exchange::{CleanSource, RegionPointerHint};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum InputUse {
    Free,
    Pointing(PointingCue),
}

#[derive(Default)]
pub(super) struct MotionWindow {
    physical: MotionRing,
    external: MotionRing,
    drag: Option<F8Drag>,
}

/// F8 is the hold edge. Mouse button edges still take the ordinary takeover path.
struct F8Drag {
    source: CleanSource,
    binding: SurfaceBinding,
    generation: u64,
    topology: u64,
    privacy: crate::config::PrivacyConfig,
    started: Instant,
    cursor: NormPoint,
    region: Option<RegionPointerHint>,
}

impl F8Drag {
    fn matches(&self, owner: &Owner) -> bool {
        self.binding == owner.binding
            && self.binding == owner.desktop.binding()
            && self.generation == owner.status.generation_id
            && self.topology == owner.topology
            && self.privacy == owner.config.privacy
            && !owner.protected_input
            && owner.last.as_ref().is_some_and(|frame| {
                self.source.matches(frame, owner.status.scene_revision)
                    && (owner.monitors.is_empty() || frame.monitors == owner.monitors)
            })
    }

    fn rectangle(&self, frame: &Observation, deadband: f64) -> Option<Rect> {
        let (x, y) = frame.pointer?.point.to_pixel(frame.bounds).ok()?;
        let (end_x, end_y) = self.cursor.to_pixel(frame.bounds).ok()?;
        let (dx, dy) = (x.abs_diff(end_x), y.abs_diff(end_y));
        if f64::from(dx.min(dy)) <= deadband {
            return None;
        }
        Some(Rect {
            x: x.min(end_x),
            y: y.min(end_y),
            width: dx + 1,
            height: dy + 1,
        })
    }
}

impl MotionWindow {
    pub(super) fn clear(&mut self) {
        *self = Self {
            drag: self.drag.take(),
            ..Self::default()
        };
    }

    fn exceeds(&mut self, event: InputEvent, deadband_px: f64) -> bool {
        let ring = match event.source {
            InputSource::Physical => &mut self.physical,
            InputSource::ExternalInjected => &mut self.external,
            InputSource::Synthetic => return false,
        };
        ring.exceeds(event, deadband_px)
    }
}

// Signed displacement in 10 ms bins. Advance only on eligible motion, so the
// window needs neither a timer nor a sample limit at high polling rates.
#[derive(Default)]
struct MotionRing {
    bins: [(f64, f64); 25],
    slot: usize,
    sum: (f64, f64),
    last: Option<InputEvent>,
    remainder: Duration,
}

impl MotionRing {
    fn exceeds(&mut self, event: InputEvent, deadband_px: f64) -> bool {
        const BIN: Duration = Duration::from_millis(10);
        let InputKind::Motion { dx, dy } = event.kind else {
            unreachable!("only motion enters the displacement window")
        };
        if let Some(last) = &self.last {
            if event.server_time_ms.is_some() == last.server_time_ms.is_some()
                && let Some(gap) = event.interval_since(last)
                && gap < BIN * self.bins.len() as u32
            {
                self.remainder += gap;
                while self.remainder >= BIN {
                    self.remainder -= BIN;
                    self.slot = (self.slot + 1) % self.bins.len();
                    let (x, y) = std::mem::take(&mut self.bins[self.slot]);
                    self.sum.0 -= x;
                    self.sum.1 -= y;
                }
            } else {
                *self = Self::default();
            }
        }
        self.last = Some(event);
        self.bins[self.slot].0 += dx;
        self.bins[self.slot].1 += dy;
        self.sum.0 += dx;
        self.sum.1 += dy;
        dx.hypot(dy) > deadband_px || self.sum.0.hypot(self.sum.1) > deadband_px
    }
}

pub(super) struct Takeover {
    started: Instant,
    epoch: ExecutionEpoch,
    source: InputSource,
    input_class: &'static str,
    active_control: bool,
    held_before: Option<usize>,
}

impl Owner {
    // Never sample a backend input mutex on the release path. A down still
    // in flight has no trustworthy count until its driver settles.
    pub(super) fn begin_takeover(
        &mut self,
        started: Instant,
        source: InputSource,
        input_class: &'static str,
        active_control: bool,
    ) {
        let held_before = if let Some(attempt) = &self.holding {
            attempt
                .phase
                .try_lock()
                .ok()
                .and_then(|phase| match *phase {
                    HoldState::Held => attempt.hold.as_ref().map(|hold| hold.inputs.edge_count()),
                    HoldState::Reserved | HoldState::Released => self.held.known_count(),
                    _ => None,
                })
        } else if active_control {
            None
        } else {
            self.held.known_count()
        };
        self.takeover = Some(Takeover {
            started,
            epoch: self.authority.epoch(),
            source,
            input_class,
            active_control,
            held_before,
        });
    }

    pub(super) fn takeover_settled(&mut self) {
        let Some(t) = self.takeover.take() else {
            return;
        };
        if self.protected_input {
            return;
        }
        let release_elapsed_us = Instant::now()
            .saturating_duration_since(t.started)
            .as_micros();
        use crate::desktop::InterventionSource;
        let backend = match self.desktop.capabilities().intervention.map(|i| i.source) {
            Some(InterventionSource::Evdev) => "evdev",
            Some(InterventionSource::XInput2) => "xinput2",
            Some(InterventionSource::Win32LowLevelHook) => "win32_low_level_hook",
            Some(InterventionSource::QuartzEventTap) => "quartz_event_tap",
            Some(InterventionSource::Fake) => "fake",
            None if self.desktop.external_intervention() => "external",
            None => "unknown",
        };
        let source = match t.source {
            InputSource::Physical => "physical",
            InputSource::ExternalInjected => "external_injected",
            InputSource::Synthetic => "synthetic",
        };
        fn count(value: &Option<usize>) -> &dyn tracing::Value {
            match value {
                Some(n) => n,
                None => &"unknown",
            }
        }
        let release_state = match self.held.state {
            HeldInputState::Known => "known",
            HeldInputState::ReleasePending => "release_pending",
            HeldInputState::Unknown => "unknown",
        };
        let session_tag = self.session_tag.as_str();
        let epoch = t.epoch.0;
        // The bounded visitor has twelve scalar slots. Keep the optional
        // pause bracket correlated by the same session and retired epoch.
        let held_after_known = self.held.known_count();
        tracing::debug!(name: "takeover_settled", target: "deskdive::control",
            session_tag, epoch, backend, source, input_class = t.input_class,
            active_control = t.active_control,
            threshold_exceeded = t.input_class == "motion",
            held_before = count(&t.held_before), held_after = count(&held_after_known),
            release_state, release_elapsed_us);
        let released_at_ns = crate::recording::audio::timestamp_ns();
        let elapsed_ns =
            u64::try_from(release_elapsed_us.saturating_mul(1_000)).unwrap_or(u64::MAX);
        self.emit_timeline(ControlTimelineEvent::TakeoverReleased {
            input_at_ns: released_at_ns.saturating_sub(elapsed_ns),
            released_at_ns,
            held_after: held_after_known,
        });
        if let Some(pause) = self.pause {
            tracing::debug!(target: "deskdive::control", session_tag, epoch, pause = pause.0, "takeover_pause");
        }
    }

    fn cue(&mut self, cue: PointingCue) {
        if let Some(brain) = &mut self.dialogue
            && let Some(epoch) = brain.epoch
            && let Some(frame) = &self.last
            && let Ok(view) = cue.derived_view(frame)
        {
            brain.enqueue(
                view.into_input(epoch, self.status.scene_revision),
                None,
                self.status.scene_revision,
            );
        }
    }

    pub(super) async fn pointer_hint(
        &mut self,
        client: crate::host::ClientId,
        hint: crate::host::PointerHint,
    ) -> Result<(), ControlError> {
        let valid = self.last.as_ref().is_some_and(|f| {
            self.reference(f.observation_id) == Some(hint.source)
                && f.bounds == hint.bounds
                && f.monitors
                    .iter()
                    .any(|m| m.id == hint.display_id && m.bounds == hint.bounds)
                && self
                    .dialogue
                    .as_ref()
                    .is_some_and(|d| d.can_point(f.observation_id, self.status.scene_revision))
        });
        if !valid
            || hint.ttl_ms == 0
            || self.topology != hint.topology_revision
            || self.f8_down
            || !canvas::point(hint.point)
            || self.status.state != Running
            || self.job.is_some()
            || self.attempt.is_some()
            || self.overlay.active_trusted().is_some()
            || !self.models.brain.supports_pointing()
        {
            return Err(ControlError::InvalidRequest("stale_context".into()));
        }
        let cue = PointingCue::point(hint.source.observation_id.get(), Some(hint.point));
        self.remote.hint = Some((
            client,
            Instant::now() + Duration::from_millis(hint.ttl_ms.into()),
            hint,
        ));
        self.input_use = InputUse::Pointing(cue);
        if let Err(error) = self.paint_pointing().await {
            self.retire_pointing();
            return Err(error.into());
        }
        self.cue(cue);
        Ok(())
    }

    pub(super) fn retire_pointing(&mut self) {
        if let Some(brain) = &mut self.dialogue {
            brain.paint = None;
        }
        self.hint_repaint = None;
        self.remote.hint = None;
        let drag = self.motion.drag.take();
        if let InputUse::Pointing(cue) = self.input_use {
            self.input_use = InputUse::Free;
            // Never republish a withheld image or move the clear to a new display.
            if drag.is_none_or(|d| d.matches(self)) {
                self.cue(PointingCue::point(cue.observation_id, None));
            }
        }
    }

    fn can_point_at(&self, id: u64) -> bool {
        self.config.conversational_pointing
            && self.status.state == Running
            && !self.protected_input
            && self.desktop.binding() == self.binding
            && self.job.is_none()
            && self.attempt.is_none()
            && self.holding.is_none()
            && self.held.clear()
            && self.overlay.active_trusted().is_none()
            && self.monitor == MonitorState::Healthy
            && self.intervention_available()
            && self.models.brain.supports_pointing()
            && self
                .dialogue
                .as_ref()
                .is_some_and(|d| d.can_point(id, self.status.scene_revision))
    }

    fn clear_pointing(&mut self) {
        self.retire_pointing();
        self.hint_repaint = Some(self.paint_pointing());
    }

    // This runs on the input loop. Bound both drawing and clearing the ring.
    pub(super) fn paint_pointing(&mut self) -> BoxFuture<'static, Result<(), OverlayError>> {
        self.hint_repaint = None;
        let overlay = self.overlay.clone();
        let (scene, context) = (self.scene(), self.hud_context());
        Box::pin(async move {
            tokio::time::timeout(
                Duration::from_millis(80),
                overlay.present_hud(scene, context),
            )
            .await
            .map_err(|_| OverlayError::Unavailable("Pointing display timed out".into()))?
        })
    }

    // The current cue holds the latest position. Only the Owner polls the
    // paint, and dropping its private receiver retires that generation.
    fn queue_pointing(&mut self, cue: PointingCue, down: bool) {
        self.input_use = InputUse::Pointing(cue);
        if self.dialogue.as_ref().is_some_and(|d| d.paint.is_some()) {
            return;
        }
        let (mut done, completion) = oneshot::channel();
        self.dialogue.as_mut().unwrap().paint = Some(completion);
        let paint = self.paint_pointing();
        self.hint_repaint = Some(Box::pin(async move {
            let result = tokio::select! {
                biased;
                _ = done.closed() => return Ok(()),
                result = paint => result,
            };
            if result.is_ok() {
                let _ = done.send((cue, down));
            }
            result
        }));
        if down {
            // A short press must still have both edges even if no paint finishes.
            self.cue(cue);
        }
    }

    pub(super) fn settle_pointing(&mut self) {
        // Check input ownership on every control message, before polling the job.
        self.check_hold_authority();
        let deadline = self
            .motion
            .drag
            .as_ref()
            .and_then(|d| d.region.as_ref())
            .map(RegionPointerHint::expires_at);
        if let Some(drag) = &self.motion.drag {
            let InputUse::Pointing(cue) = self.input_use else {
                self.motion.drag = None;
                return;
            };
            if !self.f8_down
                || !drag.matches(self)
                || !self.can_point_at(cue.observation_id)
                || deadline.is_some_and(|until| Instant::now() >= until)
            {
                self.clear_pointing();
                return;
            }
        }
        if self.hint_repaint.is_some() {
            return;
        }
        let Some(mut completion) = self.dialogue.as_mut().and_then(|d| d.paint.take()) else {
            return;
        };
        let InputUse::Pointing(latest) = self.input_use else {
            return;
        };
        if let Ok((painted, down)) = completion.try_recv()
            && self.motion.drag.is_some()
        {
            if painted != latest {
                self.queue_pointing(latest, false);
            } else if !down {
                self.cue(painted);
                // Wake the Owner even if the operator stops moving. A new
                // position replaces this wakeup without extending the hold.
                if let Some(until) = deadline {
                    self.hint_repaint = Some(Box::pin(async move {
                        tokio::time::sleep_until(until).await;
                        Ok(())
                    }));
                }
            }
        } else {
            self.clear_pointing();
        }
    }

    fn pointing_input(&mut self, event: &InputEvent) -> bool {
        let edge = event.f8_edge(self.config.conversational_pointing);
        match edge {
            Some(F8Edge::Down) => {
                if self.f8_down {
                    return true;
                }
                self.f8_down = true;
                if self.remote.hint.is_some() {
                    if self.last.as_ref().and_then(|f| f.pointer).is_none() {
                        self.clear_pointing();
                        return true;
                    }
                    self.remote.hint = None;
                    self.input_use = InputUse::Free;
                }
            }
            Some(F8Edge::Up) => self.f8_down = false,
            None if self.remote.hint.is_some() => return false,
            None => {}
        }
        if edge == Some(F8Edge::Up)
            && self.remote.hint.is_none()
            && matches!(self.input_use, InputUse::Pointing(_))
        {
            self.clear_pointing();
            return true;
        }
        let Some(frame) = &self.last else {
            return false;
        };
        let id = frame.observation_id;
        let cue = match (self.input_use, edge, &event.kind) {
            (InputUse::Free, Some(F8Edge::Down), _) => {
                let Some(pointer) = frame.pointer else {
                    return false;
                };
                if !self.can_point_at(id) || !canvas::point(pointer.point) {
                    return false;
                }
                self.motion.drag = Some(F8Drag {
                    source: CleanSource::capture(frame, self.status.scene_revision),
                    binding: self.binding,
                    generation: self.status.generation_id,
                    topology: self.topology,
                    privacy: self.config.privacy.clone(),
                    started: event.at,
                    cursor: pointer.point,
                    region: None,
                });
                PointingCue::point(id, Some(pointer.point))
            }
            (InputUse::Pointing(previous), None, InputKind::Motion { dx, dy }) => {
                if !self.f8_down
                    || !self.can_point_at(id)
                    || !self.motion.drag.as_ref().is_some_and(|d| d.matches(self))
                    || !dx.is_finite()
                    || !dy.is_finite()
                {
                    self.clear_pointing();
                    return false;
                }
                let stamp = self
                    .reference(id)
                    .and_then(|source| self.index.lookup(self.scope(), source).ok())
                    .copied();
                let drag = self.motion.drag.as_mut().unwrap();
                let shift = |p: f64, delta: f64, extent: u32| {
                    if extent <= 1 {
                        0.
                    } else {
                        (p + delta / f64::from(extent - 1)).clamp(0., 1.)
                    }
                };
                drag.cursor.x = shift(drag.cursor.x, *dx, frame.bounds.width);
                drag.cursor.y = shift(drag.cursor.y, *dy, frame.bounds.height);
                let cue = if let Some(rect) = drag.rectangle(frame, self.config.deadband_px) {
                    let Some(stamp) = stamp.filter(|s| {
                        s.bounds == frame.bounds
                            && s.topology_revision == drag.topology
                            && s.scene_revision == self.status.scene_revision
                    }) else {
                        self.clear_pointing();
                        return true;
                    };
                    let hint = RegionPointerHint::new(stamp, drag.binding, rect, drag.started);
                    if Instant::now() >= hint.expires_at() {
                        self.clear_pointing();
                        return true;
                    }
                    let cue = hint.cue();
                    drag.region = Some(hint);
                    cue
                } else {
                    drag.region = None;
                    PointingCue::point(id, Some(drag.cursor))
                };
                if cue == previous {
                    return true;
                }
                cue
            }
            _ => return false,
        };
        self.queue_pointing(cue, edge == Some(F8Edge::Down));
        true
    }

    pub(super) fn active_automated_control(&self, at: Instant) -> bool {
        self.input_window.lock().unwrap().contains(at)
            || !self.held.clear()
            || self.desktop.held_inputs().is_some_and(|held| !held.clear())
            || matches!(
                self.hold_state(),
                HoldState::Pressing
                    | HoldState::Held
                    | HoldState::Releasing
                    | HoldState::ReleasePending
            )
            || self.attempt.as_ref().is_some_and(|a| {
                a.effect == Effect::ExternalInput
                    && a.progress.lock().unwrap().dispatch == DispatchDisposition::Uncertain
            })
    }

    pub(super) async fn input(&mut self, event: InputEvent) {
        if !event.source.may_interrupt(false) && !event.is_interrupting_escape(true) {
            return;
        }
        // Manual input during a handoff must never become a pointing cue.
        if matches!(
            self.resume_gate,
            ResumeGate::HandoffPending | ResumeGate::HandoffReady
        ) && !event.is_interrupting_escape(true)
        {
            return;
        }
        let physical = event.source == InputSource::Physical;
        let running = self.active_automated_control(event.at);
        if physical && !running && self.pointing_input(&event) {
            self.motion.clear();
            return;
        }
        let cause = if physical {
            PauseCause::PhysicalTakeover
        } else {
            PauseCause::ExternalInput
        };
        let source = event.source;
        let input_class = match event.kind {
            InputKind::Motion { .. } => "motion",
            InputKind::Button { .. } => "button",
            InputKind::Scroll { .. } => "scroll",
            InputKind::Key { .. } => "keyboard",
        };
        let event_at = event.at;
        if let InputKind::Key { ref key, pressed } = event.kind
            && let Some(ptt_key) = std::env::var("DESKDIVE_PTT_KEY").ok().filter(|s| !s.trim().is_empty())
            && key.eq_ignore_ascii_case(ptt_key.trim())
        {
            let ptt = crate::models::speech::vad::PttController::global();
            if ptt.is_enabled() {
                if pressed {
                    ptt.press();
                } else {
                    ptt.release();
                }
                return;
            }
        }
        let takeover = match event.kind {
            _ if event.is_interrupting_escape(true) => {
                if self
                    .last_escape
                    .as_ref()
                    .and_then(|last| event.interval_since(last))
                    .is_some_and(|gap| gap <= DOUBLE_ESCAPE_WINDOW)
                {
                    self.last_escape = None;
                    self.begin_takeover(event_at, source, input_class, running);
                    let _ = self.interrupt(Terminated).await;
                    return;
                }
                self.last_escape = Some(event);
                if physical && !matches!(self.status.state, Paused | Terminated) {
                    self.begin_takeover(event_at, source, input_class, running);
                    let _ = self.pause_for(cause).await;
                }
                return;
            }
            InputKind::Key { pressed, .. } => pressed,
            InputKind::Motion { .. } => {
                if running {
                    self.motion.exceeds(event, self.config.deadband_px)
                } else {
                    self.motion.clear();
                    false
                }
            }
            InputKind::Button {
                pressed,
                on_overlay,
                ..
            } => pressed && !(physical && on_overlay),
            InputKind::Scroll { delta } => delta != 0,
        };
        if takeover && running {
            self.begin_takeover(event_at, source, input_class, running);
            let _ = self.pause_for(cause).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        Brain, Input,
        brain::{PromptEpoch, history::EpochId},
        routing::{RoutingConfig, build_models},
    };

    struct PointingBrain;

    impl Brain for PointingBrain {
        fn supports_pointing(&self) -> bool {
            true
        }

        fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
            input.filter_map(|_| async { None }).boxed()
        }
    }

    fn owner() -> Owner {
        owner_with_desktop(Arc::new(crate::desktop::FakeDesktop::new()))
    }

    fn owner_with_desktop(desktop: Arc<crate::desktop::FakeDesktop>) -> Owner {
        let mut models = build_models(&RoutingConfig::default()).unwrap();
        models.brain = Arc::new(PointingBrain);
        let mut owner = Owner::new(
            ControlConfig {
                conversational_pointing: true,
                ..Default::default()
            },
            desktop,
            Arc::new(crate::overlay::FakeOverlay::new()),
            None,
            models,
            ControlRuntime::default(),
        );
        owner.monitor = MonitorState::Healthy;
        owner.status.state = Running;
        owner.begin_turn();
        owner
    }

    fn physical(kind: InputKind) -> InputEvent {
        InputEvent {
            at: Instant::now(),
            server_time_ms: None,
            source: InputSource::Physical,
            kind,
        }
    }

    fn key(key: &str, pressed: bool) -> InputEvent {
        physical(InputKind::Key {
            key: key.into(),
            pressed,
        })
    }

    async fn pointing_session() -> (
        Owner,
        Arc<crate::desktop::FakeDesktop>,
        mpsc::Receiver<BrainInput>,
    ) {
        let desktop = Arc::new(
            crate::desktop::FakeDesktop::with_monitors(vec![crate::desktop::MonitorInfo {
                id: "left".into(),
                bounds: Rect {
                    x: -100,
                    y: -20,
                    width: 100,
                    height: 80,
                },
                scale_factor: 1.5,
                primary: true,
                work_area: None,
            }])
            .unwrap(),
        );
        let mut owner = owner_with_desktop(desktop.clone());
        let mut frame = desktop.observe(Default::default()).await.unwrap();
        frame.pointer.as_mut().unwrap().point =
            NormPoint::from_pixel(frame.bounds, -30, 40).unwrap();
        owner.publish_observation(&frame, false);
        owner.last = Some(frame);
        owner.start_turn(BrainInput::Text("Look".into()));
        let dialogue = owner.dialogue.as_mut().unwrap();
        dialogue.epoch = Some(PromptEpoch {
            connection_id: crate::models::ConnectionId(1),
            prompt_epoch: EpochId(1),
        });
        let (input, rx) = mpsc::channel(8);
        dialogue.input = input;
        (owner, desktop, rx)
    }

    async fn paint(owner: &mut Owner) {
        owner.hint_repaint.take().unwrap().await.unwrap();
        owner.settle_pointing();
    }

    #[tokio::test(start_paused = true)]
    async fn physical_f8_region_is_conversational_and_only_a_fresh_clean_crop_can_ground_it() {
        use crate::models::FrameView;
        let (mut owner, desktop, mut rx) = pointing_session().await;
        let source = owner.last.clone().unwrap();
        let original = source.frame.as_ref().clone();
        let grant = owner.authority.current_owner();
        owner.input(key("F8", true)).await;
        owner
            .input(physical(InputKind::Motion { dx: -40., dy: -30. }))
            .await;
        paint(&mut owner).await;
        paint(&mut owner).await;
        assert!(
            matches!(rx.try_recv().unwrap(), BrainInput::Pointing { cue, .. } if cue.point.is_some())
        );
        let BrainInput::Pointing {
            cue, observation, ..
        } = rx.try_recv().unwrap()
        else {
            panic!()
        };
        let rect = Rect {
            x: -70,
            y: 10,
            width: 41,
            height: 31,
        };
        assert_eq!(cue, PointingCue::region(source.observation_id, rect));
        assert!(Arc::ptr_eq(&observation.frame, &source.frame));
        let marked = cue.derived_view(&observation).unwrap();
        assert_eq!(marked.view(), FrameView::Decorated);
        let pixels = marked.pixels().unwrap();
        assert_eq!(observation.bounds, source.bounds);
        assert_eq!(pixels[(30, 30)].0, [255, 57, 56, 255]);
        assert_eq!(pixels[(70, 60)].0, [255, 57, 56, 255]);
        assert_eq!(pixels[(50, 44)], original[(50, 44)]);
        assert_eq!(*source.frame, original);

        let requested = Instant::now();
        let fresh = desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&fresh, false);
        let stamp = |id| {
            *owner
                .index
                .lookup(owner.scope(), owner.reference(id).unwrap())
                .unwrap()
        };
        let hint = owner.motion.drag.as_ref().unwrap().region.as_ref().unwrap();
        let crop = |frame, stamp| hint.clean_crop(frame, stamp, owner.binding, requested);
        let old = stamp(source.observation_id);
        assert!(crop(&source, Some(&old)).is_none());
        let current = stamp(fresh.observation_id);
        assert!(crop(&fresh, None).is_none());
        let mut changed = current;
        changed.topology_revision += 1;
        assert!(crop(&fresh, Some(&changed)).is_none());
        let clean = crop(&fresh, Some(&current)).unwrap().to_image();
        assert_eq!(clean.dimensions(), (41, 31));
        assert_eq!(clean[(0, 0)], original[(30, 30)]);

        owner.input(key("F8", false)).await;
        let BrainInput::Pointing {
            cue, observation, ..
        } = rx.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(cue, PointingCue::point(source.observation_id, None));
        let cleared = cue.derived_view(&observation).unwrap();
        assert_eq!(cleared.view(), FrameView::CleanPostPointing);
        assert!(std::ptr::eq(
            cleared.pixels().unwrap().as_ref(),
            source.frame.as_ref()
        ));
        assert!(owner.motion.drag.is_none());
        assert_eq!(owner.authority.current_owner(), grant);
        assert!(owner.attempt.is_none());
        assert!(desktop.recorded().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_region_expires_without_motion_and_cannot_be_repainted_after_invalidation() {
        for cause in [
            "timeout",
            "display",
            "topology",
            "binding",
            "privacy",
            "protected",
        ] {
            let (mut owner, desktop, mut rx) = pointing_session().await;
            owner.input(key("F8", true)).await;
            rx.try_recv().unwrap();
            paint(&mut owner).await;
            owner
                .input(physical(InputKind::Motion { dx: 300., dy: 300. }))
                .await;
            let InputUse::Pointing(cue) = owner.input_use else {
                panic!()
            };
            assert_eq!(
                cue.region,
                Some(Rect {
                    x: -30,
                    y: 40,
                    width: 30,
                    height: 20
                })
            );
            let paint = owner.hint_repaint.take().unwrap();
            paint.await.unwrap();
            match cause {
                "timeout" => {
                    owner.settle_pointing();
                    assert!(
                        matches!(rx.try_recv().unwrap(), BrainInput::Pointing { cue, .. } if cue.region.is_some())
                    );
                    owner.hint_repaint.take().unwrap().await.unwrap();
                }
                "display" => owner.last.as_mut().unwrap().monitors[0].id = "other".into(),
                "topology" => owner.topology += 1,
                "binding" => owner.binding.reference.binding_generation += 1,
                "privacy" => owner.config.privacy.excluded_apps.push("Fake".into()),
                "protected" => owner.protected_input = true,
                _ => unreachable!(),
            }
            owner.settle_pointing();
            assert_eq!(owner.input_use, InputUse::Free, "{cause}");
            assert!(owner.motion.drag.is_none());
            if cause == "timeout" {
                assert!(
                    matches!(rx.try_recv().unwrap(), BrainInput::Pointing { cue, .. } if cue.region.is_none() && cue.point.is_none())
                );
            }
            assert!(rx.try_recv().is_err(), "{cause}");
            assert!(desktop.recorded().is_empty());
        }
    }

    #[tokio::test]
    async fn motion_burst_keeps_one_paint_and_retires_late_completions() {
        let mut owner = owner();
        let frame = owner.desktop.observe(Default::default()).await.unwrap();
        let x = frame.pointer.unwrap().point.x;
        let width = frame.bounds.width;
        owner.last = Some(frame);
        owner.start_turn(BrainInput::Text("Look".into()));
        owner.dialogue.as_mut().unwrap().epoch = Some(PromptEpoch {
            connection_id: crate::models::ConnectionId(1),
            prompt_epoch: EpochId(1),
        });
        owner.input(key("F8", true)).await;
        assert!(owner.hint_repaint.is_some());
        for _ in 0..256 {
            owner
                .input(physical(InputKind::Motion { dx: 1., dy: 0. }))
                .await;
        }
        let InputUse::Pointing(latest) = owner.input_use else {
            panic!()
        };
        assert!((latest.point.unwrap().x - x - 256. / f64::from(width - 1)).abs() < 1e-9);
        owner.hint_repaint.take().unwrap().await.unwrap();
        owner.settle_pointing();
        assert!(owner.hint_repaint.is_some());
        owner.hint_repaint.take().unwrap().await.unwrap();
        owner.settle_pointing();
        assert!(owner.hint_repaint.is_none());

        owner
            .input(physical(InputKind::Motion { dx: 3., dy: 0. }))
            .await;
        let old = owner.hint_repaint.take().unwrap();
        owner.input(key("F8", false)).await;
        assert_eq!(owner.input_use, InputUse::Free);
        owner.input(key("F8", true)).await;
        let new = owner.input_use;
        old.await.unwrap();
        owner.hint_repaint.take().unwrap().await.unwrap();
        owner.settle_pointing();
        assert_eq!(owner.input_use, new);
        assert_ne!(new, InputUse::Pointing(latest));
        owner.input(key("Escape", true)).await;
        assert_eq!(owner.input_use, InputUse::Free);
        assert_eq!(owner.status.state, Paused);
    }

    #[tokio::test]
    async fn task_seam_takeover_only_during_input_or_held_edges() {
        let mut owner = owner();
        owner.start_turn(BrainInput::Text("Check the screen".into()));
        owner.input(key("a", true)).await;
        assert_eq!(owner.status.state, Running);
        owner.input_window.lock().unwrap().begin(Instant::now());
        assert!(owner.active_automated_control(Instant::now()));
        owner.input_window.lock().unwrap().end(Instant::now());
        let mut after = key("b", true);
        after.at += Duration::from_millis(1);
        owner.input(after).await;
        assert_eq!(owner.status.state, Running);
        owner.input_window.lock().unwrap().begin(Instant::now());
        owner.input(key("c", true)).await;
        assert_eq!(owner.status.pause_cause, Some(PauseCause::PhysicalTakeover));
    }

    #[tokio::test]
    async fn protected_handoff_revokes_history_even_while_paused() {
        let mut owner = owner();
        owner.status.state = Paused;
        owner.visual_history =
            crate::frame::EphemeralVisualHistory::new(crate::config::VisualHistoryFormat::Luma);
        let frame = owner.desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&frame, false);
        assert!(owner.visual_history.expire().is_some());
        owner.begin_handoff();
        assert!(owner.visual_history.expire().is_none());
    }

    #[tokio::test]
    async fn task_seam_external_double_escape_stops_without_granting_authority() {
        let mut owner = owner();
        owner.visual_history =
            crate::frame::EphemeralVisualHistory::new(crate::config::VisualHistoryFormat::Luma);
        let frame = owner.desktop.observe(Default::default()).await.unwrap();
        owner.publish_observation(&frame, false);
        assert!(owner.visual_history.expire().is_some());
        let mut esc = key("Esc", true);
        esc.source = InputSource::ExternalInjected;
        owner.input(esc.clone()).await;
        assert_eq!(owner.status.state, Running);
        esc.at += Duration::from_millis(100);
        owner.input(esc).await;
        assert_eq!(owner.status.state, Terminated);
        assert!(owner.visual_history.expire().is_none());
        assert!(!owner.authority.is_active());
    }

    #[tokio::test]
    async fn modifier_wheel_and_double_escape_still_interrupt() {
        for event in [
            key("Control", true),
            key("a", true),
            physical(InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: false,
            }),
            physical(InputKind::Scroll { delta: 1 }),
            key("Escape", true),
        ] {
            let mut owner = owner();
            owner.input_window.lock().unwrap().begin(event.at);
            owner
                .authority
                .acquire(GrantOwner::Mcp, None, std::time::Instant::now())
                .unwrap();
            owner.input(event).await;
            assert_eq!(owner.status.state, Paused);
            assert_eq!(owner.authority.current_owner(), None);
            owner.input(key("Escape", true)).await;
            owner.input(key("Escape", true)).await;
            assert_eq!(owner.status.state, Terminated);
        }
    }
}
