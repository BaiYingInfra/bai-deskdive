use std::time::Duration;

use super::{ExternalRequest as R, ExternalTurnState::*, RequestState::*, *};
use crate::{
    control::{Action, AppScope, Authority, ExecutionEpoch, HandoffStatus, HeldInputs},
    host::{Assessment, ExecutionReceipt, HostObservation, Plan, SubmissionOutcome},
    models::Target,
};
use serde_json::json;

fn caps() -> HostCapabilities {
    HostCapabilities {
        instance_id: uuid::Uuid::new_v4(),
        client_scope: ClientId(uuid::Uuid::nil()),
        surface: SurfaceCapabilities {
            kind: SurfaceKind::Native,
            binding_generation: 1,
            gestures: GestureSet {
                hold: true,
                ..Default::default()
            },
            max_hold_ms: 250,
            frame_formats: vec![],
            regions: vec![],
        },
        operations: HostOperations {
            observe: true,
            semantic_only: true,
            act: true,
            release: true,
            annotate: true,
            external_turn: true,
            take_command: true,
            get_result: true,
            ..Default::default()
        },
        intervention: true,
        confirmation: true,
        preflight: true,
        action_admission: true,
        text_entry: true,
        handoff: None,
    }
}

fn review() -> HandoffStatus {
    HandoffStatus {
        app_scope: AppScope::AllowlistAndDenylist,
        local_resume_required: true,
        handoff_ready: Some(false),
    }
}

#[test]
fn client_negotiation_preserves_review_when_removing_control() {
    let mut owner = caps();
    owner.surface.kind = SurfaceKind::ExternalCapture;
    let client = ClientId(uuid::Uuid::new_v4());
    for status in [None, Some(review())] {
        owner.handoff = status;
        let negotiated = owner.for_client(client);
        assert_eq!(negotiated.client_scope, client);
        assert!(!negotiated.operations.act);
        assert_eq!(negotiated.handoff, status);
    }
}

#[test]
fn secondary_status_preserves_legacy_wire_and_reports_review_separately() {
    let mut wire = json!({
        "state":"paused", "pause_cause":"physical_takeover", "active":false,
        "recording":false, "microphone_active":false, "pending_review":false
    });
    let mut status: SecondaryStatus = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(status.handoff, None);
    assert_eq!(serde_json::to_value(status).unwrap(), wire);

    status.handoff = Some(review());
    wire["review"] = json!({
        "review_policy":"unattended", "app_scope":"allowlist_and_denylist",
        "require_verified_non_protected_entry":false, "local_resume_required":true,
        "handoff_ready":false
    });
    assert_eq!(serde_json::to_value(status).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<SecondaryStatus>(wire).unwrap(),
        status
    );
}

fn setup() -> (ExternalRegistry, ClientId, Instant) {
    let now = Instant::now();
    let capabilities = caps();
    let instance_id = capabilities.instance_id;
    let mut registry = ExternalRegistry::new("s".into(), capabilities);
    let ExternalRoute::Reply(ExternalReply::Registered(c)) =
        registry.prepare(R::RegisterClient, now).unwrap()
    else {
        panic!()
    };
    assert_eq!(c.instance_id, instance_id);
    (registry, c.client_scope, now)
}

fn result(reg: &mut ExternalRegistry, req: R, now: Instant) -> RequestState {
    let ExternalRoute::Reply(ExternalReply::Result(state)) = reg.prepare(req, now).unwrap() else {
        panic!("unexpected dispatch")
    };
    state
}

fn reserve(reg: &mut ExternalRegistry, req: R, now: Instant) -> CanonicalMutation {
    let ExternalRoute::Reserved { mutation, .. } = reg.prepare(req, now).unwrap() else {
        panic!("expected a new reservation")
    };
    mutation
}

fn begin(reg: &mut ExternalRegistry, client: ClientId, now: Instant) {
    let request_id = RequestId(1);
    let req = R::BeginTurn { client, request_id };
    reserve(reg, req.clone(), now);
    assert_eq!(result(reg, req.clone(), now), Pending);
    let origin = origin();
    let state = reg.begin_turn(client, request_id, now, || Ok(origin.clone()));
    assert_eq!(state, Begun(origin));
    assert_eq!(result(reg, req, now), state);
    assert_eq!(
        reg.begin_turn(client, request_id, now, || panic!("duplicate allocation")),
        state
    );
}

fn origin() -> ProposalOrigin {
    ProposalOrigin {
        session_id: "s".into(),
        epoch: ExecutionEpoch(1),
        generation_id: 2,
        turn_id: 8,
    }
}

