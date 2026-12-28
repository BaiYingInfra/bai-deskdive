//! A single Owner-issued step spans admission, dispatch and verification.
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use super::{
    policy::{BoundDecision, PolicyAction, PolicyGate, PolicyRequest, PolicyState},
    work::Work,
    *,
};
use crate::desktop::{
    CheckResult, EntryEvidence, EntryReason, EntrySource, EntryState, InterventionSource,
    ObservationRef, SurfaceEvidence, TargetBinding, TextEntryEvidence, WindowGeometry,
    WindowIdentity,
};

pub(super) const EXTERNAL_EVIDENCE_MAX_AGE: Duration = Duration::from_millis(250);

impl ResultMsg {
    /// Settle a complete model response once, after all sibling calls have
    /// returned. An inconclusive dispatch has its own verification budget.
    pub fn check_refused_batch<'a>(
        streak: &mut u8,
        calls: impl IntoIterator<Item = (&'a Update, &'a Self)>,
    ) -> Result<(), ModelError> {
        let mut refused = false;
        let mut dispatched = false;
        for (update, result) in calls {
            if !gate::effect(update).is_actuation()
                || matches!(update, Update::Block(block) if block.steps().iter().all(|s| matches!(s, ActionBlockStep::Wait { .. })))
            {
                continue;
            }
            match result {
                Self::Nack { .. } | Self::Failed(_) => refused = true,
                Self::Block(BlockOutcome::Aborted {
                    completed_steps, ..
                }) => {
                    // A completed wait advances the ordinal, never the actuator.
                    if matches!(update, Update::Block(block) if block.steps().iter()
                        .take(*completed_steps).any(|s| !matches!(s, ActionBlockStep::Wait { .. })))
                    {
                        dispatched = true;
                    } else {
                        refused = true;
                    }
                }
                Self::Verified(Evidence {
                    verdict: Verdict::Confirmed { .. },
                    ..
                })
                | Self::Executed { .. }
                | Self::Block(BlockOutcome::Completed {
                    completed_steps: 1..,
                }) => {
                    *streak = 0;
                    return Ok(());
                }
                _ => dispatched = true,
            }
        }
        if refused && !dispatched {
            *streak = streak.saturating_add(1);
            if *streak >= 3 {
                return Err(ModelError::NoProgress(
                    "Three consecutive action batches were refused".into(),
                ));
            }
        }
        Ok(())
    }
}

pub(super) struct Policy {
    pub gate: PolicyGate,
    pub regions: Arc<crate::desktop::RegionMap>,
    pub background: Option<native::BackgroundActions>,
    state: Mutex<PolicyState>,
    source: EntrySource,
    started: Instant,
}

impl Policy {
    pub fn new(config: &ControlConfig, desktop: &dyn DesktopBackend) -> Self {
        desktop.configure_boundaries(&config.boundaries);
        let source = match desktop.capabilities().intervention.map(|c| c.source) {
            Some(InterventionSource::QuartzEventTap) => EntrySource::Ax,
            Some(InterventionSource::Win32LowLevelHook) => EntrySource::Uia,
            _ if cfg!(target_os = "macos") => EntrySource::Ax,
            _ if cfg!(windows) => EntrySource::Uia,
            _ => EntrySource::AtSpi,
        };
        Self {
            regions: Arc::new(crate::desktop::RegionMap::new(
                &config.boundaries.blocked_regions,
            )),
            background: native::BackgroundActions::new(config, desktop),
            gate: PolicyGate {
                settings: config.boundaries.clone(),
                revision: 1,
            },
            state: Mutex::new(PolicyState::for_desktop(source)),
            source,
            started: Instant::now(),
        }
    }

    pub(super) fn remember_protected(&self, binding: SurfaceBindingRef, window: WindowIdentity) {
        let sample = self.entry(&TextEntryEvidence::Protected, None).sample;
        self.state.lock().unwrap().remember_protected(
            binding,
            Some(window),
            sample.sampled_mono_us,
        );
    }

    pub(super) async fn track_entry<T>(
        &self,
        binding: SurfaceBindingRef,
        foreground: Option<WindowIdentity>,
        dispatch: impl Future<Output = Result<T, DesktopError>>,
    ) -> Result<T, DesktopError> {
        TextEntryEvidence::with_probe(async {
            let result = dispatch.await;
            if matches!(
                result,
                Err(DesktopError::Preflight(RefusalCode::ProtectedEntry))
            ) && let Some(window) = TextEntryEvidence::Protected.sampled_window(foreground)
            {
                self.remember_protected(binding, window);
            }
            result
        })
        .await
    }

