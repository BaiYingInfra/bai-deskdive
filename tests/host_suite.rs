#[path = "fixtures/surface/mod.rs"]
pub mod fixtures;
#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    config::AppConfig,
    control::{
        Action, ActionBlock, ActionBlockStep, BlockOutcome, ClaimError, DesktopClaim, GrantOwner,
        RefusalCode, SessionResetOutcome, SessionState, TaskKind, Update,
    },
    daemon::{DaemonIpc, DaemonServer, IpcRequest, IpcResponse, LocalIpcClient, spawn_ipc_server},
    desktop::{CoordinateSpace, ObservationViewport, Rect},
    host::{
        ActRequest, Assessment, ClientId, ExternalAction, ExternalHost, ExternalReply,
        ExternalRequest, Host, HostCapabilities, HostError, IpcHost, LocalHost, ObserveResult,
        PostAction, Rejection, RequestId, RequestState, SubmissionOutcome, SubmitOptions,
    },
    models::Verdict,
    overlay::FakeOverlay,
    telemetry::JsonlLedger,
};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use support::{Harness, envelope};
use tokio::task::JoinHandle;

struct Fixture {
    _dir: tempfile::TempDir,
    io: Arc<Harness>,
    host: Box<dyn Host>,
    server: DaemonServer,
    listener: Option<JoinHandle<std::io::Result<()>>>,
    client: Arc<LocalIpcClient>,
}

impl Fixture {
    async fn start(remote: bool, mode: TaskKind) -> Self {
        let mut app = AppConfig::default();
        app.control.task_kind = mode;
        Self::start_with_config(remote, tempfile::tempdir().unwrap(), &app).await
    }

    async fn start_with_config(remote: bool, dir: tempfile::TempDir, app: &AppConfig) -> Self {
        let io = Arc::new(Harness::default());
        let control = io.start_with_config(app.into()).await;
        Self::with_control(remote, dir, app, io, control).await
    }

    async fn with_control(
        remote: bool,
        dir: tempfile::TempDir,
        app: &AppConfig,
        io: Arc<Harness>,
        control: deskdive::control::ControlHandle,
    ) -> Self {
        let server = DaemonServer::new(
            control.clone(),
            Arc::new(FakeOverlay::new()),
            dir.path().join("settings.toml"),
            app,
            JsonlLedger::new(dir.path().join("ledger")).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        let path = dir.path().join("run/host.sock");
        #[cfg(windows)]
        let path =
            std::path::PathBuf::from(format!(r"\\.\pipe\deskdive-test-{}", uuid::Uuid::new_v4()));
        let client = Arc::new(LocalIpcClient::new(path));
        let listener = remote.then(|| spawn_ipc_server(client.endpoint(), server.clone()).unwrap());
        let host: Box<dyn Host> = if remote {
            Box::new(IpcHost::attach(client.clone()).await.unwrap().unwrap())
        } else {
            Box::new(LocalHost::new(control))
        };
        Self {
            _dir: dir,
            io,
            server,
            listener,
            host,
            client,
        }
    }

    async fn submit(&self, update: Update) -> SubmissionOutcome {
        let header = envelope(&self.host.status().await.unwrap());
        self.host
            .submit(Some(GrantOwner::Mcp), header, update)
            .await
            .unwrap()
    }

    async fn submit_scroll(&self, options: SubmitOptions) -> deskdive::host::SubmitReply {
        self.host
            .submit_with_options(
                Some(GrantOwner::Mcp),
                envelope(&self.host.status().await.unwrap()),
                point_scroll(),
                options,
            )
            .await
            .unwrap()
    }

    async fn close(self) {
        if let Some(task) = self.listener {
            self.server.cancellation_token().cancel();
            task.await.unwrap().unwrap();
        } else {
            self.host.stop().await.unwrap();
        }
    }
}

fn type_once() -> Update {
    Update::Ready(Action::Text("once".into()))
}

fn block() -> Update {
    Update::Block(
        ActionBlock::new(vec![
            ActionBlockStep::TypeText {
                text: "first".into(),
            },
            ActionBlockStep::TypeText {
                text: "second".into(),
            },
        ])
        .unwrap(),
    )
}

async fn register(host: &dyn ExternalHost) -> HostCapabilities {
    let ExternalReply::Registered(caps) =
        host.request(ExternalRequest::RegisterClient).await.unwrap()
    else {
        panic!("expected host capabilities")
    };
    caps
}

async fn observe_view(
    host: &dyn ExternalHost,
    client: ClientId,
) -> (deskdive::host::HostObservation, ObservationViewport) {
    let ExternalReply::Image {
        result: ObserveResult::Full(image),
        viewport,
    } = host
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
        panic!("expected a full observation and viewport")
    };
    assert_eq!(image.observation_id, viewport.source.observation_id.get());
    assert_eq!(image.bounds, viewport.source_bounds);
    (image, viewport)
}

#[tokio::test]
async fn host_capabilities_negotiate_effective_operations_per_registered_client() {
    use deskdive::surface::{GestureSet, SurfaceKind, frame::FrameFormat};

    for remote in [false, true] {
        let f = Fixture::start(remote, TaskKind::Run).await;
        let external = f.host.external().unwrap();
        let caps = register(external).await;
        let other = register(external).await;
        assert_ne!(caps.client_scope, other.client_scope);
        assert_ne!(caps.instance_id, uuid::Uuid::nil());
        assert_eq!(other, caps.for_client(other.client_scope));

        let access = f
            .server
            .control()
            .observation_access(caps.client_scope)
            .await
            .unwrap();
        assert_eq!(caps.surface.kind, SurfaceKind::Native);
        assert_eq!(
            caps.surface.binding_generation,
            access.binding.reference.binding_generation
        );
        // The frozen Harness supports ordinary input but has no Hold backend.
        assert_eq!(
            caps.surface.gestures,
            GestureSet {
                r#move: true,
                click: true,
                drag: true,
                scroll: true,
                key: true,
                text: true,
                hold: false,
            }
        );
        assert_eq!(caps.surface.max_hold_ms, 0);
        assert_eq!(caps.surface.frame_formats, [FrameFormat::Jpeg]);
        assert!(caps.surface.regions.is_empty());
        assert!(caps.operations.observe && caps.operations.crop && caps.operations.annotate);
        assert!(caps.operations.act && caps.operations.release && caps.operations.get_result);
        assert!(caps.operations.external_turn);
        assert!(caps.intervention && !caps.confirmation && caps.preflight);
        assert!(caps.action_admission && caps.text_entry);
        f.server
            .control()
            .set_task_kind(TaskKind::Guide)
            .await
            .unwrap();
        assert!(!register(external).await.action_admission);
        f.server
            .control()
            .set_task_kind(TaskKind::Run)
            .await
            .unwrap();
        assert!(register(external).await.action_admission);
        let wire = serde_json::to_value(&caps).unwrap();
        assert!(wire["operations"]["semantic_only"].is_boolean());
        assert_eq!(
            serde_json::from_value::<HostCapabilities>(wire).unwrap(),
            caps
        );

        if remote {
            // A registration cannot be used with a stale endpoint nonce.
            let stale = f
                .client
                .request(IpcRequest::External(deskdive::daemon::ExternalIpcRequest {
                    nonce: uuid::Uuid::nil(),
                    request: ExternalRequest::GetResult {
                        client: caps.client_scope,
                        request_id: RequestId(1),
                    },
                }))
                .await
                .unwrap();
            assert!(matches!(
                stale,
                IpcResponse::Error { code, .. } if code == "protocol_mismatch"
            ));
        }
        assert_eq!(f.host.status().await.unwrap().grant_owner, None);
        assert_eq!(f.io.captures.load(Ordering::Relaxed), 0);
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.close().await;
    }
}

#[test]
fn earlier_v2_observations_can_omit_desktop_metadata() {
    let legacy = serde_json::json!({"observation":{
        "observation_id": 3, "bounds": {"x":0,"y":0,"width":10,"height":10}, "image":[1]
    }});
    let bytes = rmp_serde::to_vec_named(&legacy).unwrap();
    assert!(
        matches!(rmp_serde::from_slice::<IpcResponse>(&bytes).unwrap(),
        IpcResponse::Observation { monitors, active_window: None, pointer: None, .. }
            if monitors.is_empty())
    );
}

