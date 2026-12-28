//! Owner-side coordination. The registration survives the request connection.
use super::*;
use crate::{
    desktop::{
        CoordinateSpace, ObservationRef, ObservationViewport, ViewId,
        index::{Freshness, ProposalEvidence},
        viewport::ViewContext,
    },
    host::{
        ActRequest, CanonicalMutation, ClientId, CompanionSignal, ExternalAction, ExternalHost,
        ExternalRegistry, ExternalReply, ExternalRequest, ExternalRoute, ExternalTurnState, Host,
        HostCapabilities, HostError, HostOperations, LocalHost, ObserveResult, RequestKey,
        RequestState, SubmissionOutcome, SubmitReply, SurfaceCapabilities,
    },
    models::{FrameDelivery, FrameRecipient, FrameView},
    session_events::SessionEventStream,
    surface::{
        ConnectionBinding, ConnectionScope, GestureSet, LocalConnection,
        external::AdapterMessage,
        frame::{FrameFormat, FrameSequence},
        tap::{FrameTapState, keeps_indicator_visible},
    },
};
use ExternalTurnState::{Executing, Working};
use RefusalCode::{InputUnavailable, StaleContext};

pub(in crate::control) type Response = oneshot::Sender<Result<ExternalReply, HostError>>;
pub(super) struct Mutation {
    pub client: ClientId,
    pub id: RequestKey,
    pub hold: Option<HoldSpec>,
    pub refusal: Option<RefusalCode>,
    pub incomplete: bool,
    pub checkpoints: Vec<(u8, crate::host::HostObservation)>,
    pub workflow: bool,
    pub image_generation: Option<u64>,
    visibility_revision: u64,
    reply: Option<Response>,
}

fn legacy_rejection(reason: crate::host::Rejection) -> RequestState {
    RequestState::Submitted(Box::new(SubmitReply {
        review_progress: None,
        outcome: SubmissionOutcome::Rejected(reason),
        observation: None,
        review_metadata: None,
        observation_error: None,
    }))
}

pub(super) struct Remote {
    pub policy_reason: Option<PolicyRestriction>,
    pub tap: FrameTapState,
    pub connections: Vec<LocalConnection>,
    pub registry: ExternalRegistry,
    pub repeats: std::collections::HashMap<Option<ClientId>, gate::RepeatGuard>,
    pub inflight: Option<Mutation>,
    pub view: Option<(ObservationViewport, FrameDelivery)>,
    pub post_owner: Option<(u64, ClientId, u64)>,
    pub hint: Option<(ClientId, Instant, crate::host::PointerHint)>,
    pub edit_destination: crate::host::CommandDestination,
    pub semantic: Option<Arc<work::SemanticBinding>>,
    pub companion: Option<ClientId>,
    pub gate: crate::models::VoiceGateHint,
    last_signal: std::collections::HashMap<ClientId, u64>,
    last_report: Option<u64>,
}

fn workflow_capable(caps: &crate::desktop::Capabilities) -> bool {
    // Evdev takeover on Wayland does not establish foreground/hit ownership.
    caps.capture
        && caps.input_injection
        && caps.physical_input_monitoring
        && caps
            .intervention
            .is_some_and(|i| i.source != crate::desktop::InterventionSource::Evdev)
}

fn capture_exclusion(desktop: &dyn DesktopBackend) -> bool {
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    if let Some(proof) = desktop.wayland_evidence() {
        return proof.supports_capture_exclusion();
    }
    desktop.capabilities().capture_exclusion
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
fn wayland_permits(proof: crate::desktop::WaylandEvidence, action: &ExternalAction) -> bool {
    let pointer = proof.supports_pointer(true);
    let keyboard = proof.supports_keyboard(true);
    match action {
        ExternalAction::Update(Update::Ready(action)) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. } => pointer,
            Action::Key { .. } | Action::Text(_) => keyboard,
            _ => true,
        },
        ExternalAction::Update(Update::Block(block)) => {
            block.steps().iter().all(|step| match step {
                ActionBlockStep::Move { .. }
                | ActionBlockStep::Click { .. }
                | ActionBlockStep::Scroll { .. } => pointer,
                ActionBlockStep::PressKey { .. } | ActionBlockStep::TypeText { .. } => keyboard,
                ActionBlockStep::Wait { .. } => true,
            })
        }
        ExternalAction::Hold(spec) => {
            proof.supports_hold(true)
                && (matches!(spec.inputs, HeldGroup::Button { .. }) || keyboard)
        }
        // Workflow admission independently requires verified focus and hit ownership.
        _ => true,
    }
}

impl Remote {
    pub fn new(
        session: &str,
        instance_id: Uuid,
        config: &ControlConfig,
        desktop: &dyn DesktopBackend,
        overlay: &dyn Overlay,
    ) -> Self {
        let capabilities = Self::capabilities(instance_id, config, desktop, overlay);
        let registry = ExternalRegistry::new(session.into(), capabilities);

        Self {
            policy_reason: None,
            tap: if config.frame_tap.enabled {
                FrameTapState::Available
            } else {
                FrameTapState::Disabled
            },
            connections: Vec::new(),
            registry,
            repeats: Default::default(),
            inflight: None,
            view: None,
            post_owner: None,
            hint: None,
            edit_destination: crate::host::CommandDestination::LocalBrain,
            semantic: None,
            companion: None,
            gate: Default::default(),
            last_signal: Default::default(),
            last_report: None,
        }
    }

    fn capabilities(
        instance_id: Uuid,
        config: &ControlConfig,
        desktop: &dyn DesktopBackend,
        overlay: &dyn Overlay,
    ) -> HostCapabilities {
        let caps = desktop.capabilities();
        let visible = overlay.is_visible_surface();
        let live = !desktop.external().is_some_and(|(s, _)| s.revoked());
        let native = desktop.binding().kind == SurfaceKind::Native;
        let intervention = (caps.physical_input_monitoring && caps.intervention.is_some())
            || desktop.external_intervention();
        let eligible = live && caps.input_injection && intervention;
        let hold = eligible && desktop.supports_hold();
        #[cfg(not(all(target_os = "linux", feature = "wayland")))]
        let (pointer, keyboard, preflight) = (eligible, eligible, eligible);
        #[cfg(all(target_os = "linux", feature = "wayland"))]
        let (pointer, keyboard, hold, preflight) = match desktop.wayland_evidence() {
            Some(proof) => (
                proof.supports_pointer(eligible),
                proof.supports_keyboard(eligible),
                proof.supports_hold(hold),
                proof.focus_and_hit_ownership,
            ),
            None => (eligible, eligible, hold, eligible),
        };
        let act = pointer || keyboard;
        let mut surface = desktop
            .external()
            .map(|(s, _)| s.capabilities().clone())
            .unwrap_or(SurfaceCapabilities {
                kind: SurfaceKind::Native,
                binding_generation: desktop.binding().reference.binding_generation,
                gestures: GestureSet {
                    r#move: pointer,
                    click: pointer,
                    drag: pointer,
                    scroll: pointer,
                    key: keyboard,
                    hold,
                    text: keyboard,
                },
                max_hold_ms: crate::config::HARD_MAX_HOLD_MS,
                frame_formats: vec![FrameFormat::Jpeg],
                regions: vec![],
            });
        surface.max_hold_ms = surface.max_hold_ms.min(crate::config::HARD_MAX_HOLD_MS);
        if !act {
            surface.gestures = GestureSet::default();
        }
        HostCapabilities {
            instance_id,
            operations: HostOperations {
                observe: live && caps.capture,
                visibility_revision: Some(desktop.visibility_revision()),
                annotate: true,
                act,
                workflow_v1: native
                    && live
                    && workflow_capable(&caps)
                    && config.task_kind != TaskKind::Guide,
                desktop_post_v1: act,
                review_receipt_v1: false,
                release: act,
                get_result: true,
                external_turn: true,
                take_command: visible,
                companion: config.companion.enabled,
                read_session_events: config.session_events.enabled,
                ..Default::default()
            },
            intervention: live && intervention,
            confirmation: false,
            preflight: act && preflight,
            client_scope: ClientId(Uuid::nil()),
            action_admission: act && config.task_kind == TaskKind::Run,
            text_entry: keyboard
                && (native
                    || config
                        .surface
                        .external
                        .as_ref()
                        .is_some_and(|s| s.allow_text)),
            surface,
            handoff: Some(HandoffStatus::from_config(config, ResumeGate::Ordinary)),
        }
    }