    pub(super) fn has_app_rules(&self) -> bool {
        self.gate.has_app_rules(&self.state.lock().unwrap())
    }

    pub fn permits_app(&self, app: &str) -> bool {
        self.gate.permits_app(&self.state.lock().unwrap(), app)
    }

    pub fn win32(&self) -> bool {
        cfg!(windows) || self.source == EntrySource::Uia
    }

    fn entry(&self, value: &TextEntryEvidence, window: Option<WindowIdentity>) -> EntryEvidence {
        let (state, reason) = match value {
            TextEntryEvidence::Unavailable => {
                (EntryState::Unavailable, Some(EntryReason::Unsupported))
            }
            TextEntryEvidence::Protected => (EntryState::Protected, None),
            TextEntryEvidence::Clear => (EntryState::Clear, None),
            TextEntryEvidence::UnknownFocus { .. } => {
                (EntryState::UnknownFocus, Some(EntryReason::NoValue))
            }
        };
        EntryEvidence {
            window: value.sampled_window(window),
            sample: EntryEvidenceRef {
                source: self.source,
                state,
                reason,
                sampled_mono_us: self.started.elapsed().as_micros() as u64,
            },
        }
    }
}

pub(super) struct Progress {
    pub evidence: EvidenceRefs,
    pub dispatch: DispatchDisposition,
    pub decision: Option<BoundaryDecision>,
    pub defer_proposal: bool,
    pub refusal: Option<RefusalCode>,
    pub received: Option<bool>,
    pub application: Option<crate::surface::ApplicationDisposition>,
    pub held: Option<HeldInputs>,
}

pub(super) struct Attempt {
    pub step: StepRef,
    pub effect: Effect,
    pub deadline: Instant,
    pub progress: Mutex<Progress>,
    pub elevated: Arc<AtomicBool>,
    pub bound: OnceLock<BoundDecision>,
    drag_drop: OnceLock<BoundDecision>,
    wheel: Mutex<Option<Result<BoundDecision, RefusalCode>>>,
    pub resolved: OnceLock<ResolvedAction>,
    #[cfg(any(windows, target_os = "macos"))]
    pub launch: OnceLock<native::ResolvedLaunch>,
    pub semantic: Option<Arc<work::SemanticBinding>>,
    pub hold: Option<HoldSpec>,
    pub dispatch: OnceLock<crate::surface::external::Dispatch>,
    pub release: tokio_util::sync::CancellationToken,
    pub phase: Mutex<HoldState>,
    pub reconciled: tokio::sync::Notify,
}

impl Attempt {
    pub fn button(&self) -> Option<&crate::desktop::semantic::BackgroundTargetBinding> {
        match &self.bound.get()?.request().action {
            PolicyAction::PressButton { binding, .. } => Some(binding),
            _ => None,
        }
    }

    pub fn new(step: StepRef, effect: Effect, evidence: EvidenceRefs, deadline: Instant) -> Self {
        Self {
            step,
            effect,
            deadline,
            hold: None,
            dispatch: OnceLock::new(),
            release: Default::default(),
            phase: Mutex::new(HoldState::Free),
            reconciled: Default::default(),
            bound: OnceLock::new(),
            drag_drop: OnceLock::new(),
            wheel: Mutex::default(),
            resolved: OnceLock::new(),
            #[cfg(any(windows, target_os = "macos"))]
            launch: OnceLock::new(),
            semantic: None,
            elevated: Arc::default(),
            progress: Mutex::new(Progress {
                evidence,
                dispatch: DispatchDisposition::NotDispatched,
                decision: None,
                defer_proposal: false,
                refusal: None,
                received: None,
                application: None,
                held: None,
            }),
        }
    }

    fn accept_sample(&self, bound: &BoundDecision) -> Result<(), ControlError> {
        let decision = bound.decision();
        self.progress.lock().unwrap().decision = Some(decision);
        match decision {
            BoundaryDecision::Allow => Ok(()),
            BoundaryDecision::Deny(reason) => Err(self.refuse(reason.refusal_code())),
        }
    }