#[tokio::test]
async fn ipc_status_limits_only_legacy_replies_to_six_locales() {
    use deskdive::i18n::Locale;

    for (locale, legacy_tag) in [
        (Locale::En, "en"),
        (Locale::ZhCn, "zh-CN"),
        (Locale::Ja, "ja"),
        (Locale::Ko, "ko"),
        (Locale::Es, "es"),
        (Locale::PtBr, "pt-BR"),
        (Locale::Ru, "en"),
        (Locale::De, "en"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let config = format!("version=1\n[routing]\n[ui]\nlocale='{}'\n", locale.tag());
        std::fs::write(&path, &config).unwrap();
        let app = AppConfig::from_file(&path).unwrap();
        let f = Fixture::start_with_config(true, dir, &app).await;
        let IpcResponse::Status(legacy) = f.client.request(IpcRequest::Status).await.unwrap()
        else {
            panic!("expected legacy status")
        };
        assert_eq!(legacy.settings.locale.tag(), legacy_tag, "{locale:?}");
        let IpcResponse::Status(current) = f.client.status().await.unwrap() else {
            panic!("expected current status")
        };
        assert_eq!(current.settings.locale, locale);
        assert_eq!(*f.server.settings().borrow(), current.settings);
        assert_eq!(std::fs::read_to_string(path).unwrap(), config);
        f.close().await;
    }
}

#[tokio::test]
async fn observations_rejections_and_lifecycle_share_one_session() {
    for remote in [false, true] {
        let f = Fixture::start(remote, TaskKind::Run).await;
        let view = f.host.observe(Default::default(), None).await.unwrap();
        assert_eq!(image::load_from_memory(&view.image).unwrap().width(), 64);
        let invalid = Rect {
            x: -30,
            y: 10,
            width: 2,
            height: 1,
        };
        assert!(
            f.host
                .observe(Default::default(), Some(invalid))
                .await
                .is_err()
        );
        let state = f.host.status().await.unwrap();
        assert_eq!(state.observation_id, Some(view.observation_id));
        let mut stale = envelope(&state);
        stale.generation_id += 1;
        assert!(
            matches!(f.host.submit(None, stale, type_once()).await.unwrap(),
            SubmissionOutcome::Rejected(Rejection::Nack {current_generation, ..}) if current_generation == state.generation_id)
        );
        let control = f.server.control();
        let grant = control
            .acquire_grant(GrantOwner::Voice, None)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            f.host.submit(None, envelope(&state), type_once()).await,
            Err(HostError::Busy(GrantOwner::Voice))
        ));
        control.release_grant(grant.id).await.unwrap();
        f.host.pause().await.unwrap();
        assert!(matches!(
            f.submit(type_once()).await,
            SubmissionOutcome::Rejected(Rejection::Blocked(SessionState::Paused))
        ));
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.host.resume().await.unwrap();
        assert!(matches!(
            f.host.reset_session().await.unwrap(),
            SessionResetOutcome::Reset { .. }
        ));
        assert_ne!(f.host.status().await.unwrap().session_id, state.session_id);
        f.host.stop().await.unwrap();
        assert_eq!(
            f.host.status().await.unwrap().state,
            SessionState::Terminated
        );
        f.close().await;
    }
}

#[tokio::test]
async fn ipc_prompts_preserve_terminal_outcomes() {
    use deskdive::control::CommandOutcome;
    for (mode, expected) in [
        (TaskKind::Plan, CommandOutcome::Planned),
        (TaskKind::Run, CommandOutcome::Completed),
    ] {
        let f = Fixture::start(true, mode).await;
        let host = IpcHost::new(f.client.clone());
        let outcome = host
            .command(IpcRequest::Prompt {
                text: "scroll down".into(),
            })
            .await
            .unwrap();
        assert_eq!(outcome, Some(expected));
        f.close().await;
    }
}

#[tokio::test]
async fn ipc_prompt_preserves_applied_unverified_after_lost_capture() {
    use deskdive::{control::CommandOutcome, models::BrainEvent};
    let f = Fixture::start(true, TaskKind::Run).await;
    let host = IpcHost::new(f.client.clone());
    let prompt = host.command(IpcRequest::Prompt {
        text: "write once".into(),
    });
    let turn = async {
        while f.io.brain_inputs.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
        let brain = f.io.brains.lock().unwrap()[0].1.clone();
        f.io.fail_capture.store(true, Ordering::Relaxed);
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: envelope(&f.server.control().status().await.unwrap()),
                update: type_once(),
            })
            .unwrap();
        while f.io.brain_inputs.lock().unwrap().len() < 3 {
            tokio::task::yield_now().await;
        }
        brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(prompt, turn) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), Some(CommandOutcome::AppliedUnverified));
    assert_eq!(f.io.applied.lock().unwrap().len(), 1);
    f.close().await;
}

#[tokio::test]
async fn applied_receipts_distinguish_verification_and_lost_post_capture() {
    for remote in [false, true] {
        let f = Fixture::start(remote, TaskKind::Run).await;
        assert!(matches!(f.submit(type_once()).await,
            SubmissionOutcome::Applied { receipt, verification: Assessment::Unavailable(reason) }
                if receipt.observation_id > 0 && reason == "No confirmed target change"));
        assert!(matches!(f.submit(support::query_click("Next")).await,
            SubmissionOutcome::Applied { receipt, verification: Assessment::Evidence(Verdict::Confirmed {..}) } if receipt.observation_id > 0));
        let before = f.host.observe(Default::default(), None).await.unwrap();
        let applied = f.io.applied.lock().unwrap().len();
        f.io.fail_capture.store(true, Ordering::Relaxed);
        let outcome = f.submit(type_once()).await;
        assert!(
            matches!(&outcome, SubmissionOutcome::Applied {
            receipt, verification: Assessment::Unavailable(reason)
        } if receipt.observation_id == before.observation_id && reason.contains("Capture failed")),
            "{outcome:?}"
        );
        assert_eq!(f.io.applied.lock().unwrap().len(), applied + 1);
        f.close().await;
    }
}

#[tokio::test]
async fn mode_ceiling_distinguishes_plan_block_failure_and_real_steps() {
    for remote in [false, true] {
        let f = Fixture::start(remote, TaskKind::Guide).await;
        let caps = register(f.host.external().unwrap()).await;
        assert!(caps.operations.annotate);
        assert!(!caps.action_admission);
        assert!(matches!(
            f.submit(type_once()).await,
            SubmissionOutcome::Rejected(Rejection::Failed(_))
        ));
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.close().await;
        let f = Fixture::start(remote, TaskKind::Plan).await;
        assert!(!register(f.host.external().unwrap()).await.action_admission);
        assert!(
            matches!(f.submit(type_once()).await, SubmissionOutcome::Planned(plan) if plan.observation_id.is_some())
        );
        assert_eq!(
            f.submit(block()).await,
            SubmissionOutcome::Block(BlockOutcome::Planned { planned_steps: 2 })
        );
        assert!(f.io.applied.lock().unwrap().is_empty());
        f.close().await;
        let f = Fixture::start(remote, TaskKind::Run).await;
        assert_eq!(
            f.submit(block()).await,
            SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 2 })
        );
        assert_eq!(f.io.applied.lock().unwrap().len(), 2);
        f.close().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn only_current_status_falls_back_once_on_old_peer_errors() {
    use IpcRequest::{Pause, Status, StatusCurrent};
    use deskdive::daemon::ipc::IpcWireRequest;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let client = LocalIpcClient::new(dir.path().join("old.sock"));
    let listener = tokio::net::UnixListener::bind(client.endpoint()).unwrap();
    // Each step accepts one connection. A missing reply closes the stream.
    let exchange = async |steps: &[(IpcRequest, Option<&[u8]>)]| {
        let peer = async {
            for (expected, reply) in steps {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = vec![0; stream.read_u32().await.unwrap() as usize];
                stream.read_exact(&mut bytes).await.unwrap();
                let wire: IpcWireRequest = rmp_serde::from_slice(&bytes).unwrap();
                assert_eq!(wire.protocol_version, 2);
                assert_eq!(&wire.request, expected);
                if let Some(reply) = reply {
                    stream.write_u32(reply.len() as u32).await.unwrap();
                    stream.write_all(reply).await.unwrap();
                }
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(client.request(steps[0].0.clone()), peer)
        })
        .await
        .unwrap();
        result
    };

    let old = rmp_serde::to_vec_named(&json!({"status": {
        "session": {"state":"paused", "session_id":"old", "generation_id":1,
                    "scene_revision":0, "next_seq":1},
        "settings": {"locale":"ja"}
    }}))
    .unwrap();
    let error = |code: &str| {
        rmp_serde::to_vec_named(&json!({"error":{"code":code, "message":""}})).unwrap()
    };
    let unknown = error("unknown_variant");
    let invalid = error("invalid_data");
    for first in [None, Some(&[0xc1][..]), Some(&unknown), Some(&invalid)] {
        let reply = exchange(&[(StatusCurrent, first), (Status, Some(&old))]).await;
        let IpcResponse::Status(status) = reply.unwrap() else {
            panic!("expected legacy status")
        };
        assert_eq!(status.session.state, SessionState::Paused);
        assert_eq!(status.session.pause_cause, None);
        assert_eq!(status.settings.locale.tag(), "ja");
        assert!(matches!(
            exchange(&[(Pause, first)]).await,
            Err(_) | Ok(IpcResponse::Error { .. })
        ));
    }
    let closed = exchange(&[(StatusCurrent, None), (Status, None)]).await;
    assert_eq!(
        closed.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    let denied = exchange(&[(StatusCurrent, Some(&error("blocked")))]).await;
    assert!(matches!(denied, Ok(IpcResponse::Error { code, .. }) if code == "blocked"));
}

#[cfg(unix)]
#[tokio::test]
async fn version_one_cannot_mutate_a_live_v2_session() {
    use deskdive::daemon::ipc::IpcWireRequest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let f = Fixture::start(true, TaskKind::Run).await;
    let before = f.host.status().await.unwrap();
    let frame = rmp_serde::to_vec_named(&IpcWireRequest {
        jpeg_bin_v1: None,
        protocol_version: 1,
        request: IpcRequest::Submit {
            owner: None,
            envelope: envelope(&before),
            update: type_once(),
        },
    })
    .unwrap();
    let mut socket = tokio::net::UnixStream::connect(f.client.endpoint())
        .await
        .unwrap();
    socket.write_u32(frame.len() as u32).await.unwrap();
    socket.write_all(&frame).await.unwrap();
    let mut reply = vec![0; socket.read_u32().await.unwrap() as usize];
    socket.read_exact(&mut reply).await.unwrap();
    assert!(
        matches!(rmp_serde::from_slice::<IpcResponse>(&reply).unwrap(),
        IpcResponse::Error { code,message } if code == "protocol_mismatch" && message.contains("v2"))
    );
    assert_eq!(f.host.status().await.unwrap(), before);
    assert!(f.io.applied.lock().unwrap().is_empty());
    f.close().await;
}

#[tokio::test]
async fn timeout_leaves_execution_uncertain_without_retrying_or_starting_an_owner() {
    let f = Fixture::start(true, TaskKind::Run).await;
    let client = f
        .client
        .as_ref()
        .clone()
        .with_timeout(Duration::from_millis(100));
    let host = IpcHost::new(Arc::new(client));
    for (index, options) in [
        SubmitOptions::default(),
        SubmitOptions {
            post_action: PostAction::ClientManaged,
            return_observation: true,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let gate = f.io.actuator.lock().await;
        let header = envelope(&f.host.status().await.unwrap());
        let result = host
            .submit_with_options(Some(GrantOwner::Mcp), header, point_scroll(), options)
            .await;
        assert!(
            matches!(result, Err(HostError::Unavailable(message)) if message.contains("Outcome unknown"))
        );
        assert_eq!(
            f.host.status().await.unwrap().grant_owner,
            Some(GrantOwner::Mcp)
        );
        assert_eq!(f.io.applied.lock().unwrap().len(), index);
        drop(gate);
        tokio::time::timeout(Duration::from_secs(3), async {
            while f.host.status().await.unwrap().grant_owner.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.io.applied.lock().unwrap().len(), index + 1);
    }
    assert!(matches!(
        f.client.request(IpcRequest::Status).await.unwrap(),
        IpcResponse::Status(_)
    ));
    f.close().await;
}

#[tokio::test]
async fn concurrent_duplicate_mutations_share_one_dispatch_and_conflicts_preserve_the_result() {
    for remote in [false, true] {
        let f = Fixture::start(remote, TaskKind::Run).await;
        let external = f.host.external().unwrap();
        let client = register(external).await.client_scope;
        let begin = ExternalRequest::BeginTurn {
            client,
            request_id: RequestId(1),
        };
        let begun = external.request(begin.clone()).await.unwrap();
        let ExternalReply::Result(RequestState::Begun(origin)) = &begun else {
            panic!("expected a fresh ExternalTurn")
        };
        assert_eq!(external.request(begin).await.unwrap(), begun);
        assert_eq!(f.host.status().await.unwrap().grant_owner, None);
        let (_, viewport) = observe_view(external, client).await;
        let request_id = RequestId(2);
        let request = ExternalRequest::Act {
            client,
            request_id,
            action: ActRequest {
                observation: viewport.source,
                coordinates: CoordinateSpace::SourceNormalized,
                action: ExternalAction::Update(type_once()),
                options: SubmitOptions::default(),
            },
        };
        let mut conflict = request.clone();
        let ExternalRequest::Act { action, .. } = &mut conflict else {
            unreachable!()
        };
        action.action = ExternalAction::Update(Update::Ready(Action::Text("changed".into())));
        let lookup = ExternalRequest::GetResult { client, request_id };
        let gate = f.io.actuator.lock().await;
        let duplicate = async {
            let in_flight = loop {
                let state = external.request(lookup.clone()).await.unwrap();
                match state {
                    ExternalReply::Result(RequestState::InFlight(_)) => break state,
                    ExternalReply::Result(
                        RequestState::Pending
                        | RequestState::Refused(RefusalCode::ResultUnavailable),
                    ) => tokio::task::yield_now().await,
                    _ => panic!("expected pending dispatch, got {state:?}"),
                }
            };
            assert_eq!(
                f.host.status().await.unwrap().grant_owner,
                Some(GrantOwner::Mcp)
            );
            // The first submission cannot settle until its actuator is released.
            assert_eq!(external.request(request.clone()).await.unwrap(), in_flight);
            assert_eq!(
                external.request(conflict.clone()).await.unwrap(),
                ExternalReply::Result(RequestState::Refused(RefusalCode::IdempotencyConflict))
            );
            assert_eq!(external.request(lookup.clone()).await.unwrap(), in_flight);
            assert!(f.io.applied.lock().unwrap().is_empty());
            drop(gate);
        };
        let (first, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(external.request(request.clone()), duplicate)
        })
        .await
        .expect("a duplicate must return while the original is in flight");
        let first = first.unwrap();
        assert!(
            matches!(&first, ExternalReply::Result(RequestState::Submitted(reply))
                if matches!(reply.outcome, SubmissionOutcome::Applied { .. })),
            "{first:?}"
        );
        assert_eq!(external.request(lookup.clone()).await.unwrap(), first);
        let (_, fresh) = observe_view(external, client).await;
        assert_ne!(fresh.source, viewport.source);
        // Replay uses the original canonical observation, even after a new delivery.
        assert_eq!(external.request(request).await.unwrap(), first);
        assert_eq!(
            external.request(conflict).await.unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::IdempotencyConflict))
        );
        assert_eq!(external.request(lookup).await.unwrap(), first);
        assert_eq!(
            f.io.applied.lock().unwrap().as_slice(),
            &[(
                viewport.source.observation_id.get(),
                deskdive::desktop::Primitive::Text("once".into())
            )]
        );
        assert_eq!(f.host.status().await.unwrap().grant_owner, None);
        assert_eq!(
            external
                .request(ExternalRequest::Finish {
                    client,
                    request_id: RequestId(3),
                    turn_id: origin.turn_id,
                })
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Completed)
        );
        f.close().await;
    }
}

