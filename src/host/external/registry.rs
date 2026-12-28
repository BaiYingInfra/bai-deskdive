use std::{collections::HashMap, time::Duration};

use super::{requests::Requests, *};
use crate::control::{HeldInputState, HeldInputs, HoldState};

/// Only Reserved is a new correlated operation. Owner still performs admission.
pub enum ExternalRoute {
    Reply(ExternalReply),
    Reserved {
        client: ClientId,
        request_id: RequestKey,
        applicable_turn: Option<u64>,
        mutation: CanonicalMutation,
    },
    SemanticOnly(ClientId),
    Forward(ExternalRequest),
}

fn result(state: RequestState) -> ExternalRoute {
    ExternalRoute::Reply(ExternalReply::Result(state))
}

struct Registration {
    last_activity: Instant,
    watermark: Option<RequestId>,
    legacy_ordinal: u64,
}

/// One per daemon instance and Session. Request connection lifetimes never
/// enter this table. Replace it on Session reset, including the result history.
pub struct ExternalRegistry {
    session_id: String,
    capabilities: HostCapabilities,
    clients: HashMap<ClientId, Registration>,
    turn: Option<ExternalTurn>,
    shell_client: Option<ClientId>,
    command: Option<(CommandDestination, String)>,
    requests: Requests,
}

impl ExternalRegistry {
    pub fn new(session_id: String, capabilities: HostCapabilities) -> Self {
        Self {
            session_id,
            capabilities: capabilities.for_client(capabilities.client_scope),
            clients: HashMap::new(),
            turn: None,
            shell_client: None,
            command: None,
            requests: Requests::default(),
        }
    }

    pub(crate) fn refresh_visibility(&mut self, revision: u64) -> bool {
        let previous = self
            .capabilities
            .operations
            .visibility_revision
            .replace(revision);
        if previous == Some(revision) {
            return false;
        }
        self.requests.discard_images();
        true
    }

    pub(crate) fn set_capabilities(&mut self, capabilities: HostCapabilities) {
        self.capabilities = capabilities.for_client(capabilities.client_scope);
    }

    pub(crate) fn max_hold_ms(&self) -> u16 {
        self.capabilities.surface.max_hold_ms
    }

    pub(crate) fn next_expiry(&self, timeout: Duration) -> Option<Instant> {
        self.clients
            .values()
            .map(|c| c.last_activity)
            .min()
            .map(|at| at + timeout)
    }

    pub fn register_client(&mut self, now: Instant) -> HostCapabilities {
        let client = ClientId(uuid::Uuid::new_v4());
        self.clients.insert(
            client,
            Registration {
                last_activity: now,
                watermark: None,
                legacy_ordinal: 0,
            },
        );
        self.client_capabilities(client)
    }

    fn client_capabilities(&self, client: ClientId) -> HostCapabilities {
        let mut caps = self.capabilities.for_client(client);
        if self.shell_client == Some(client) {
            caps.operations.take_command = false;
            caps.operations.companion = false;
        }
        caps
    }

    pub(crate) fn client_operations(&self, client: ClientId) -> HostOperations {
        self.client_capabilities(client).operations
    }

    /// Owner verifies the live run and controller before binding its committed Turn.
    pub fn bind_shell(
        &mut self,
        client: ClientId,
        origin: ProposalOrigin,
        now: Instant,
    ) -> Result<HostCapabilities, HostError> {
        if self.shell_client.is_some()
            || self.turn.as_ref().is_some_and(ExternalTurn::active)
            || self.capabilities.surface.kind != SurfaceKind::Native
            || !self.capabilities.operations.external_turn
            || origin.session_id != self.session_id
        {
            return Err(HostError::Unavailable("shell binding unavailable".into()));
        }
        self.touch(client, now)?;
        self.shell_client = Some(client);
        self.open_turn(client, origin, now);
        Ok(self.client_capabilities(client))
    }

    fn open_turn(&mut self, client: ClientId, origin: ProposalOrigin, now: Instant) {
        self.turn = Some(ExternalTurn {
            id: origin.turn_id,
            client,
            origin,
            state: ExternalTurnState::Working,
            last_activity: now,
        });
    }

    pub fn retire_client(&mut self, client: ClientId) {
        if self.clients.remove(&client).is_none() {
            return;
        }
        let shell = self.shell_client.take_if(|id| *id == client).is_some();
        self.requests.retire_client(client, shell);
        if matches!(&self.command, Some((CommandDestination::External(id), _)) if *id == client) {
            self.command = None;
        }
        if let Some(turn) = &mut self.turn
            && turn.client == client
            && turn.active()
        {
            turn.state = ExternalTurnState::Cancelled;
        }
    }