    pub(super) fn deny(&self, reason: PolicyReason) -> ControlError {
        self.progress.lock().unwrap().decision = Some(BoundaryDecision::Deny(reason));
        self.refuse(reason.refusal_code())
    }

    pub(super) fn refuse_probe(&self, code: RefusalCode) -> ControlError {
        if code == RefusalCode::InputUnavailable {
            self.elevated.store(true, Ordering::Relaxed);
        }
        self.refuse(code)
    }

    pub(super) fn stage_wheel(&self, bound: Result<BoundDecision, RefusalCode>) {
        *self.wheel.lock().unwrap() = Some(bound);
    }

    pub fn refuse(&self, code: RefusalCode) -> ControlError {
        let mut p = self.progress.lock().unwrap();
        let code = *p.refusal.get_or_insert(code);
        if p.dispatch == DispatchDisposition::Dispatched {
            p.dispatch = DispatchDisposition::Partial;
        }
        ControlError::InvalidRequest(self.refusal_detail(code).into())
    }

    pub fn refusal_detail(&self, code: RefusalCode) -> &'static str {
        if code == RefusalCode::InputUnavailable && self.elevated.load(Ordering::Relaxed) {
            "elevated_target"
        } else {
            code.label()
        }
    }

    pub fn mark(&self, id: u64, dispatch: DispatchDisposition) {
        let mut p = self.progress.lock().unwrap();
        if !matches!(
            dispatch,
            DispatchDisposition::AlreadySatisfied | DispatchDisposition::NotDispatched
        ) {
            p.evidence.dispatched_against = self.bound.get().and_then(|b| {
                Some(ObservationRef {
                    surface_id: b.request().target.observation.surface_id,
                    observation_id: id.try_into().ok()?,
                })
            });
        }
        p.dispatch = dispatch;
    }
}

impl RefusalCode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::ConfirmationUnavailable => crate::ui_copy::ERR_REVIEW_UNAVAILABLE,
            Self::PolicyDenied => "policy_denied",
            Self::BoundaryUnresolved => "boundary_unresolved",
            Self::PolicyUnavailable => "policy_unavailable",
            Self::StaleTarget => "stale_target",
            Self::EntryEvidenceRequired => "entry_evidence_required",
            Self::ProtectedEntry => "protected_entry",
            Self::PreflightUnavailable => "preflight_unavailable",
            Self::InputUnavailable => "input_unavailable",
            Self::AdapterUnavailable => "adapter_unavailable",
            Self::ObservationExpired => "observation_expired",
            Self::StreamStalled => "stream_stalled",
            Self::SurfaceRevoked => "surface_revoked",
            _ => "stale_context",
        }
    }
}

pub(super) fn window_geometry(
    desktop: &dyn DesktopBackend,
    frame: &Observation,
) -> Option<WindowGeometry> {
    let outer_bounds = frame.active_window.as_ref()?.bounds?;
    Some(WindowGeometry {
        outer_bounds,
        visible_frame_bounds: desktop
            .window_geometry(frame.observation_id)
            .filter(|geometry| geometry.outer_bounds == outer_bounds)
            .and_then(|geometry| geometry.visible_frame_bounds),
    })
}

impl PolicyRequest {
    pub(super) fn drag_destination(&self, source: &TargetBinding) -> Option<TargetBinding> {
        let PolicyAction::Native(ResolvedStep::Drag { to, .. }) = &self.action else {
            return None;
        };
        let mut pin = source.clone();
        pin.anchor = Some(to.point);
        pin.evidence.hit.clone_from(&self.destination);
        Some(pin)
    }
}

// Owned by playback until the corresponding row is due. A discarded probe
// must not publish a policy decision or bind a later drop to this point.
pub(super) struct DragSample {
    bound: Option<BoundDecision>,
    source: TargetBinding,
    pub destination: TargetBinding,
}

impl DragSample {
    pub fn permitted(&self) -> bool {
        self.bound
            .as_ref()
            .is_none_or(|bound| bound.decision() == BoundaryDecision::Allow)
    }

    pub fn accept(&self, attempt: &Attempt) -> Result<(), ControlError> {
        if let Some(bound) = &self.bound {
            attempt.accept_sample(bound)?;
        }
        Ok(())
    }
}