#[test]
fn only_the_registered_shell_reuses_the_owner_turn() {
    let (mut reg, client, now) = setup();
    let other = reg.register_client(now).client_scope;
    assert!(
        reg.bind_shell(ClientId(uuid::Uuid::nil()), origin(), now)
            .is_err()
    );
    let mut stale = origin();
    stale.session_id = "previous".into();
    assert!(reg.bind_shell(client, stale, now).is_err());
    assert!(reg.turn().is_none());
    let bound = reg.bind_shell(client, origin(), now).unwrap();
    assert_eq!(bound.client_scope, client);
    assert!(reg.bind_shell(other, origin(), now).is_err());
    let begin = |client, n| R::BeginTurn {
        client,
        request_id: RequestId(n),
    };
    assert_eq!(result(&mut reg, begin(client, 1), now), Begun(origin()));
    reg.transition(client, 8, Working, Executing, now).unwrap();
    for n in [1, 2] {
        assert_eq!(result(&mut reg, begin(client, n), now), Begun(origin()));
    }
    assert_eq!(reg.turn().unwrap().state, Executing);
    assert_eq!(
        result(&mut reg, begin(other, 1), now),
        Refused(RefusalCode::InputUnavailable)
    );
    assert!(
        reg.handoff(CommandDestination::External(client), "private".into())
            .is_err()
    );
    assert_eq!(
        result(&mut reg, legacy(other, Update::Ready(Action::Clear)), now),
        Refused(RefusalCode::StaleContext)
    );
}

#[test]
fn shell_finish_is_idempotent_and_closes_every_mutation_path() {
    let (mut reg, client, now) = setup();
    reg.bind_shell(client, origin(), now).unwrap();
    let finish = |id, turn_id| R::Finish {
        client,
        request_id: RequestId(id),
        turn_id,
    };
    let held = HeldInputs::default();
    reg.transition(client, 8, Working, Executing, now).unwrap();
    reserve(&mut reg, finish(1, 8), now);
    assert_eq!(
        reg.finish(
            client,
            RequestId(1),
            crate::control::HoldState::Free,
            &held,
            now
        ),
        Refused(RefusalCode::InputUnavailable)
    );
    reg.transition(client, 8, Executing, Working, now).unwrap();
    reserve(&mut reg, finish(2, 8), now);
    assert_eq!(
        reg.finish(
            client,
            RequestId(2),
            crate::control::HoldState::Free,
            &held,
            now
        ),
        Completed
    );
    for id in [2, 3] {
        assert_eq!(result(&mut reg, finish(id, 8), now), Completed);
    }
    for request in [
        finish(4, 999),
        act(client, 5, Action::Clear),
        legacy(client, Update::Ready(Action::Clear)),
        R::Annotate {
            client,
            request_id: RequestId(6),
            annotation: AnnotationRequest {
                observation: observation(),
                changes: vec![],
                coordinates: Default::default(),
            },
        },
        R::BeginTurn {
            client,
            request_id: RequestId(7),
        },
    ] {
        assert_eq!(
            result(&mut reg, request, now),
            Refused(RefusalCode::StaleContext)
        );
    }
    assert_eq!(reg.turn().unwrap().state, Finished);
}

#[test]
fn retired_shell_keeps_landed_and_late_receipts_without_images_or_new_work() {
    let (mut reg, client, now) = setup();
    let caps = reg.bind_shell(client, origin(), now).unwrap();
    let ExternalRoute::Reply(ExternalReply::Registered(refreshed)) =
        reg.prepare(R::Capabilities { client }, now).unwrap()
    else {
        panic!("expected capabilities for the same client")
    };
    assert_eq!(refreshed, caps);
    reserve(&mut reg, act(client, 1, Action::Clear), now);
    reg.settle(client, RequestId(1), applied(32));
    reserve(&mut reg, act(client, 2, Action::Clear), now);
    reg.retire_client(client);
    reg.retire_client(client);
    assert!(reg.prepare(R::Capabilities { client }, now).is_err());
    assert!(reg.prepare(act(client, 3, Action::Clear), now).is_err());
    assert_eq!(reg.turn().unwrap().state, Cancelled);
    let lookup = |client, id| R::GetResult {
        client,
        request_id: RequestId(id),
    };
    let unavailable = Refused(RefusalCode::ResultUnavailable);
    assert_eq!(result(&mut reg, lookup(client, 2), now), unavailable);
    reg.settle(client, RequestId(2), applied(32));
    let other = reg.register_client(now).client_scope;
    for id in [1, 2] {
        assert_eq!(result(&mut reg, lookup(client, id), now), applied(0));
        assert_eq!(result(&mut reg, lookup(other, id), now), unavailable);
    }
}