    /// Only discard coordination. Session pause and release belong to Owner.
    pub fn expire_inactive(&mut self, now: Instant, timeout: Duration) -> Vec<ClientId> {
        let expired: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| now.duration_since(c.last_activity) >= timeout)
            .map(|(&id, _)| id)
            .collect();
        for &client in &expired {
            self.retire_client(client);
        }
        expired
    }

    pub(crate) fn replan(&mut self, origin: ProposalOrigin) {
        if let Some(turn) = self
            .turn
            .as_mut()
            .filter(|t| t.active() && t.id == origin.turn_id)
        {
            turn.origin = origin;
            turn.state = ExternalTurnState::Working;
        }
    }

    pub fn turn(&self) -> Option<&ExternalTurn> {
        self.turn.as_ref()
    }

    fn touch(&mut self, client: ClientId, now: Instant) -> Result<(), HostError> {
        let registration = self
            .clients
            .get_mut(&client)
            .ok_or_else(|| HostError::Unavailable("client registration expired".into()))?;
        registration.last_activity = now;
        if let Some(turn) = &mut self.turn
            && turn.client == client
            && turn.active()
        {
            turn.last_activity = now;
        }
        Ok(())
    }

    pub(crate) fn authorize_read(
        &mut self,
        client: ClientId,
        now: Instant,
    ) -> Result<(), HostError> {
        if !self.capabilities.operations.observe {
            return Err(HostError::Unavailable("observation unavailable".into()));
        }
        self.touch(client, now)
    }

    /// One outstanding handoff. Never overwrite or reroute an unread command.
    pub fn handoff(
        &mut self,
        destination: CommandDestination,
        text: String,
    ) -> Result<(), HostError> {
        if self.command.is_some() {
            return Err(HostError::Unavailable("command pending".into()));
        }
        if let CommandDestination::External(client) = destination
            && (!self.capabilities.operations.take_command
                || !self.clients.contains_key(&client)
                || self.shell_client == Some(client))
        {
            return Err(HostError::Unavailable(
                "command destination unavailable".into(),
            ));
        }
        self.command = Some((destination, text));
        Ok(())
    }

    fn take(&mut self, destination: CommandDestination) -> Option<String> {
        self.command
            .take_if(|(target, _)| *target == destination)
            .map(|(_, text)| text)
    }

    pub fn take_local_command(&mut self) -> Option<String> {
        self.take(CommandDestination::LocalBrain)
    }

    pub fn get_result(&self, client: ClientId, id: RequestId) -> RequestState {
        self.requests
            .get_result(client, id)
            .unwrap_or(RequestState::Refused(RefusalCode::ResultUnavailable))
    }

    pub fn settle(&mut self, client: ClientId, id: impl Into<RequestKey>, state: RequestState) {
        if state == RequestState::Refused(RefusalCode::ProtectedEntry) {
            self.forget_protected(client, id);
        } else {
            self.requests.settle(client, id.into(), state);
        }
    }

    /// May also be called before reservation if protection is already known.
    pub fn forget_protected(&mut self, client: ClientId, key: impl Into<RequestKey>) {
        let key = key.into();
        if let RequestKey::Explicit(id) = key
            && let Some(reg) = self.clients.get_mut(&client)
            && reg.watermark.is_none_or(|last| last.0 < id.0)
        {
            reg.watermark = Some(id);
        }
        self.requests.forget(client, key);
    }

    /// Called by the serialized Owner before starting any capture, traversal,
    /// command consumption or effect. GetResult never reserves or advances IDs.
    pub fn prepare(
        &mut self,
        request: ExternalRequest,
        now: Instant,
    ) -> Result<ExternalRoute, HostError> {
        use CanonicalMutation as M;
        use ExternalRequest as R;
        let ops = self.capabilities.operations;
        request.validate_selectors()?;
        if let Some((_, workflow, post)) = request.required_extensions()
            && ((workflow && !ops.workflow_v1) || (post && !ops.desktop_post_v1))
        {
            return Err(HostError::Unavailable(
                "Requested desktop operation unavailable".into(),
            ));
        }
        let unavailable = || HostError::Unavailable("external operation unavailable".into());
        let (client, id, mutation, enabled) = match request {
            R::RegisterClient => {
                return Ok(ExternalRoute::Reply(ExternalReply::Registered(
                    self.register_client(now),
                )));
            }
            R::Capabilities { client } => {
                self.touch(client, now)?;
                return Ok(ExternalRoute::Reply(ExternalReply::Registered(
                    self.client_capabilities(client),
                )));
            }
            R::RetireClient { client } => {
                self.retire_client(client);
                return Ok(ExternalRoute::Reply(ExternalReply::Acknowledged));
            }
            R::GetResult { client, request_id } => {
                if !ops.get_result {
                    return Err(unavailable());
                }
                if self.clients.contains_key(&client) {
                    self.touch(client, now)?;
                }
                return Ok(result(self.get_result(client, request_id)));
            }
            R::Observe {
                client,
                include_image,
                ..
            } => {
                if !include_image && !ops.semantic_only {
                    return Err(unavailable());
                }
                self.authorize_read(client, now)?;
                return Ok(if include_image {
                    ExternalRoute::Forward(request)
                } else {
                    ExternalRoute::SemanticOnly(client)
                });
            }
            R::Crop { client, .. } if ops.crop => return self.forward(client, request, now),
            R::Wait { client, .. } if ops.wait => return self.forward(client, request, now),
            R::Verify { client, .. } if ops.verify => return self.forward(client, request, now),
            R::Companion { client, .. } if ops.companion && self.shell_client != Some(client) => {
                return self.forward(client, request, now);
            }
            R::ReadSessionEvents { client, .. } if ops.read_session_events => {
                return self.forward(client, request, now);
            }
            R::BeginTurn { client, request_id } => {
                (client, Some(request_id), M::BeginTurn, ops.external_turn)
            }
            R::TakeCommand { client, request_id } => (
                client,
                Some(request_id),
                M::TakeCommand,
                ops.take_command && self.shell_client != Some(client),
            ),
            R::Act {
                client,
                request_id,
                action,
            } => (client, Some(request_id), M::Act(action), ops.act),
            R::LegacySubmit {
                client,
                envelope,
                update,
                options,
            } => {
                let enabled = if matches!(update, Update::SceneDelta { .. }) {
                    ops.annotate
                } else {
                    ops.act
                };
                (
                    client,
                    None,
                    M::LegacySubmit {
                        envelope,
                        update,
                        options,
                    },
                    enabled,
                )
            }
            R::Annotate {
                client,
                request_id,
                annotation,
            } => (
                client,
                Some(request_id),
                M::Annotate(annotation),
                ops.annotate,
            ),
            R::Release {
                client,
                request_id,
                step,
            } => (client, Some(request_id), M::Release(step), ops.release),
            R::Finish {
                client,
                request_id,
                turn_id,
            } => (
                client,
                Some(request_id),
                M::Finish { turn_id },
                ops.external_turn,
            ),
            _ => return Err(unavailable()),
        };
        if !enabled {
            return Err(unavailable());
        }
        self.reserve(client, id, mutation, now)
    }

    fn reserve(
        &mut self,
        client: ClientId,
        id: Option<RequestId>,
        mutation: CanonicalMutation,
        now: Instant,
    ) -> Result<ExternalRoute, HostError> {
        use CanonicalMutation as M;
        self.touch(client, now)?;
        let mutation = mutation.normalized()?;
        // Shell Finish closes callbacks while Owner still owns the Turn. Keep
        // its identity for receipt lookups until the controller is retired.
        let current = self
            .turn
            .as_ref()
            .filter(|t| t.active() || self.shell_client.is_some());
        let turn = match &mutation {
            M::BeginTurn | M::TakeCommand => None,
            M::Finish { turn_id } => Some(*turn_id),
            M::Release(step) => Some(step.origin.turn_id),
            M::Act(_) | M::Annotate(_) | M::LegacySubmit { .. } => {
                current.filter(|t| t.client == client).map(|t| t.id)
            }
        };
        let registration = self.clients.get_mut(&client).unwrap();
        let id = match id {
            Some(id) => RequestKey::Explicit(id),
            None => {
                registration.legacy_ordinal = registration
                    .legacy_ordinal
                    .checked_add(1)
                    .ok_or_else(|| HostError::Unavailable("legacy request IDs exhausted".into()))?;
                RequestKey::Legacy(registration.legacy_ordinal)
            }
        };
        if let Some(state) =
            self.requests
                .reserve(client, &mut registration.watermark, turn, id, &mutation)?
        {
            return Ok(result(state));
        }
        let state = match (&mutation, current) {
            (M::Finish { turn_id }, Some(t))
                if t.client == client
                    && t.id == *turn_id
                    && t.state == ExternalTurnState::Finished =>
            {
                RequestState::Completed
            }
            (_, Some(t)) if t.client == client && !t.active() => {
                RequestState::Refused(RefusalCode::StaleContext)
            }
            (M::TakeCommand, _) => {
                RequestState::Command(self.take(CommandDestination::External(client)))
            }
            (M::BeginTurn, Some(t)) if self.shell_client == Some(client) => {
                RequestState::Begun(t.origin.clone())
            }
            (M::BeginTurn, Some(_)) => RequestState::Refused(RefusalCode::InputUnavailable),
            (M::Release(step), current)
                if step.origin.session_id != self.session_id
                    || !current
                        .is_some_and(|t| t.client == client && t.id == step.origin.turn_id) =>
            {
                RequestState::Refused(RefusalCode::StaleContext)
            }
            (M::Act(_) | M::Annotate(_) | M::LegacySubmit { .. } | M::Finish { .. }, Some(t))
                if t.client != client =>
            {
                RequestState::Refused(RefusalCode::StaleContext)
            }
            _ => {
                return Ok(ExternalRoute::Reserved {
                    client,
                    request_id: id,
                    applicable_turn: turn,
                    mutation,
                });
            }
        };
        self.settle(client, id, state.clone());
        Ok(result(state))
    }

    fn forward(
        &mut self,
        client: ClientId,
        request: ExternalRequest,
        now: Instant,
    ) -> Result<ExternalRoute, HostError> {
        self.touch(client, now)?;
        Ok(ExternalRoute::Forward(request))
    }

    /// Allocate only after BeginTurn has been reserved, never for a replay.
    pub fn begin_turn(
        &mut self,
        client: ClientId,
        id: impl Into<RequestKey>,
        now: Instant,
        allocate: impl FnOnce() -> Result<ProposalOrigin, RefusalCode>,
    ) -> RequestState {
        let id = id.into();
        let Some(record) = self.requests.find(client, id) else {
            return RequestState::Refused(RefusalCode::ResultUnavailable);
        };
        if record.canonical != Some(CanonicalMutation::BeginTurn) {
            return RequestState::Refused(RefusalCode::IdempotencyConflict);
        }
        if record.state != RequestState::Pending {
            return record.state.clone();
        }
        let state = if self.turn.as_ref().is_some_and(ExternalTurn::active) {
            RequestState::Refused(RefusalCode::InputUnavailable)
        } else {
            match allocate() {
                Ok(origin) if origin.session_id == self.session_id => {
                    self.open_turn(client, origin.clone(), now);
                    RequestState::Begun(origin)
                }
                Ok(_) => RequestState::Refused(RefusalCode::StaleContext),
                Err(code) => RequestState::Refused(code),
            }
        };
        self.settle(client, id, state.clone());
        state
    }

    /// Owner reports the phase of admitted work. Match the prior phase including
    /// the ReviewId so late decisions cannot advance a different review.
    pub fn transition(
        &mut self,
        client: ClientId,
        turn_id: u64,
        from: ExternalTurnState,
        to: ExternalTurnState,
        now: Instant,
    ) -> Result<(), RefusalCode> {
        use ExternalTurnState::*;
        let turn = self
            .turn
            .as_mut()
            .filter(|t| t.client == client && t.id == turn_id && t.state == from && t.active())
            .ok_or(RefusalCode::StaleContext)?;
        if !matches!(
            (from, to),
            (Working, Executing | Reviewing(_))
                | (Executing, Working | Reviewing(_))
                | (Reviewing(_), Working | Executing)
                | (_, Cancelled)
        ) {
            return Err(RefusalCode::StaleContext);
        }
        turn.state = to;
        turn.last_activity = now;
        self.clients.get_mut(&client).unwrap().last_activity = now;
        Ok(())
    }

    pub fn finish(
        &mut self,
        client: ClientId,
        id: impl Into<RequestKey>,
        hold: HoldState,
        held: &HeldInputs,
        now: Instant,
    ) -> RequestState {
        let id = id.into();
        let Some(record) = self.requests.find(client, id) else {
            return RequestState::Refused(RefusalCode::ResultUnavailable);
        };
        let Some(CanonicalMutation::Finish { turn_id }) = record.canonical else {
            return RequestState::Refused(RefusalCode::IdempotencyConflict);
        };
        if record.state != RequestState::Pending {
            return record.state.clone();
        }
        let state = match &mut self.turn {
            Some(turn) if turn.client == client && turn.id == turn_id && turn.active() => {
                if turn.state != ExternalTurnState::Working
                    || !matches!(hold, HoldState::Free | HoldState::Released)
                    || held.state != HeldInputState::Known
                    || !held.keys.is_empty()
                    || !held.buttons.is_empty()
                    || !held.modifiers.is_empty()
                    || !held.unresolved.is_empty()
                {
                    RequestState::Refused(RefusalCode::InputUnavailable)
                } else {
                    turn.state = ExternalTurnState::Finished;
                    turn.last_activity = now;
                    RequestState::Completed
                }
            }
            _ => RequestState::Refused(RefusalCode::StaleContext),
        };
        self.settle(client, id, state.clone());
        state
    }
}

impl ExternalTurn {
    pub fn active(&self) -> bool {
        !matches!(
            self.state,
            ExternalTurnState::Finished | ExternalTurnState::Cancelled
        )
    }
}
