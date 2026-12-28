#[path = "models_motor_fixtures.rs"]
pub mod fixture;
#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use deskdive::{
    config::{AppConfig, EnvFileStore, MemoryStore},
    control::*,
    desktop::*,
    frame::FrameDelivery,
    models::{
        brain::{PromptEpoch, history::EpochId},
        *,
    },
    overlay::OverlayEvent,
    telemetry::{
        TelemetryEvent, TelemetrySink,
        history::{HistoryAction, HistoryDescriptor, HistoryDisposition},
    },
};
use futures::{
    StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use support::{Harness, config, envelope, query_click};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

fn models(io: &Arc<Harness>) -> ModelBundle {
    ModelBundle {
        decider: Arc::new(NoopDecider),
        speech: io.clone(),
        brain: io.clone(),
        motor: io.clone(),
        verify: io.clone(),
        capabilities: io.capabilities,
    }
}

async fn wait_for(state: SessionState, owner: &ControlHandle) -> ControlStatus {
    timeout(Duration::from_secs(3), async {
        loop {
            let status = owner.status().await.unwrap();
            if status.state == state {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

fn text(value: &str) -> Update {
    Update::Ready(Action::Text(value.into()))
}

#[tokio::test]
async fn four_turns_replace_screen_truth_after_failed_action_and_external_app_switches() {
    use deskdive::{
        config::{MemoryRevision, MemorySnapshot, ProviderCacheConfig},
        session_events::{SessionEventStream, SessionFact},
    };
    use serde_json::{Value, json};

    struct Unchanged;
    impl Verify for Unchanged {
        fn assess(&self, _: Ctx, _: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
            Box::pin(async {
                Ok(Verdict::Contradicted {
                    reason: "Unchanged".into(),
                })
            })
        }
    }

    let click = json!({"choices":[{"message":{"tool_calls":[{
        "id":"first", "type":"function",
        "function":{"name":"click","arguments":r#"{"target":"Play"}"#}
    }]},"finish_reason":"tool_calls"}]});
    // Deliberately inconsistent narration must never become execution evidence.
    let done =
        json!({"choices":[{"message":{"content":"Playback started"},"finish_reason":"stop"}]});
    let (endpoint, server) =
        fixture::http(vec![click, done.clone(), done.clone(), done.clone(), done]).await;
    let mut profile = fixture::profile("openai-compat", Some(endpoint));
    profile.cache = Some(ProviderCacheConfig {
        cache_prompt: Some(true),
        ..Default::default()
    });
    let io = Arc::new(Harness::default());
    let mut bundle = models(&io);
    bundle.brain = brain::build(&profile, None).unwrap();
    bundle.verify = Arc::new(Unchanged);
    let mut cfg = config();
    cfg.session_events.enabled = true;
    cfg.memory.enabled = true;
    cfg.memory.snapshot = Some(MemorySnapshot {
        profile: cfg.memory.profile.clone(),
        revision: MemoryRevision(1),
        text: "Local reference".into(),
    });
    let desktop = Arc::new(FakeDesktop::new());
    let owner = start_control(cfg, desktop.clone(), io, None, bundle)
        .await
        .unwrap();
    let reader = owner.session_events().await.unwrap();
    for (index, app) in ["org.player", "org.editor", "org.files", "org.clock"]
        .into_iter()
        .enumerate()
    {
        desktop.set_active_window(Some(WindowInfo {
            id: index.to_string(),
            title: "Private title".into(),
            app: Some(app.into()),
            editable: None,
            bounds: None,
        }));
        let outcome = timeout(
            Duration::from_secs(5),
            owner.command_with_origin(
                CommandOrigin::LocalText,
                format!("Describe the current screen in turn {index}"),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        if index == 0 {
            assert_eq!(outcome, CommandOutcome::Failed);
        }
    }
    let requests = timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 5);
    for (i, app) in [
        "org.player",
        "org.player",
        "org.editor",
        "org.files",
        "org.clock",
    ]
    .into_iter()
    .enumerate()
    {
        let messages = requests[i].body["messages"].as_array().unwrap();
        let facts: Vec<Value> = messages
            .iter()
            .flat_map(|msg| {
                let text = msg["content"]
                    .as_str()
                    .or_else(|| msg["content"][0]["text"].as_str())
                    .unwrap_or("");
                text.lines()
                    .filter_map(|line| line.strip_prefix("Current screen fact: "))
                    .map(|fact| serde_json::from_str(fact).unwrap())
            })
            .collect();
        assert_eq!(facts.len(), 1, "request {i}");
        assert_eq!(facts[0]["app_id"], app);
        assert_eq!(facts[0]["fresh"], true);
        if i == 1 {
            assert_eq!(facts[0]["latest_outcome"]["verification"], "contradicted");
        } else {
            assert!(facts[0]["latest_outcome"].is_null());
        }
        assert!(!messages[0].to_string().contains("Current screen fact"));
        assert!(!requests[i].body.to_string().contains("Private title"));
    }
    let receipts: Vec<_> = reader
        .read_after(0)
        .into_iter()
        .filter_map(|event| match event.fact {
            SessionFact::VerificationSettled { disposition, .. } => Some(disposition),
            _ => None,
        })
        .collect();
    assert_eq!(receipts, [VerificationDisposition::Contradicted]);
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn lost_explicit_capture_monitor_never_falls_back_to_another_output() {
    for full_desktop in [false, true] {
        let io = Arc::new(Harness::default());
        let mut cfg = config();
        cfg.capture.monitor_id = Some("missing".into());
        let mut frame = io.observe(Default::default()).await.unwrap();
        frame.monitors.push(MonitorInfo {
            id: "remaining".into(),
            bounds: Rect {
                width: if full_desktop {
                    frame.bounds.width / 2
                } else {
                    frame.bounds.width
                },
                ..frame.bounds
            },
            scale_factor: 1.,
            primary: true,
            work_area: None,
        });
        io.observations.lock().unwrap().push_back(frame);
        let owner = io.start_with_config(cfg).await;
        owner.observe(Default::default()).await.unwrap();
        let result = owner
            .submit(
                envelope(&owner.status().await.unwrap()),
                Update::Ready(Action::Key {
                    chord: vec!["Tab".into()],
                }),
            )
            .await
            .unwrap();
        assert!(
            matches!(result, ResultMsg::AppliedUnverified { reason, .. } if reason.contains("missing monitor"))
        );
        assert_eq!(owner.status().await.unwrap().observation_id, None);
        assert_eq!(io.applied.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn elevated_target_uses_the_input_unavailable_wire_code_with_specific_detail() {
    use deskdive::session_events::{SessionEventStream, SessionFact};
    let io = Arc::new(Harness::default());
    io.preflight
        .lock()
        .unwrap()
        .push_back(CheckResult::Elevated);
    let mut cfg = config();
    cfg.session_events.enabled = true;
    let owner = io.start_with_config(cfg).await;
    let result = owner
        .submit(envelope(&owner.status().await.unwrap()), text("private"))
        .await
        .unwrap();
    assert_eq!(result, ResultMsg::Failed("elevated_target".into()));
    assert_eq!(result.wire_payload()["code"], "input_unavailable");
    assert!(io.applied.lock().unwrap().is_empty());
    let events = owner.session_events().await.unwrap().read_after(0);
    assert!(events.iter().any(|e| matches!(
        e.fact,
        SessionFact::ActuationSettled {
            dispatch: DispatchDisposition::NotDispatched,
            reason: Some(RefusalCode::InputUnavailable),
            ..
        }
    )));
}

#[tokio::test]
async fn epoch_12_physical_takeover_permanently_rejects_delayed_proposal_in_epoch_13() {
    let io = Arc::new(Harness::default());
    let owner = io.start().await;
    for _ in 1..12 {
        owner.pause().await.unwrap();
        owner.resume().await.unwrap();
    }
    let lease = owner
        .acquire_grant(GrantOwner::Cli, None)
        .await
        .unwrap()
        .unwrap();
    for turn in 0..2 {
        owner.command("describe this window".into()).await.unwrap();
        io.brains.lock().unwrap()[turn]
            .1
            .unbounded_send(BrainEvent::UtteranceComplete)
            .unwrap();
        let idle = wait_for(SessionState::Ready, &owner).await;
        assert_eq!(idle.execution_epoch, ExecutionEpoch(12));
        assert_eq!(idle.grant_owner, Some(GrantOwner::Cli));
    }
    owner.command("look for the file".into()).await.unwrap();
    let old = envelope(&owner.status().await.unwrap());
    let (ctx, stream) = io.brains.lock().unwrap().last().unwrap().clone();
    stream
        .unbounded_send(BrainEvent::Update {
            envelope: old.clone(),
            update: text("slow"),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    io.physical(InputKind::Motion { dx: 40., dy: 0. });
    let paused = wait_for(SessionState::Paused, &owner).await;
    assert!(ctx.cancellation_token.is_cancelled());
    assert_eq!(paused.execution_epoch, ExecutionEpoch(13));
    assert_eq!(paused.grant_owner, None);
    assert!(owner.command("ordinary prompt".into()).await.is_err());
    owner.resume().await.unwrap();
    let renewed = owner
        .acquire_grant(GrantOwner::Cli, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renewed.epoch, ExecutionEpoch(13));
    assert_ne!(lease.id, renewed.id);
    assert!(
        stream
            .unbounded_send(BrainEvent::Update {
                envelope: old.clone(),
                update: text("late")
            })
            .is_err()
    );
    assert!(matches!(
        owner.submit(old, text("late")).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    assert!(io.applied.lock().unwrap().is_empty());
    owner.release_grant(renewed.id).await.unwrap();
    let fresh = envelope(&owner.status().await.unwrap());
    assert!(matches!(
        owner
            .submit_with_owner(GrantOwner::Mcp, fresh, text("fresh"))
            .await
            .unwrap(),
        ResultMsg::AppliedUnverified { .. }
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[test]
fn epoch_is_independent_of_conversation_and_grant_expiry() {
    let mut auth = Authority::new();
    let now = Instant::now();
    for _ in 1..12 {
        auth.revoke();
        auth.reactivate();
    }
    let mut proposal = ProposalOrigin {
        session_id: "warm".into(),
        generation_id: 7,
        turn_id: 1,
        epoch: auth.epoch(),
    };
    let old = auth
        .acquire(GrantOwner::Cli, Some(Duration::from_secs(1)), now)
        .unwrap();
    assert!(auth.permits(&proposal));
    proposal.turn_id += 1;
    assert!(auth.permits(&proposal));
    let fresh = auth
        .acquire(GrantOwner::Mcp, None, now + Duration::from_secs(1))
        .unwrap();
    assert!(!auth.release(old.id));
    assert_eq!(auth.current_owner(), Some(GrantOwner::Mcp));
    assert_eq!(auth.revoke(), ExecutionEpoch(13));
    assert!(!auth.permits(&proposal));
    auth.reactivate();
    let next = auth.acquire(GrantOwner::Mcp, None, now).unwrap();
    assert!(!auth.release(fresh.id));
    assert!(!auth.permits(&proposal));
    assert!(auth.permits(&ProposalOrigin {
        epoch: next.epoch,
        ..proposal
    }));
    assert!(auth.release(next.id));
}

#[tokio::test]
async fn ordinary_commands_and_grants_cannot_reactivate_blocked_states() {
    let io = Arc::new(Harness::default());
    let owner = io.start().await;
    for state in [
        SessionState::Paused,
        SessionState::Terminated,
        SessionState::Editing,
    ] {
        match state {
            SessionState::Paused => owner.pause().await.unwrap(),
            SessionState::Terminated => owner.stop().await.unwrap(),
            _ => owner.begin_edit().await.unwrap(),
        }
        let before = owner.status().await.unwrap();
        assert!(
            matches!(owner.command("type hello".into()).await, Err(ControlError::Blocked(s)) if s == state)
        );
        assert!(
            matches!(owner.acquire_grant(GrantOwner::Cli, None).await, Err(ControlError::Blocked(s)) if s == state)
        );
        assert!(
            matches!(owner.submit_with_owner(GrantOwner::Mcp, envelope(&before), text("hello")).await, Err(ControlError::Blocked(s)) if s == state)
        );
        assert_eq!(owner.status().await.unwrap().state, state);
        owner.resume().await.unwrap();
        assert_eq!(
            owner.status().await.unwrap().execution_epoch,
            before.execution_epoch
        );
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.brains.lock().unwrap().is_empty());
}

struct Monitored {
    desktop: FakeDesktop,
    caps: Capabilities,
    eof: AtomicBool,
}

impl DesktopBackend for Monitored {
    fn preflight<'a>(
        &'a self,
        target: &'a deskdive::desktop::TargetBinding,
    ) -> BoxFuture<'a, deskdive::desktop::CheckResult> {
        self.desktop.preflight(target)
    }
    fn capabilities(&self) -> Capabilities {
        self.caps
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        if self.eof.swap(false, Ordering::Relaxed) {
            stream::empty().boxed()
        } else {
            self.desktop.events()
        }
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.desktop.observe(request)
    }
    fn apply(
        &self,
        id: u64,
        action: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.desktop.apply(id, action, token)
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.desktop.release_all_inputs()
    }
}

#[tokio::test]
async fn only_eligible_sources_can_pause_or_stop_and_only_physical_f8_has_edges() {
    use InputSource::*;
    for (source, opt_in, interrupts, points) in [
        (Physical, false, true, false),
        (Physical, true, true, true),
        (Synthetic, true, false, false),
        (ExternalInjected, false, false, false),
        (ExternalInjected, true, true, false),
    ] {
        let io = Arc::new(Harness::default());
        let owner = io.start_with_config(config()).await;
        let key = |key: &str, pressed| InputEvent {
            source,
            at: tokio::time::Instant::now(),
            server_time_ms: None,
            kind: InputKind::Key {
                key: key.into(),
                pressed,
            },
        };
        assert_eq!(source.may_interrupt(opt_in), interrupts);
        assert_eq!(
            key("F8", true).f8_edge(opt_in),
            points.then_some(F8Edge::Down)
        );
        assert_eq!(
            key("F8", false).f8_edge(opt_in),
            points.then_some(F8Edge::Up)
        );
        assert_eq!(key("Escape", true).f8_edge(opt_in), None);
        let scroll = InputEvent {
            kind: InputKind::Scroll { delta: 1 },
            ..key("F8", false)
        };
        assert_eq!(io.review_scroll_owner(&scroll), None);
        for expected in [SessionState::Paused, SessionState::Terminated] {
            io.input.push(key("Escape", true));
            io.input.push(key("Escape", false));
            let status = owner.status().await.unwrap();
            assert_eq!(
                status.state,
                match source {
                    Physical => expected,
                    ExternalInjected if expected == SessionState::Terminated => expected,
                    _ => SessionState::Ready,
                }
            );
            let cause = match (source, status.state) {
                (Physical, SessionState::Paused) => Some(PauseCause::PhysicalTakeover),
                (ExternalInjected, SessionState::Paused) => Some(PauseCause::ExternalInput),
                _ => None,
            };
            assert_eq!(status.pause_cause, cause);
        }
    }
}

#[tokio::test]
async fn capture_only_monitor_eof_preserves_observation_without_authorizing_input() {
    let io = Arc::new(Harness::default());
    let desktop = FakeDesktop::new();
    let backend = Arc::new(Monitored {
        caps: Capabilities {
            capture: true,
            ..Default::default()
        },
        desktop: desktop.clone(),
        eof: true.into(),
    });
    let owner = start_control(config(), backend, io.clone(), None, models(&io))
        .await
        .unwrap();
    owner.observe(Default::default()).await.unwrap();
    let status = owner.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert_eq!(status.pause_cause, None);
    assert!(matches!(
        owner
            .reset_session(SessionResetReason::UserRequested)
            .await
            .unwrap(),
        SessionResetOutcome::Reset { .. }
    ));
    let status = owner.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    owner.observe(Default::default()).await.unwrap();
    let status = owner.status().await.unwrap();
    assert!(
        owner
            .submit(envelope(&status), text("blocked"))
            .await
            .is_err()
    );
    assert!(desktop.recorded().is_empty());
    assert_eq!(owner.status().await.unwrap().review_id, None);
}

#[tokio::test]
async fn task_seam_monitor_reconnect_needs_no_physical_input() {
    let io = Arc::new(Harness::default());
    let desktop = FakeDesktop::new();
    let backend = Arc::new(Monitored {
        caps: desktop.capabilities(),
        desktop: desktop.clone(),
        eof: true.into(),
    });
    let owner = start_control(
        ControlConfig {
            conversational_pointing: true,
            ..config()
        },
        backend,
        io.clone(),
        None,
        models(&io),
    )
    .await
    .unwrap();
    let paused = wait_for(SessionState::Paused, &owner).await;
    assert_eq!(paused.pause_cause, Some(PauseCause::MonitorLost));
    assert!(owner.resume().await.is_err());
    owner.reconnect_monitor().await.unwrap();
    assert_eq!(owner.status().await.unwrap().state, SessionState::Paused);
    owner.resume().await.unwrap();
    assert_eq!(
        owner.status().await.unwrap().execution_epoch,
        paused.execution_epoch
    );
    assert!(desktop.recorded().is_empty());
}

#[tokio::test]
async fn intervention_capability_and_live_input_monitor_are_independent_prerequisites() {
    for no_source in [false, true] {
        let io = Arc::new(Harness::default());
        let desktop = FakeDesktop::new();
        let mut caps = desktop.capabilities();
        if no_source {
            caps.intervention = None
        } else {
            caps.physical_input_monitoring = false
        }
        let backend = Arc::new(Monitored {
            desktop: desktop.clone(),
            caps,
            eof: false.into(),
        });
        let owner = start_control(config(), backend, io.clone(), None, models(&io))
            .await
            .unwrap();
        for update in [text("hello"), query_click("Delete")] {
            let status = owner.status().await.unwrap();
            assert!(matches!(
                owner.submit(envelope(&status), update).await,
                Err(ControlError::Desktop(DesktopError::Unavailable(_)))
            ));
        }
        assert!(io.goals.lock().unwrap().is_empty());
        assert!(desktop.recorded().is_empty());
        owner.set_task_kind(TaskKind::Plan).await.unwrap();
        let status = owner.status().await.unwrap();
        assert!(matches!(
            owner
                .submit(envelope(&status), text("preview"))
                .await
                .unwrap(),
            ResultMsg::Planned { .. }
        ));
        assert!(desktop.recorded().is_empty());
    }
}

fn isolated_memory(test: &str) -> Option<(ControlConfig, MemoryStore)> {
    const CHILD: &str = "DESKDIVE_CONTROL_MEMORY_HOME";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .env("HOME", root.path())
                .env("USERPROFILE", root.path())
                .env(CHILD, root.path())
                .args(["--exact", test, "--test-threads=1", "-q"])
                .status()
                .unwrap()
                .success()
        );
        return None;
    }
    let home = std::env::home_dir().unwrap();
    assert_eq!(home.as_os_str(), std::env::var_os(CHILD).unwrap());
    let mut cfg = config();
    cfg.memory.enabled = true;
    let store = MemoryStore::new(
        deskdive::config::default_config_dir().unwrap(),
        &cfg.memory.profile,
    )
    .unwrap();
    Some((cfg, store))
}

#[tokio::test]
async fn dormant_http_reload_during_observation_never_replays_deleted_memory() {
    use futures::StreamExt;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::Notify;

    struct Http {
        brain: Arc<dyn Brain>,
        barrier: Arc<Notify>,
        opens: AtomicUsize,
    }
    impl Brain for Http {
        fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            let barrier = self.barrier.clone();
            self.brain
                .open(ctx, input)
                .inspect(move |event| {
                    if matches!(event, Ok(BrainEvent::BarrierReady(_))) {
                        barrier.notify_one();
                    }
                })
                .boxed()
        }
    }

    let Some((mut cfg, store)) =
        isolated_memory("dormant_http_reload_during_observation_never_replays_deleted_memory")
    else {
        return;
    };
    let saved = store
        .replace(store.load().unwrap().revision, "deleted reference")
        .unwrap();
    cfg.memory.snapshot = Some(saved.clone());
    let done =
        serde_json::json!({"choices":[{"message":{"content":"done"},"finish_reason":"stop"}]});
    let (endpoint, server) = fixture::http(vec![done.clone(), done]).await;
    let http = Arc::new(Http {
        brain: brain::build(&fixture::profile("openai-compat", Some(endpoint)), None).unwrap(),
        barrier: Default::default(),
        opens: Default::default(),
    });
    let io = Arc::new(Harness::default());
    let mut bundle = models(&io);
    bundle.brain = http.clone();
    let owner = start_control(cfg, io.clone(), io.clone(), None, bundle)
        .await
        .unwrap();
    owner
        .command_with_origin(CommandOrigin::LocalText, "first prompt".into())
        .await
        .unwrap();
    io.stall_capture.store(true, Ordering::Relaxed);
    let caller = owner.clone();
    let capture = tokio::spawn(async move { caller.observe(Default::default()).await });
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"capturing") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    store.replace(saved.revision, "").unwrap();
    owner.reload_memory().await.unwrap();
    timeout(Duration::from_secs(2), http.barrier.notified())
        .await
        .unwrap();
    io.stall_capture.store(false, Ordering::Relaxed);
    io.resume_capture.notify_one();
    capture.await.unwrap().unwrap();
    owner
        .command_with_origin(CommandOrigin::LocalText, "next prompt".into())
        .await
        .unwrap();
    let requests = timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(http.opens.load(Ordering::Relaxed), 1);
    assert!(requests[0].body.to_string().contains("deleted reference"));
    assert!(!requests[1].body.to_string().contains("deleted reference"));
}

#[tokio::test]
async fn paused_reload_retains_the_snapshot_until_the_next_dialogue() {
    let Some((cfg, store)) =
        isolated_memory("paused_reload_retains_the_snapshot_until_the_next_dialogue")
    else {
        return;
    };
    let io = Arc::new(Harness::default());
    let owner = io.start_with_config(cfg).await;
    owner.pause().await.unwrap();
    let snapshot = store
        .replace(store.load().unwrap().revision, "captured while paused")
        .unwrap();
    owner.reload_memory().await.unwrap();
    store
        .replace(snapshot.revision, "later disk change")
        .unwrap();
    assert!(io.brains.lock().unwrap().is_empty());
    assert_eq!(owner.status().await.unwrap().state, SessionState::Paused);
    owner.resume().await.unwrap();
    owner.command("describe the screen".into()).await.unwrap();
    let brains = io.brains.lock().unwrap();
    assert_eq!(brains[0].0.memory.snapshot.as_ref(), Some(&snapshot));
}

struct Records(mpsc::UnboundedSender<TelemetryEvent>);
impl TelemetrySink for Records {
    fn record(&self, event: TelemetryEvent) -> std::io::Result<()> {
        self.0.send(event).map_err(std::io::Error::other)
    }
}

fn telemetry() -> (ControlRuntime, mpsc::UnboundedReceiver<TelemetryEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        ControlRuntime {
            telemetry: Some((Arc::new(Records(tx)), "local".into(), "fixture".into())),
            ..Default::default()
        },
        rx,
    )
}

async fn without_brain(
    io: &Arc<Harness>,
    cfg: ControlConfig,
    runtime: ControlRuntime,
) -> ControlHandle {
    let root = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(root.path().join("env"));
    let mut bundle = routing::build_models_for_app(&AppConfig::default(), &store).unwrap();
    if io.capabilities.speech_input {
        bundle.speech = io.clone();
        bundle.capabilities.speech_input = true;
    }
    ControlHandle::start_with_runtime(
        cfg,
        io.clone(),
        io.clone(),
        Some(io.clone()),
        bundle,
        runtime,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn disabled_brain_keeps_remember_local_and_explicit() {
    let Some((cfg, store)) = isolated_memory("disabled_brain_keeps_remember_local_and_explicit")
    else {
        return;
    };
    let io = Arc::new(Harness::default());
    let owner = without_brain(&io, cfg, ControlRuntime::default()).await;
    let before = owner.status().await.unwrap();
    assert!(matches!(
        owner
            .command_with_origin(CommandOrigin::Mcp, "remember remote note".into())
            .await,
        Err(ControlError::InvalidRequest(_))
    ));
    owner.command("remember local note".into()).await.unwrap();
    assert_eq!(store.load().unwrap().text, "local note");
    assert_eq!(owner.status().await.unwrap(), before);
}

#[tokio::test]
async fn legacy_disabled_brain_with_timeout_is_rejected_before_turn() {
    let routes = RoutingConfig::from_toml_str(
        r#"
[routing]
brain = "off"
speech = "disabled"
motor = "direct"
verify = "os"
[profiles.off]
adapter = "disabled"
timeout_secs = 7
"#,
    )
    .unwrap();
    let io = Arc::new(Harness::default());
    let owner = start_control(
        config(),
        io.clone(),
        io.clone(),
        None,
        routing::build_models(&routes).unwrap(),
    )
    .await
    .unwrap();
    let before = owner.status().await.unwrap();
    assert!(matches!(
        owner.command("describe this window".into()).await,
        Err(ControlError::Model(ModelError::Unavailable(_)))
    ));
    assert_eq!(owner.status().await.unwrap(), before);
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn attached_disabled_brain_rejects_before_contending_for_the_mcp_grant() {
    use deskdive::{
        daemon::{DaemonServer, IpcRequest, IpcResponse},
        telemetry::JsonlLedger,
    };
    let io = Arc::new(Harness::default());
    let owner = without_brain(&io, config(), ControlRuntime::default()).await;
    let root = tempfile::tempdir().unwrap();
    let server = DaemonServer::new(
        owner.clone(),
        io.clone(),
        root.path().join("settings.toml"),
        &AppConfig::default(),
        JsonlLedger::new(root.path().join("ledger")).unwrap(),
    )
    .unwrap();
    let grant = owner
        .acquire_grant(GrantOwner::Mcp, None)
        .await
        .unwrap()
        .unwrap();
    let before = owner.status().await.unwrap();
    let response = server
        .request(IpcRequest::Prompt {
            text: "describe the screen".into(),
        })
        .await;
    assert!(
        matches!(&response, IpcResponse::Error { code, .. } if code == "brain_disabled"),
        "{response:?}"
    );
    assert_eq!(owner.status().await.unwrap(), before);
    owner.release_grant(grant.id).await.unwrap();
    assert!(matches!(
        server
            .request(IpcRequest::Prompt {
                text: "scroll down".into()
            })
            .await,
        IpcResponse::CommandOutcome(CommandOutcome::Completed)
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn disabled_brain_rejects_prompts_without_a_turn_or_grant_loss() {
    let io = Arc::new(Harness::default());
    let (runtime, mut records) = telemetry();
    let owner = without_brain(&io, config(), runtime).await;
    let grant = owner
        .acquire_grant(GrantOwner::Mcp, None)
        .await
        .unwrap()
        .unwrap();
    owner.observe(Default::default()).await.unwrap();
    let before = owner.status().await.unwrap();
    let result = owner
        .command_with_origin(CommandOrigin::Mcp, "describe this window".into())
        .await;
    assert_eq!(owner.status().await.unwrap(), before);
    assert!(matches!(
        result,
        Err(ControlError::Model(ModelError::Unavailable(_)))
    ));
    assert_eq!(
        owner.acquire_grant(GrantOwner::Cli, None).await.unwrap(),
        Err(GrantOwner::Mcp)
    );
    owner.release_grant(grant.id).await.unwrap();
    assert_eq!(owner.status().await.unwrap().grant_owner, None);

    owner.command("scroll down".into()).await.unwrap();
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Scroll { delta: -3, .. })]
    ));
    let TelemetryEvent::History(record) = timeout(Duration::from_secs(2), records.recv())
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("missing instant command history")
    };
    assert_eq!(record.turn_id, 1);
    assert!(matches!(record.steps.steps(), [step] if step.action == HistoryAction::Scroll));
}

#[tokio::test]
async fn disabled_brain_reports_editor_rejection_after_explicit_resume() {
    let io = Arc::new(Harness::default());
    let owner = without_brain(&io, config(), ControlRuntime::default()).await;
    owner.begin_edit().await.unwrap();
    let editing = owner.status().await.unwrap();
    assert!(matches!(
        owner.command("describe this window".into()).await,
        Err(ControlError::Blocked(SessionState::Editing))
    ));
    let mut events = owner.events().await.unwrap();
    io.hud
        .push(OverlayEvent::SubmitCommand("describe this window".into()));
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv()).await.unwrap(),
        Ok(SessionEvent::Error(message)) if message.contains("No brain selected")
    ));
    let ready = owner.status().await.unwrap();
    assert_eq!(
        ready,
        ControlStatus {
            state: SessionState::Ready,
            ..editing
        }
    );
    assert!(matches!(
        owner.reset_session(SessionResetReason::UserRequested).await.unwrap(),
        SessionResetOutcome::Reset { session_id, .. } if session_id != ready.session_id
    ));
    owner.stop().await.unwrap();
    assert!(matches!(
        owner.command("describe this window".into()).await,
        Err(ControlError::Blocked(SessionState::Terminated))
    ));
}

#[tokio::test]
async fn disabled_brain_keeps_listening_without_claiming_a_voice_grant() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let owner = without_brain(&io, config(), ControlRuntime::default()).await;
    let listening = owner.status().await.unwrap();
    assert_eq!(listening.state, SessionState::Listening);
    let mut events = owner.events().await.unwrap();
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![3])
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), events.recv()).await.unwrap(),
        Ok(SessionEvent::Error(message)) if message.contains("No brain selected")
    ));
    assert_eq!(owner.status().await.unwrap(), listening);
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn disabled_brain_preserves_browser_shortcuts_only_with_live_browser_focus() {
    let io = Arc::new(Harness::default());
    let desktop = Arc::new(FakeDesktop::new());
    let owner = start_control(
        config(),
        desktop.clone(),
        io,
        None,
        routing::build_models(&RoutingConfig::default()).unwrap(),
    )
    .await
    .unwrap();
    desktop.set_active_window(Some(WindowInfo {
        id: "browser".into(),
        app: Some("Firefox".into()),
        title: "Inbox".into(),
        editable: None,
        bounds: None,
    }));
    assert_eq!(
        owner
            .command_with_origin(CommandOrigin::Cli, "next tab".into())
            .await
            .unwrap(),
        CommandOutcome::AppliedUnverified
    );
    assert!(matches!(
        desktop.recorded().as_slice(),
        [Primitive::Key { chord }] if chord == &["Ctrl", "Tab"]
    ));

    desktop.set_active_window(None);
    let ready = owner.status().await.unwrap();
    assert!(matches!(
        owner.command("next tab".into()).await,
        Err(ControlError::Model(ModelError::Unavailable(_)))
    ));
    assert_eq!(owner.status().await.unwrap(), ready);
    assert_eq!(desktop.recorded().len(), 1);
}

#[tokio::test]
async fn disabled_brain_browser_focus_check_does_not_occupy_the_pointer() {
    let io = Arc::new(Harness {
        stall_capture: true.into(),
        ..Default::default()
    });
    let owner = without_brain(&io, config(), ControlRuntime::default()).await;
    let client = owner.clone();
    let pending = tokio::spawn(async move { client.command("next tab".into()).await });
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"capturing") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    io.physical(InputKind::Motion { dx: 40., dy: 0. });
    assert_eq!(owner.status().await.unwrap().state, SessionState::Ready);
    owner.stop().await.unwrap();
    assert!(pending.await.unwrap().is_err());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disabled_brain_preserves_running_mcp_work_until_physical_takeover() {
    let io = Arc::new(Harness::default());
    let owner = without_brain(&io, config(), ControlRuntime::default()).await;
    let proposal = envelope(&owner.status().await.unwrap());
    let client = owner.clone();
    let pending = tokio::spawn(async move {
        client
            .submit_with_owner(GrantOwner::Mcp, proposal, text("slow"))
            .await
    });
    let running = wait_for(SessionState::Running, &owner).await;
    assert_eq!(running.grant_owner, Some(GrantOwner::Mcp));
    let captures = io.captures.load(Ordering::Relaxed);
    assert!(matches!(
        owner.command("describe the screen".into()).await,
        Err(ControlError::Model(ModelError::Unavailable(_)))
    ));
    assert!(matches!(
        owner
            .command_with_origin(CommandOrigin::CommittedSpeech, "next tab".into())
            .await,
        Err(ControlError::Busy(GrantOwner::Mcp))
    ));
    assert_eq!(io.captures.load(Ordering::Relaxed), captures);
    assert_eq!(owner.status().await.unwrap(), running);
    assert!(!pending.is_finished());

    io.physical(InputKind::Motion { dx: 40., dy: 0. });
    let paused = wait_for(SessionState::Paused, &owner).await;
    assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
    assert_eq!(paused.grant_owner, None);
    assert_ne!(paused.execution_epoch, running.execution_epoch);
    assert!(matches!(
        pending.await.unwrap(),
        Err(ControlError::Blocked(SessionState::Paused))
    ));
    for command in ["describe the screen", "scroll down"] {
        assert!(matches!(
            owner.command(command.into()).await,
            Err(ControlError::Blocked(SessionState::Paused))
        ));
    }
    assert_eq!(owner.status().await.unwrap(), paused);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn external_turn_settles_ready_or_listening_and_records_monitor_local_geometry() {
    let display = |id: &str, x| MonitorInfo {
        id: id.into(),
        primary: x == 0,
        scale_factor: 1.,
        work_area: None,
        bounds: Rect {
            x,
            y: 0,
            width: 101,
            height: 101,
        },
    };
    for listening in [false, true] {
        let io = Arc::new(Harness {
            capabilities: ModelCapabilities {
                speech_input: listening,
                ..Default::default()
            },
            ..Default::default()
        });
        // Enumeration order differs from the display ordering used by replay.
        let desktop = Arc::new(
            FakeDesktop::with_monitors(vec![display("main", 0), display("left", -101)]).unwrap(),
        );
        let (runtime, mut events) = telemetry();
        let owner = ControlHandle::start_with_runtime(
            ControlConfig {
                pacing: ActionPacing::Fast,
                ..config()
            },
            desktop.clone(),
            io.clone(),
            Some(io.clone()),
            models(&io),
            runtime,
        )
        .await
        .unwrap();
        let idle = if listening {
            SessionState::Listening
        } else {
            SessionState::Ready
        };
        for (action, update) in [
            (HistoryAction::Click, query_click("File")),
            (
                HistoryAction::Scroll,
                Update::Ready(Action::Scroll {
                    target: Target::Query("List".into()),
                    delta: 1,
                }),
            ),
            (
                HistoryAction::Drag,
                Update::Ready(Action::Drag {
                    from: Target::Point(NormPoint { x: 0., y: 0. }),
                    to: Target::Query("Folder".into()),
                }),
            ),
        ] {
            owner
                .observe(CaptureRequest {
                    monitor_id: Some("main".into()),
                    max_size: Some((32, 32)),
                    full_desktop: false,
                })
                .await
                .unwrap();
            let status = owner.status().await.unwrap();
            let result = owner
                .submit_with_owner(GrantOwner::Mcp, envelope(&status), update)
                .await
                .unwrap();
            assert!(
                matches!(result, ResultMsg::Verified(_)),
                "expected Verified, got {result:?}"
            );
            let after = owner.status().await.unwrap();
            assert_eq!(after.state, idle);
            assert_eq!(after.grant_owner, None);
            assert_eq!(after.execution_epoch, status.execution_epoch);
            let TelemetryEvent::History(record) = timeout(Duration::from_secs(2), events.recv())
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("missing turn history")
            };
            assert_eq!(record.state, idle);
            let [step] = record.steps.steps() else {
                panic!("expected one action")
            };
            assert_eq!(step.action, action);
            assert_eq!(step.display_ref, 1);
            assert_eq!(step.disposition, HistoryDisposition::Verified);
            match (action, step.descriptor) {
                (HistoryAction::Drag, HistoryDescriptor::Vector { from, to }) => {
                    let union = Rect {
                        x: -101,
                        y: 0,
                        width: 202,
                        height: 101,
                    };
                    assert_eq!(NormPoint::from(from).to_pixel(union).unwrap(), (0, 0));
                    assert_eq!(NormPoint::from(to).to_pixel(union).unwrap(), (25, 75));
                }
                (HistoryAction::Click | HistoryAction::Scroll, HistoryDescriptor::Point(point)) => {
                    assert_eq!(NormPoint::from(point), NormPoint { x: 0.25, y: 0.75 });
                }
                _ => panic!("wrong recorded geometry"),
            }
        }
    }
}

mod pointer_hints {
    use super::*;
    use deskdive::{
        host::{
            ClientId, CompanionSignal, ExternalHost, ExternalReply, ExternalRequest, PointerHint,
        },
        session_events::{SessionEventStream, SessionFact},
    };

    struct Conversation {
        io: Arc<Harness>,
        desktop: Arc<FakeDesktop>,
        owner: ControlHandle,
        client: ClientId,
        hint: PointerHint,
        physical_point: NormPoint,
    }

    impl Conversation {
        async fn start() -> Self {
            Self::with_pointer(true).await
        }

        async fn with_pointer(present: bool) -> Self {
            let io = Arc::new(Harness {
                capabilities: ModelCapabilities {
                    brain_video: true,
                    ..Default::default()
                },
                ..Default::default()
            });
            let display = MonitorInfo {
                id: "main".into(),
                primary: true,
                scale_factor: 1.,
                work_area: None,
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 101,
                    height: 101,
                },
            };
            let desktop = Arc::new(FakeDesktop::with_monitors(vec![display]).unwrap());
            if !present {
                desktop.inject_physical(InputKind::Motion { dx: 200., dy: 0. });
            }
            let mut cfg = ControlConfig {
                conversational_pointing: true,
                ..config()
            };
            cfg.companion.enabled = true;
            cfg.companion.allow_pointer_hint = true;
            cfg.session_events.enabled = true;
            let owner = start_control(cfg, desktop.clone(), io.clone(), None, models(&io))
                .await
                .unwrap();
            let ExternalReply::Registered(caps) = owner
                .request(ExternalRequest::RegisterClient)
                .await
                .unwrap()
            else {
                panic!()
            };
            let mut events = owner.events().await.unwrap();
            owner.command("describe this window".into()).await.unwrap();
            let frame = desktop.observations().pop().unwrap();
            let tx = io.brains.lock().unwrap()[0].1.clone();
            let epoch = PromptEpoch {
                connection_id: ConnectionId(45),
                prompt_epoch: EpochId(2),
            };
            tx.unbounded_send(BrainEvent::EpochStarted {
                connection_id: epoch.connection_id,
                prompt_epoch: epoch.prompt_epoch,
            })
            .unwrap();
            tx.unbounded_send(BrainEvent::FrameDelivery {
                epoch,
                delivery: FrameDelivery::Sent(frame.observation_id),
            })
            .unwrap();
            tx.unbounded_send(BrainEvent::TextDelta("visible".into()))
                .unwrap();
            timeout(Duration::from_secs(2), async {
                while !matches!(events.recv().await.unwrap(), SessionEvent::Text(text) if text == "visible") {}
            }).await.unwrap();
            let hint = PointerHint {
                source: ObservationRef {
                    surface_id: desktop.binding().reference.surface_id,
                    observation_id: frame.observation_id.try_into().unwrap(),
                },
                display_id: frame.monitors[0].id.clone(),
                bounds: frame.bounds,
                topology_revision: 1,
                point: NormPoint { x: 0.6, y: 0.5 },
                ttl_ms: 5000,
            };
            Self {
                io,
                desktop,
                owner,
                client: caps.client_scope,
                hint,
                physical_point: frame
                    .pointer
                    .map_or(NormPoint { x: 0., y: 0. }, |p| p.point),
            }
        }

        fn request(&self, sequence: u64, hint: PointerHint) -> ExternalRequest {
            ExternalRequest::Companion {
                client: self.client,
                sequence,
                signal: CompanionSignal::PointerHint(hint),
            }
        }

        fn points(&self) -> Vec<Option<NormPoint>> {
            self.io
                .brain_inputs
                .lock()
                .unwrap()
                .iter()
                .filter_map(|input| match input {
                    BrainInput::Pointing { cue, .. } => Some(cue.point),
                    _ => None,
                })
                .collect()
        }

        async fn wait_points(&self, count: usize) -> Vec<Option<NormPoint>> {
            timeout(Duration::from_secs(2), async {
                loop {
                    let points = self.points();
                    if points.len() >= count {
                        break points;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap()
        }
    }

    #[tokio::test]
    async fn physical_f8_without_pointer_clears_hint_and_recovers_clean_frame() {
        let c = Conversation::with_pointer(false).await;
        assert!(c.desktop.observations().last().unwrap().pointer.is_none());
        c.owner.request(c.request(1, c.hint.clone())).await.unwrap();
        c.wait_points(1).await;
        c.desktop.inject_physical(InputKind::Key {
            key: "F8".into(),
            pressed: true,
        });
        assert_eq!(c.wait_points(2).await, [Some(c.hint.point), None]);
        assert!(c.io.pointer_hint.lock().unwrap().is_none());
        assert!(c.io.pointing_cue.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn physical_f8_takes_precedence_and_stale_hints_cannot_alter_the_cue() {
        let conversation = Conversation::start().await;
        let Conversation {
            owner,
            desktop,
            io,
            hint,
            physical_point,
            ..
        } = &conversation;
        let initial = owner.status().await.unwrap();
        for (index, invalid) in [
            PointerHint {
                bounds: Rect {
                    width: hint.bounds.width + 1,
                    ..hint.bounds
                },
                ..hint.clone()
            },
            PointerHint {
                display_id: "other".into(),
                ..hint.clone()
            },
            PointerHint {
                topology_revision: hint.topology_revision + 1,
                ..hint.clone()
            },
            PointerHint {
                source: ObservationRef {
                    observation_id: (hint.source.observation_id.get() + 1).try_into().unwrap(),
                    ..hint.source
                },
                ..hint.clone()
            },
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                owner
                    .request(conversation.request(index as u64 + 1, invalid))
                    .await
                    .is_err()
            );
            assert!(io.pointer_hint.lock().unwrap().is_none());
            assert!(conversation.points().is_empty());
        }
        assert!(matches!(
            owner
                .request(conversation.request(5, hint.clone()))
                .await
                .unwrap(),
            ExternalReply::Acknowledged
        ));
        assert_eq!(conversation.wait_points(1).await, [Some(hint.point)]);
        assert_eq!(io.pointer_hint.lock().unwrap().as_ref(), Some(hint));
        let f8 = |pressed| InputKind::Key {
            key: "F8".into(),
            pressed,
        };
        desktop.inject_synthetic(f8(true));
        owner.status().await.unwrap();
        assert_eq!(io.pointer_hint.lock().unwrap().as_ref(), Some(hint));
        assert_eq!(*io.pointing_cue.lock().unwrap(), None);

        desktop.inject_physical(f8(true));
        assert_eq!(
            conversation.wait_points(2).await,
            [Some(hint.point), Some(*physical_point)]
        );
        assert!(io.pointer_hint.lock().unwrap().is_none());
        assert_eq!(*io.pointing_cue.lock().unwrap(), Some(*physical_point));
        desktop.inject_physical(f8(true));
        assert!(
            owner
                .request(conversation.request(6, hint.clone()))
                .await
                .is_err()
        );
        assert_eq!(*io.pointing_cue.lock().unwrap(), Some(*physical_point));
        desktop.inject_physical(f8(false));
        assert_eq!(
            conversation.wait_points(3).await,
            [Some(hint.point), Some(*physical_point), None]
        );
        desktop.inject_physical(InputKind::Motion { dx: 1., dy: 0. });
        let after = owner.status().await.unwrap();
        assert!(io.pointer_hint.lock().unwrap().is_none());
        assert_eq!(*io.pointing_cue.lock().unwrap(), None);
        assert_eq!(
            (
                after.state,
                after.execution_epoch,
                after.grant_owner,
                after.review_id
            ),
            (
                SessionState::Running,
                initial.execution_epoch,
                initial.grant_owner,
                None
            )
        );
        assert!(desktop.recorded().is_empty());
        assert!(
            !owner
                .session_events()
                .await
                .unwrap()
                .read_after(0)
                .iter()
                .any(|event| matches!(
                    event.fact,
                    SessionFact::ActionProposed { .. }
                        | SessionFact::ActuationSettled { .. }
                        | SessionFact::ReviewSettled { .. }
                ))
        );
    }

    #[tokio::test]
    async fn changing_topology_retires_an_active_hint_on_the_brain_and_hud() {
        let conversation = Conversation::start().await;
        let Conversation {
            owner,
            desktop,
            io,
            hint,
            ..
        } = &conversation;
        owner
            .request(conversation.request(1, hint.clone()))
            .await
            .unwrap();
        assert_eq!(conversation.wait_points(1).await, [Some(hint.point)]);
        let mut monitors = desktop.observations().pop().unwrap().monitors;
        monitors.push(MonitorInfo {
            id: "second".into(),
            primary: false,
            scale_factor: 1.,
            work_area: None,
            bounds: Rect {
                x: hint.bounds.width as i32,
                ..hint.bounds
            },
        });
        // Keep the original display's geometry identical while changing topology.
        desktop.set_monitors(monitors).unwrap();
        let new = owner
            .observe(CaptureRequest {
                monitor_id: Some(hint.display_id.clone()),
                max_size: None,
                full_desktop: false,
            })
            .await
            .unwrap();
        assert_eq!(new.bounds, hint.bounds);
        assert_ne!(new.observation_id, hint.source.observation_id.get());
        assert_eq!(conversation.wait_points(2).await, [Some(hint.point), None]);
        assert!(
            owner
                .request(conversation.request(2, hint.clone()))
                .await
                .is_err()
        );
        assert!(
            io.pointer_hint.lock().unwrap().is_none(),
            "old hint remains rendered after topology change"
        );
        assert_eq!(*io.pointing_cue.lock().unwrap(), None);
        assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
        assert!(desktop.recorded().is_empty());
    }
}

mod bounded_hold {
    use super::*;
    use deskdive::{
        host::{
            ActRequest, Assessment, ClientId, ExternalAction, ExternalHost, ExternalReply,
            ExternalRequest, RequestId, RequestState, SubmissionOutcome,
        },
        session_events::{EventReader, SessionEventStream, SessionFact},
    };
    use std::{
        num::NonZeroU16,
        sync::{Mutex, atomic::AtomicUsize},
    };
    use tokio::{
        sync::Notify,
        time::{Instant as MonoInstant, sleep},
    };

    #[derive(Default)]
    struct HoldDesktop {
        io: Arc<Harness>,
        stall_down: bool,
        stall_renewal: bool,
        protected: AtomicBool,
        renewal_checks: Mutex<Vec<MonoInstant>>,
        stall_release: bool,
        press_started: Notify,
        down_gate: Notify,
        down_finished: Notify,
        release_started: Notify,
        release_gate: Notify,
        fail_release: AtomicBool,
        pressed: AtomicBool,
        downs: AtomicUsize,
        releases: AtomicUsize,
        released_at: Mutex<Vec<MonoInstant>>,
    }

    impl DesktopBackend for HoldDesktop {
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.io.observe(request)
        }
        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            self.io.apply(id, primitive, token)
        }
        fn preflight<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
            if self.pressed.load(Ordering::SeqCst) {
                self.renewal_checks.lock().unwrap().push(MonoInstant::now());
                if self.stall_renewal {
                    return Box::pin(std::future::pending());
                }
            }
            self.io.preflight(target)
        }
        fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
            if self.protected.load(Ordering::SeqCst) {
                Box::pin(async { Ok(TextEntryEvidence::Protected) })
            } else {
                self.io.text_entry_evidence()
            }
        }
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.io.events()
        }
        fn capabilities(&self) -> Capabilities {
            self.io.capabilities()
        }
        fn supports_hold(&self) -> bool {
            true
        }
        fn press_group(
            &self,
            inputs: HeldGroup,
            _: TargetBinding,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DesktopError>> {
            Box::pin(async move {
                assert_eq!(inputs, group());
                self.downs.fetch_add(1, Ordering::SeqCst);
                self.press_started.notify_one();
                // Model a native down already in flight, which can still land
                // after its caller has revoked the cancellation token.
                if self.stall_down {
                    self.down_gate.notified().await;
                }
                assert!(!self.pressed.swap(true, Ordering::SeqCst));
                self.down_finished.notify_one();
                Ok(())
            })
        }
        fn held_inputs(&self) -> Option<HeldInputs> {
            let mut held = HeldInputs::default();
            if self.pressed.load(Ordering::SeqCst) {
                held.keys.push("f2".into());
                held.modifiers.push(Modifier::Shift);
            }
            Some(held)
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            Box::pin(async move {
                self.releases.fetch_add(1, Ordering::SeqCst);
                self.release_started.notify_one();
                if self.stall_release {
                    self.release_gate.notified().await;
                }
                if self.fail_release.load(Ordering::SeqCst) {
                    return Err(DesktopError::Backend("up failed".into()));
                }
                if self.pressed.swap(false, Ordering::SeqCst) {
                    self.released_at.lock().unwrap().push(MonoInstant::now());
                }
                Ok(())
            })
        }
    }

    fn group() -> HeldGroup {
        HeldGroup::Keys {
            keys: HeldKeys::One(["f2".into()]),
            modifier: Some(Modifier::Shift),
        }
    }

    async fn start(desktop: &Arc<HoldDesktop>, mut cfg: ControlConfig) -> ControlHandle {
        cfg.session_events.enabled = true;
        start_control(
            cfg,
            desktop.clone(),
            desktop.io.clone(),
            None,
            models(&desktop.io),
        )
        .await
        .unwrap()
    }

    async fn observe(owner: &ControlHandle, client: ClientId) -> ObservationRef {
        let ExternalReply::Image { viewport, .. } = owner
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
            panic!("observation unavailable")
        };
        viewport.source
    }

    async fn client(owner: &ControlHandle) -> (ClientId, ObservationRef) {
        let ExternalReply::Registered(caps) = owner
            .request(ExternalRequest::RegisterClient)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert!(caps.surface.gestures.hold);
        assert_eq!(caps.surface.max_hold_ms, 10_000);
        let client = caps.client_scope;
        assert!(matches!(
            owner
                .request(ExternalRequest::BeginTurn {
                    client,
                    request_id: RequestId(1)
                })
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Begun(_))
        ));
        (client, observe(owner, client).await)
    }

    fn hold(
        client: ClientId,
        request_id: u64,
        observation: ObservationRef,
        ms: u16,
    ) -> ExternalRequest {
        ExternalRequest::Act {
            client,
            request_id: RequestId(request_id),
            action: ActRequest {
                observation,
                coordinates: Default::default(),
                options: Default::default(),
                action: ExternalAction::Hold(HoldSpec {
                    inputs: group(),
                    duration_ms: NonZeroU16::new(ms).unwrap(),
                }),
            },
        }
    }

    async fn wait_phase(owner: &ControlHandle, phase: HoldState) -> ControlStatus {
        timeout(Duration::from_secs(2), async {
            loop {
                let status = owner.status().await.unwrap();
                if status.supervision.as_ref().unwrap().hold == phase {
                    break status;
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("hold never reached {phase:?}"))
    }

    fn takeover(desktop: &HoldDesktop) -> MonoInstant {
        let t0 = MonoInstant::now();
        desktop.io.input.push(InputEvent {
            source: InputSource::Physical,
            at: t0,
            server_time_ms: None,
            kind: InputKind::Key {
                key: "Escape".into(),
                pressed: true,
            },
        });
        t0
    }

    fn settlement(
        reader: &EventReader,
    ) -> (
        StepRef,
        DispatchDisposition,
        deskdive::session_events::HeldInputCounts,
    ) {
        let settled = reader
            .read_after(0)
            .into_iter()
            .filter_map(|event| match event.fact {
                SessionFact::ActuationSettled {
                    step,
                    dispatch,
                    held_inputs,
                    evidence,
                    ..
                } => {
                    assert!(evidence.dispatched_against.is_some());
                    Some((step, dispatch, held_inputs))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(settled.len(), 1, "{settled:?}");
        settled.into_iter().next().unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn renewable_hold_has_one_down_and_one_up_at_each_requested_end() {
        for ms in [1, 999, 1000, 1001, 3000, 10_000] {
            let desktop = Arc::new(HoldDesktop::default());
            let owner = start(&desktop, config()).await;
            let reader = owner.session_events().await.unwrap();
            let (client, source) = client(&owner).await;
            let start = MonoInstant::now();
            let result = owner.request(hold(client, 2, source, ms)).await.unwrap();
            assert!(
                matches!(result, ExternalReply::Result(RequestState::Submitted(_))),
                "{ms}: {result:?}"
            );
            let end = start + Duration::from_millis(ms.into());
            assert_eq!(*desktop.released_at.lock().unwrap(), [end]);
            assert_eq!(desktop.downs.load(Ordering::SeqCst), 1);
            assert!(desktop.held_inputs().unwrap().clear());
            let (_, dispatch, held) = settlement(&reader);
            assert_eq!(dispatch, DispatchDisposition::Dispatched);
            assert_eq!(held, (&HeldInputs::default()).into());
            let checks = desktop.renewal_checks.lock().unwrap();
            let expected = (25..ms)
                .step_by(25)
                .map(|n| start + Duration::from_millis(n.into()));
            assert!(checks.iter().copied().eq(expected), "{ms}: {checks:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_renewal_cannot_delay_the_watchdog_or_claim_full_execution() {
        let desktop = Arc::new(HoldDesktop {
            stall_renewal: true,
            ..Default::default()
        });
        let owner = start(&desktop, config()).await;
        let reader = owner.session_events().await.unwrap();
        let (client, source) = client(&owner).await;
        let start = MonoInstant::now();
        let result = timeout(
            STOP_DEADLINE,
            owner.request(hold(client, 2, source, 10_000)),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(result, ExternalReply::Result(RequestState::Submitted(reply))
            if matches!(reply.outcome, SubmissionOutcome::Applied { verification: Assessment::Unavailable(_), .. }))
        );
        assert_eq!(
            *desktop.renewal_checks.lock().unwrap(),
            [start + Duration::from_millis(25)]
        );
        assert_eq!(
            *desktop.released_at.lock().unwrap(),
            [start + Duration::from_millis(60)]
        );
        assert!(desktop.held_inputs().unwrap().clear());
        let (_, dispatch, held) = settlement(&reader);
        assert_eq!(dispatch, DispatchDisposition::Partial);
        assert_eq!(held, (&HeldInputs::default()).into());
    }

    #[tokio::test(start_paused = true)]
    async fn returning_the_grant_interrupts_a_hold_before_lease_expiry() {
        let desktop = Arc::new(HoldDesktop::default());
        let owner = start(&desktop, config()).await;
        let (client, source) = client(&owner).await;
        let active = owner.clone();
        let task = tokio::spawn(async move { active.request(hold(client, 2, source, 3000)).await });
        let held = wait_phase(&owner, HoldState::Held).await;
        assert_eq!(held.grant_owner, Some(GrantOwner::Mcp));
        let start = MonoInstant::now();
        // The fresh Owner issued its first grant to this Hold.
        owner.release_grant(GrantId(1)).await.unwrap();
        timeout(HOLD_LEASE_TTL, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(desktop.held_inputs().unwrap().clear());
        assert!(desktop.released_at.lock().unwrap()[0] - start < HOLD_RENEW_INTERVAL);
        assert_eq!(owner.status().await.unwrap().grant_owner, None);
    }

    #[tokio::test(start_paused = true)]
    async fn protection_during_a_hold_releases_before_the_next_lease() {
        let desktop = Arc::new(HoldDesktop::default());
        let owner = start(&desktop, config()).await;
        let (client, source) = client(&owner).await;
        let active = owner.clone();
        let task = tokio::spawn(async move { active.request(hold(client, 2, source, 3000)).await });
        wait_phase(&owner, HoldState::Held).await;
        desktop.protected.store(true, Ordering::SeqCst);
        timeout(HOLD_LEASE_TTL, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(desktop.held_inputs().unwrap().clear());
        assert_eq!(desktop.released_at.lock().unwrap().len(), 1);
        assert_eq!(owner.status().await.unwrap().state, SessionState::Paused);
        assert_eq!(
            owner
                .request(ExternalRequest::GetResult {
                    client,
                    request_id: RequestId(2)
                })
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::ResultUnavailable))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn takeover_during_down_keeps_release_pending_until_the_late_edge_is_released() {
        use deskdive::logging::{self, LogFormat, LogOverrides, LoggingSettings, ProcessRole};
        const TEST: &str = "bounded_hold::takeover_during_down_keeps_release_pending_until_the_late_edge_is_released";
        const SINK: &str = "DESKDIVE_TEST_HOLD_LOG";
        let Some(path) = std::env::var_os(SINK) else {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hold.jsonl");
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--test-threads=1"])
                .env(SINK, &path)
                .env("HOME", dir.path())
                .env("USERPROFILE", dir.path())
                .env_remove("RUST_LOG")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            let text = std::fs::read_to_string(path).unwrap();
            let lines: Vec<serde_json::Value> = text
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            let settled = lines
                .iter()
                .position(|r| r["name"] == "takeover_settled")
                .unwrap_or_else(|| panic!("missing takeover_settled in:\n{text}"));
            let reconciled = lines
                .iter()
                .position(|r| r["fields"]["message"] == "release_reconciled")
                .unwrap();
            assert!(reconciled > settled);
            assert_eq!(text.matches("release_reconciled").count(), 1);
            let first = &lines[settled]["fields"];
            let last = &lines[reconciled]["fields"];
            assert_eq!(first["release_state"], "release_pending");
            assert_eq!(first["held_after"], "unknown");
            assert_eq!(first["session_tag"], last["session_tag"]);
            assert_eq!(first["epoch"], last["epoch"]);
            assert_eq!(last["held_after"], 0);
            assert!(
                !text.contains("Shift") && !text.contains("Escape") && !text.contains("\"f2\"")
            );
            return;
        };
        let hook = std::panic::take_hook();
        let guard = logging::install(
            &LoggingSettings::default(),
            &LogOverrides {
                level: Some("control=debug".into()),
                format: Some(LogFormat::Jsonl),
                file: Some(path.clone().into()),
                ..Default::default()
            },
            ProcessRole::Foreground,
        )
        .unwrap();
        std::panic::set_hook(hook);
        let desktop = Arc::new(HoldDesktop {
            stall_down: true,
            fail_release: AtomicBool::new(true),
            ..Default::default()
        });
        let owner = start(&desktop, config()).await;
        let reader = owner.session_events().await.unwrap();
        let (client, source) = client(&owner).await;
        assert!(matches!(
            owner
                .request(hold(client, 2, source, 10_001))
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::InputUnavailable))
        ));
        assert_eq!(desktop.downs.load(Ordering::SeqCst), 0);
        let active = owner.clone();
        let task = tokio::spawn(async move {
            active
                .request(hold(client, 3, source, 10_000))
                .await
                .unwrap()
        });
        timeout(Duration::from_secs(2), desktop.press_started.notified())
            .await
            .unwrap();
        let pressing = wait_phase(&owner, HoldState::Pressing).await;
        assert!(!desktop.pressed.load(Ordering::SeqCst));
        takeover(&desktop);
        let pending = wait_phase(&owner, HoldState::ReleasePending).await;
        assert_eq!(pending.state, SessionState::Paused);
        assert_eq!(pending.pause_cause, Some(PauseCause::PhysicalTakeover));
        assert!(pending.execution_epoch > pressing.execution_epoch);
        assert_eq!(pending.grant_owner, None);
        assert!(
            matches!(task.await.unwrap(), ExternalReply::Result(RequestState::Submitted(reply))
            if matches!(reply.outcome, SubmissionOutcome::Applied { verification: Assessment::Unavailable(_), .. }))
        );
        assert_eq!(desktop.releases.load(Ordering::SeqCst), 1);
        let (step, dispatch, held) = settlement(&reader);
        assert_eq!(dispatch, DispatchDisposition::Uncertain);
        assert_eq!(
            (held.state, held.unresolved),
            (HeldInputState::ReleasePending, 2)
        );

        owner.resume().await.unwrap();
        let status = owner.status().await.unwrap();
        assert!(
            matches!(owner.submit_with_owner(GrantOwner::Mcp, envelope(&status),
            Update::Ready(Action::Key { chord: vec!["Tab".into()] })).await,
            Err(ControlError::Desktop(DesktopError::Unavailable(reason))) if reason == "input_unavailable")
        );
        assert!(matches!(
            owner
                .request(ExternalRequest::BeginTurn {
                    client,
                    request_id: RequestId(4)
                })
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::InputUnavailable))
        ));
        assert!(desktop.io.applied.lock().unwrap().is_empty());

        desktop.down_gate.notify_one();
        timeout(Duration::from_secs(1), desktop.down_finished.notified())
            .await
            .unwrap();
        assert!(desktop.pressed.load(Ordering::SeqCst));
        assert_eq!(
            owner.status().await.unwrap().supervision.unwrap().hold,
            HoldState::ReleasePending
        );
        assert!(matches!(owner.submit_with_owner(GrantOwner::Mcp,
            envelope(&owner.status().await.unwrap()), Update::Ready(Action::Key { chord: vec!["Tab".into()] })).await,
            Err(ControlError::Desktop(DesktopError::Unavailable(reason))) if reason == "input_unavailable"));
        assert!(desktop.io.applied.lock().unwrap().is_empty());
        desktop.fail_release.store(false, Ordering::SeqCst);
        wait_phase(&owner, HoldState::Free).await;
        assert!(desktop.held_inputs().unwrap().clear());
        assert_eq!(desktop.downs.load(Ordering::SeqCst), 1);
        assert!(desktop.releases.load(Ordering::SeqCst) >= 2);
        // Release settles the keys, not the uncertain dispatch. A dependent
        // effect must wait for a new observation after cleanup.
        let status = owner.status().await.unwrap();
        assert!(matches!(owner.submit_with_owner(GrantOwner::Mcp,
            envelope(&status), Update::Ready(Action::Key { chord: vec!["Tab".into()] })).await,
            Err(ControlError::Desktop(DesktopError::Unavailable(reason))) if reason == "input_unavailable"));
        assert!(desktop.io.applied.lock().unwrap().is_empty());
        owner.observe(Default::default()).await.unwrap();
        assert_eq!(settlement(&reader), (step.clone(), dispatch, held));
        assert!(
            reader
                .read_after(0)
                .iter()
                .any(|event| matches!(&event.fact,
            SessionFact::InputStateChanged { step: released, held_inputs }
                if *released == step && *held_inputs == (&HeldInputs::default()).into()))
        );
        let status = owner.status().await.unwrap();
        assert!(matches!(
            owner
                .submit_with_owner(
                    GrantOwner::Mcp,
                    envelope(&status),
                    Update::Ready(Action::Key {
                        chord: vec!["Tab".into()]
                    })
                )
                .await
                .unwrap(),
            ResultMsg::AppliedUnverified { .. }
        ));
        assert_eq!(desktop.io.applied.lock().unwrap().len(), 1);
        guard.shutdown();
        let mut lock = path.clone();
        lock.push(".lock");
        std::fs::File::open(lock).unwrap().lock().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn takeover_cancels_held_or_releasing_group_and_preserves_the_down_receipt() {
        for during_release in [false, true] {
            let desktop = Arc::new(HoldDesktop {
                stall_release: during_release,
                ..Default::default()
            });
            let owner = start(&desktop, config()).await;
            let reader = owner.session_events().await.unwrap();
            let (client, source) = client(&owner).await;
            let active = owner.clone();
            let task = tokio::spawn(async move {
                active
                    .request(hold(client, 2, source, 10_000))
                    .await
                    .unwrap()
            });
            timeout(Duration::from_secs(1), desktop.down_finished.notified())
                .await
                .unwrap();
            let held = wait_phase(&owner, HoldState::Held).await;
            assert!(desktop.pressed.load(Ordering::SeqCst));
            if during_release {
                owner.release_all().await.unwrap();
                timeout(Duration::from_secs(1), desktop.release_started.notified())
                    .await
                    .unwrap();
                wait_phase(&owner, HoldState::Releasing).await;
            }
            let t0 = takeover(&desktop);
            // Revocation must be recorded even while an up call has not returned.
            timeout(Duration::from_millis(50), async {
                loop {
                    if reader.read_after(0).iter().any(|event| {
                        matches!(event.fact,
                        SessionFact::AuthorityRevoked { epoch } if epoch > held.execution_epoch)
                    }) {
                        break;
                    }
                    sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            if during_release {
                assert!(desktop.pressed.load(Ordering::SeqCst));
                desktop.release_gate.notify_one();
            }
            let bound = desktop
                .capabilities()
                .intervention
                .unwrap()
                .relinquishment_bound;
            let result = timeout(bound, task).await.unwrap().unwrap();
            assert!(
                matches!(result, ExternalReply::Result(RequestState::Submitted(reply))
                if matches!(reply.outcome, SubmissionOutcome::Applied { verification: Assessment::Unavailable(_), .. }))
            );
            let t2 = *desktop.released_at.lock().unwrap().last().unwrap();
            assert!(t2 - t0 <= bound.min(STOP_DEADLINE));
            assert!(t2 - t0 < HOLD_LEASE_TTL);
            assert_eq!(desktop.releases.load(Ordering::SeqCst), 1);
            assert_eq!(desktop.downs.load(Ordering::SeqCst), 1);
            assert!(desktop.held_inputs().unwrap().clear());
            let paused = wait_phase(&owner, HoldState::Free).await;
            assert_eq!(paused.state, SessionState::Paused);
            assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
            assert_eq!(paused.grant_owner, None);
            let (_, dispatch, inputs) = settlement(&reader);
            assert_eq!(dispatch, DispatchDisposition::Dispatched);
            assert_eq!(inputs, (&HeldInputs::default()).into());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_external_turn_expires_without_another_client_request() {
        let desktop = Arc::new(HoldDesktop::default());
        let owner = start(&desktop, config()).await;
        let (client, _) = client(&owner).await;
        tokio::time::advance(Duration::from_secs(15 * 60 + 1)).await;
        let status = wait_for(SessionState::Ready, &owner).await;
        assert!(!status.supervision.unwrap().external_working);
        assert_eq!(
            owner
                .request(ExternalRequest::GetResult {
                    client,
                    request_id: RequestId(1)
                })
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::ResultUnavailable))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn live_preflight_loss_releases_a_hold_without_client_input() {
        let desktop = Arc::new(HoldDesktop::default());
        let owner = start(&desktop, config()).await;
        let (client, source) = client(&owner).await;
        let active = owner.clone();
        let task =
            tokio::spawn(
                async move { active.request(hold(client, 2, source, 250)).await.unwrap() },
            );
        wait_phase(&owner, HoldState::Held).await;
        desktop
            .io
            .preflight
            .lock()
            .unwrap()
            .push_back(CheckResult::Changed);
        timeout(Duration::from_millis(60), task)
            .await
            .unwrap()
            .unwrap();
        assert!(!desktop.pressed.load(Ordering::SeqCst));
        assert_eq!(desktop.releases.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn replay_of_completed_hold_does_not_release_new_hold() {
        let desktop = Arc::new(HoldDesktop::default());
        let owner = start(&desktop, config()).await;
        let (client, source) = client(&owner).await;
        let first = owner.request(hold(client, 2, source, 30)).await.unwrap();
        let next = observe(&owner, client).await;
        let active = owner.clone();
        let task =
            tokio::spawn(async move { active.request(hold(client, 3, next, 250)).await.unwrap() });
        wait_phase(&owner, HoldState::Held).await;
        assert_eq!(
            owner.request(hold(client, 2, source, 30)).await.unwrap(),
            first
        );
        sleep(Duration::from_millis(30)).await;
        assert!(desktop.pressed.load(Ordering::SeqCst));
        assert_eq!(desktop.releases.load(Ordering::SeqCst), 1);
        owner.release_all().await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_fresh_over_limit_hold_releases_an_active_group() {
        let desktop = Arc::new(HoldDesktop::default());
        let owner = start(&desktop, config()).await;
        let (client, source) = client(&owner).await;
        let refused = ExternalReply::Result(RequestState::Refused(RefusalCode::InputUnavailable));
        assert_eq!(
            owner
                .request(hold(client, 2, source, 10_001))
                .await
                .unwrap(),
            refused
        );
        let active = owner.clone();
        let task =
            tokio::spawn(
                async move { active.request(hold(client, 3, source, 250)).await.unwrap() },
            );
        wait_phase(&owner, HoldState::Held).await;
        assert_eq!(
            owner
                .request(hold(client, 2, source, 10_001))
                .await
                .unwrap(),
            refused
        );
        sleep(Duration::from_millis(10)).await;
        assert!(desktop.pressed.load(Ordering::SeqCst));
        assert_eq!(
            owner
                .request(hold(client, 4, source, 10_001))
                .await
                .unwrap(),
            refused
        );
        timeout(Duration::from_millis(60), task)
            .await
            .unwrap()
            .unwrap();
        assert!(!desktop.pressed.load(Ordering::SeqCst));
        assert_eq!(desktop.downs.load(Ordering::SeqCst), 1);
        assert_eq!(desktop.releases.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_button_anchor_releases_only_on_a_fresh_hold() {
        for ms in [250, 10_001] {
            let desktop = Arc::new(HoldDesktop::default());
            let owner = start(&desktop, config()).await;
            let (client, source) = client(&owner).await;
            let button = |id, x| ExternalRequest::Act {
                client,
                request_id: RequestId(id),
                action: ActRequest {
                    observation: source,
                    coordinates: Default::default(),
                    options: Default::default(),
                    action: ExternalAction::Hold(HoldSpec {
                        inputs: HeldGroup::Button {
                            button: MouseButton::Left,
                            anchor: NormPoint { x, y: 0.5 },
                        },
                        duration_ms: NonZeroU16::new(ms).unwrap(),
                    }),
                },
            };
            let refused =
                ExternalReply::Result(RequestState::Refused(RefusalCode::InputUnavailable));
            assert_eq!(owner.request(button(2, 1.1)).await.unwrap(), refused);
            let active = owner.clone();
            let task =
                tokio::spawn(
                    async move { active.request(hold(client, 3, source, 250)).await.unwrap() },
                );
            wait_phase(&owner, HoldState::Held).await;
            assert_eq!(owner.request(button(2, 1.1)).await.unwrap(), refused);
            assert_eq!(
                owner.request(button(2, 1.2)).await.unwrap(),
                ExternalReply::Result(RequestState::Refused(RefusalCode::IdempotencyConflict))
            );
            sleep(Duration::from_millis(10)).await;
            assert!(desktop.pressed.load(Ordering::SeqCst));
            assert_eq!(owner.request(button(4, 1.1)).await.unwrap(), refused);
            timeout(Duration::from_millis(60), task)
                .await
                .unwrap()
                .unwrap();
            assert!(!desktop.pressed.load(Ordering::SeqCst));
            assert_eq!(desktop.downs.load(Ordering::SeqCst), 1);
            assert_eq!(desktop.releases.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unverified_holds_keep_the_turn_open_and_preserve_each_receipt() {
        let desktop = Arc::new(HoldDesktop::default());
        let owner = start(&desktop, config()).await;
        let (client, mut source) = client(&owner).await;
        for id in 2..=5 {
            if id > 2 {
                source = observe(&owner, client).await;
            }
            let result = owner.request(hold(client, id, source, 30)).await.unwrap();
            assert!(
                matches!(&result, ExternalReply::Result(RequestState::Submitted(reply))
                if matches!(reply.outcome, SubmissionOutcome::Applied { .. })),
                "{id}: {result:?}"
            );
            assert_eq!(
                owner
                    .request(ExternalRequest::GetResult {
                        client,
                        request_id: RequestId(id)
                    })
                    .await
                    .unwrap(),
                result
            );
        }
        assert_eq!(desktop.downs.load(Ordering::SeqCst), 4);
        let status = owner.status().await.unwrap();
        assert_eq!(status.state, SessionState::Running);
        assert_eq!(status.pause_cause, None);
        owner.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn scoped_release_is_prompt_even_after_the_held_targets_evidence_changes() {
        let desktop = Arc::new(HoldDesktop::default());
        let owner = start(&desktop, config()).await;
        let (client, source) = client(&owner).await;
        let active = owner.clone();
        let task =
            tokio::spawn(
                async move { active.request(hold(client, 2, source, 250)).await.unwrap() },
            );
        timeout(Duration::from_secs(1), desktop.down_finished.notified())
            .await
            .unwrap();
        wait_phase(&owner, HoldState::Held).await;
        let ExternalReply::Result(RequestState::InFlight(step)) = owner
            .request(ExternalRequest::GetResult {
                client,
                request_id: RequestId(2),
            })
            .await
            .unwrap()
        else {
            panic!("missing held step")
        };
        desktop.io.window.store(17, Ordering::Relaxed);
        let probes = desktop.io.probes.lock().unwrap().clone();
        desktop
            .io
            .preflight
            .lock()
            .unwrap()
            .push_back(CheckResult::Changed);
        let release = |id, step| ExternalRequest::Release {
            client,
            request_id: RequestId(id),
            step,
        };
        assert!(matches!(
            owner
                .request(release(
                    3,
                    StepRef {
                        proposal_id: step.proposal_id + 1,
                        ..step.clone()
                    }
                ))
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Refused(RefusalCode::StaleContext))
        ));
        assert!(desktop.pressed.load(Ordering::SeqCst));
        let t0 = MonoInstant::now();
        let bound = desktop
            .capabilities()
            .intervention
            .unwrap()
            .relinquishment_bound;
        assert!(matches!(
            timeout(bound, owner.request(release(4, step)))
                .await
                .unwrap()
                .unwrap(),
            ExternalReply::Result(RequestState::Completed)
        ));
        let result = timeout(bound, task).await.unwrap().unwrap();
        assert!(
            matches!(result, ExternalReply::Result(RequestState::Submitted(reply))
            if matches!(reply.outcome, SubmissionOutcome::Applied { .. }))
        );
        assert!(*desktop.released_at.lock().unwrap().last().unwrap() - t0 <= bound);
        assert!(desktop.held_inputs().unwrap().clear());
        assert_eq!(*desktop.io.probes.lock().unwrap(), probes);
        assert_eq!(owner.status().await.unwrap().grant_owner, None);
    }
}

struct OfflineVerifier;
impl Verify for OfflineVerifier {
    fn assess(&self, _: Ctx, _: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        Box::pin(async { Err(ModelError::Transport("offline".into())) })
    }
}

#[tokio::test]
async fn lost_verification_preserves_the_receipt_and_allows_followup_actions() {
    let io = Arc::new(Harness::default());
    let owner = start_control(
        config(),
        io.clone(),
        io.clone(),
        None,
        ModelBundle {
            verify: Arc::new(OfflineVerifier),
            ..models(&io)
        },
    )
    .await
    .unwrap();
    let before = owner.observe(Default::default()).await.unwrap();
    let status = owner.status().await.unwrap();
    let result = owner
        .submit(envelope(&status), query_click("File"))
        .await
        .unwrap();
    assert!(
        matches!(result, ResultMsg::AppliedUnverified { receipt, reason } if receipt.observation_id == before.observation_id && reason.contains("offline"))
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);

    owner.command("open the file".into()).await.unwrap();
    let brain = io.brains.lock().unwrap()[0].1.clone();
    for i in 0..4 {
        io.pixel.store(40 + i * 40, Ordering::Relaxed);
        let status = owner.status().await.unwrap();
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: envelope(&status),
                update: query_click(&format!("file {i}")),
            })
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while io.applied.lock().unwrap().len() < i as usize + 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    assert_eq!(io.applied.lock().unwrap().len(), 5);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    owner.stop().await.unwrap();
}