#[tokio::test]
async fn lost_correlated_ipc_reply_is_recovered_by_get_result_without_recapture_or_redispatch() {
    use std::sync::atomic::AtomicUsize;

    struct DropActReply {
        client: Arc<LocalIpcClient>,
        submissions: AtomicUsize,
    }
    impl DaemonIpc for DropActReply {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            Box::pin(async move {
                let act = matches!(
                    request,
                    IpcRequest::External(deskdive::daemon::ExternalIpcRequest {
                        request: ExternalRequest::Act { .. },
                        ..
                    })
                );
                let reply = self.client.request(request).await?;
                if act {
                    assert!(matches!(
                        reply,
                        IpcResponse::External(ExternalReply::Result(RequestState::Submitted(_)))
                    ));
                    self.submissions.fetch_add(1, Ordering::Relaxed);
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                Ok(reply)
            })
        }
    }

    let f = Fixture::start(true, TaskKind::Run).await;
    let peer = Arc::new(DropActReply {
        client: f.client.clone(),
        submissions: AtomicUsize::new(0),
    });
    let host = IpcHost::new(peer.clone());
    let external = host.external().unwrap();
    let client = register(external).await.client_scope;
    let (_, before) = observe_view(external, client).await;
    let request_id = RequestId(1);
    let action = ExternalRequest::Act {
        client,
        request_id,
        action: ActRequest {
            observation: before.source,
            coordinates: CoordinateSpace::SourceNormalized,
            action: ExternalAction::Update(point_scroll()),
            options: SubmitOptions {
                post_action: PostAction::Automatic,
                return_observation: true,
            },
        },
    };
    assert!(matches!(
        external.request(action.clone()).await,
        Err(HostError::Unavailable(reason)) if reason.contains("Outcome unknown")
    ));
    assert_eq!(peer.submissions.load(Ordering::Relaxed), 1);
    let lookup = ExternalRequest::GetResult { client, request_id };
    let settled = external.request(lookup.clone()).await.unwrap();
    let ExternalReply::Result(RequestState::Submitted(reply)) = &settled else {
        panic!("lost reply must retain the original outcome: {settled:?}")
    };
    let SubmissionOutcome::Applied {
        receipt,
        verification: Assessment::Evidence(Verdict::Confirmed { .. }),
    } = &reply.outcome
    else {
        panic!("expected verified application: {reply:?}")
    };
    let post = reply
        .observation
        .as_ref()
        .expect("retained inline observation");
    assert_eq!(post.observation_id, before.source.observation_id.get() + 1);
    assert_eq!(receipt.observation_id, post.observation_id);
    assert_eq!(
        f.host.status().await.unwrap().observation_id,
        Some(post.observation_id)
    );
    assert!(image::load_from_memory(&post.image).is_ok());
    // Another short-lived IPC request sees the same record, without replaying
    // the action or acquiring another image to recreate its response.
    assert_eq!(
        f.host.external().unwrap().request(lookup).await.unwrap(),
        settled
    );
    assert_eq!(
        f.host.external().unwrap().request(action).await.unwrap(),
        settled
    );
    assert_eq!(f.io.captures.load(Ordering::Relaxed), 2);
    assert_eq!(f.io.checks.lock().unwrap().len(), 1);
    assert_eq!(f.io.applied.lock().unwrap().len(), 1);
    assert_eq!(peer.submissions.load(Ordering::Relaxed), 1);
    assert_eq!(f.host.status().await.unwrap().grant_owner, None);
    f.close().await;
}