#[test]
fn capability_refresh_renews_only_the_original_live_registration() {
    let (mut reg, client, now) = setup();
    let ttl = Duration::from_secs(10);
    let refreshed = now + Duration::from_secs(9);
    for at in [now, refreshed] {
        let ExternalRoute::Reply(ExternalReply::Registered(caps)) =
            reg.prepare(R::Capabilities { client }, at).unwrap()
        else {
            panic!("expected current capabilities")
        };
        assert_eq!(caps.client_scope, client);
    }
    assert!(reg.expire_inactive(now + ttl, ttl).is_empty());
    assert_eq!(reg.expire_inactive(refreshed + ttl, ttl), vec![client]);
    assert!(
        reg.prepare(R::Capabilities { client }, refreshed + ttl)
            .is_err()
    );
    assert!(reg.next_expiry(ttl).is_none());
}

#[test]
fn finish_requires_idle_turn_and_reconciled_inputs() {
    use crate::control::{
        HeldInputState::*,
        HoldState::{Free, Released, Releasing},
    };
    let (mut reg, client, now) = setup();
    begin(&mut reg, client, now);
    let finish = |reg: &mut ExternalRegistry, n, hold, state| {
        let request_id = RequestId(n);
        reserve(
            reg,
            R::Finish {
                client,
                request_id,
                turn_id: 8,
            },
            now,
        );
        let held = HeldInputs {
            state,
            keys: vec![],
            buttons: vec![],
            modifiers: vec![],
            unresolved: vec![],
        };
        reg.finish(client, request_id, hold, &held, now)
    };
    let busy = Refused(RefusalCode::InputUnavailable);
    reg.transition(client, 8, Working, Executing, now).unwrap();
    assert_eq!(finish(&mut reg, 2, Free, Known), busy);
    let review = Reviewing(ReviewId(4));
    reg.transition(client, 8, Executing, review, now).unwrap();
    assert_eq!(finish(&mut reg, 3, Free, Known), busy);
    assert!(
        reg.transition(client, 8, Reviewing(ReviewId(3)), Working, now)
            .is_err()
    );
    reg.transition(client, 8, review, Working, now).unwrap();
    assert_eq!(finish(&mut reg, 4, Releasing, Known), busy);
    assert_eq!(finish(&mut reg, 5, Free, ReleasePending), busy);
    assert_eq!(finish(&mut reg, 6, Free, Unknown), busy);
    assert_eq!(finish(&mut reg, 7, Released, Known), Completed);
    assert_eq!(reg.turn().unwrap().state, Finished);
    assert!(reg.transition(client, 8, Finished, Executing, now).is_err());
}

#[test]
fn expiry_cancels_coordination_while_paused_and_retires_the_registration() {
    let (mut reg, client, now) = setup();
    let mut authority = Authority::new();
    begin(&mut reg, client, now);
    assert!(authority.current_owner().is_none());
    authority.revoke();
    let timeout = Duration::from_secs(10);
    reg.expire_inactive(now + timeout, timeout);
    let turn = reg.turn().unwrap();
    assert_eq!(turn.state, Cancelled);
    assert!(!authority.is_active());
    assert!(!authority.permits(&turn.origin));
    assert_eq!(
        reg.get_result(client, RequestId(1)),
        Refused(RefusalCode::ResultUnavailable)
    );
    assert!(
        reg.prepare(
            R::BeginTurn {
                client,
                request_id: RequestId(2)
            },
            now + timeout
        )
        .is_err()
    );
}

#[test]
fn priority_release_is_bound_to_the_registered_client_and_turn() {
    let (mut reg, client, now) = setup();
    let other = reg.register_client(now).client_scope;
    begin(&mut reg, client, now);
    reg.transition(client, 8, Working, Executing, now).unwrap();
    let step = StepRef {
        origin: reg.turn().unwrap().origin.clone(),
        proposal_id: 1,
        step_index: 0,
    };
    let release = |client| R::Release {
        client,
        request_id: RequestId(2),
        step: step.clone(),
    };
    assert_eq!(
        result(&mut reg, release(other), now),
        Refused(RefusalCode::StaleContext)
    );
    assert_eq!(
        reserve(&mut reg, release(client), now),
        CanonicalMutation::Release(step.clone())
    );
    assert_eq!(result(&mut reg, release(client), now), Pending);
    assert_eq!(reg.turn().unwrap().state, Executing);
    let mut restarted = ExternalRegistry::new("s".into(), caps());
    assert!(restarted.prepare(release(client), now).is_err());
    assert_eq!(
        restarted.get_result(client, RequestId(2)),
        Refused(RefusalCode::ResultUnavailable)
    );
}