impl Work {
    pub(super) async fn hit_window(
        &self,
        point: (i32, i32),
        window: &WindowIdentity,
    ) -> Result<Option<WindowIdentity>, RefusalCode> {
        let desktop = self.desktop.clone();
        let window = window.clone();
        let task = tokio::task::spawn_blocking(move || desktop.hit_window(point, &window));
        tokio::select! { biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(RefusalCode::StaleContext),
            result = tokio::time::timeout_at(self.ctx.deadline.min(Instant::now()+crate::subprocess::STATELESS_TIMEOUT),task)
                => result.ok().and_then(Result::ok).ok_or(RefusalCode::PreflightUnavailable),
        }
    }

    pub async fn target(
        &self,
        frame: &Observation,
        anchor: Option<(i32, i32)>,
    ) -> Result<TargetBinding, ControlError> {
        self.probe_target(frame, anchor)
            .await
            .map_err(|code| match code {
                RefusalCode::StaleContext if frame.observation_id == 0 => {
                    DesktopError::StaleObservation(0).into()
                }
                _ => self.attempt.as_ref().unwrap().refuse(code),
            })
    }

    async fn probe_target(
        &self,
        frame: &Observation,
        anchor: Option<(i32, i32)>,
    ) -> Result<TargetBinding, RefusalCode> {
        let foreground = self.desktop.window_identity(frame);
        let geometry = window_geometry(self.desktop.as_ref(), frame);
        let hit = if let (Some(point), Some(window)) = (anchor, foreground.as_ref()) {
            self.hit_window(point, window).await?
        } else {
            None
        };
        if anchor.is_some()
            && let Some(a) = &self.attempt
            && let Some(binding) = &a.semantic
            && hit.as_ref() != Some(&binding.sample.window)
        {
            return Err(RefusalCode::StaleTarget);
        }
        let binding = self.binding.reference;
        Ok(TargetBinding {
            observation: ObservationRef {
                surface_id: binding.surface_id,
                observation_id: frame
                    .observation_id
                    .try_into()
                    .map_err(|_| RefusalCode::StaleContext)?,
            },
            evidence: SurfaceEvidence {
                binding,
                topology_revision: self.topology,
                layout_revision: self
                    .desktop
                    .layout_revision(frame.observation_id)
                    .unwrap_or(self.topology),
                source_revision: self.desktop.source_revision(frame.observation_id),
                foreground,
                geometry,
                hit,
            },
            anchor,
        })
    }

    async fn policy_target(
        &self,
        frame: &Observation,
        anchor: Option<(i32, i32)>,
        action: &PolicyAction,
    ) -> Result<(TargetBinding, Option<WindowIdentity>), ControlError> {
        let mut target = self.target(frame, anchor).await?;
        if matches!(action, PolicyAction::PressButton { .. }) {
            // A button binding names the destination. The foreground is
            // unrelated to this action and must never become its policy app.
            target.evidence.foreground = None;
            target.evidence.geometry = None;
        }
        let destination = if let PolicyAction::Native(ResolvedStep::FocusWindow(query)) = action
            && (self.policy.has_app_rules() || self.policy.gate.settings.protect_password_managers)
            && let Some(windows) = self.wait(self.desktop.list_windows()).await?
            && let crate::desktop::FocusMatch::Unique(w) =
                crate::desktop::focus::pick_focus_window(&windows, query)
        {
            Some(WindowIdentity {
                id: w.id.clone(),
                app: w.app.clone(),
                process_id: None,
                lifetime: None,
            })
        } else if let Some(point) = action.drag_to(frame.bounds)?
            && let Some(window) = target.evidence.foreground.as_ref()
        {
            if Some(point) == anchor {
                target.evidence.hit.clone()
            } else {
                self.hit_window(point, window)
                    .await
                    .map_err(|code| self.attempt.as_ref().unwrap().refuse(code))?
            }
        } else {
            None
        };
        Ok((target, destination))
    }

    pub async fn evaluate(
        &self,
        frame: &Observation,
        pin: &ResolvedAction,
    ) -> Result<BoundaryDecision, ControlError> {
        let a = self.attempt.as_ref().expect("admitted step");
        if let Some(bound) = a.bound.get() {
            return Ok(bound.decision());
        }
        let anchor = match pin.step {
            ResolvedStep::Move(t)
            | ResolvedStep::Click { target: t, .. }
            | ResolvedStep::Scroll { target: t, .. }
            | ResolvedStep::Drag { from: t, .. } => Some(t.point),
            _ => None,
        };
        let action = if a.effect == Effect::ExternalInput {
            PolicyAction::External(
                pin.gesture(a.hold.as_ref())
                    .ok_or_else(|| a.refuse(RefusalCode::InputUnavailable))?,
            )
        } else if let Some(hold) = &a.hold {
            PolicyAction::Hold(hold.clone())
        } else {
            PolicyAction::Native(pin.step.clone())
        };
        self.evaluate_action(frame, action, anchor).await
    }