#[tokio::test]
async fn release_all_needs_no_client_registration_and_settles_an_active_hold_early() {
    use deskdive::{
        control::{HeldGroup, HeldKeys, HoldSpec, start_control},
        desktop::FakeDesktop,
        models::routing::{RoutingConfig, build_models},
    };

    for remote in [false, true] {
        let app = AppConfig::default();
        let io = Arc::new(Harness::default());
        let desktop = Arc::new(FakeDesktop::new());
        let control = start_control(
            (&app).into(),
            desktop.clone(),
            io.clone(),
            None,
            build_models(&RoutingConfig::default()).unwrap(),
        )
        .await
        .unwrap();
        let f =
            Fixture::with_control(remote, tempfile::tempdir().unwrap(), &app, io, control).await;
        let external = f.host.external().unwrap();
        let caps = register(external).await;
        let client = caps.client_scope;
        assert!(caps.surface.gestures.hold && caps.operations.release);
        assert_eq!(caps.surface.max_hold_ms, 10_000);
        let ExternalReply::Result(RequestState::Begun(origin)) = external
            .request(ExternalRequest::BeginTurn {
                client,
                request_id: RequestId(1),
            })
            .await
            .unwrap()
        else {
            panic!("expected ExternalTurn")
        };
        let (_, viewport) = observe_view(external, client).await;
        let request_id = RequestId(2);
        let hold = ExternalRequest::Act {
            client,
            request_id,
            action: ActRequest {
                observation: viewport.source,
                coordinates: CoordinateSpace::SourceNormalized,
                action: ExternalAction::Hold(HoldSpec {
                    duration_ms: 10_000.try_into().unwrap(),
                    inputs: HeldGroup::Keys {
                        keys: HeldKeys::One(["a".into()]),
                        modifier: None,
                    },
                }),
                options: SubmitOptions::default(),
            },
        };
        // Use a Host that never registered a client or received a step reference.
        let emergency: Box<dyn Host> = if remote {
            Box::new(IpcHost::new(f.client.clone()))
        } else {
            Box::new(LocalHost::new(f.server.control().clone()))
        };
        let release = async {
            while desktop.held_keys().is_empty() {
                tokio::task::yield_now().await;
            }
            assert_eq!(desktop.held_keys(), ["a"]);
            assert_eq!(
                emergency
                    .external()
                    .unwrap()
                    .request(ExternalRequest::ReleaseAll)
                    .await
                    .unwrap(),
                ExternalReply::Acknowledged
            );
        };
        let (settled, ()) = tokio::time::timeout(Duration::from_millis(750), async {
            tokio::join!(external.request(hold), release)
        })
        .await
        .expect("ReleaseAll must settle before the 10 second Hold deadline");
        let settled = settled.unwrap();
        assert!(
            matches!(&settled, ExternalReply::Result(RequestState::Submitted(reply))
                if matches!(reply.outcome, SubmissionOutcome::Applied { .. })),
            "{settled:?}"
        );
        assert!(desktop.held_keys().is_empty());
        assert!(desktop.held_buttons().is_empty());
        assert_eq!(f.host.status().await.unwrap().grant_owner, None);
        assert_eq!(
            external
                .request(ExternalRequest::GetResult { client, request_id })
                .await
                .unwrap(),
            settled
        );
        assert_eq!(
            external
                .request(ExternalRequest::Finish {
                    client,
                    request_id: RequestId(3),
                    turn_id: origin.turn_id,
                })
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Completed)
        );
        f.close().await;
    }
}

#[test]
fn acting_launch_modes_cannot_bypass_a_live_claim() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = deskdive::runtime_scope::RuntimePaths::resolve()
        .unwrap()
        .root
        .clone();
    let claim = DesktopClaim::try_acquire(&runtime).unwrap();
    assert!(matches!(
        DesktopClaim::try_acquire(&runtime),
        Err(ClaimError::Busy(_))
    ));
    for args in [
        &["run", "--text-only", "--headless"][..],
        &["daemon", "run"],
        &["mcp", "--headless"],
        &["bench", "--gui", "--output", "unused"],
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_deskdive"))
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(5), "{args:?} {result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("runtime.lock"),
            "{args:?} {result:?}"
        );
    }
    let config = dir.path().join("modes.toml");
    for mode in ["guide", "dry_run"] {
        std::fs::write(
            &config,
            format!("version=1\n[routing]\n[control]\nexecution_mode='{mode}'\n"),
        )
        .unwrap();
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_deskdive"))
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .args(["mcp", "--headless", "--config"])
            .arg(&config)
            .output()
            .unwrap();
        assert!(result.status.success(), "{mode}: {result:?}");
    }
    drop(claim);
    DesktopClaim::try_acquire(&runtime).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn attached_clients_share_the_resident_session_even_headless() {
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        process::Command,
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".config/deskdive");
    let _claim = DesktopClaim::try_acquire(&root.join("run")).unwrap();
    let mut harness = Harness::default();
    harness.capabilities.declared.structured_tools = deskdive::models::StructuredTools::Declared;
    let io = Arc::new(harness);
    let server = DaemonServer::new(
        io.start().await,
        Arc::new(FakeOverlay::new()),
        root.join("deskdive.toml"),
        &AppConfig::default(),
        JsonlLedger::new(root.join("ledger")).unwrap(),
    )
    .unwrap();
    let task = spawn_ipc_server(
        deskdive::runtime_scope::RuntimePaths::resolve()
            .unwrap()
            .root
            .join("deskdive.sock"),
        server.clone(),
    )
    .unwrap();
    let client = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_deskdive"));
        cmd.args(args)
            .env("HOME", dir.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    };
    let mut mcp = client(&["mcp", "--headless"]).spawn().unwrap();
    mcp.stdin.as_mut().unwrap().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"session_status\"}}\n").await.unwrap();
    let mut stdout = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let line = tokio::time::timeout(Duration::from_secs(3), stdout.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let output = mcp.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    let response: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        response["result"]["structuredContent"]["session_id"],
        server.control().status().await.unwrap().session_id
    );
    let mut run = client(&["run", "--headless", "--text-only", "--prompt", "say hello"])
        .spawn()
        .unwrap();
    drop(run.stdin.take());
    tokio::time::timeout(Duration::from_secs(24), async {
        while io.brains.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            server.control().status().await.unwrap().grant_owner,
            Some(GrantOwner::Cli)
        );
        // Keep the real child attached beyond the one-shot IPC deadline.
        tokio::time::sleep(deskdive::daemon::ipc::IPC_CLIENT_TIMEOUT + Duration::from_secs(1))
            .await;
        assert!(run.try_wait().unwrap().is_none());
        assert_eq!(io.brains.lock().unwrap().len(), 1);
        io.brains.lock().unwrap()[0]
            .1
            .unbounded_send(deskdive::models::BrainEvent::TaskFinish(
                deskdive::control::TaskFinish {
                    status: deskdive::control::FinishDisposition::Completed,
                    summary: "Hello".into(),
                },
            ))
            .unwrap();
    })
    .await
    .unwrap();
    let result = run.wait_with_output().await.unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"Hello\n");
    assert_eq!(
        server.control().status().await.unwrap().state,
        SessionState::Ready
    );
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_generic_acknowledgement_cannot_be_reported_as_execution() {
    struct Untyped;
    impl DaemonIpc for Untyped {
        fn request(
            &self,
            _: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            Box::pin(async { Ok(IpcResponse::Accepted) })
        }
    }
    let f = Fixture::start(false, TaskKind::Run).await;
    let header = envelope(&f.host.status().await.unwrap());
    let host = IpcHost::new(Arc::new(Untyped));
    assert_eq!(
        host.command(IpcRequest::Prompt {
            text: "hello".into()
        })
        .await
        .unwrap(),
        None
    );
    let result = host.submit(None, header, type_once()).await;
    assert!(matches!(result, Err(HostError::ProtocolMismatch(_))));
    f.close().await;
}

#[tokio::test]
async fn differential_observation_compares_raw_pixels_focus_and_viewport_before_encoding() {
    use deskdive::host::ObserveResult;
    for remote in [false, true] {
        let f = Fixture::start(remote, TaskKind::Run).await;
        let ObserveResult::Full(mut full) = f
            .host
            .observe_since(Default::default(), None, None)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(image::load_from_memory(&full.image).unwrap().width(), 64);
        let token = full.take_observe_token().unwrap();
        assert_eq!(
            token.raw_digest,
            xxhash_rust::xxh3::xxh3_128(&[0; 64 * 48 * 4])
        );
        let same = f
            .host
            .observe_since(Default::default(), None, Some(token.clone()))
            .await
            .unwrap();
        assert!(
            matches!(same, ObserveResult::Unchanged { observation_id: 2, digest, .. } if digest == token.raw_digest)
        );
        for mismatch in 0..5 {
            let mut other = token.clone();
            match mismatch {
                0 => other.topology_hash ^= 1,
                1 => other.max_size = Some((64, 48)),
                2 => other.roi = Some(full.bounds),
                3 => other.monitor_id = Some("left".into()),
                _ => other.bounds.x += 1,
            }
            assert!(matches!(
                f.host
                    .observe_since(Default::default(), None, Some(other))
                    .await
                    .unwrap(),
                ObserveResult::Full(_)
            ));
        }
        f.io.window.store(7, Ordering::Relaxed);
        assert!(matches!(
            f.host
                .observe_since(Default::default(), None, Some(token.clone()))
                .await
                .unwrap(),
            ObserveResult::Full(_)
        ));
        f.io.window.store(0, Ordering::Relaxed);
        f.io.pixel.store(1, Ordering::Relaxed);
        let ObserveResult::Full(mut changed) = f
            .host
            .observe_since(Default::default(), None, Some(token.clone()))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_ne!(
            changed.take_observe_token().unwrap().raw_digest,
            token.raw_digest
        );
        assert_eq!(
            changed.image, full.image,
            "JPEG quantization hid the one-level pixel change"
        );
        f.close().await;
    }
}