#[test]
fn hud_handoff_is_consumed_once_by_the_selected_recipient() {
    let (mut reg, a, now) = setup();
    let b = reg.register_client(now).client_scope;
    let take = |client, n| R::TakeCommand {
        client,
        request_id: RequestId(n),
    };
    reg.handoff(CommandDestination::External(a), "private".into())
        .unwrap();
    assert_eq!(reg.take_local_command(), None);
    assert_eq!(result(&mut reg, take(b, 1), now), Command(None));
    assert_eq!(
        result(&mut reg, take(a, 1), now),
        Command(Some("private".into()))
    );
    assert_eq!(result(&mut reg, take(a, 2), now), Command(None));
    assert_eq!(reg.get_result(b, RequestId(1)), Command(None));
    reg.handoff(CommandDestination::LocalBrain, "local".into())
        .unwrap();
    assert_eq!(result(&mut reg, take(b, 2), now), Command(None));
    assert_eq!(reg.take_local_command().as_deref(), Some("local"));
    assert!(reg.take_local_command().is_none());
    reg.handoff(CommandDestination::External(a), "discard".into())
        .unwrap();
    reg.prepare(R::RetireClient { client: a }, now).unwrap();
    assert!(reg.prepare(take(a, 3), now).is_err());
    assert_eq!(
        reg.get_result(a, RequestId(1)),
        Refused(RefusalCode::ResultUnavailable)
    );
    assert_eq!(result(&mut reg, take(b, 3), now), Command(None));
}

#[test]
fn semantic_only_checks_selectors_and_negotiation_before_routing() {
    let (mut reg, client, now) = setup();
    let semantic = json!({"observe":{"client":client, "include_image":false}});
    for (key, value) in [
        ("monitor_id", json!("display")),
        ("roi", json!({"x":0,"y":0,"width":10,"height":20})),
        ("max_size", json!([1, 2])),
        ("since_observation_id", json!("0")),
    ] {
        let mut req = semantic.clone();
        req["observe"][key] = value;
        assert!(matches!(
            reg.prepare(serde_json::from_value(req).unwrap(), now),
            Err(HostError::Invalid(_))
        ));
    }
    assert!(
        matches!(reg.prepare(serde_json::from_value(semantic.clone()).unwrap(), now),
        Ok(ExternalRoute::SemanticOnly(id)) if id == client)
    );
    let mut unsupported = caps();
    unsupported.operations.semantic_only = false;
    let mut reg = ExternalRegistry::new("s".into(), unsupported);
    let id = reg.register_client(now).client_scope;
    let req =
        serde_json::from_value(json!({"observe":{"client":id,"include_image":false}})).unwrap();
    assert!(matches!(
        reg.prepare(req, now),
        Err(HostError::Unavailable(_))
    ));
    let req = serde_json::from_value(json!({"observe":{"client":id}})).unwrap();
    assert!(matches!(
        reg.prepare(req, now),
        Ok(ExternalRoute::Forward(R::Observe {
            include_image: true,
            ..
        }))
    ));
}

#[test]
fn hold_needs_priority_release_and_external_capture_cannot_offer_control() {
    let mut c = caps();
    c.operations.release = false;
    let negotiated = c.for_client(c.client_scope);
    assert!(!negotiated.surface.gestures.hold);
    assert_eq!(negotiated.surface.max_hold_ms, 0);
    c.surface.kind = SurfaceKind::ExternalCapture;
    let negotiated = c.for_client(c.client_scope);
    assert!(!negotiated.operations.semantic_only);
    assert!(!negotiated.operations.act);
    assert!(!negotiated.action_admission);
    assert!(!negotiated.text_entry);
}

fn observation() -> ObservationRef {
    ObservationRef {
        surface_id: 1,
        observation_id: 3.try_into().unwrap(),
    }
}

fn act(client: ClientId, id: u64, action: Action) -> R {
    R::Act {
        client,
        request_id: RequestId(id),
        action: ActRequest {
            observation: observation(),
            coordinates: CoordinateSpace::default(),
            action: ExternalAction::Update(Update::Ready(action)),
            options: SubmitOptions::default(),
        },
    }
}