    pub(super) async fn evaluate_action(
        &self,
        frame: &Observation,
        action: PolicyAction,
        anchor: Option<(i32, i32)>,
    ) -> Result<BoundaryDecision, ControlError> {
        let a = self.attempt.as_ref().expect("admitted step");
        let (target, destination) = self.policy_target(frame, anchor, &action).await?;
        let entry = self
            .entry
            .as_ref()
            .map(|v| self.policy.entry(v, target.evidence.foreground.clone()));
        if let Some(TextEntryEvidence::UnknownFocus {
            application,
            window_id,
        }) = &self.entry
            && !target
                .evidence
                .foreground
                .as_ref()
                .is_some_and(|w| w.id == *window_id && w.app.as_ref() == Some(application))
        {
            return Err(a.refuse(RefusalCode::StaleTarget));
        }
        {
            let mut p = a.progress.lock().unwrap();
            p.evidence.entry = entry.as_ref().map(|v| v.sample);
            p.evidence.proposed_from.get_or_insert(target.observation);
        }
        let request = PolicyRequest {
            step: a.step.clone(),
            action,
            target,
            destination,
            entry,
            expires_at: a.deadline,
        };
        let bound = self.bind_policy(a, frame, request)?;
        let decision = bound.decision();
        let _ = a.bound.set(bound);
        Ok(decision)
    }

    fn probe_policy(&self, frame: &Observation, request: PolicyRequest) -> BoundDecision {
        self.policy.gate.evaluate_on(
            &mut self.policy.state.lock().unwrap(),
            request,
            Some((&self.policy.regions, frame)),
        )
    }

    fn bind_policy(
        &self,
        a: &Attempt,
        frame: &Observation,
        request: PolicyRequest,
    ) -> Result<BoundDecision, ControlError> {
        let bound = self.probe_policy(frame, request);
        a.accept_sample(&bound)?;
        Ok(bound)
    }