#[tokio::test]
async fn only_unsupported_observe_since_falls_back_to_legacy_capture() {
    use deskdive::host::ObserveResult;
    use std::sync::Mutex;
    struct Legacy(&'static str, Mutex<Vec<IpcRequest>>);
    impl DaemonIpc for Legacy {
        fn request(
            &self,
            req: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            Box::pin(async move {
                self.1.lock().unwrap().push(req.clone());
                match req {
                    IpcRequest::ObserveSince { .. } if self.0 == "timeout" => {
                        Err(std::io::ErrorKind::TimedOut.into())
                    }
                    IpcRequest::ObserveSince { .. } => Ok(IpcResponse::Error {
                        code: self.0.into(),
                        message: String::new(),
                    }),
                    IpcRequest::Observe(_) | IpcRequest::ObserveRoi { .. } => {
                        let mut image = Vec::new();
                        image::codecs::jpeg::JpegEncoder::new(&mut image)
                            .encode_image(&image::RgbaImage::new(50, 50))
                            .unwrap();
                        Ok(IpcResponse::Observation {
                            observation_id: 4,
                            bounds: Rect {
                                x: 0,
                                y: 0,
                                width: 50,
                                height: 50,
                            },
                            image,
                            monitors: vec![],
                            active_window: None,
                            pointer: None,
                        })
                    }
                    _ => panic!(),
                }
            })
        }
    }
    for code in [
        "unavailable",
        "protocol_mismatch",
        "invalid_request",
        "timeout",
    ] {
        for roi in [
            None,
            Some(Rect {
                x: 10,
                y: 10,
                width: 20,
                height: 20,
            }),
        ] {
            let ipc = Arc::new(Legacy(code, Mutex::default()));
            let result = IpcHost::new(ipc.clone())
                .observe_since(Default::default(), roi, None)
                .await;
            let calls = ipc.1.lock().unwrap();
            if matches!(code, "invalid_request" | "timeout") {
                assert!(result.is_err());
                assert_eq!(calls.len(), 1);
            } else {
                let ObserveResult::Full(full) = result.unwrap() else {
                    panic!()
                };
                assert_eq!(
                    image::load_from_memory(&full.image).unwrap().width(),
                    if roi.is_some() { 20 } else { 50 }
                );
                assert_eq!(calls.len(), 2);
                assert_eq!(
                    calls[1],
                    match roi {
                        None => IpcRequest::Observe(Default::default()),
                        Some(roi) => IpcRequest::ObserveRoi {
                            request: Default::default(),
                            roi
                        },
                    }
                );
            }
        }
    }
}

#[tokio::test]
async fn monitor_roi_ignores_outside_pixels_but_invalidates_on_pointer_or_scale_change() {
    use deskdive::{
        desktop::{CaptureRequest, FakeDesktop, InputKind, MonitorInfo},
        host::ObserveResult,
    };
    let bounds = Rect {
        x: -80,
        y: 0,
        width: 80,
        height: 40,
    };
    let monitor = MonitorInfo {
        id: "left".into(),
        bounds,
        scale_factor: 1.0,
        primary: true,
        work_area: None,
    };
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![monitor.clone()]).unwrap());
    let io = Arc::new(support::Recorder::default());
    let host = LocalHost::new(io.start_with(desktop.clone(), io.io.clone()).await)
        .with_monitor(Some("left".into()));
    let roi = Some(Rect {
        x: -40,
        y: 0,
        width: 40,
        height: 20,
    });
    let capture = |token| {
        host.observe_since(
            CaptureRequest {
                monitor_id: None,
                max_size: Some((20, 20)),
                full_desktop: false,
            },
            roi,
            token,
        )
    };
    let ObserveResult::Full(mut image) = capture(None).await.unwrap() else {
        panic!()
    };
    let token = image.take_observe_token().unwrap();
    assert_eq!(token.monitor_id.as_deref(), Some("left"));
    assert_eq!(token.roi, roi);
    assert_eq!(token.max_size, Some((20, 20)));
    assert_eq!(image.bounds, bounds);
    let jpeg = image::load_from_memory(&image.image).unwrap().to_rgb8();
    assert_eq!(jpeg.dimensions(), (20, 10));
    let mut frame = image::RgbaImage::new(80, 40);
    frame.put_pixel(0, 0, image::Rgba([255; 4]));
    desktop.set_frame(frame).unwrap();
    assert!(matches!(
        capture(Some(token.clone())).await.unwrap(),
        ObserveResult::Unchanged { .. }
    ));
    desktop.inject_physical(InputKind::Motion { dx: 10., dy: 10. });
    let ObserveResult::Full(mut moved) = capture(Some(token)).await.unwrap() else {
        panic!()
    };
    let token = moved.take_observe_token().unwrap();
    desktop
        .set_monitors(vec![MonitorInfo {
            scale_factor: 2.,
            ..monitor
        }])
        .unwrap();
    let ObserveResult::Full(mut scaled) = capture(Some(token.clone())).await.unwrap() else {
        panic!()
    };
    let updated = scaled.take_observe_token().unwrap();
    assert_eq!(updated.raw_digest, token.raw_digest);
    assert_ne!(updated.topology_hash, token.topology_hash);
    assert_eq!(host.jpeg_encodes(), 3);
    host.stop().await.unwrap();
}

#[tokio::test]
async fn retained_crop_after_downscaling_uses_the_original_region_seam() {
    use fixtures::{Path, Rig, adapter, models};

    let wire = adapter::WireAdapter::launch(Default::default(), false, false).await;
    let mut app = fixtures::app(TaskKind::Run);
    app.surface.source = deskdive::config::SurfaceSource::External;
    app.surface.external = Some(wire.settings.clone());
    let io = Arc::new(Harness::default());
    let rig = Rig::start(
        Path::Local,
        app,
        wire.desktop.clone(),
        io.clone(),
        io.clone(),
        models(&io),
    )
    .await;
    let client = rig.register().await.client_scope;
    let ExternalReply::Image { viewport: full, .. } = rig
        .request(ExternalRequest::Observe {
            client,
            include_image: true,
            monitor_id: None,
            roi: None,
            max_size: Some((360, 180)),
            since_observation_id: None,
            full_desktop: false,
        })
        .await
    else {
        panic!()
    };
    assert_eq!(full.source_raster, (1440, 16));
    assert_eq!(full.delivered_raster, (360, 4));
    let captures = wire.count("capture");
    let roi = Rect {
        x: adapter::BOUNDS.x + 717,
        y: adapter::BOUNDS.y + 3,
        width: 8,
        height: 5,
    };
    let ExternalReply::Image {
        result: ObserveResult::Full(image),
        viewport,
    } = rig
        .request(ExternalRequest::Crop {
            client,
            source: full.source,
            roi,
            max_size: None,
        })
        .await
    else {
        panic!()
    };
    assert_eq!(wire.count("capture"), captures);
    assert_eq!(viewport.source, full.source);
    assert_eq!(viewport.regions, adapter::regions(false));
    assert_eq!(
        viewport.crop,
        Rect {
            x: 717,
            y: 3,
            ..roi
        }
    );
    assert_eq!(viewport.delivered_raster, (8, 5));
    let pixels = image::load_from_memory(&image.image).unwrap().to_luma8();
    assert_eq!(pixels.dimensions(), viewport.delivered_raster);
    for (x, region) in [(2, 0), (3, 1)] {
        let point = viewport.to_source_pixel((x, 0)).unwrap();
        assert!(viewport.regions[region].contains(point.0 - adapter::BOUNDS.x, 3));
        assert_eq!(pixels.get_pixel(x as u32, 0)[0] > 128, region == 1);
    }
    rig.close().await;
}