fn legacy(client: ClientId, update: Update) -> R {
    R::LegacySubmit {
        client,
        envelope: crate::control::Envelope {
            session_id: "s".into(),
            generation_id: 2,
            seq: 1,
            command_id: "old-client".into(),
            observation_id: None,
            scene_revision: 0,
        },
        update,
        options: SubmitOptions::default(),
    }
}

#[test]
fn legacy_actions_and_annotations_never_consume_or_retire_public_ids() {
    let (mut reg, client, now) = setup();
    let mut last = None;
    for update in [
        Update::Ready(Action::Clear),
        Update::SceneDelta {
            base_revision: 0,
            changes: vec![],
        },
    ] {
        let ExternalRoute::Reserved {
            request_id: key, ..
        } = reg.prepare(legacy(client, update), now).unwrap()
        else {
            panic!("legacy submit was not reserved")
        };
        assert!(matches!(key, RequestKey::Legacy(_)));
        assert_ne!(last, Some(key));
        last = Some(key);
        reg.settle(client, key, Refused(RefusalCode::ProtectedEntry));
    }

    let request = act(client, 1, Action::Clear);
    reserve(&mut reg, request.clone(), now);
    reg.settle(client, RequestId(1), Completed);
    let ExternalRoute::Reserved {
        request_id: key, ..
    } = reg
        .prepare(legacy(client, Update::Ready(Action::Clear)), now)
        .unwrap()
    else {
        panic!("legacy call collided with a public key")
    };
    reg.settle(client, key, Refused(RefusalCode::StaleContext));
    assert_eq!(result(&mut reg, request, now), Completed);
    assert_eq!(
        reg.get_result(client, RequestId(3)),
        Refused(RefusalCode::ResultUnavailable)
    );
    reserve(&mut reg, act(client, 2, Action::Clear), now);
}

#[test]
fn legacy_and_explicit_correlations_share_the_record_and_byte_limits() {
    let (mut reg, client, now) = setup();
    let unavailable = Refused(RefusalCode::ResultUnavailable);
    let first = act(client, 999, Action::Clear);
    reserve(&mut reg, first.clone(), now);
    reg.settle(client, RequestId(999), Completed);
    let unnumbered = legacy(client, Update::Ready(Action::Clear));
    for _ in 1..MAX_REQUEST_RECORDS {
        reserve(&mut reg, unnumbered.clone(), now);
    }
    assert_eq!(result(&mut reg, first.clone(), now), Completed);
    reserve(&mut reg, unnumbered, now);
    assert_eq!(result(&mut reg, first, now), unavailable);

    let large = Action::Text("x".repeat(MAX_REQUEST_BYTES / 2));
    let request = act(client, 1000, large.clone());
    reserve(&mut reg, request.clone(), now);
    reserve(&mut reg, legacy(client, Update::Ready(large)), now);
    assert_eq!(result(&mut reg, request, now), unavailable);
}

#[test]
fn legacy_submit_keeps_the_action_and_annotation_contracts() {
    let (mut reg, client, now) = setup();
    assert!(
        reg.prepare(legacy(client, Update::Delta("part".into())), now)
            .is_err()
    );
    let mut invalid = legacy(
        client,
        Update::SceneDelta {
            base_revision: 0,
            changes: vec![],
        },
    );
    let R::LegacySubmit { options, .. } = &mut invalid else {
        unreachable!()
    };
    options.return_observation = true;
    assert!(reg.prepare(invalid, now).is_err());
    let mut caps = caps();
    caps.operations.act = false;
    reg.set_capabilities(caps);
    assert!(
        reg.prepare(legacy(client, Update::Ready(Action::Clear)), now)
            .is_err()
    );
    reserve(
        &mut reg,
        legacy(
            client,
            Update::SceneDelta {
                base_revision: 0,
                changes: vec![],
            },
        ),
        now,
    );
}

#[test]
fn a_review_can_only_transition_to_one_terminal_result() {
    let (mut reg, client, now) = setup();
    let id = RequestId(2);
    reserve(
        &mut reg,
        act(
            client,
            2,
            Action::Key {
                chord: vec!["Enter".into()],
            },
        ),
        now,
    );
    let review = Submitted(Box::new(SubmitReply {
        outcome: SubmissionOutcome::Reviewing(ReviewId(7)),
        review_progress: None,
        observation: None,
        observation_error: None,
        review_metadata: None,
    }));
    reg.settle(client, id, review.clone());
    reg.settle(client, id, Pending);
    assert_eq!(reg.get_result(client, id), review);
    let settled = Refused(RefusalCode::StaleTarget);
    reg.settle(client, id, settled.clone());
    reg.settle(client, id, review);
    reg.settle(client, id, Completed);
    assert_eq!(reg.get_result(client, id), settled);
}