    pub fn active(&self) -> bool {
        self.registry.turn().is_some_and(|t| t.active())
    }

    pub fn transition(&mut self, to: ExternalTurnState) {
        if let Some(t) = self.registry.turn().filter(|t| t.active() && t.state != to) {
            let _ = self
                .registry
                .transition(t.client, t.id, t.state, to, Instant::now());
        }
    }
}

impl ExternalHost for ControlHandle {
    fn request(&self, request: ExternalRequest) -> BoxFuture<'_, Result<ExternalReply, HostError>> {
        Box::pin(async move {
            if matches!(request, ExternalRequest::ReleaseAll) {
                self.release_all().await?;
                return Ok(ExternalReply::Acknowledged);
            }
            let capture = match &request {
                ExternalRequest::Observe {
                    client,
                    include_image: true,
                    monitor_id,
                    roi: None,
                    max_size,
                    full_desktop,
                    ..
                } => Some((
                    *client,
                    CaptureRequest {
                        monitor_id: monitor_id.clone(),
                        max_size: *max_size,
                        full_desktop: *full_desktop,
                    },
                )),
                _ => None,
            };
            let (tx, rx) = oneshot::channel();
            self.controls
                .send(Control::External(Box::new(request), tx))
                .await
                .map_err(|_| ControlError::Unavailable)?;
            let reply = rx.await.map_err(|_| ControlError::Unavailable)??;
            if let Some((client, request)) = capture
                && matches!(reply, ExternalReply::Acknowledged)
            {
                let image = LocalHost::new(self.clone()).observe(request, None).await?;
                let viewport = self
                    .delivered_view(client, image.observation_id, None)
                    .await?;
                return Ok(ExternalReply::Image {
                    result: ObserveResult::Full(image),
                    viewport,
                });
            }
            Ok(reply)
        })
    }
}

impl ControlHandle {
    /// A read-only check for a registered client. Does not capture, allocate
    /// an image ID or advance the recipient's baseline.
    pub async fn observation_access(
        &self,
        client: ClientId,
    ) -> Result<crate::host::ObservationAccess, ControlError> {
        ask(&self.controls, |reply| {
            Control::ObservationAccess(client, reply)
        })
        .await
    }

    pub(crate) async fn delivered_view(
        &self,
        client: ClientId,
        id: u64,
        view: Option<crate::host::DeliveredView>,
    ) -> Result<ObservationViewport, ControlError> {
        ask(&self.controls, |reply| {
            Control::Delivered(client, id, view, reply)
        })
        .await
    }

    pub(crate) async fn publish_semantic(
        &self,
        source: crate::host::observation::SemanticSource,
        sample: crate::desktop::SemanticSnapshot,
    ) -> Result<(), ControlError> {
        ask(&self.controls, |reply| {
            Control::Semantic(Box::new(source), Box::new(sample), reply)
        })
        .await
    }

    /// Only the bound adapter transport supplies these messages.
    pub async fn adapter_message(&self, message: AdapterMessage) -> Result<(), ControlError> {
        ask(&self.controls, |reply| {
            Control::Adapter(Box::new(message), reply)
        })
        .await
    }

    pub async fn release_all(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::ReleaseAll).await
    }
}

impl Owner {
    fn refresh_visibility(&mut self) -> u64 {
        let revision = self.desktop.visibility_revision();
        if self.remote.registry.refresh_visibility(revision) {
            self.remote.view = None;
            self.remote.post_owner = None;
            self.remote.semantic = None;
        }
        revision
    }

    pub(super) fn refresh_capabilities(&mut self) {
        self.refresh_visibility();
        let mut caps = Remote::capabilities(
            self.index.instance_id,
            &self.config,
            self.desktop.as_ref(),
            self.overlay.as_ref(),
        );
        caps.handoff = Some(self.handoff_status());
        self.remote.registry.set_capabilities(caps);
    }

    pub(super) fn supervision(&self) -> SupervisionStatus {
        let visible = self.overlay.is_visible_surface();
        SupervisionStatus {
            surface: self.binding.kind,
            external_working: self
                .remote
                .registry
                .turn()
                .is_some_and(|t| t.state == Working),
            hold: if !self.held.clear() {
                HoldState::ReleasePending
            } else {
                self.hold_state()
            },
            hud_visible: visible,
            confirmation_available: false,
            frame_tap: if visible
                && capture_exclusion(self.desktop.as_ref())
                && self
                    .overlay
                    .hud_diagnostics()
                    .is_some_and(keeps_indicator_visible)
            {
                self.remote.tap
            } else {
                FrameTapState::Disabled
            },
            companion: self.config.companion.clone(),
            companion_connected: self.remote.companion.is_some(),
            speech_gate: self
                .config
                .companion
                .voice_gate
                .then(|| self.remote.gate.state(Instant::now())),
            policy_reason: self.remote.policy_reason,
            handoff: Some(self.handoff_status()),
        }
    }