#[tokio::test]
async fn derived_view_preserves_prescaled_geometry_and_rejects_foreign_or_stale_handles() {
    for remote in [false, true] {
        let f = Fixture::start(remote, TaskKind::Run).await;
        let external = f.host.external().unwrap();
        let client = register(external).await.client_scope;
        let other = register(external).await.client_scope;
        let (image, full) = observe_view(external, client).await;
        let bounds = Rect {
            x: -20,
            y: 10,
            width: 640,
            height: 480,
        };
        assert_eq!(full.source_bounds, bounds);
        assert_eq!(full.source_raster, (64, 48));
        assert_eq!(full.delivered_raster, (64, 48));
        assert_eq!(
            full.crop,
            Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 48,
            }
        );
        assert_eq!(image::load_from_memory(&image.image).unwrap().width(), 64);

        // The virtual ROI cuts through both edges of the pre-scaled raster.
        let crop = |client| ExternalRequest::Crop {
            client,
            source: full.source,
            roi: Rect {
                x: -15,
                y: 25,
                width: 200,
                height: 90,
            },
            max_size: Some((10, 10)),
        };
        assert!(matches!(
            external.request(crop(other)).await,
            Err(HostError::Invalid(_))
        ));
        let ExternalReply::Image {
            result: ObserveResult::Full(image),
            viewport: derived,
        } = external.request(crop(client)).await.unwrap()
        else {
            panic!("expected derived view")
        };
        assert_eq!(derived.source, full.source);
        assert_eq!(derived.source_bounds, bounds);
        assert_eq!(derived.source_raster, full.source_raster);
        assert_eq!(derived.topology_revision, full.topology_revision);
        assert_eq!(derived.layout_revision, full.layout_revision);
        assert_ne!(derived.view_id, full.view_id);
        assert_eq!(
            derived.crop,
            Rect {
                x: 0,
                y: 1,
                width: 21,
                height: 10,
            }
        );
        assert_eq!(derived.delivered_raster, (10, 5));
        assert_eq!(
            image::load_from_memory(&image.image)
                .unwrap()
                .to_rgb8()
                .dimensions(),
            derived.delivered_raster
        );
        assert_eq!(derived.to_source_pixel((0, 0)).unwrap(), (-20, 20));
        assert_eq!(derived.to_source_pixel((9, 4)).unwrap(), (183, 112));
        assert_eq!(derived.to_view_pixel((183, 112)).unwrap(), (9, 4));
        assert!(derived.to_view_pixel((619, 489)).is_err());
        assert_eq!(image.observation_id, full.source.observation_id.get());
        assert_eq!(f.io.captures.load(Ordering::Relaxed), 1);
        assert_eq!(
            f.host.status().await.unwrap().observation_id,
            Some(image.observation_id)
        );

        let move_to_corner = |client, request_id, view, return_observation| ExternalRequest::Act {
            client,
            request_id: RequestId(request_id),
            action: ActRequest {
                observation: full.source,
                coordinates: CoordinateSpace::ViewNormalized(view),
                action: ExternalAction::Update(Update::Ready(Action::Move {
                    target: deskdive::models::Target::Point(deskdive::desktop::NormPoint {
                        x: 1.0,
                        y: 1.0,
                    }),
                })),
                options: SubmitOptions {
                    post_action: PostAction::ClientManaged,
                    return_observation,
                },
            },
        };
        for request in [
            move_to_corner(other, 1, derived.view_id, false),
            move_to_corner(client, 1, full.view_id, false),
        ] {
            assert_eq!(
                external.request(request).await.unwrap(),
                ExternalReply::Result(RequestState::Refused(RefusalCode::StaleContext))
            );
        }
        // IPC v2 forwards the invalid_request class rather than the local
        // diagnostic text. MCP exposes the precise crop diagnostic itself.
        for request in [
            move_to_corner(client, 2, derived.view_id, true),
            ExternalRequest::LegacySubmit {
                client,
                envelope: envelope(&f.host.status().await.unwrap()),
                update: point_scroll(),
                options: SubmitOptions {
                    return_observation: true,
                    ..Default::default()
                },
            },
        ] {
            let rejected = external.request(request).await;
            assert!(
                matches!(&rejected, Err(HostError::Invalid(reason)) if remote || reason.contains("After a crop")),
                "{rejected:?}"
            );
        }
        assert!(f.io.applied.lock().unwrap().is_empty());
        assert_eq!(f.io.captures.load(Ordering::Relaxed), 1);
        let reply = external
            .request(move_to_corner(client, 2, derived.view_id, false))
            .await
            .unwrap();
        assert!(
            matches!(reply, ExternalReply::Result(RequestState::Submitted(reply))
                if matches!(reply.outcome, SubmissionOutcome::Applied { .. })),
            "view-relative action must be admitted"
        );
        {
            let applied = f.io.applied.lock().unwrap();
            let [(id, deskdive::desktop::Primitive::Move { point })] = applied.as_slice() else {
                panic!("expected one move, got {applied:?}")
            };
            assert_eq!(*id, full.source.observation_id.get());
            assert_eq!(point.to_pixel(bounds).unwrap(), (183, 112));
        }
        // An intervening automatic action without feedback advances the active
        // observation_id while the client's last delivered view stays cropped.
        f.io.window.store(1, Ordering::Relaxed);
        let before_refresh = f.host.status().await.unwrap();
        let refreshed_action = external
            .request(ExternalRequest::LegacySubmit {
                client,
                envelope: envelope(&before_refresh),
                update: point_scroll(),
                options: SubmitOptions::default(),
            })
            .await
            .unwrap();
        assert!(matches!(
            refreshed_action,
            ExternalReply::Result(RequestState::Submitted(reply))
                if matches!(reply.outcome, SubmissionOutcome::Applied { .. })
        ));
        let after_refresh = f.host.status().await.unwrap();
        assert_ne!(
            after_refresh.observation_id,
            Some(derived.source.observation_id.get())
        );
        let applied_before_reject = f.io.applied.lock().unwrap().len();
        let rejected_refreshed = external
            .request(ExternalRequest::LegacySubmit {
                client,
                envelope: envelope(&after_refresh),
                update: point_scroll(),
                options: SubmitOptions {
                    return_observation: true,
                    ..Default::default()
                },
            })
            .await;
        assert!(
            matches!(&rejected_refreshed, Err(HostError::Invalid(reason)) if remote || reason.contains("After a crop")),
            "{rejected_refreshed:?}"
        );
        assert_eq!(f.io.applied.lock().unwrap().len(), applied_before_reject);
        // Delivering a full uncropped observation clears the crop guard.
        let _full_again = external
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
            .unwrap();
        let after_full = external
            .request(ExternalRequest::LegacySubmit {
                client,
                envelope: envelope(&f.host.status().await.unwrap()),
                update: point_scroll(),
                options: SubmitOptions {
                    return_observation: true,
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        assert!(
            matches!(
                &after_full,
                ExternalReply::Result(RequestState::Submitted(reply))
                    if matches!(reply.outcome, SubmissionOutcome::Applied { .. })
                        && reply.observation.is_some()
            ),
            "{after_full:?}"
        );
        f.close().await;
    }
}

fn point_scroll() -> Update {
    Update::Ready(Action::Scroll {
        target: deskdive::models::Target::Point(deskdive::desktop::NormPoint { x: 0.25, y: 0.5 }),
        delta: 1,
    })
}

#[tokio::test]
async fn point_options_preserve_assessment_and_return_only_requested_fresh_images() {
    for remote in [false, true] {
        for post_action in [PostAction::Automatic, PostAction::ClientManaged] {
            for return_observation in [true, false] {
                let f = Fixture::start(remote, TaskKind::Run).await;
                let before = f.host.observe(Default::default(), None).await.unwrap();
                let reply = f
                    .submit_scroll(SubmitOptions {
                        post_action,
                        return_observation,
                    })
                    .await;
                let SubmissionOutcome::Applied { verification, .. } = reply.outcome else {
                    panic!("expected applied")
                };
                match post_action {
                    PostAction::Automatic => {
                        assert!(matches!(verification, Assessment::Evidence(_)))
                    }
                    PostAction::ClientManaged => assert_eq!(verification, Assessment::NotRequested),
                }
                assert_eq!(
                    f.io.checks.lock().unwrap().len(),
                    usize::from(post_action == PostAction::Automatic)
                );
                assert_eq!(reply.observation.is_some(), return_observation);
                assert_eq!(f.io.applied.lock().unwrap().len(), 1);
                let needs_frame = return_observation || post_action == PostAction::Automatic;
                assert_eq!(
                    f.io.captures.load(Ordering::Relaxed),
                    1 + u64::from(needs_frame)
                );
                if let Some(obs) = reply.observation {
                    assert!(obs.observation_id > before.observation_id);
                    assert!(image::load_from_memory(&obs.image).is_ok());
                    assert_eq!(
                        Some(obs.observation_id),
                        f.host.status().await.unwrap().observation_id
                    );
                }
                f.close().await;
            }
        }
    }
}

#[tokio::test]
async fn deferred_client_scrolls_compare_only_against_their_own_window() {
    check_deferred_scrolls(true).await;
}

#[tokio::test]
async fn consecutive_client_scrolls_without_observations_never_reuse_an_old_window() {
    check_deferred_scrolls(false).await;
}

async fn check_deferred_scrolls(observe_between: bool) {
    use deskdive::desktop::DesktopBackend;
    let f = Fixture::start(false, TaskKind::Run).await;
    // The automatic action makes progress, leaving its last frame in window A.
    let before = f.io.observe(Default::default()).await.unwrap();
    f.io.observations.lock().unwrap().push_back(before);
    f.io.window.store(1, Ordering::Relaxed);
    assert!(matches!(
        f.submit(Update::Ready(Action::Scroll {
            target: deskdive::models::Target::Point(deskdive::desktop::NormPoint {
                x: 0.25,
                y: 0.5
            }),
            delta: -1,
        }))
        .await,
        SubmissionOutcome::Applied { .. }
    ));

    f.io.window.store(2, Ordering::Relaxed);
    for index in 0..3 {
        if index == 0 || observe_between {
            let frame = f.host.observe(Default::default(), None).await.unwrap();
            assert_eq!(frame.active_window.unwrap().id, "2");
        }
        let reply = f
            .submit_scroll(SubmitOptions {
                post_action: PostAction::ClientManaged,
                return_observation: false,
            })
            .await;
        assert!(matches!(reply.outcome, SubmissionOutcome::Applied { .. }));
    }
    let status = f.host.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert_eq!(status.pause_cause, None);
    assert_eq!(f.io.applied.lock().unwrap().len(), 4);
    f.close().await;
}

#[tokio::test]
async fn failed_post_capture_requires_a_fresh_frame_before_the_next_action() {
    let options = SubmitOptions {
        post_action: PostAction::ClientManaged,
        return_observation: false,
    };
    for remote in [false, true] {
        let f = Fixture::start(remote, TaskKind::Run).await;
        for _ in 0..2 {
            assert!(matches!(
                f.submit_scroll(options).await.outcome,
                SubmissionOutcome::Applied { .. }
            ));
        }
        let before = f.host.observe(Default::default(), None).await.unwrap();
        f.io.fail_capture.store(true, Ordering::Relaxed);
        let reply = f
            .submit_scroll(SubmitOptions {
                return_observation: true,
                ..options
            })
            .await;
        assert!(reply.observation.is_none());
        assert!(
            matches!(&reply.outcome, SubmissionOutcome::Applied {
                receipt, verification: Assessment::Unavailable(reason),
            } if receipt.observation_id == before.observation_id && reason.contains("Capture failed")),
            "{:?}",
            reply.outcome
        );
        let status = f.host.status().await.unwrap();
        assert_eq!(status.state, SessionState::Ready);
        assert_eq!(status.pause_cause, None);
        let fourth = f
            .host
            .submit_with_options(
                Some(GrantOwner::Mcp),
                envelope(&status),
                point_scroll(),
                options,
            )
            .await;
        assert!(
            matches!(
                fourth,
                Err(HostError::Unavailable(_))
                    | Ok(deskdive::host::SubmitReply {
                        outcome: SubmissionOutcome::Rejected(_),
                        ..
                    })
            ),
            "{fourth:?}"
        );
        assert_eq!(f.io.applied.lock().unwrap().len(), 3);
        assert!(f.io.checks.lock().unwrap().is_empty());
        f.close().await;
    }
}

#[tokio::test]
async fn submit_requires_positive_negotiation_and_never_replays_timeout() {
    use std::{io::ErrorKind, sync::Mutex};
    struct Peer {
        supported: bool,
        lost_reply: ErrorKind,
        requests: Mutex<Vec<IpcRequest>>,
    }
    impl DaemonIpc for Peer {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            self.requests.lock().unwrap().push(request.clone());
            Box::pin(async move {
                match request {
                    IpcRequest::SubmitCapabilities => Ok(IpcResponse::SubmitCapabilities {
                        options: self.supported,
                        desktop_post_v1: false,
                    }),
                    IpcRequest::SubmitWithOptions { .. } => Err(self.lost_reply.into()),
                    _ => panic!("unexpected fallback"),
                }
            })
        }
    }
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let status = control.status().await.unwrap();
    for (supported, lost_reply) in [
        (false, ErrorKind::TimedOut),
        (true, ErrorKind::TimedOut),
        (true, ErrorKind::UnexpectedEof),
        (true, ErrorKind::InvalidData),
    ] {
        let peer = Arc::new(Peer {
            supported,
            lost_reply,
            requests: Mutex::default(),
        });
        let err = IpcHost::new(peer.clone())
            .submit_with_options(
                Some(GrantOwner::Mcp),
                envelope(&status),
                point_scroll(),
                SubmitOptions {
                    post_action: PostAction::ClientManaged,
                    return_observation: true,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string().contains("Outcome unknown"),
            supported,
            "{err}"
        );
        assert_eq!(
            peer.requests.lock().unwrap().len(),
            1 + usize::from(supported)
        );
    }
}

#[tokio::test]
async fn expanded_post_images_require_positive_negotiation_even_after_point_options() {
    use std::sync::atomic::AtomicUsize;
    struct Peer {
        server: DaemonServer,
        expanded: bool,
        probes: AtomicUsize,
        sent: AtomicUsize,
    }
    impl DaemonIpc for Peer {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            Box::pin(async move {
                match request {
                    IpcRequest::SubmitCapabilities => {
                        self.probes.fetch_add(1, Ordering::Relaxed);
                        if !self.expanded {
                            let old = serde_json::json!({"submit_capabilities": {"options": true}});
                            let wire = rmp_serde::to_vec_named(&old).unwrap();
                            return Ok(rmp_serde::from_slice(&wire).unwrap());
                        }
                    }
                    IpcRequest::SubmitWithOptions { .. } => {
                        self.sent.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => panic!("unexpected fallback"),
                }
                Ok(self.server.request(request).await)
            })
        }
    }
    for expanded in [false, true] {
        let f = Fixture::start(false, TaskKind::Run).await;
        let peer = Arc::new(Peer {
            server: f.server.clone(),
            expanded,
            probes: 0.into(),
            sent: 0.into(),
        });
        let host = IpcHost::new(peer.clone());
        let submit = async |update| {
            host.submit_with_options(
                Some(GrantOwner::Mcp),
                envelope(&f.host.status().await.unwrap()),
                update,
                SubmitOptions {
                    return_observation: true,
                    ..Default::default()
                },
            )
            .await
        };
        assert!(submit(point_scroll()).await.unwrap().observation.is_some());
        let key = submit(Update::Ready(Action::Key {
            chord: vec!["x".into()],
        }))
        .await;
        if expanded {
            assert!(key.unwrap().observation.is_some());
        } else {
            assert!(matches!(key, Err(HostError::Unavailable(reason))
                if reason == "Expanded post-action options unsupported by daemon. No action sent."));
        }
        assert_eq!(peer.probes.load(Ordering::Relaxed), 1);
        assert_eq!(peer.sent.load(Ordering::Relaxed), 1 + usize::from(expanded));
        f.close().await;
    }
}

#[tokio::test]
async fn options_are_negotiated_once_per_daemon_even_when_an_endpoint_is_reused() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    struct Endpoint {
        server: DaemonServer,
        legacy: AtomicBool,
        probes: AtomicUsize,
    }
    impl DaemonIpc for Endpoint {
        fn request(
            &self,
            request: IpcRequest,
        ) -> futures::future::BoxFuture<'_, std::io::Result<IpcResponse>> {
            Box::pin(async move {
                let legacy = self.legacy.load(Ordering::Relaxed);
                match request {
                    IpcRequest::SubmitCapabilities => {
                        self.probes.fetch_add(1, Ordering::Relaxed);
                        return Ok(IpcResponse::SubmitCapabilities {
                            options: !legacy,
                            desktop_post_v1: false,
                        });
                    }
                    IpcRequest::SubmitWithOptions { .. } if legacy => {
                        panic!("mutation sent to old peer")
                    }
                    _ => {}
                }
                let mut reply = self.server.request(request).await;
                if legacy && let IpcResponse::Status(status) = &mut reply {
                    status.instance.as_mut().unwrap().nonce = uuid::Uuid::nil();
                }
                Ok(reply)
            })
        }
    }
    let f = Fixture::start(false, TaskKind::Run).await;
    let endpoint = Arc::new(Endpoint {
        server: f.server.clone(),
        legacy: false.into(),
        probes: 0.into(),
    });
    let host = IpcHost::attach(endpoint.clone()).await.unwrap().unwrap();
    let submit = async |host: &IpcHost| {
        host.submit_with_options(
            Some(GrantOwner::Mcp),
            envelope(&host.status().await.unwrap()),
            point_scroll(),
            SubmitOptions {
                post_action: PostAction::ClientManaged,
                return_observation: false,
            },
        )
        .await
    };
    submit(&host).await.unwrap();
    submit(&host.clone()).await.unwrap();
    assert_eq!(endpoint.probes.load(Ordering::Relaxed), 1);
    endpoint.legacy.store(true, Ordering::Relaxed);
    assert!(submit(&host).await.is_err());
    assert_eq!(endpoint.probes.load(Ordering::Relaxed), 2);
    assert_eq!(f.io.applied.lock().unwrap().len(), 2);
    f.close().await;
}