#[test]
fn exact_replay_reuses_defaults_and_typed_outcomes() {
    let (mut reg, client, now) = setup();
    let request_id = RequestId(3);
    let move_to = |x| {
        act(
            client,
            3,
            Action::Move {
                target: Target::Point(NormPoint { x, y: 0.4 }),
            },
        )
    };
    let mut wire = serde_json::to_value(move_to(-0.0)).unwrap();
    let body = wire["act"]["action"].as_object_mut().unwrap();
    body.remove("coordinates");
    body.remove("options");
    let first = serde_json::from_value(wire).unwrap();
    let canonical = reserve(&mut reg, first, now);
    let CanonicalMutation::Act(a) = canonical else {
        panic!()
    };
    let ExternalAction::Update(Update::Ready(Action::Move {
        target: Target::Point(p),
    })) = a.action
    else {
        panic!()
    };
    assert_eq!(p.x.to_bits(), 0.0_f64.to_bits());
    assert_eq!(a.observation, observation());
    assert_eq!(result(&mut reg, move_to(0.0), now), Pending);
    assert_eq!(
        result(&mut reg, move_to(f64::EPSILON), now),
        Refused(RefusalCode::IdempotencyConflict)
    );
    let reply = Submitted(Box::new(SubmitReply {
        review_progress: None,
        outcome: SubmissionOutcome::Planned(Plan {
            observation_id: Some(3),
            planned_steps: Some(1),
            label: None,
        }),
        observation: None,
        observation_error: None,
        review_metadata: None,
    }));
    reg.settle(client, request_id, reply.clone());
    assert_eq!(
        result(&mut reg, R::GetResult { client, request_id }, now),
        reply
    );
    assert_eq!(result(&mut reg, move_to(-0.0), now), reply);
    assert_eq!(
        result(
            &mut reg,
            R::GetResult {
                client,
                request_id: RequestId(50)
            },
            now
        ),
        Refused(RefusalCode::ResultUnavailable)
    );
    assert!(
        reg.prepare(
            act(
                client,
                4,
                Action::Move {
                    target: Target::Point(NormPoint {
                        x: f64::NAN,
                        y: 0.0
                    })
                }
            ),
            now
        )
        .is_err()
    );
    reserve(&mut reg, act(client, 4, Action::Clear), now);
}

#[test]
fn aliases_and_backspace_are_normalized_without_folding_literal_text() {
    let (mut reg, client, now) = setup();
    let key = |names: &[&str]| Action::Key {
        chord: names.iter().map(|s| s.to_string()).collect(),
    };
    reserve(&mut reg, act(client, 1, Action::Text("\x08".into())), now);
    for form in ["\x08", "Backspace", "backspace"] {
        assert_eq!(result(&mut reg, act(client, 1, key(&[form])), now), Pending);
    }
    reserve(&mut reg, act(client, 2, key(&["Ctrl", "DEL"])), now);
    assert_eq!(
        result(&mut reg, act(client, 2, key(&["Control", "Delete"])), now),
        Pending
    );
    reserve(&mut reg, act(client, 3, Action::Text("A".into())), now);
    assert_eq!(
        result(&mut reg, act(client, 3, Action::Text("a".into())), now),
        Refused(RefusalCode::IdempotencyConflict)
    );
}

#[test]
fn eviction_and_protection_never_reopen_old_ids() {
    let (mut reg, client, now) = setup();
    assert_eq!(MAX_REQUEST_RECORDS, 128);
    let unavailable = Refused(RefusalCode::ResultUnavailable);
    let text = |id, n| act(client, id, Action::Text("x".repeat(n)));
    for id in 1..=MAX_REQUEST_RECORDS as u64 + 1 {
        reserve(&mut reg, text(id, 1), now);
        reg.settle(client, RequestId(id), Completed);
    }
    assert_eq!(result(&mut reg, text(1, 1), now), unavailable);
    assert_eq!(reg.get_result(client, RequestId(2)), Completed);
    let id = MAX_REQUEST_RECORDS as u64 + 10;
    for i in id..=id + 1 {
        reserve(&mut reg, text(i, MAX_REQUEST_BYTES / 2), now);
        reg.settle(client, RequestId(i), Completed);
    }
    assert_eq!(reg.get_result(client, RequestId(id)), unavailable);
    assert_eq!(reg.get_result(client, RequestId(id + 1)), Completed);
    assert_eq!(result(&mut reg, text(id - 1, 1), now), unavailable);
    assert!(
        reg.prepare(text(id + 2, MAX_REQUEST_BYTES + 1), now)
            .is_err()
    );
    reserve(&mut reg, text(id + 3, 7), now);
    reg.settle(
        client,
        RequestId(id + 3),
        Refused(RefusalCode::ProtectedEntry),
    );
    assert_eq!(reg.get_result(client, RequestId(id + 3)), unavailable);
    assert_eq!(result(&mut reg, text(id + 3, 7), now), unavailable);
    reserve(&mut reg, text(id + 4, 7), now);
    reg.forget_protected(client, RequestId(id + 4));
    reg.settle(client, RequestId(id + 4), Completed);
    assert_eq!(result(&mut reg, text(id + 4, 8), now), unavailable);
    reg.forget_protected(client, RequestId(id + 5));
    assert_eq!(result(&mut reg, text(id + 5, 1), now), unavailable);
}