    pub(super) fn connect_local(
        &mut self,
        scope: ConnectionScope,
    ) -> Result<LocalConnection, ControlError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if scope == ConnectionScope::Adapter
            || (scope == ConnectionScope::FrameTap
                && (blocked(self.status.state)
                    || !self.config.frame_tap.enabled
                    || !self.overlay.is_visible_surface()
                    || !capture_exclusion(self.desktop.as_ref())
                    // The first capture can establish the strategy. Sharing requires positive evidence.
                    || self.overlay.hud_diagnostics().is_some_and(|hud| !keeps_indicator_visible(hud))
                    || self.active_tap.borrow().is_some()))
        {
            return Err(ControlError::Unavailable);
        }
        let registration_id = if scope == ConnectionScope::Controller {
            self.refresh_capabilities();
            self.remote
                .registry
                .register_client(Instant::now())
                .client_scope
        } else {
            ClientId(Uuid::new_v4())
        };
        let connection = LocalConnection::new(ConnectionBinding {
            instance_id: self.index.instance_id,
            session_id: self.status.session_id.clone(),
            registration_id,
            surface: self.binding.reference,
            connection_id: NEXT.fetch_add(1, Ordering::Relaxed),
            scope,
        });
        if scope == ConnectionScope::FrameTap {
            self.active_tap
                .send_replace(Some(connection.binding().connection_id));
        }
        self.remote.connections.push(connection.clone());
        Ok(connection)
    }

    pub(super) fn forget_client(&mut self, client: ClientId) {
        self.remote.semantic.take_if(|s| s.source.client == client);
        self.remote
            .view
            .take_if(|(_, delivery)| delivery.recipient == FrameRecipient::Client(client));
        self.remote.last_signal.remove(&client);
        self.remote.repeats.remove(&Some(client));
        if self.remote.companion == Some(client) {
            self.close_voice_gate();
            self.remote.companion = None;
        }
    }

    pub(super) fn disconnect_local(&mut self, id: u64) -> Option<ClientId> {
        if let Some(index) = self
            .remote
            .connections
            .iter()
            .position(|c| c.binding().connection_id == id)
        {
            let connection = self.remote.connections.swap_remove(index);
            connection.revoke();
            if connection.binding().scope == ConnectionScope::FrameTap {
                self.remote.tap = FrameTapState::Revoked;
            } else {
                let client = connection.binding().registration_id;
                self.shell.retire_callback(client);
                self.forget_client(client);
                self.remote.registry.retire_client(client);
                return Some(client);
            }
        }
        None
    }

    pub(super) fn revoke_connections(&mut self, tap_only: bool) {
        self.revoke_except(tap_only, None);
    }

    pub(super) fn revoke_except(&mut self, tap_only: bool, keep: Option<ClientId>) {
        while let Some(id) = self
            .remote
            .connections
            .iter()
            .find(|c| {
                Some(c.binding().registration_id) != keep
                    && (!tap_only || c.binding().scope == ConnectionScope::FrameTap)
            })
            .map(|c| c.binding().connection_id)
        {
            self.disconnect_local(id);
        }
    }

    pub(super) fn hold_state(&self) -> HoldState {
        self.holding
            .as_ref()
            .map_or(HoldState::Free, |a| *a.phase.lock().unwrap())
    }

    pub(super) fn release_hold(&self) {
        if let Some(a) = self
            .holding
            .as_ref()
            .or(self.attempt.as_ref())
            .filter(|a| a.hold.is_some())
        {
            a.release.cancel();
        }
    }

    pub(super) async fn priority_release(&mut self) -> Result<(), ControlError> {
        self.release_hold();
        if self.holding.is_some() {
            return Ok(());
        }
        let released = hold::release(&self.desktop).await;
        self.released(released.is_ok());
        Ok(released?)
    }

    pub(super) fn observation_access(
        &mut self,
        client: ClientId,
    ) -> Result<crate::host::ObservationAccess, ControlError> {
        if blocked(self.status.state) {
            return Err(ControlError::Blocked(self.status.state));
        }
        if self.shell.owns(client) && !self.shell.allows(client) {
            return Err(ControlError::Unavailable);
        }
        self.remote
            .registry
            .authorize_read(client, Instant::now())
            .map_err(|_| ControlError::Unavailable)?;
        let visibility_revision = self.refresh_visibility();
        Ok(crate::host::ObservationAccess {
            visibility_revision,
            session_id: self.status.session_id.clone(),
            binding: self.binding,
            clock_origin: self.started,
            generation_id: self.status.generation_id,
            topology_revision: self.topology,
            excluded_apps: self.config.privacy.excluded_apps.clone(),
        })
    }

    pub(super) fn delivered(
        &mut self,
        client: ClientId,
        id: u64,
        delivered: Option<crate::host::DeliveredView>,
    ) -> Result<ObservationViewport, ControlError> {
        let err = || ControlError::InvalidRequest("stale_context".into());
        self.remote
            .registry
            .authorize_read(client, Instant::now())
            .map_err(|_| err())?;
        let visibility_revision = self.refresh_visibility();
        if delivered.is_some_and(|view| view.visibility_revision != visibility_revision) {
            return Err(err());
        }
        let source = self.reference(id).ok_or_else(err)?;
        if self.client_id() != Some(id)
            || blocked(self.status.state)
            || self.desktop.binding() != self.binding
            || matches!(
                self.resume_gate,
                ResumeGate::HandoffPending | ResumeGate::HandoffReady
            )
            || self
                .remote
                .post_owner
                .is_some_and(|(post, owner, generation)| {
                    post == id && (owner != client || generation != self.status.generation_id)
                })
        {
            return Err(err());
        }
        let stamp = self.index.lookup(self.scope(), source).map_err(|_| err())?;
        let regions = self
            .desktop
            .external()
            .map(|(s, _)| s.capabilities().regions.clone())
            .unwrap_or_default();
        let delivered = delivered.unwrap_or(crate::host::DeliveredView {
            visibility_revision,
            view_id: ViewId(id),
            roi: stamp.bounds,
            raster: self
                .client_observation
                .as_ref()
                .filter(|f| f.observation_id == id)
                .map_or(stamp.raster, |f| f.frame.dimensions()),
        });
        let view = ObservationViewport::new(
            delivered.view_id,
            stamp,
            delivered.roi,
            delivered.raster,
            regions,
        )?;
        let delivery = FrameDelivery {
            source,
            recipient: FrameRecipient::Client(client),
            view: FrameView::Clean,
            frame: FrameSequence {
                stream_generation: self.status.generation_id,
                sequence: id,
            },
            acknowledged_baseline: None,
        };
        self.remote.view = Some((view.clone(), delivery));
        self.emit(SessionFact::ViewDelivered {
            view_id: view.view_id,
            delivery,
        });
        Ok(view)
    }

    pub(super) fn publish_semantic(
        &mut self,
        source: crate::host::observation::SemanticSource,
        sample: crate::desktop::SemanticSnapshot,
    ) -> Result<(), ControlError> {
        use crate::control::policy::{ObservationAllowlist, WindowSurface};
        if self.observation_access(source.client)? != source.access
            || (!self.config.privacy.is_default()
                && ObservationAllowlist(&self.config.privacy).check(
                    sample.window.app.as_deref(),
                    None,
                    WindowSurface::Application,
                ) != crate::desktop::VisibilityOutcome::Allowed)
            || self
                .remote
                .semantic
                .as_ref()
                .is_some_and(|old| old.sample.sampled_mono_us > sample.sampled_mono_us)
        {
            return Err(ControlError::InvalidRequest("stale_context".into()));
        }
        // A semantic-only read never captures pixels or changes the delivered view.
        let frame = self.client_observation.as_ref().or(self.last.as_ref());
        let geometry = frame
            .filter(|f| self.desktop.window_identity(f).as_ref() == Some(&sample.window))
            .and_then(|f| execution::window_geometry(self.desktop.as_ref(), f));
        self.remote.semantic = Some(Arc::new(work::SemanticBinding {
            source,
            sample,
            geometry,
            monitors: self.monitors.clone(),
        }));
        Ok(())
    }

    fn client_view(
        &self,
        client: ClientId,
        observation: ObservationRef,
    ) -> Result<ViewContext<'_>, RefusalCode> {
        let (view, delivery) = self.remote.view.as_ref().ok_or(StaleContext)?;
        let recipient = FrameRecipient::Client(client);
        let stream_generation = self.status.generation_id;
        let freshness = if self.binding.kind == SurfaceKind::Native {
            Freshness::Desktop
        } else {
            Freshness::External {
                instance_start: self.started,
                now_mono_us: self.started.elapsed().as_micros() as u64,
                frame_period_us: 1_000_000 / u64::from(crate::surface::frame::DEFAULT_FPS),
                max_age_us: None,
            }
        };
        let source = self.index.eligible(
            self.scope(),
            &ProposalEvidence {
                observation,
                retained: self.client_id().and_then(|id| self.reference(id)),
                scene_revision: self.status.scene_revision,
                recipient,
                stream_generation,
                delivery: Some(*delivery),
                region: None,
                target_region: None,
            },
            freshness,
        )?;
        Ok(ViewContext {
            source,
            regions: &view.regions,
            recipient,
            stream_generation,
            delivered: Some((view, *delivery)),
        })
    }

    fn workflow_scope(&self, accepted: Instant) -> Result<block::WorkflowScope, RefusalCode> {
        if self.config.task_kind == TaskKind::Guide
            || self.binding.kind != SurfaceKind::Native
            || self.desktop.binding() != self.binding
            || !workflow_capable(&self.desktop.capabilities())
            || self.require_monitor().is_err()
            || self.reconcile_after.is_some()
        {
            return Err(InputUnavailable);
        }
        let frame = self.client_observation.as_ref().ok_or(StaleContext)?;
        let (view, _) = self.remote.view.as_ref().ok_or(StaleContext)?;
        if (view.crop.width, view.crop.height) != view.source_raster
            || view.source_bounds != frame.bounds
            || view.topology_revision != self.topology
        {
            return Err(StaleContext);
        }
        let window = self
            .desktop
            .window_identity(frame)
            .filter(|w| !w.id.trim().is_empty())
            .ok_or(RefusalCode::PreflightUnavailable)?;
        let outer = execution::window_geometry(self.desktop.as_ref(), frame)
            .ok_or(RefusalCode::PreflightUnavailable)?
            .outer_bounds;
        let mut deadline = accepted + Duration::from_secs(block::WORKFLOW_DEADLINE_SECS);
        if let Some(turn) = &self.turn {
            deadline = deadline.min(turn.deadline);
        }
        if let Some(expiry) = self.authority.expires_at() {
            deadline = deadline.min(expiry.into());
        }
        Ok(block::WorkflowScope {
            deadline,
            binding: self.binding.reference,
            topology: self.topology,
            layout: view.layout_revision,
            window,
            outer,
            bounds: frame.bounds,
            monitors: frame.monitors.clone(),
            excluded_apps: self.config.privacy.excluded_apps.clone(),
        })
    }

    fn resolve_act(
        &self,
        client: ClientId,
        req: ActRequest,
    ) -> Result<ExternalAction, RefusalCode> {
        let ctx = self.client_view(client, req.observation)?;
        let mut region = None;
        let mut point = |p: &mut NormPoint| -> Result<(), RefusalCode> {
            let resolved = req.coordinates.resolve(*p, &ctx, region)?;
            region = resolved.region;
            if req.coordinates != CoordinateSpace::SourceNormalized {
                *p = NormPoint::from_pixel(ctx.source.bounds, resolved.anchor.0, resolved.anchor.1)
                    .map_err(|_| StaleContext)?;
            }
            Ok(())
        };
        match req.action {
            ExternalAction::Update(mut u) => {
                if !effect(&u).is_actuation()
                    || req.options.validate(Some(GrantOwner::Mcp), &u).is_err()
                {
                    return Err(InputUnavailable);
                }
                match &mut u {
                    Update::Ready(
                        Action::Move {
                            target: Target::Point(p),
                        }
                        | Action::Click {
                            target: Target::Point(p),
                            ..
                        }
                        | Action::Scroll {
                            target: Target::Point(p),
                            ..
                        },
                    ) => point(p)?,
                    Update::Ready(Action::Drag {
                        from: Target::Point(p),
                        to: Target::Point(q),
                    }) => {
                        point(p)?;
                        point(q)?;
                    }
                    Update::Ready(Action::Key { .. } | Action::Text(_)) => {}
                    _ if self.binding.kind != SurfaceKind::Native
                        || req.coordinates != CoordinateSpace::SourceNormalized =>
                    {
                        return Err(InputUnavailable);
                    }
                    _ => {}
                }
                Ok(ExternalAction::Update(u))
            }
            ExternalAction::Workflow(workflow) => Ok(ExternalAction::Workflow(workflow)),
            ExternalAction::Hold(mut spec) => {
                if !self.remote.active()
                    || !crate::surface::external::valid_hold(&spec.inputs)
                    || req.options != SubmitOptions::default()
                {
                    return Err(InputUnavailable);
                }
                if let HeldGroup::Button { anchor, .. } = &mut spec.inputs {
                    point(anchor)?;
                }
                Ok(ExternalAction::Hold(spec))
            }
        }
    }

    pub(super) fn close_voice_gate(&mut self) {
        self.remote.gate = Default::default();
        self.models.speech.voice_gate_hint(self.remote.gate);
    }

    pub(super) async fn external_request(&mut self, request: ExternalRequest, reply: Response) {
        self.refresh_visibility();
        if matches!(
            request,
            ExternalRequest::RegisterClient
                | ExternalRequest::TakeCommand { .. }
                | ExternalRequest::BindShell { .. }
                | ExternalRequest::Capabilities { .. }
        ) {
            self.refresh_capabilities();
        }
        if let ExternalRequest::BindShell {
            client,
            run_id,
            session_id,
            instance_id,
            surface,
        } = request
        {
            let result = self.bind_shell(client, run_id, session_id, instance_id, surface);
            if result.is_err() && self.shell.pending(run_id) {
                self.cancel_shell(crate::shell::ShellFailure::ShellAttachFailed)
                    .await;
            }
            let _ = reply.send(result);
            return;
        }
        if let ExternalRequest::RetireClient { client } = &request {
            if self.shell.owns(*client) {
                self.shell_disconnected().await;
                self.remote.registry.retire_client(*client);
                self.forget_client(*client);
                let _ = reply.send(Ok(ExternalReply::Acknowledged));
                return;
            }
            self.forget_client(*client);
            let mut persistent = false;
            for connection in &self.remote.connections {
                if connection.binding().registration_id == *client {
                    persistent = true;
                    connection.revoke();
                }
            }
            if self.remote.hint.as_ref().is_some_and(|(c, ..)| c == client) {
                self.retire_pointing();
                let _ = self.paint_pointing().await;
            }
            if self
                .remote
                .registry
                .turn()
                .is_some_and(|t| t.active() && t.client == *client)
                || self.remote.inflight.as_ref().is_some_and(|m| {
                    m.client == *client && (persistent || matches!(m.id, RequestKey::Explicit(_)))
                })
            {
                let _ = self.pause_for(PauseCause::ExternalInput).await;
            }
        }
        let now = Instant::now();
        let route = match self.remote.registry.prepare(request, now) {
            Ok(route) => route,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let (client, id, mutation) = match route {
            ExternalRoute::Reply(r) => {
                let _ = reply.send(Ok(r));
                return;
            }
            ExternalRoute::Reserved {
                client,
                request_id,
                mutation,
                ..
            } => (client, request_id, mutation),
            ExternalRoute::Forward(ExternalRequest::Observe { roi: None, .. }) => {
                let _ = reply.send(Ok(ExternalReply::Acknowledged));
                return;
            }
            ExternalRoute::Forward(ExternalRequest::ReadSessionEvents { after, .. }) => {
                let reader = self.stream.reader();
                tokio::task::spawn_blocking(move || {
                    let _ = reply.send(Ok(ExternalReply::Events(reader.read_after(after))));
                });
                return;
            }
            ExternalRoute::Forward(ExternalRequest::Companion {
                client,
                sequence,
                signal,
            }) => {
                let last = self.remote.last_signal.entry(client).or_default();
                let result = if sequence <= *last {
                    Err(HostError::Invalid("stale_context".into()))
                } else {
                    *last = sequence;
                    if self.remote.companion.replace(client) != Some(client) {
                        self.close_voice_gate();
                    }
                    match signal {
                        CompanionSignal::RequestStatus => {
                            Ok(ExternalReply::Status(crate::host::SecondaryStatus {
                                state: self.status.state,
                                pause_cause: self.status.pause_cause,
                                error_pause: self.status.error_pause,
                                active: self.turn.is_some(),
                                recording: false,
                                microphone_active: self.speech.is_some(),
                                pending_review: false,
                                handoff: Some(self.handoff_status()),
                            }))
                        }
                        CompanionSignal::SubmitPrompt { text }
                            if self.config.companion.allow_prompts =>
                        {
                            let (tx, rx) = oneshot::channel();
                            self.command(
                                CommandOrigin::Companion,
                                text,
                                Some(CommandReply::Accepted(tx)),
                            )
                            .await;
                            tokio::spawn(async move {
                                let result = rx
                                    .await
                                    .unwrap_or(Err(ControlError::Unavailable))
                                    .map(|_| ExternalReply::Acknowledged)
                                    .map_err(Into::into);
                                let _ = reply.send(result);
                            });
                            return;
                        }
                        CompanionSignal::VoiceGateHint { open }
                            if self.config.companion.voice_gate && !blocked(self.status.state) =>
                        {
                            let hint = crate::models::VoiceGateHint::received(open, now);
                            if self.models.speech.voice_gate_hint(hint) {
                                self.remote.gate = hint;
                                Ok(ExternalReply::Acknowledged)
                            } else {
                                Err(HostError::Unavailable("voice_gate_unavailable".into()))
                            }
                        }
                        CompanionSignal::PointerHint(hint)
                            if self.config.companion.allow_pointer_hint =>
                        {
                            self.pointer_hint(client, hint)
                                .await
                                .map(|()| ExternalReply::Acknowledged)
                                .map_err(Into::into)
                        }
                        CompanionSignal::Pause => {
                            self.intervention = Some(InterventionOrigin::Companion);
                            self.pause_for(PauseCause::Operator)
                                .await
                                .map(|()| ExternalReply::Acknowledged)
                                .map_err(Into::into)
                        }
                        CompanionSignal::Stop => self
                            .interrupt(Terminated)
                            .await
                            .map(|()| ExternalReply::Acknowledged)
                            .map_err(Into::into),
                        _ => Err(HostError::Unavailable(
                            "companion operation unavailable".into(),
                        )),
                    }
                };
                let _ = reply.send(result);
                return;
            }
            _ => {
                let _ = reply.send(Err(HostError::Unavailable(
                    "external operation unavailable".into(),
                )));
                return;
            }
        };
        use CanonicalMutation::*;
        // Only a newly reserved conflicting Hold can retire an active one.
        if matches!(&mutation, Act(req) if matches!(req.action,ExternalAction::Hold(_)))
            && self
                .remote
                .inflight
                .as_ref()
                .is_some_and(|m| m.client == client && m.hold.is_some() && m.id != id)
        {
            self.release_hold();
        }
        let busy = self.job.is_some()
            || self.remote.inflight.is_some()
            || self.shortcut_check.is_some()
            || blocked(self.status.state)
            || !self.authority.is_active();
        let conflict = self.authority.current_owner();
        let state = match mutation {
            _ if !self.shell.allows(client) => RequestState::Refused(InputUnavailable),
            LegacySubmit { .. } if blocked(self.status.state) => {
                legacy_rejection(crate::host::Rejection::Blocked(self.status.state))
            }
            LegacySubmit { .. } if conflict.is_some() => {
                legacy_rejection(crate::host::Rejection::Busy(conflict.unwrap()))
            }
            Act(ActRequest {
                action: ExternalAction::Hold(spec),
                ..
            }) if !spec.authorized(self.remote.registry.max_hold_ms()) => {
                RequestState::Refused(InputUnavailable)
            }
            Release(step) => {
                if self
                    .holding
                    .as_ref()
                    .or(self.attempt.as_ref())
                    .is_some_and(|a| a.hold.is_some() && a.step == step)
                {
                    self.release_hold();
                    RequestState::Completed
                } else {
                    RequestState::Refused(StaleContext)
                }
            }
            _ if busy || !self.held.clear() || self.holding.is_some() => {
                RequestState::Refused(InputUnavailable)
            }
            Finish { .. } => {
                self.remote
                    .registry
                    .finish(client, id, self.hold_state(), &self.held, now)
            }
            BeginTurn if self.turn.is_none() => {
                self.begin_turn();
                let origin = self.proposal_origin();
                let state = self
                    .remote
                    .registry
                    .begin_turn(client, id, now, || Ok(origin));
                self.status.state = Running;
                let _ = self.present().await;
                state
            }
            Act(_) | Annotate(_) | LegacySubmit { .. }
                if self.turn.is_none()
                    || self.remote.active()
                    || matches!(id, RequestKey::Legacy(_)) =>
            {
                let header = |observation: ObservationRef| Envelope {
                    session_id: self.status.session_id.clone(),
                    generation_id: self.status.generation_id,
                    seq: self.status.next_seq,
                    scene_revision: self.status.scene_revision,
                    observation_id: Some(observation.observation_id.get()),
                    command_id: id.to_string(),
                };
                let (envelope, options, action) = match mutation {
                    LegacySubmit {
                        envelope,
                        update,
                        options,
                    } => (envelope, options, Ok(ExternalAction::Update(update))),
                    Act(req) => (
                        header(req.observation),
                        req.options,
                        self.resolve_act(client, req),
                    ),
                    Annotate(a) => (
                        header(a.observation),
                        SubmitOptions::default(),
                        self.client_view(client, a.observation).and_then(|_| {
                            if a.coordinates != CoordinateSpace::SourceNormalized {
                                return Err(StaleContext);
                            }
                            Ok(ExternalAction::Update(Update::SceneDelta {
                                base_revision: self.status.scene_revision,
                                changes: a.changes,
                            }))
                        }),
                    ),
                    _ => unreachable!(),
                };
                let admitted = action.and_then(|action| {
                    #[cfg(all(target_os = "linux", feature = "wayland"))]
                    if self.config.task_kind != TaskKind::Guide
                        && let Some(proof) = self.desktop.wayland_evidence()
                        && !wayland_permits(proof, &action)
                    {
                        return Err(InputUnavailable);
                    }
                    let scope = if matches!(action, ExternalAction::Workflow(_)) {
                        Some(self.workflow_scope(now)?)
                    } else {
                        None
                    };
                    let needs_grant = match &action {
                        ExternalAction::Update(update) => {
                            effect(update).requires_execution_authority()
                        }
                        _ => true,
                    };
                    let grant = if needs_grant && self.config.task_kind == TaskKind::Run {
                        Some(
                            self.authority
                                .acquire(GrantOwner::Mcp, None, now.into())
                                .map_err(|_| InputUnavailable)?,
                        )
                    } else {
                        None
                    };
                    Ok((action, scope, grant))
                });
                match admitted {
                    Err(code) => RequestState::Refused(code),
                    Ok((action, scope, grant)) => {
                        self.remote.inflight = Some(Mutation {
                            client,
                            id,
                            hold: None,
                            workflow: scope.is_some(),
                            visibility_revision: self.desktop.visibility_revision(),
                            image_generation: options
                                .return_observation
                                .then_some(self.status.generation_id),
                            checkpoints: Vec::new(),
                            refusal: None,
                            incomplete: false,
                            reply: Some(reply),
                        });
                        if grant.is_some() {
                            self.remote.transition(Executing);
                        }
                        let destination = Destination {
                            external: true,
                            grant,
                            options,
                            ..Destination::new(self.proposal_origin())
                        };
                        let update = match action {
                            ExternalAction::Workflow(workflow) => {
                                self.start_workflow(
                                    envelope,
                                    *workflow,
                                    scope.unwrap(),
                                    destination,
                                );
                                return;
                            }
                            ExternalAction::Hold(spec) => {
                                let update = spec.safety_update();
                                self.remote.inflight.as_mut().unwrap().hold = Some(spec);
                                update
                            }
                            ExternalAction::Update(update) => update,
                        };
                        self.submit(envelope, update, destination).await;
                        return;
                    }
                }
            }
            _ => RequestState::Refused(InputUnavailable),
        };
        self.remote.registry.settle(client, id, state.clone());
        let _ = reply.send(Ok(ExternalReply::Result(state)));
    }

    fn start_workflow(
        &mut self,
        envelope: Envelope,
        workflow: Workflow,
        mut scope: block::WorkflowScope,
        mut reply: Destination,
    ) {
        self.begin_turn();
        scope.deadline = scope.deadline.min(self.turn.as_ref().unwrap().deadline);
        reply.origin = self.proposal_origin();
        self.next_proposal += 1;
        let (run, first) = block::BlockRun::workflow(
            workflow,
            envelope.observation_id.unwrap(),
            self.next_proposal,
            scope,
            self.config.task_kind == TaskKind::Plan,
        );
        if let Some(rejected) = self.reject(&envelope, &first, false) {
            self.respond(reply, rejected);
            return;
        }
        self.status.next_seq += 1;
        self.block = Some(run);
        // Even a leading Wait must pass through admission.
        self.admit(first, reply);
    }

    // A non-final step normally has no image job. Keep its own frame only
    // if verification terminates the block. The cursor discards it on Continue.
    pub(super) fn prepare_block_image(&mut self) {
        let (Some(run), Some(step)) = (&self.block, &mut self.active_step) else {
            return;
        };
        if run.last_step()
            || run.checkpoint().is_some()
            || step.image_prepared
            || self
                .remote
                .inflight
                .as_ref()
                .is_some_and(|m| m.image_generation.is_none())
            || self.dialogue.is_some() && self.remote.inflight.is_none()
        {
            return;
        }
        let Some(job) = self.job.take() else { return };
        step.image_prepared = true;
        let scope = run.workflow.clone();
        self.job = Some(Box::pin(async move {
            let (work, mut completion) = job.await;
            if let Completion::Submitted(reply, _, Ok(result)) = &mut completion
                && reply.local()
                && reply.options.return_observation
                && !work.capture_failed.load(Ordering::Relaxed)
                && !work.ctx.cancellation_token.is_cancelled()
                && let Some(frame) = &work.last
                && work.attempt.as_ref().is_some_and(|attempt| {
                    let p = attempt.progress.lock().unwrap();
                    p.dispatch == DispatchDisposition::Dispatched
                        && p.refusal.is_none()
                        && p.evidence.dispatched_against.is_some_and(|source| {
                            source.observation_id.get() != frame.observation_id
                        })
                })
                && match result {
                    ResultMsg::Verified(ev) => {
                        ev.observation_id == frame.observation_id
                            && !matches!(ev.verdict, Verdict::Confirmed { .. })
                    }
                    ResultMsg::AppliedUnverified { receipt, .. } => {
                        frame.captured_at >= receipt.completed_at
                    }
                    _ => false,
                }
            {
                if !reply.external {
                    reply.post_frame = Some(Box::new(frame.clone()));
                } else {
                    let image = if let Some(scope) = scope {
                        if scope.check_frame(work.desktop.as_ref(), frame).is_ok() {
                            crate::host::local::workflow_observation(
                                frame.clone(),
                                scope.deadline,
                                work.ctx.cancellation_token.clone(),
                            )
                            .await
                        } else {
                            None
                        }
                    } else {
                        crate::host::local::inline_observation(frame.clone(), Default::default())
                            .await
                    };
                    reply.inline = image.map(Box::new);
                }
            }
            (work, completion)
        }));
    }

    pub(super) fn external_result(
        &mut self,
        result: Result<ResultMsg, ControlError>,
        observation: Option<crate::host::HostObservation>,
    ) {
        let Some(mut m) = self.remote.inflight.take() else {
            return;
        };
        let isolated = self.resume_gate == ResumeGate::HandoffPending;
        let revoked = m.workflow
            && (self.desktop.binding() != self.binding
                || (m.reply.is_some()
                    && (!self.authority.is_active() || self.token.is_cancelled()))
                || matches!(
                    m.refusal,
                    Some(
                        RefusalCode::SurfaceRevoked
                            | RefusalCode::PolicyDenied
                            | RefusalCode::ProtectedEntry
                    )
                ));
        let discard_images = isolated
            || m.visibility_revision != self.refresh_visibility()
            || revoked
            || self.protected_input
            || matches!(
                self.resume_gate,
                ResumeGate::HandoffPending | ResumeGate::HandoffReady
            )
            || self.desktop.binding() != self.binding
            || !self.authority.is_active()
            || self.token.is_cancelled()
            || blocked(self.status.state)
            || m.image_generation
                .is_some_and(|g| g != self.status.generation_id)
            || matches!(
                m.refusal,
                Some(
                    RefusalCode::SurfaceRevoked
                        | RefusalCode::PolicyDenied
                        | RefusalCode::ProtectedEntry
                )
            );
        let erase_protected = isolated || matches!(m.refusal, Some(RefusalCode::ProtectedEntry));
        let observation = observation.filter(|_| !discard_images && m.reply.is_some());
        // A later edge can be refused after an earlier one landed.
        let refusal = match &result {
            Ok(ResultMsg::Block(_)) if isolated => Some(RefusalCode::ProtectedEntry),
            _ if revoked => Some(m.refusal.unwrap_or(RefusalCode::SurfaceRevoked)),
            Ok(
                ResultMsg::AppliedUnverified { .. }
                | ResultMsg::Verified(Evidence {
                    verdict: Verdict::Uncertain { .. },
                    ..
                }),
            ) => None,
            _ => m.refusal,
        };
        let mut state = match (refusal, result) {
            (Some(code), Ok(ResultMsg::Block(BlockOutcome::Completed { completed_steps })))
                if discard_images =>
            {
                RequestState::Submitted(Box::new(SubmitReply {
                    review_progress: None,
                    outcome: SubmissionOutcome::Block(BlockOutcome::Aborted {
                        completed_steps,
                        planned_steps: 0,
                        state: self.status.state,
                        reason: code.label().into(),
                    }),
                    observation: None,
                    review_metadata: None,
                    observation_error: None,
                }))
            }
            (
                Some(code),
                Ok(ResultMsg::Block(BlockOutcome::Aborted {
                    completed_steps,
                    planned_steps,
                    state,
                    ..
                })),
            ) if completed_steps > 0
                || m.workflow
                || m.incomplete
                || m.reply.is_none()
                || code == RefusalCode::ConfirmationUnavailable =>
            {
                // A bare refusal would lose already executed steps. Never echo
                // free-form failure detail or a frame from the aborted block.
                RequestState::Submitted(Box::new(SubmitReply {
                    review_progress: None,
                    outcome: SubmissionOutcome::Block(BlockOutcome::Aborted {
                        completed_steps,
                        planned_steps,
                        state,
                        reason: code.label().into(),
                    }),
                    observation: None,
                    review_metadata: None,
                    observation_error: None,
                }))
            }
            (_, Err(ControlError::Blocked(state))) if matches!(m.id, RequestKey::Legacy(_)) => {
                legacy_rejection(crate::host::Rejection::Blocked(state))
            }
            (Some(code), _) => RequestState::Refused(code),
            (_, Ok(msg)) => RequestState::Submitted(Box::new(SubmitReply {
                review_progress: None,
                outcome: SubmissionOutcome::from_result(msg, None, self.status.state),
                observation: observation.filter(|frame| {
                    self.remote.post_owner
                        == Some((frame.observation_id, m.client, self.status.generation_id))
                        && self.delivered(m.client, frame.observation_id, None).is_ok()
                }),
                review_metadata: None,
                observation_error: None,
            })),
            (_, Err(_)) => RequestState::Refused(InputUnavailable),
        };
        if let RequestState::Submitted(reply) = &mut state {
            reply.check_post_image(m.image_generation.is_some() && m.reply.is_some());
            reply.set_review_metadata(self.remote.registry.client_operations(m.client), None);
        }
        if erase_protected {
            // The current caller still gets its receipt. No canonical payload survives.
            self.remote.registry.forget_protected(m.client, m.id);
        } else {
            self.remote.registry.settle(m.client, m.id, state.clone());
        }
        if let Some(tx) = m.reply.take() {
            let outgoing = match state {
                RequestState::Submitted(reply) if m.workflow && !discard_images => {
                    if !matches!(
                        reply.outcome,
                        SubmissionOutcome::Block(BlockOutcome::Completed { .. })
                    ) {
                        m.checkpoints.clear();
                    }
                    ExternalReply::Workflow {
                        reply,
                        checkpoints: std::mem::take(&mut m.checkpoints),
                    }
                }
                state => ExternalReply::Result(state),
            };
            let _ = tx.send(Ok(outgoing));
        }
        m.checkpoints.clear();
        self.remote.transition(Working);
    }

    pub(super) async fn adapter(&mut self, message: AdapterMessage) -> Result<(), ControlError> {
        let invalid = || ControlError::InvalidRequest("stale_context".into());
        let (surface, actuator) = self.desktop.external().ok_or_else(invalid)?;
        match message {
            AdapterMessage::ExternalOperator { binding, report_id } => {
                let origin = surface
                    .operator(binding, report_id)
                    .map_err(|_| invalid())?;
                if self.remote.last_report.is_some_and(|id| report_id <= id) {
                    return Err(invalid());
                }
                self.remote.last_report = Some(report_id);
                if !matches!(self.status.state, Paused | Terminated) {
                    self.intervention = Some(origin);
                    self.pause_for(PauseCause::ExternalInput).await?;
                }
            }
            AdapterMessage::Received(step) => {
                let a = self
                    .attempt
                    .as_ref()
                    .filter(|a| a.step == step && a.dispatch.get().is_some())
                    .ok_or_else(invalid)?;
                a.progress.lock().unwrap().received = Some(true);
            }
            AdapterMessage::Invalidated { binding, scene } => {
                let a = self.attempt.as_ref().ok_or_else(invalid)?;
                let active = a.dispatch.get().ok_or_else(invalid)?;
                let revision = a
                    .bound
                    .get()
                    .ok_or_else(invalid)?
                    .request()
                    .target
                    .evidence
                    .source_revision;
                let kind = surface
                    .invalidation(binding, &scene, active, revision)
                    .map_err(|_| invalid())?;
                actuator.cancel(&active.step);
                self.interrupted(kind);
                self.cancel_work();
                self.status.generation_id += 1;
                self.status.scene_revision += 1;
                self.status.observation_id = None;
                self.last = None;
                self.client_observation = None;
                self.remote.view = None;
                let origin = self.proposal_origin();
                self.turn.as_mut().unwrap().origin = origin.clone();
                self.authority.commit(origin.clone());
                if let Some(brain) = &mut self.dialogue {
                    brain.replan(origin.clone(), self.status.scene_revision);
                }
                self.remote.registry.replan(origin);
                self.drain_cancelled(false, ModelError::Cancelled.into())
                    .await?;
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux", feature = "wayland"))]
#[test]
fn wayland_host_negotiates_pointer_keyboard_and_exclusion_independently() {
    use crate::desktop::{
        Capabilities, InterventionCapability, InterventionSource, Receipt, WaylandEvidence,
    };

    struct Backend(WaylandEvidence);
    impl DesktopBackend for Backend {
        fn wayland_evidence(&self) -> Option<WaylandEvidence> {
            Some(self.0)
        }
        fn capabilities(&self) -> Capabilities {
            self.0.capabilities(true)
        }
        fn supports_hold(&self) -> bool {
            self.0.supports_hold(true)
        }
        fn observe(&self, _: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            unreachable!()
        }
        fn apply(
            &self,
            _: u64,
            _: crate::desktop::Primitive,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            unreachable!()
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            unreachable!()
        }
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            unreachable!()
        }
    }
    let negotiate = |desktop: &dyn DesktopBackend| {
        Remote::capabilities(
            Uuid::nil(),
            &ControlConfig::default(),
            desktop,
            &crate::overlay::FakeOverlay::new(),
        )
        .for_client(ClientId(Uuid::new_v4()))
    };
    for (pointer, keyboard, monitored, expected_pointer, expected_keys) in [
        (true, false, true, true, false),
        (false, true, true, false, true),
        (true, true, true, true, true),
        (true, true, false, false, false),
        (false, false, true, false, false),
    ] {
        let desktop = Backend(WaylandEvidence {
            pointer_verified: pointer,
            keyboard_verified: keyboard,
            compositor_authorized: true,
            release_verified: true,
            hold_verified: true,
            live_takeover: monitored.then_some(InterventionCapability {
                source: InterventionSource::Evdev,
                relinquishment_bound: Duration::from_millis(100),
            }),
            ..Default::default()
        });
        let caps = negotiate(&desktop);
        let gestures = caps.surface.gestures;
        assert_eq!(gestures.r#move, expected_pointer);
        assert_eq!(gestures.click, expected_pointer);
        assert_eq!(gestures.drag, expected_pointer);
        assert_eq!(gestures.scroll, expected_pointer);
        assert_eq!(gestures.hold, expected_pointer);
        assert_eq!(gestures.key, expected_keys);
        assert_eq!(gestures.text, expected_keys);
        assert_eq!(caps.text_entry, expected_keys);
        assert_eq!(caps.operations.act, expected_pointer || expected_keys);
        assert!(!caps.operations.workflow_v1);
        assert!(!caps.confirmation && !caps.preflight);
        assert!(!capture_exclusion(&desktop));
        let point = Target::Point(NormPoint { x: 0.3, y: 0.2 });
        let movement = ExternalAction::Update(Update::Ready(Action::Move {
            target: point.clone(),
        }));
        let typing = ExternalAction::Update(Update::Ready(Action::Text("a".into())));
        let block = ActionBlock::new(vec![
            ActionBlockStep::Move { target: point },
            ActionBlockStep::TypeText { text: "a".into() },
        ])
        .unwrap();
        assert_eq!(wayland_permits(desktop.0, &movement), expected_pointer);
        assert_eq!(wayland_permits(desktop.0, &typing), expected_keys);
        assert_eq!(
            wayland_permits(desktop.0, &ExternalAction::Update(Update::Block(block))),
            expected_pointer && expected_keys
        );
    }
    let exclusion = Backend(WaylandEvidence {
        clean_exclusion: true,
        ..Default::default()
    });
    assert!(capture_exclusion(&exclusion));
    assert!(!negotiate(&exclusion).operations.act);
    let native = negotiate(&crate::desktop::FakeDesktop::new());
    assert!(native.surface.gestures.click && native.surface.gestures.key && native.text_entry);
}

#[cfg(test)]
#[tokio::test]
async fn first_step_partial_or_uncertain_refusal_keeps_a_sanitized_block_receipt() {
    use crate::models::routing::{RoutingConfig, build_models};
    for dispatch in [DispatchDisposition::Partial, DispatchDisposition::Uncertain] {
        let mut owner = Owner::new(
            ControlConfig::default(),
            Arc::new(crate::desktop::FakeDesktop::new()),
            Arc::new(crate::overlay::FakeOverlay::new()),
            None,
            build_models(&RoutingConfig::default()).unwrap(),
            ControlRuntime::default(),
        );
        let (tx, rx) = oneshot::channel();
        let client = owner
            .remote
            .registry
            .register_client(Instant::now())
            .client_scope;
        owner.remote.inflight = Some(Mutation {
            checkpoints: Vec::new(),
            workflow: false,
            image_generation: None,
            visibility_revision: 0,
            client,
            id: crate::host::RequestId(1).into(),
            hold: None,
            refusal: None,
            incomplete: false,
            reply: Some(tx),
        });
        owner.begin_turn();
        let reply = Destination {
            external: true,
            ..Destination::new(owner.proposal_origin())
        };
        let block = ActionBlock::new(vec![ActionBlockStep::TypeText {
            text: "secret".into(),
        }])
        .unwrap();
        let (run, first) = block::BlockRun::start(block, None, 1, false);
        owner.block = Some(run);
        owner.open_attempt(&reply, &first);
        let a = owner.attempt.as_ref().unwrap();
        a.mark(1, dispatch);
        a.refuse(RefusalCode::ProtectedEntry);
        owner.record_policy();
        owner
            .complete(Completion::Submitted(
                reply,
                None,
                Ok(ResultMsg::AppliedUnverified {
                    receipt: Receipt {
                        observation_id: 1,
                        started_at: Instant::now(),
                        completed_at: Instant::now(),
                    },
                    reason: "sensitive detail".into(),
                }),
            ))
            .await;
        let ExternalReply::Result(RequestState::Submitted(reply)) = rx.await.unwrap().unwrap()
        else {
            panic!("lost the aborted block")
        };
        assert!(reply.observation.is_none());
        assert!(
            matches!(&reply.outcome, SubmissionOutcome::Block(BlockOutcome::Aborted {
            completed_steps: 0, planned_steps: 1, state: Paused, reason,
        }) if reason == "protected_entry"),
            "{reply:?}"
        );
    }
}

#[cfg(test)]
#[tokio::test]
async fn refusal_cannot_replace_an_uncertain_verdict() {
    use crate::models::routing::{RoutingConfig, build_models};

    let mut owner = Owner::new(
        ControlConfig::default(),
        Arc::new(crate::desktop::FakeDesktop::new()),
        Arc::new(crate::overlay::FakeOverlay::new()),
        None,
        build_models(&RoutingConfig::default()).unwrap(),
        ControlRuntime::default(),
    );
    let (tx, rx) = oneshot::channel();
    owner.remote.inflight = Some(Mutation {
        checkpoints: Vec::new(),
        workflow: false,
        image_generation: None,
        visibility_revision: 0,
        client: owner
            .remote
            .registry
            .register_client(Instant::now())
            .client_scope,
        id: crate::host::RequestId(1).into(),
        hold: None,
        refusal: Some(RefusalCode::StaleTarget),
        incomplete: false,
        reply: Some(tx),
    });
    let verdict = Verdict::Uncertain {
        reason: "Target changed".into(),
    };
    owner.external_result(
        Ok(ResultMsg::Verified(Evidence {
            observation_id: 42,
            verdict: verdict.clone(),
            elapsed: Duration::ZERO,
        })),
        None,
    );
    let ExternalReply::Result(RequestState::Submitted(reply)) = rx.await.unwrap().unwrap() else {
        panic!("lost the submitted receipt")
    };
    assert!(matches!(reply.outcome, SubmissionOutcome::Applied {
        receipt, verification: crate::host::Assessment::Evidence(actual)
    } if receipt.observation_id == 42 && actual == verdict));
}

#[cfg(test)]
#[tokio::test]
async fn registered_read_scope_and_derived_view_do_not_allocate_frames() {
    use crate::{
        desktop::FakeDesktop,
        host::DeliveredView,
        models::routing::{RoutingConfig, build_models},
    };
    let driver = Arc::new(FakeDesktop::new());
    let control = start_control(
        ControlConfig::default(),
        driver.clone(),
        Arc::new(crate::overlay::FakeOverlay::new()),
        None,
        build_models(&RoutingConfig::default()).unwrap(),
    )
    .await
    .unwrap();
    let reply = control
        .request(ExternalRequest::RegisterClient)
        .await
        .unwrap();
    let wire = serde_json::to_vec(&reply).unwrap();
    assert_eq!(
        serde_json::from_slice::<ExternalReply>(&wire).unwrap(),
        reply
    );
    let ExternalReply::Registered(caps) = reply else {
        panic!()
    };
    let client = caps.client_scope;
    let scope = control.observation_access(client).await.unwrap();
    assert_eq!(scope.binding, driver.binding());
    assert!(driver.observations().is_empty());
    let frame = control.observe(Default::default()).await.unwrap();
    let roi = Rect {
        x: 2,
        y: 3,
        width: 80,
        height: 60,
    };
    let view = DeliveredView {
        visibility_revision: 0,
        view_id: ViewId(100),
        roi,
        raster: (40, 30),
    };
    let delivered = control
        .delivered_view(client, frame.observation_id, Some(view))
        .await
        .unwrap();
    assert_eq!(delivered.source.observation_id.get(), frame.observation_id);
    assert_eq!(delivered.crop, roi);
    assert_eq!(delivered.delivered_raster, view.raster);
    assert_eq!(driver.observations().len(), 1);
    control
        .request(ExternalRequest::RetireClient { client })
        .await
        .unwrap();
    assert!(control.observation_access(client).await.is_err());
    control.stop().await.unwrap();
}

#[tokio::test]
async fn clean_controller_disconnect_releases_its_held_key() {
    use crate::host::RequestId;
    let (host, desktop) = crate::host::local::test_host().await;
    let owner = host.control();
    let connection = owner
        .connect_local(ConnectionScope::Controller)
        .await
        .unwrap();
    let client = connection.binding().registration_id;
    owner
        .request(ExternalRequest::BeginTurn {
            client,
            request_id: RequestId(1),
        })
        .await
        .unwrap();
    let ExternalReply::Image { viewport, .. } = host
        .request(ExternalRequest::Observe {
            client,
            include_image: true,
            monitor_id: None,
            roi: None,
            max_size: None,
            since_observation_id: None,
            full_desktop: false,
        })
        .await
        .unwrap()
    else {
        panic!("missing source")
    };
    let hold = host.request(ExternalRequest::Act {
        client,
        request_id: RequestId(2),
        action: ActRequest {
            observation: viewport.source,
            coordinates: Default::default(),
            options: Default::default(),
            action: ExternalAction::Hold(HoldSpec {
                duration_ms: 1000.try_into().unwrap(),
                inputs: HeldGroup::Keys {
                    keys: HeldKeys::One(["a".into()]),
                    modifier: None,
                },
            }),
        },
    });
    let disconnect = async {
        while desktop.held_keys().is_empty() {
            tokio::task::yield_now().await;
        }
        owner
            .disconnect_local(connection.binding().connection_id)
            .await;
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_millis(750), async {
        tokio::join!(hold, disconnect)
    })
    .await
    .unwrap();
    reply.unwrap();
    assert!(desktop.held_keys().is_empty());
    let status = owner.status().await.unwrap();
    assert_eq!(status.pause_cause, Some(PauseCause::ExternalInput));
    assert_eq!(status.grant_owner, None);
    owner.stop().await.unwrap();
}