#[tokio::test]
async fn stop_during_requested_post_capture_keeps_the_applied_receipt() {
    let f = Fixture::start(false, TaskKind::Run).await;
    let before = f.host.observe(Default::default(), None).await.unwrap();
    f.io.stall_capture.store(true, Ordering::Relaxed);
    let submit = f.submit_scroll(SubmitOptions {
        post_action: PostAction::ClientManaged,
        return_observation: true,
    });
    let stop = async {
        while !f.io.trace.lock().unwrap().contains(&"capturing") {
            tokio::task::yield_now().await;
        }
        f.host.stop().await.unwrap();
    };
    let (reply, ()) =
        tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(submit, stop) })
            .await
            .unwrap();
    assert!(reply.observation.is_none());
    assert!(
        matches!(&reply.outcome, SubmissionOutcome::Applied {
            receipt, verification: Assessment::Unavailable(reason),
        } if receipt.observation_id == before.observation_id && reason.contains("Capture failed")),
        "{:?}",
        reply.outcome
    );
    assert_eq!(f.io.applied.lock().unwrap().len(), 1);
    assert_eq!(
        f.host.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test]
async fn stop_during_successful_post_capture_restore_keeps_the_applied_receipt() {
    let f = Fixture::start(false, TaskKind::Run).await;
    let before = f.host.observe(Default::default(), None).await.unwrap();
    let gate = f.io.restore_gate.lock().await;
    f.io.trace.lock().unwrap().clear();
    let submit = f.submit_scroll(SubmitOptions {
        post_action: PostAction::ClientManaged,
        return_observation: true,
    });
    let stop = async {
        while !f.io.trace.lock().unwrap().contains(&"restore") {
            tokio::task::yield_now().await;
        }
        let token = f.io.tokens.lock().unwrap()[0].clone();
        let restore = async {
            token.cancelled().await;
            drop(gate);
        };
        tokio::join!(f.host.stop(), restore).0.unwrap();
    };
    let (reply, ()) =
        tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(submit, stop) })
            .await
            .unwrap();
    assert!(
        matches!(&reply.outcome, SubmissionOutcome::Applied {
            receipt, verification: Assessment::Unavailable(_),
        } if receipt.observation_id == before.observation_id),
        "{:?}",
        reply.outcome
    );
    assert_eq!(f.io.applied.lock().unwrap().len(), 1);
    assert_eq!(
        f.host.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test]
async fn missing_requested_image_preserves_the_applied_receipt_without_replay() {
    for (remote, post_action) in [
        (false, PostAction::Automatic),
        (true, PostAction::Automatic),
        (false, PostAction::ClientManaged),
        (true, PostAction::ClientManaged),
    ] {
        let f = Fixture::start(remote, TaskKind::Run).await;
        let before = f.host.observe(Default::default(), None).await.unwrap();
        f.io.fail_capture.store(true, Ordering::Relaxed);
        let reply = f
            .submit_scroll(SubmitOptions {
                post_action,
                return_observation: true,
            })
            .await;
        assert!(reply.observation.is_none());
        let SubmissionOutcome::Applied {
            receipt,
            verification,
        } = reply.outcome
        else {
            panic!()
        };
        assert_eq!(receipt.observation_id, before.observation_id);
        assert!(
            matches!(verification, Assessment::Unavailable(reason) if reason.contains("Capture failed"))
        );
        assert_eq!(f.io.applied.lock().unwrap().len(), 1);
        f.close().await;
    }
}