#[test]
fn byte_cap_counts_chord_slots_and_settled_replies() {
    let (mut reg, client, now) = setup();
    let chord = vec!["a".to_string(); MAX_REQUEST_BYTES / size_of::<String>() + 1];
    let req = act(client, 1, Action::Key { chord });
    assert!(rmp_serde::to_vec_named(&req).unwrap().len() < MAX_REQUEST_BYTES);
    assert!(matches!(reg.prepare(req, now), Err(HostError::Invalid(_))));

    let req = act(client, 2, Action::Clear);
    reserve(&mut reg, req.clone(), now);
    let reply = SubmitReply {
        review_progress: None,
        outcome: SubmissionOutcome::Planned(Plan {
            observation_id: None,
            planned_steps: None,
            label: Some("x".repeat(MAX_REQUEST_BYTES)),
        }),
        observation: None,
        observation_error: None,
        review_metadata: None,
    };
    reg.settle(client, RequestId(2), Submitted(Box::new(reply)));
    assert_eq!(
        result(&mut reg, req, now),
        Refused(RefusalCode::ResultUnavailable)
    );
}

fn applied(image_bytes: usize) -> RequestState {
    Submitted(Box::new(SubmitReply {
        outcome: SubmissionOutcome::Applied {
            receipt: ExecutionReceipt {
                observation_id: 3,
                queued_ms: 7,
                grounding_ms: None,
                execution_ms: 10,
            },
            verification: Assessment::Unavailable("interrupted".into()),
        },
        review_progress: None,
        observation: (image_bytes != 0).then(|| HostObservation {
            observation_id: 4,
            #[cfg(any(all(test, unix), target_os = "macos"))]
            ocr: None,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 320,
                height: 240,
            },
            image: vec![1; image_bytes],
            monitors: vec![],
            active_window: None,
            pointer: None,
        }),
        observation_error: None,
        review_metadata: None,
    }))
}

#[test]
fn image_pressure_preserves_receipts_without_redispatching() {
    let (mut reg, client, now) = setup();
    assert_eq!(MAX_REQUEST_BYTES, 1_048_576);
    let request = |id| act(client, id, Action::Clear);
    let image = applied(MAX_REQUEST_BYTES / 2);
    for id in 1..=2 {
        reserve(&mut reg, request(id), now);
        reg.settle(client, RequestId(id), image.clone());
        assert_eq!(reg.get_result(client, RequestId(id)), image);
    }
    assert_eq!(reg.get_result(client, RequestId(1)), applied(0));
    assert_eq!(result(&mut reg, request(1), now), applied(0));
    // A single oversized image cannot evict the receipt beside it.
    reserve(&mut reg, request(3), now);
    reg.settle(client, RequestId(3), applied(MAX_REQUEST_BYTES + 1));
    assert_eq!(result(&mut reg, request(3), now), applied(0));
    assert_eq!(reg.get_result(client, RequestId(1)), applied(0));

    // Bytes above 127 cost two bytes per ARRAY element, one per BIN byte.
    // Retention always charges the owned JPEG allocation, never either wire size.
    let mut dense = applied(786_432);
    let Submitted(reply) = &mut dense else {
        unreachable!()
    };
    reply.observation.as_mut().unwrap().image.fill(0xff);
    assert!(rmp_serde::to_vec_named(&dense).unwrap().len() > MAX_REQUEST_BYTES);
    reserve(&mut reg, request(4), now);
    reg.settle(client, RequestId(4), dense.clone());
    assert_eq!(result(&mut reg, request(4), now), dense);
}