    pub(super) fn probe_drag<'a>(
        &'a self,
        frame: &'a Observation,
        to: ResolvedTarget,
        bound_at_pickup: bool,
    ) -> futures::future::BoxFuture<'a, Result<DragSample, RefusalCode>> {
        Box::pin(async move {
            let a = self.attempt.as_ref().expect("admitted drag");
            let pickup = a.bound.get().expect("bound pickup").request();
            if bound_at_pickup {
                return Ok(DragSample {
                    bound: None,
                    source: pickup.target.clone(),
                    destination: pickup
                        .drag_destination(&pickup.target)
                        .ok_or(RefusalCode::StaleTarget)?,
                });
            }
            let mut request = pickup.clone();
            let PolicyAction::Native(ResolvedStep::Drag { to: end, .. }) = &mut request.action
            else {
                return Err(RefusalCode::StaleTarget);
            };
            *end = to;
            let destination = self.probe_target(frame, Some(to.point)).await?;
            request.destination.clone_from(&destination.evidence.hit);
            let bound = self.probe_policy(frame, request);
            let source = if bound.decision() == BoundaryDecision::Allow {
                let source = self.probe_target(frame, pickup.target.anchor).await?;
                self.check_pins(&source, Some(&destination)).await?;
                let mut live = bound.request().clone();
                live.target.evidence.clone_from(&source.evidence);
                if let BoundaryDecision::Deny(reason) = self.policy.gate.recheck_on(
                    &mut self.policy.state.lock().unwrap(),
                    &bound,
                    &live,
                    Some((&self.policy.regions, frame)),
                )? {
                    return Err(reason.refusal_code());
                }
                source
            } else {
                pickup.target.clone()
            };
            Ok(DragSample {
                bound: Some(bound),
                source,
                destination,
            })
        })
    }

    async fn check_pins(
        &self,
        source: &TargetBinding,
        destination: Option<&TargetBinding>,
    ) -> Result<(), RefusalCode> {
        let distinct = destination.filter(|pin| pin.anchor != source.anchor);
        for pin in std::iter::once(source).chain(distinct) {
            match self.desktop.preflight(pin).await {
                CheckResult::Matched => {}
                CheckResult::Changed => return Err(RefusalCode::StaleTarget),
                CheckResult::Unavailable => return Err(RefusalCode::PreflightUnavailable),
                CheckResult::Elevated => return Err(RefusalCode::InputUnavailable),
            }
        }
        Ok(())
    }

    pub(super) fn probe_wheel<'a>(
        &'a self,
        frame: &'a Observation,
        sample: &'a DragSample,
        target: ResolvedTarget,
        delta: i32,
        approach: Instant,
    ) -> futures::future::BoxFuture<'a, Result<BoundDecision, RefusalCode>> {
        Box::pin(async move {
            let a = self.attempt.as_ref().expect("admitted drag");
            let bound = self.probe_policy(
                frame,
                PolicyRequest {
                    step: a.step.clone(),
                    action: PolicyAction::Native(ResolvedStep::Scroll { target, delta }),
                    target: sample.destination.clone(),
                    destination: None,
                    entry: None,
                    expires_at: a.deadline,
                },
            );
            if bound.decision() == BoundaryDecision::Allow {
                if Instant::now() < approach {
                    tokio::time::sleep_until(approach).await;
                }
                self.check_pins(&sample.source, Some(&sample.destination))
                    .await?;
            }
            Ok(bound)
        })
    }

    pub(super) fn consume_drag(
        &self,
        frame: &Observation,
        point: (i32, i32),
        sample: DragSample,
        release: bool,
    ) -> Result<(), ControlError> {
        let a = self.attempt.as_ref().expect("admitted drag");
        if self.desktop.binding() != self.binding {
            return Err(a.refuse(RefusalCode::SurfaceRevoked));
        }
        if sample.destination.observation.observation_id.get() != frame.observation_id
            || sample.destination.anchor != Some(point)
            || Instant::now() >= a.deadline
        {
            return Err(a.refuse(RefusalCode::StaleTarget));
        }
        sample.accept(a)?;
        if release && let Some(bound) = sample.bound {
            let _ = a.drag_drop.set(bound);
        }
        Ok(())
    }

    pub(super) async fn sampled_scroll(
        &self,
        frame: &Observation,
        target: ResolvedTarget,
        delta: i32,
    ) -> Result<TargetBinding, ControlError> {
        let a = self.attempt.as_ref().expect("admitted drag");
        if let Some(bound) = a.wheel.lock().unwrap().take() {
            let bound = bound.map_err(|code| a.refuse_probe(code))?;
            let request = bound.request();
            if request.target.observation.observation_id.get() != frame.observation_id
                || request.action != PolicyAction::Native(ResolvedStep::Scroll { target, delta })
                || self.desktop.binding() != self.binding
            {
                return Err(a.refuse(RefusalCode::StaleTarget));
            }
            a.accept_sample(&bound)?;
            return Ok(request.target.clone());
        }
        let anchor = Some(target.point);
        let drag = a
            .drag_drop
            .get()
            .or_else(|| a.bound.get())
            .expect("bound drag");
        let pin = self.target(frame, anchor).await?;
        let request = PolicyRequest {
            step: a.step.clone(),
            action: PolicyAction::Native(ResolvedStep::Scroll { target, delta }),
            target: pin,
            destination: None,
            entry: None,
            expires_at: a.deadline,
        };
        let bound = self.bind_policy(a, frame, request)?;
        if matches!(&drag.request().action,
            PolicyAction::Native(ResolvedStep::Drag { to, .. }) if Some(to.point) == anchor)
        {
            // The drop check already includes a native probe at the wheel anchor.
            let (live, _) = self.preflight_bound(frame, anchor, drag).await?;
            if live != bound.request().target {
                return Err(a.refuse(RefusalCode::StaleTarget));
            }
            Ok(live)
        } else {
            Ok(self.preflight_bound(frame, anchor, &bound).await?.0)
        }
    }

    pub async fn preflight(
        &self,
        frame: &Observation,
        anchor: Option<(i32, i32)>,
    ) -> Result<TargetBinding, ControlError> {
        self.preflight_edge(frame, anchor)
            .await
            .map(|(source, _)| source)
    }

    pub(super) async fn preflight_edge(
        &self,
        frame: &Observation,
        anchor: Option<(i32, i32)>,
    ) -> Result<(TargetBinding, Option<TargetBinding>), ControlError> {
        let a = self.attempt.as_ref().expect("admitted step");
        let bound = a
            .bound
            .get()
            .ok_or_else(|| a.refuse(RefusalCode::StaleContext))?;
        self.preflight_bound(frame, anchor, bound).await
    }

    async fn preflight_bound(
        &self,
        frame: &Observation,
        anchor: Option<(i32, i32)>,
        bound: &BoundDecision,
    ) -> Result<(TargetBinding, Option<TargetBinding>), ControlError> {
        let a = self.attempt.as_ref().expect("admitted step");
        let mut live = bound.request().clone();
        // A sampled release can carry a scroll at the destination. Recheck
        // both original windows, then give the scroll its own dispatch pin.
        let at_drop = self.continuous
            && matches!(&live.action,
            PolicyAction::Native(ResolvedStep::Drag { to, .. }) if Some(to.point) == anchor);
        let source = if at_drop { live.target.anchor } else { anchor };
        let (target, destination) = self.policy_target(frame, source, &live.action).await?;
        if self.desktop.binding() != self.binding {
            return Err(a.refuse(RefusalCode::SurfaceRevoked));
        }
        // Captures used to recheck a pin are not new proposals.
        live.target.evidence.clone_from(&target.evidence);
        live.destination = destination;
        if self.binding.kind != SurfaceKind::Native
            && frame.captured_at.elapsed() > EXTERNAL_EVIDENCE_MAX_AGE
        {
            return Err(a.refuse(RefusalCode::ObservationExpired));
        }
        // Both endpoints share the observed foreground and layout. Only the
        // physical anchor and the client hit there differ.
        let drop_target = live.drag_destination(&target);
        // Button providers recheck their own pin immediately before dispatch.
        // A pointer/foreground probe here would bind an unrelated application.
        if a.effect.requires_target_preflight()
            && self.binding.kind == SurfaceKind::Native
            && !matches!(live.action, PolicyAction::PressButton { .. })
        {
            self.wait(async {
                self.check_pins(&target, drop_target.as_ref())
                    .await
                    .map_err(|code| a.refuse_probe(code))
            })
            .await?;
        }
        if live.action.requires_entry_check() {
            live.entry = Some(
                TextEntryEvidence::with_probe(async {
                    let current = self.wait(self.desktop.text_entry_evidence()).await?;
                    Ok::<_, ControlError>(
                        self.policy
                            .entry(&current, target.evidence.foreground.clone()),
                    )
                })
                .await?,
            );
        }
        if anchor != live.target.anchor && !self.continuous {
            return Err(a.refuse(RefusalCode::StaleTarget));
        }
        let decision = self
            .policy
            .gate
            .recheck_on(
                &mut self.policy.state.lock().unwrap(),
                bound,
                &live,
                Some((&self.policy.regions, frame)),
            )
            .map_err(|code| a.refuse(code))?;
        if let BoundaryDecision::Deny(reason) = decision {
            return Err(a.deny(reason));
        }
        if at_drop {
            return Ok((drop_target.expect("drag endpoint"), None));
        }
        Ok((target, drop_target))
    }
}

impl ResolvedAction {
    pub(super) fn gesture(&self, hold: Option<&HoldSpec>) -> Option<SurfaceGesture> {
        if let Some(spec) = hold {
            return Some(SurfaceGesture::Hold(spec.clone()));
        }
        let norm =
            |t: ResolvedTarget| NormPoint::from_pixel(self.bounds, t.point.0, t.point.1).ok();
        Some(match &self.step {
            ResolvedStep::Move(t) => SurfaceGesture::Move { point: norm(*t)? },
            ResolvedStep::Click {
                target,
                button,
                count,
            } => SurfaceGesture::Click {
                point: norm(*target)?,
                button: *button,
                count: *count,
            },
            ResolvedStep::Scroll { target, delta } => SurfaceGesture::Scroll {
                target: norm(*target)?,
                delta: *delta,
            },
            ResolvedStep::Drag { from, to } => SurfaceGesture::Drag {
                from: norm(*from)?,
                to: norm(*to)?,
                button: MouseButton::Left,
            },
            ResolvedStep::Key { chord } => SurfaceGesture::Key {
                chord: chord.clone(),
            },
            ResolvedStep::Text(t) => SurfaceGesture::Text(t.clone()),
            _ => return None,
        })
    }
}