#[tokio::test]
async fn dry_run_finish_waits_for_grant_free_preview() {
    let f = Fixture::start(false, TaskKind::Plan).await;
    let external = f.host.external().unwrap();
    let client = register(external).await.client_scope;
    let ExternalReply::Result(RequestState::Begun(origin)) = external
        .request(ExternalRequest::BeginTurn {
            client,
            request_id: RequestId(1),
        })
        .await
        .unwrap()
    else {
        panic!("turn not started")
    };
    let (_, viewport) = observe_view(external, client).await;
    let gate = f.io.preview_gate.lock().await;
    let finish = |id| ExternalRequest::Finish {
        client,
        turn_id: origin.turn_id,
        request_id: RequestId(id),
    };
    let act = external.request(ExternalRequest::Act {
        client,
        request_id: RequestId(2),
        action: ActRequest {
            observation: viewport.source,
            coordinates: CoordinateSpace::SourceNormalized,
            action: ExternalAction::Update(type_once()),
            options: SubmitOptions::default(),
        },
    });
    let check = async {
        while !f.io.trace.lock().unwrap().contains(&"preview queued") {
            tokio::task::yield_now().await;
        }
        assert_eq!(f.host.status().await.unwrap().grant_owner, None);
        assert_eq!(
            external.request(finish(3)).await.unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::InputUnavailable))
        );
        drop(gate);
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(act, check) })
            .await
            .unwrap();
    assert!(
        matches!(result.unwrap(), ExternalReply::Result(RequestState::Submitted(reply))
        if matches!(reply.outcome, SubmissionOutcome::Planned(_)))
    );
    assert_eq!(
        external.request(finish(4)).await.unwrap(),
        ExternalReply::Result(RequestState::Completed)
    );
    assert!(f.io.applied.lock().unwrap().is_empty());
    f.close().await;
}

#[tokio::test]
async fn paused_workflow_retains_the_aborted_receipt_unless_protected() {
    use deskdive::desktop::semantic::SemanticCoordinator;
    for protected in [false, true] {
        let recorder = Arc::new(support::Recorder::default());
        let io = &recorder.io;
        let provider = Arc::new(fixtures::semantic::Provider::default());
        provider.entry_mode.store(2, Ordering::Relaxed);
        let desktop = Arc::new(fixtures::semantic::Native {
            io: io.clone(),
            semantics: Arc::new(SemanticCoordinator::new(provider.clone())),
            exclusion: true.into(),
        });
        let host = LocalHost::new(recorder.start_with(desktop, io.clone()).await);
        let client = register(&host).await.client_scope;
        let (_, view) = observe_view(&host, client).await;
        if protected {
            provider.entry_mode.store(0, Ordering::Relaxed);
        }
        let request_id = RequestId(1);
        let request = ExternalRequest::Act {
            client,
            request_id,
            action: ActRequest {
                observation: view.source,
                coordinates: Default::default(),
                action: ExternalAction::Workflow(Box::new(deskdive::control::Workflow {
                    steps: vec![
                        ActionBlockStep::PressKey {
                            chord: vec!["Down".into()],
                        },
                        ActionBlockStep::TypeText {
                            text: "slow".into(),
                        },
                    ],
                    checkpoints: vec![1],
                })),
                options: SubmitOptions {
                    return_observation: true,
                    ..Default::default()
                },
            },
        };
        let pause = async {
            if protected {
                return;
            }
            while !io.trace.lock().unwrap().contains(&"holding") {
                tokio::task::yield_now().await;
            }
            host.pause().await.unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(host.request(request.clone()), pause)
        })
        .await
        .unwrap();
        let receipt = result.unwrap();
        let ExternalReply::Result(RequestState::Submitted(reply)) = &receipt else {
            panic!("{receipt:?}")
        };
        assert!(reply.observation.is_none());
        assert_eq!(
            reply.outcome,
            SubmissionOutcome::Block(BlockOutcome::Aborted {
                completed_steps: 1,
                planned_steps: 1,
                state: SessionState::Paused,
                reason: if protected {
                    "protected_entry"
                } else {
                    "surface_revoked"
                }
                .into(),
            })
        );
        let expected = if protected {
            ExternalReply::Result(RequestState::Refused(RefusalCode::ResultUnavailable))
        } else {
            receipt
        };
        let captures = io.captures.load(Ordering::Relaxed);
        for retry in [ExternalRequest::GetResult { client, request_id }, request] {
            assert_eq!(host.request(retry).await.unwrap(), expected);
        }
        assert_eq!(io.captures.load(Ordering::Relaxed), captures);
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        host.stop().await.unwrap();
    }
}

#[tokio::test]
async fn default_workflow_on_both_hosts_obeys_task_kind() {
    use deskdive::control::Workflow;
    for remote in [false, true] {
        for mode in [TaskKind::Guide, TaskKind::Plan, TaskKind::Run] {
            let mut app = AppConfig::default();
            app.control.task_kind = mode;
            let io = Arc::new(Harness::default());
            let cfg: deskdive::control::ControlConfig = (&app).into();
            let control = io.start_with_config(cfg).await;
            let f = Fixture::with_control(remote, tempfile::tempdir().unwrap(), &app, io, control)
                .await;
            let external = f.host.external().unwrap();
            let caps = register(external).await;
            assert_eq!(caps.operations.workflow_v1, mode != TaskKind::Guide);
            let client = caps.client_scope;
            let (_, view) = observe_view(external, client).await;
            let steps = vec![
                ActionBlockStep::Wait { ms: 0 },
                ActionBlockStep::PressKey {
                    chord: vec!["a".into()],
                },
            ];
            let act = |id, action| ExternalRequest::Act {
                client,
                request_id: RequestId(id),
                action: ActRequest {
                    observation: view.source,
                    coordinates: Default::default(),
                    action,
                    options: SubmitOptions {
                        return_observation: true,
                        ..Default::default()
                    },
                },
            };
            let request = act(
                2,
                ExternalAction::Workflow(Box::new(Workflow {
                    steps,
                    checkpoints: vec![1],
                })),
            );
            let result = external.request(request.clone()).await;
            if mode == TaskKind::Guide {
                assert!(matches!(result, Err(HostError::Unavailable(_))));
            } else {
                let ExternalReply::Workflow {
                    mut reply,
                    checkpoints,
                } = result.unwrap()
                else {
                    panic!("Expected workflow receipt")
                };
                let plan = mode == TaskKind::Plan;
                if plan {
                    assert_eq!(
                        reply.outcome,
                        SubmissionOutcome::Block(BlockOutcome::Planned { planned_steps: 2 })
                    );
                } else {
                    assert_eq!(
                        reply.outcome,
                        SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 2 })
                    );
                }
                assert_eq!(checkpoints.len(), usize::from(!plan));
                assert_eq!(reply.observation.is_some(), !plan);
                reply.observation = None;
                let captures = f.io.captures.load(Ordering::Relaxed);
                let replay = external.request(request).await.unwrap();
                assert_eq!(
                    replay,
                    ExternalReply::Result(RequestState::Submitted(reply))
                );
                assert_eq!(
                    external
                        .request(ExternalRequest::GetResult {
                            client,
                            request_id: RequestId(2)
                        })
                        .await
                        .unwrap(),
                    replay
                );
                assert_eq!(captures, f.io.captures.load(Ordering::Relaxed));
            }
            assert_eq!(
                f.io.applied.lock().unwrap().len(),
                usize::from(mode == TaskKind::Run)
            );
            f.close().await;
        }
    }
}

#[tokio::test]
async fn automatic_post_images_cover_keyboard_and_actuating_blocks_on_both_hosts() {
    for remote in [false, true] {
        for update in [
            type_once(),
            Update::Ready(Action::Key {
                chord: vec!["x".into()],
            }),
            block(),
        ] {
            let f = Fixture::start(remote, TaskKind::Run).await;
            let reply = f
                .host
                .submit_with_options(
                    Some(GrantOwner::Mcp),
                    envelope(&f.host.status().await.unwrap()),
                    update,
                    SubmitOptions {
                        return_observation: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert!(reply.observation.is_some(), "{reply:?}");
            f.close().await;
        }
    }
}

#[tokio::test]
async fn visibility_change_invalidates_the_same_pixels_and_retained_crop() {
    use deskdive::{
        config::PrivacyConfig,
        control::start_control,
        desktop::{DesktopBackend, FakeDesktop},
        models::routing::{RoutingConfig, build_models},
    };
    let desktop = Arc::new(FakeDesktop::new());
    desktop.set_windows(Some(vec![]));
    let control = start_control(
        support::config(),
        desktop.clone(),
        Arc::new(FakeOverlay::new()),
        None,
        build_models(&RoutingConfig::default()).unwrap(),
    )
    .await
    .unwrap();
    let host = LocalHost::new(control.clone());
    let caps = register(&host).await;
    let client = caps.client_scope;
    let (mut image, viewport) = observe_view(&host, client).await;
    let before = control.observation_access(client).await.unwrap();
    assert_eq!(
        image.take_observe_token().unwrap().visibility_revision,
        before.visibility_revision
    );
    let crop = ExternalRequest::Crop {
        client,
        source: viewport.source,
        roi: Rect {
            x: 0,
            y: 0,
            width: 12,
            height: 12,
        },
        max_size: None,
    };
    desktop
        .configure_visibility(&PrivacyConfig {
            allowed_apps: vec!["Fake".into()],
            ..Default::default()
        })
        .unwrap();
    let after = control.observation_access(client).await.unwrap();
    assert_ne!(before.visibility_revision, after.visibility_revision);
    assert!(host.request(crop).await.is_err());
    let next = host
        .request(ExternalRequest::Observe {
            client,
            include_image: true,
            monitor_id: None,
            roi: None,
            max_size: None,
            since_observation_id: Some(image.observation_id),
            full_desktop: false,
        })
        .await
        .unwrap();
    let ExternalReply::Image {
        result: ObserveResult::Full(mut frame),
        ..
    } = next
    else {
        panic!("stale comparison reused")
    };
    assert_eq!(
        frame.take_observe_token().unwrap().visibility_revision,
        after.visibility_revision
    );
    control.stop().await.unwrap();
}