#[test]
fn unavailable_observation_preserves_the_receipt_and_forbids_retry() {
    let Submitted(mut reply) = applied(0) else {
        unreachable!()
    };
    let receipt = reply.outcome.clone();
    reply.check_post_image(false);
    assert!(reply.observation_error.is_none());
    reply.check_post_image(true);
    let error = reply.observation_error.unwrap();
    assert!(!error.retryable);
    assert!(error.message.contains("desktop_observe"));
    assert_eq!(reply.outcome, receipt);
}

#[test]
fn earlier_checkpoint_cannot_become_an_aborted_workflows_final_image() {
    let Submitted(mut reply) = applied(100) else {
        unreachable!()
    };
    reply.outcome = SubmissionOutcome::Block(crate::control::BlockOutcome::Aborted {
        completed_steps: 1,
        planned_steps: 1,
        state: crate::control::SessionState::Running,
        reason: "stale_target".into(),
    });
    let checkpoints = vec![(1, reply.observation.clone().unwrap())];
    let mut packet = ExternalReply::Workflow { reply, checkpoints };
    packet.check_workflow_images();
    let ExternalReply::Workflow { reply, checkpoints } = packet else {
        unreachable!()
    };
    assert!(checkpoints.is_empty());
    assert!(reply.observation.is_none());
    assert!(!reply.observation_error.unwrap().retryable);
}

#[test]
fn workflow_image_limits_preserve_the_receipt() {
    use crate::control::{
        BlockOutcome,
        block::{MAX_WORKFLOW_IMAGES, MAX_WORKFLOW_JPEG_BYTES},
    };
    let packet = |count: usize, bytes: usize| {
        let Submitted(mut reply) = applied(bytes) else {
            unreachable!()
        };
        reply.outcome = SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 6 });
        let checkpoints = (1..count)
            .map(|i| {
                let mut frame = reply.observation.clone().unwrap();
                frame.observation_id += i as u64;
                (i as u8, frame)
            })
            .collect();
        if count == 0 {
            reply.observation = None;
        }
        let mut result = ExternalReply::Workflow { reply, checkpoints };
        result.check_workflow_images();
        let ExternalReply::Workflow { reply, checkpoints } = result else {
            unreachable!()
        };
        assert!(matches!(
            reply.outcome,
            SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 6 })
        ));
        checkpoints.len() + usize::from(reply.observation.is_some())
    };
    for n in [0, 1, 4, 5] {
        assert_eq!(
            packet(n, 786432),
            if n > MAX_WORKFLOW_IMAGES { 1 } else { n }
        );
    }
    for bytes in [786431, 786432, 786433] {
        assert_eq!(
            packet(4, bytes),
            if bytes <= MAX_WORKFLOW_JPEG_BYTES {
                4
            } else {
                0
            }
        );
    }
    assert_eq!(MAX_WORKFLOW_IMAGES * MAX_WORKFLOW_JPEG_BYTES, 3_145_728);
    assert_eq!(
        MAX_WORKFLOW_IMAGES * base64::encoded_len(MAX_WORKFLOW_JPEG_BYTES, true).unwrap(),
        4_194_304
    );
}

#[test]
fn workflow_and_extended_post_negotiate_independently_on_v2() {
    for workflow_v1 in [false, true] {
        for desktop_post_v1 in [false, true] {
            let (mut reg, client, now) = setup();
            let mut advertised = caps();
            advertised.operations.workflow_v1 = workflow_v1;
            advertised.operations.desktop_post_v1 = desktop_post_v1;
            let wire = json!(advertised.operations);
            assert_eq!(wire.get("workflow_v1").is_some(), workflow_v1);
            assert_eq!(wire.get("desktop_post_v1").is_some(), desktop_post_v1);
            assert_eq!(
                serde_json::from_value::<HostOperations>(wire).unwrap(),
                advertised.operations
            );
            reg.set_capabilities(advertised);
            for (i, (workflow, post)) in [(true, false), (true, true), (false, true)]
                .into_iter()
                .enumerate()
            {
                let mut request = act(client, i as u64 + 1, Action::Text("a".into()));
                let R::Act { action, .. } = &mut request else {
                    unreachable!()
                };
                action.options.return_observation = post;
                if workflow {
                    action.action = ExternalAction::Workflow(Box::new(crate::control::Workflow {
                        steps: vec![crate::control::WorkflowStep::TypeText { text: "a".into() }],
                        checkpoints: vec![],
                    }));
                }
                assert_eq!(
                    reg.prepare(request, now).is_ok(),
                    (!workflow || workflow_v1) && (!post || desktop_post_v1)
                );
            }
        }
    }
}
