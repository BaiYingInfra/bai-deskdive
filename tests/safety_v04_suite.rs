#[path = "../src/desktop/macos/protected.rs"]
mod protected;
#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    control::*,
    desktop::*,
    host::{Host, LocalHost, ObserveResult},
    models::*,
    overlay::{NoopOverlay, OverlayEvent},
    session_events::{SessionEventStream, SessionFact},
};
use futures::{StreamExt, channel::mpsc, future::BoxFuture, stream::BoxStream};
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use support::{Harness, config, envelope};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

type Monitor = mpsc::UnboundedReceiver<Result<InputEvent, DesktopError>>;

#[derive(Default)]
struct Desktop {
    io: Arc<Harness>,
    visibility: std::sync::atomic::AtomicU64,
    monitors: Mutex<Vec<Monitor>>,
    requests: Mutex<Vec<CaptureRequest>>,
    bounds_queue: Mutex<std::collections::VecDeque<Rect>>,
    display_layout: Mutex<Vec<MonitorInfo>>,
    geometry: Option<WindowGeometry>,
    focus: Option<(&'static str, &'static str, Option<bool>)>,
    entry: Mutex<Option<TextEntryEvidence>>,
    entry_samples: Mutex<std::collections::VecDeque<TextEntryEvidence>>,
    entry_source: Option<InterventionSource>,
    unavailable_window: Option<WindowIdentity>,
    finish_press: Option<tokio::sync::Notify>,
    keyboard: bool,
    hit_started: Option<tokio::sync::Notify>,
    hit_delay: Option<Duration>,
    capture_idle: tokio::sync::Mutex<()>,
    modifier_down: std::sync::atomic::AtomicBool,
    release_modifier: std::sync::atomic::AtomicBool,
}

impl DesktopBackend for Desktop {
    fn visibility_revision(&self) -> u64 {
        self.visibility.load(Ordering::Acquire)
    }

    fn supports_hold(&self) -> bool {
        true
    }

    fn window_geometry(&self, _: u64) -> Option<WindowGeometry> {
        self.geometry
    }

    fn hit_window(&self, _: (i32, i32), window: &WindowIdentity) -> Option<WindowIdentity> {
        if let Some(started) = &self.hit_started {
            started.notify_one();
            std::thread::sleep(self.hit_delay.unwrap_or(Duration::from_millis(400)));
            return Some(window.clone());
        }
        None
    }
    fn preflight<'a>(
        &'a self,
        target: &'a deskdive::desktop::TargetBinding,
    ) -> BoxFuture<'a, deskdive::desktop::CheckResult> {
        self.io.preflight(target)
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.monitors
            .lock()
            .unwrap()
            .pop()
            .map(StreamExt::boxed)
            .unwrap_or_else(|| self.io.events())
    }
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.io.capabilities();
        caps.keyboard_confirmation = self.keyboard;
        if let Some(source) = self.entry_source {
            caps.intervention.as_mut().unwrap().source = source;
        }
        caps
    }
    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        Box::pin(async {
            let value = self
                .entry_samples
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    self.entry
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or(TextEntryEvidence::Clear)
                });
            if value == TextEntryEvidence::Unavailable && self.unavailable_window.is_some() {
                return Ok(value.sampled_in(self.unavailable_window.clone()));
            }
            if self.entry_source.is_some() {
                return Ok(value.sampled_in(Some(WindowIdentity {
                    id: self.io.window.load(Ordering::Relaxed).to_string(),
                    app: Some(self.focus.map_or("Editor", |(app, ..)| app).into()),
                    process_id: None,
                    lifetime: None,
                })));
            }
            Ok(value)
        })
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.requests.lock().unwrap().push(request.clone());
        Box::pin(async move {
            let mut frame = self.io.observe(request).await?;
            if let Some(bounds) = self.bounds_queue.lock().unwrap().pop_front() {
                frame.bounds = bounds;
            }
            frame.monitors = self.display_layout.lock().unwrap().clone();
            if let Some((app, title, editable)) = self.focus {
                let window = frame.active_window.as_mut().unwrap();
                window.app = Some(app.into());
                window.title = title.into();
                window.editable = editable;
            }
            Ok(frame)
        })
    }
    fn apply(
        &self,
        id: u64,
        p: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.io.apply(id, p, token)
    }
    fn wait_passive_captures_idle(&self) -> BoxFuture<'_, ()> {
        Box::pin(async { drop(self.capture_idle.lock().await) })
    }

    fn press_group(
        &self,
        inputs: HeldGroup,
        _: TargetBinding,
        _: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async move {
            assert!(matches!(
                inputs,
                HeldGroup::Keys {
                    modifier: Some(Modifier::Shift),
                    ..
                }
            ));
            self.modifier_down.store(true, Ordering::Relaxed);
            if let Some(gate) = &self.finish_press {
                gate.notified().await;
            }
            Err(DesktopError::Preflight(RefusalCode::ProtectedEntry))
        })
    }

    fn held_inputs(&self) -> Option<HeldInputs> {
        self.modifier_down
            .load(Ordering::Relaxed)
            .then(|| HeldInputs {
                modifiers: vec![Modifier::Shift],
                ..Default::default()
            })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        if self.modifier_down.load(Ordering::Relaxed) {
            if !self.release_modifier.load(Ordering::Relaxed) {
                return Box::pin(async { Err(DesktopError::Backend("modifier up failed".into())) });
            }
            self.modifier_down.store(false, Ordering::Relaxed);
        }
        self.io.release_all_inputs()
    }
}

impl Desktop {
    async fn start(self: &Arc<Self>, decider: Arc<dyn Decider>) -> ControlHandle {
        self.start_with(config(), decider).await
    }

    async fn start_with(
        self: &Arc<Self>,
        config: ControlConfig,
        decider: Arc<dyn Decider>,
    ) -> ControlHandle {
        let io = &self.io;
        start_control(
            config,
            self.clone(),
            io.clone(),
            None,
            ModelBundle {
                decider,
                speech: io.clone(),
                brain: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap()
    }
}

fn key(name: &str) -> InputKind {
    InputKind::Key {
        key: name.into(),
        pressed: true,
    }
}

fn press(name: &str) -> Update {
    Update::Ready(Action::Key {
        chord: vec![name.into()],
    })
}

async fn submit(control: &ControlHandle, update: Update) -> ResultMsg {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
        .unwrap()
}

fn shift_insert() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Shift".into(), "Insert".into()],
    })
}

fn text_inputs() -> [Update; 6] {
    let paste = |target: &str| Update::SemanticAction {
        intent: "clipboard_paste".into(),
        target: target.into(),
        expected_effect: "inserted".into(),
    };
    [
        Update::Ready(Action::Text("draft".into())),
        press("a"),
        Update::Ready(Action::Key {
            chord: vec!["Meta".into(), "v".into()],
        }),
        shift_insert(),
        paste(""),
        paste("draft"),
    ]
}

#[test]
fn shift_insert_is_protected_entry_for_key_and_hold_on_both_surface_kinds() {
    use deskdive::control::policy::PolicyAction;
    let chord = vec!["sHiFt".into(), "INSERT".into()];
    let hold = HoldSpec {
        inputs: HeldGroup::Keys {
            keys: HeldKeys::One(["Insert".into()]),
            modifier: Some(Modifier::Shift),
        },
        duration_ms: 20.try_into().unwrap(),
    };
    for action in [
        PolicyAction::Native(ResolvedStep::Key {
            chord: chord.clone(),
        }),
        PolicyAction::External(SurfaceGesture::Key { chord }),
        PolicyAction::Hold(hold.clone()),
        PolicyAction::External(SurfaceGesture::Hold(hold)),
    ] {
        assert!(action.requires_entry_check());
    }
    assert!(
        !PolicyAction::Native(ResolvedStep::Key {
            chord: vec!["Insert".into()]
        })
        .requires_entry_check()
    );
}

fn focus_evidence(
    window_id: u32,
    system: Result<Option<i32>, protected::ProtectedEntryReason>,
    app: Result<Option<i32>, protected::ProtectedEntryReason>,
) -> TextEntryEvidence {
    let foreground = || protected::Foreground {
        pid: 12,
        application: "Editor".into(),
        window_id,
        window: 7,
    };
    protected::merge_focus(foreground(), system, app, foreground())
}

fn missing_focus(window_id: u32) -> TextEntryEvidence {
    let missing = protected::ax_attribute(-25212, None);
    focus_evidence(window_id, missing, missing)
}

async fn entry_control(
    entry: TextEntryEvidence,
    cfg: ControlConfig,
) -> (Arc<Harness>, ControlHandle) {
    let desktop = Arc::new(Desktop {
        entry: Mutex::new(Some(entry)),
        entry_source: Some(InterventionSource::QuartzEventTap),
        ..Default::default()
    });
    desktop.io.window.store(42, Ordering::Relaxed);
    let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
    (desktop.io.clone(), control)
}

#[tokio::test]
async fn secure_entry_outranks_missing_or_untrusted_focus() {
    use protected::{ax_attribute, check_roles, check_trust};
    let secure = Some("AXSecureTextField");
    for reason in [
        check_trust(true, true).unwrap_err(),
        check_roles(secure, Ok(None)).unwrap_err(),
        check_roles(Some("AXTextField"), Ok(secure)).unwrap_err(),
    ] {
        for other in [
            ax_attribute(-25212, None),
            Err(check_trust(false, false).unwrap_err()),
        ] {
            for evidence in [
                focus_evidence(42, Err(reason), other),
                focus_evidence(42, other, Err(reason)),
            ] {
                assert_eq!(evidence, TextEntryEvidence::Protected);
                let (io, control) = entry_control(evidence, config()).await;
                let result = submit(&control, press("x")).await;
                assert_eq!(result, ResultMsg::Failed("protected_entry".into()));
                assert!(
                    control
                        .status()
                        .await
                        .unwrap()
                        .supervision
                        .unwrap()
                        .handoff
                        .unwrap()
                        .local_resume_required
                );
                assert!(io.applied.lock().unwrap().is_empty());
                control.stop().await.unwrap();
            }
        }
    }
}

#[tokio::test]
async fn guide_and_dry_run_never_actuate_or_offer_unknown_focus_confirmation() {
    for mode in [TaskKind::Guide, TaskKind::Plan] {
        let cfg = ControlConfig {
            task_kind: mode,
            ..config()
        };
        let (io, control) = entry_control(missing_focus(42), cfg).await;
        let pointer = Update::Ready(Action::Move {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
        });
        for update in text_inputs().into_iter().chain([press("Escape"), pointer]) {
            let result = submit(&control, update).await;
            assert!(matches!(
                (mode, result),
                (TaskKind::Guide, ResultMsg::Failed(_))
                    | (TaskKind::Plan, ResultMsg::Planned { .. })
            ));
            assert_eq!(control.status().await.unwrap().review_id, None);
        }
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn visibility_change_discards_a_capture_awaiting_restore_before_publication() {
    let desktop = Arc::new(Desktop::default());
    let mut cfg = config();
    cfg.session_events.enabled = true;
    let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
    let session = control.status().await.unwrap().session_id;
    let reader = control.session_events().await.unwrap();
    let first = control.observe(Default::default()).await.unwrap();
    let restore = desktop.io.restore_gate.lock().await;
    desktop.io.trace.lock().unwrap().clear();
    let client = control.clone();
    let pending = tokio::spawn(async move { client.observe(Default::default()).await });
    timeout(Duration::from_secs(2), async {
        while !desktop.io.trace.lock().unwrap().contains(&"restore") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    desktop.visibility.fetch_add(1, Ordering::Release);
    drop(restore);
    assert!(matches!(
        pending.await.unwrap(),
        Err(ControlError::Desktop(DesktopError::Preflight(
            RefusalCode::StaleContext
        )))
    ));
    assert_eq!(control.status().await.unwrap().observation_id, None);
    assert_eq!(*desktop.io.retired.lock().unwrap(), [session]);
    assert_eq!(
        reader
            .read_after(0)
            .iter()
            .filter(|event| matches!(event.fact, SessionFact::ObservationPublished { .. }))
            .count(),
        1
    );
    let fresh = control.observe(Default::default()).await.unwrap();
    assert_eq!(fresh.observation_id, first.observation_id + 2);
}

#[tokio::test]
async fn stop_and_takeover_acknowledge_release_while_capture_restore_is_blocked() {
    for takeover in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let restore = io.restore_gate.lock().await;
        let client = control.clone();
        let observation = tokio::spawn(async move { client.observe(Default::default()).await });
        timeout(Duration::from_secs(2), async {
            while !io.trace.lock().unwrap().contains(&"restore") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        timeout(STOP_DEADLINE, async {
            let expected = if takeover {
                io.physical(key("Escape"));
                SessionState::Paused
            } else {
                control.stop().await.unwrap();
                SessionState::Terminated
            };
            assert_eq!(control.status().await.unwrap().state, expected);
            assert!(io.trace.lock().unwrap().contains(&"release"));
        })
        .await
        .unwrap();
        drop(restore);
        assert!(matches!(
            observation.await.unwrap(),
            Err(ControlError::Blocked(_))
        ));
    }
}

#[tokio::test]
async fn blocked_native_hit_test_yields_to_takeover() {
    let desktop = Arc::new(Desktop {
        hit_started: Some(Default::default()),
        ..Default::default()
    });
    let control = desktop.start(Arc::new(NoopDecider)).await;
    let started = Instant::now();
    let active = control.clone();
    let action = tokio::spawn(async move {
        active
            .submit(
                envelope(&active.status().await.unwrap()),
                Update::Ready(Action::Click {
                    target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                    button: MouseButton::Left,
                    count: 1,
                }),
            )
            .await
    });
    timeout(
        Duration::from_secs(2),
        desktop.hit_started.as_ref().unwrap().notified(),
    )
    .await
    .unwrap();
    desktop.io.physical(key("Escape"));
    let status = timeout(Duration::from_millis(100), control.status())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, SessionState::Paused);
    assert!(started.elapsed() < Duration::from_millis(300));
    let _ = action.await.unwrap();
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn protected_entry_does_not_publish_proposal_or_admission_capture() {
    let desktop = Arc::new(Desktop {
        entry: Mutex::new(Some(TextEntryEvidence::Protected)),
        ..Default::default()
    });
    let mut cfg = config();
    cfg.session_events.enabled = true;
    let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
    let reader = control.session_events().await.unwrap();
    assert!(
        matches!(submit(&control,shift_insert()).await,ResultMsg::Failed(s) if s=="protected_entry")
    );
    assert_eq!(desktop.io.captures.load(Ordering::Relaxed), 0);
    assert!(!reader.read_after(0).iter().any(|event| matches!(
        event.fact,
        SessionFact::ActionProposed { .. } | SessionFact::ObservationPublished { .. }
    )));
}

async fn correlated_action(
    control: &ControlHandle,
    action: deskdive::host::ExternalAction,
) -> (deskdive::host::ClientId, deskdive::host::RequestState) {
    use deskdive::host::{
        ActRequest, ExternalReply, ExternalRequest as R, RequestId, RequestState,
    };
    let local = LocalHost::new(control.clone());
    let host = local.external().unwrap();
    let ExternalReply::Registered(caps) = host.request(R::RegisterClient).await.unwrap() else {
        panic!()
    };
    let client = caps.client_scope;
    assert!(matches!(
        host.request(R::BeginTurn {
            client,
            request_id: RequestId(1)
        })
        .await
        .unwrap(),
        ExternalReply::Result(RequestState::Begun(_))
    ));
    let ExternalReply::Image { viewport, .. } = host
        .request(R::Observe {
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
        panic!()
    };
    let ExternalReply::Result(state) = host
        .request(R::Act {
            client,
            request_id: RequestId(2),
            action: ActRequest {
                observation: viewport.source,
                coordinates: Default::default(),
                options: Default::default(),
                action,
            },
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    (client, state)
}

#[tokio::test]
async fn correlated_block_preserves_only_progress_and_refusal_after_a_landed_step() {
    use deskdive::host::{
        ExternalAction, ExternalReply, ExternalRequest as R, RequestId, RequestState,
        SubmissionOutcome,
    };
    for protected in [true, false] {
        let desktop = Arc::new(Desktop::default());
        let mut cfg = config();
        let reason = if protected {
            // The initial client observation precedes the protected text step.
            desktop
                .entry_samples
                .lock()
                .unwrap()
                .push_back(TextEntryEvidence::Clear);
            *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Protected);
            "protected_entry"
        } else {
            cfg.boundaries
                .blocked_actions
                .push(policy::ActionClass::Text);
            "policy_denied"
        };
        let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
        let block = ActionBlock::new(vec![
            ActionBlockStep::PressKey {
                chord: vec!["Tab".into()],
            },
            ActionBlockStep::TypeText {
                text: "private-block-canary".into(),
            },
        ])
        .unwrap();
        let (client, state) =
            correlated_action(&control, ExternalAction::Update(Update::Block(block))).await;
        assert_eq!(desktop.io.applied.lock().unwrap().len(), 1, "{state:?}");
        let RequestState::Submitted(receipt) = state else {
            panic!("{state:?}")
        };
        assert!(receipt.observation.is_none());
        assert!(
            matches!(&receipt.outcome, SubmissionOutcome::Block(BlockOutcome::Aborted {
                completed_steps: 1, planned_steps: 1, reason: r, ..
            }) if r == reason),
            "{receipt:?}"
        );
        if protected {
            assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
            let local = LocalHost::new(control);
            assert_eq!(
                local
                    .external()
                    .unwrap()
                    .request(R::GetResult {
                        client,
                        request_id: RequestId(2)
                    })
                    .await
                    .unwrap(),
                ExternalReply::Result(RequestState::Refused(RefusalCode::ResultUnavailable))
            );
        }
    }
}

async fn wait_for_handoff(control: &ControlHandle) {
    timeout(Duration::from_secs(2), async {
        while control
            .status()
            .await
            .unwrap()
            .supervision
            .unwrap()
            .handoff
            .unwrap()
            .handoff_ready
            != Some(true)
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn standalone_handoff_releases_before_waiting_for_capture_idle() {
    let desktop = Arc::new(Desktop::default());
    let worker = desktop.capture_idle.lock().await;
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Protected);
    let control = desktop.start(Arc::new(NoopDecider)).await;
    assert!(matches!(
        submit(&control, shift_insert()).await,
        ResultMsg::Failed(_)
    ));
    assert!(desktop.io.trace.lock().unwrap().contains(&"release"));
    assert!(control.resume_local().await.is_err());
    drop(worker);
    wait_for_handoff(&control).await;
    control.resume_local().await.unwrap();
}

#[tokio::test]
async fn late_protected_hold_retires_original_request_before_release_reconciles() {
    for early_release in [false, true] {
        let (desktop, control, client) = pending_protected_hold(early_release).await;
        check_protected_handoff(&desktop, &control, client).await;
    }
}

async fn pending_protected_hold(
    early_release: bool,
) -> (Arc<Desktop>, ControlHandle, deskdive::host::ClientId) {
    use deskdive::host::ExternalAction;
    let desktop = Arc::new(Desktop {
        finish_press: Some(Default::default()),
        ..Default::default()
    });
    let mut cfg = config();
    cfg.session_events.enabled = true;
    let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
    let action = correlated_action(
        &control,
        ExternalAction::Hold(HoldSpec {
            inputs: HeldGroup::Keys {
                keys: HeldKeys::One(["Insert".into()]),
                modifier: Some(Modifier::Shift),
            },
            duration_ms: if early_release { 200 } else { 50 }.try_into().unwrap(),
        }),
    );
    let ((client, _), ()) = tokio::join!(action, async {
        if early_release {
            timeout(Duration::from_secs(1), async {
                while !desktop.modifier_down.load(Ordering::Relaxed) {
                    tokio::task::yield_now().await;
                }
                control.release_all().await.unwrap();
            })
            .await
            .unwrap();
        }
    });
    assert!(desktop.modifier_down.load(Ordering::Relaxed));
    (desktop, control, client)
}

async fn check_protected_handoff(
    desktop: &Desktop,
    control: &ControlHandle,
    client: deskdive::host::ClientId,
) {
    desktop.finish_press.as_ref().unwrap().notify_one();
    timeout(Duration::from_secs(1), async {
        loop {
            let status = control.status().await.unwrap();
            let review = status.supervision.unwrap().handoff.unwrap();
            if review.handoff_ready == Some(false) {
                assert_eq!(status.state, SessionState::Paused);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(control.resume_local().await.is_err());
    assert_hold_retired(control, client).await;
    desktop.release_modifier.store(true, Ordering::Relaxed);
    wait_for_handoff(control).await;
    assert!(!desktop.modifier_down.load(Ordering::Relaxed));
}

async fn assert_hold_retired(control: &ControlHandle, client: deskdive::host::ClientId) {
    use deskdive::host::{ExternalReply, ExternalRequest, RequestId, RequestState};
    let local = LocalHost::new(control.clone());
    assert_eq!(
        local
            .external()
            .unwrap()
            .request(ExternalRequest::GetResult {
                client,
                request_id: RequestId(2)
            })
            .await
            .unwrap(),
        ExternalReply::Result(RequestState::Refused(RefusalCode::ResultUnavailable))
    );
}

async fn finish_late_press(desktop: &Desktop) {
    desktop.release_modifier.store(true, Ordering::Relaxed);
    desktop.finish_press.as_ref().unwrap().notify_one();
    // The compensating release runs only after the protection report is sent.
    timeout(Duration::from_secs(1), async {
        while desktop.modifier_down.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn late_protected_hold_after_stop_retires_request_without_reopening_session() {
    let (desktop, control, client) = pending_protected_hold(false).await;
    control.stop().await.unwrap();
    finish_late_press(&desktop).await;
    assert_hold_retired(&control, client).await;
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Terminated);
    assert_eq!(
        status.supervision.unwrap().handoff.unwrap().handoff_ready,
        None
    );
}

#[tokio::test(start_paused = true)]
async fn late_protected_hold_after_pause_isolates_without_a_second_pause() {
    let (desktop, control, client) = pending_protected_hold(false).await;
    let events = control.session_events().await.unwrap();
    control.pause().await.unwrap();
    let paused = control.status().await.unwrap();
    assert_eq!(paused.state, SessionState::Paused);
    assert_eq!(
        paused.supervision.unwrap().handoff.unwrap().handoff_ready,
        None
    );
    check_protected_handoff(&desktop, &control, client).await;
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Paused);
    assert_eq!(status.execution_epoch, paused.execution_epoch);
    let pauses: Vec<_> = events
        .read_after(0)
        .into_iter()
        .filter_map(|event| match event.fact {
            SessionFact::Intervention {
                kind: InterventionKind::Paused { pause_id, .. },
                ..
            } => Some(pause_id),
            _ => None,
        })
        .collect();
    assert_eq!(pauses, [PauseId(1)]);
}

#[tokio::test(start_paused = true)]
async fn late_protected_hold_after_reset_leaves_replacement_session_ready() {
    let (desktop, control, _) = pending_protected_hold(false).await;
    let SessionResetOutcome::Reset { session_id, .. } = control
        .reset_session(SessionResetReason::UserRequested)
        .await
        .unwrap()
    else {
        panic!("session was not reset");
    };
    finish_late_press(&desktop).await;
    let status = control.status().await.unwrap();
    assert_eq!(status.session_id, session_id);
    assert_eq!(status.state, SessionState::Ready);
    assert_eq!(
        status.supervision.unwrap().handoff.unwrap().handoff_ready,
        None
    );
}

#[tokio::test]
async fn protected_hold_waits_for_modifier_reconciliation_and_remembers_the_window() {
    let desktop = Arc::new(Desktop::default());
    let control = desktop.start_with(config(), Arc::new(NoopDecider)).await;
    let _ = correlated_action(
        &control,
        deskdive::host::ExternalAction::Hold(HoldSpec {
            inputs: HeldGroup::Keys {
                keys: HeldKeys::One(["Insert".into()]),
                modifier: Some(Modifier::Shift),
            },
            duration_ms: 200.try_into().unwrap(),
        }),
    )
    .await;
    assert!(desktop.modifier_down.load(Ordering::Relaxed));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Paused);
    assert_eq!(
        status.supervision.unwrap().handoff.unwrap().handoff_ready,
        Some(false)
    );
    assert!(control.resume_local().await.is_err());
    desktop.release_modifier.store(true, Ordering::Relaxed);
    wait_for_handoff(&control).await;
    assert!(!desktop.modifier_down.load(Ordering::Relaxed));
    control.resume_local().await.unwrap();
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Unavailable);
    assert_observation_denied(&control, &desktop).await;
    assert!(
        matches!(submit(&control, shift_insert()).await, ResultMsg::Failed(reason) if reason == "protected_entry")
    );
}

#[tokio::test]
async fn unavailable_probe_in_another_window_never_sends_pinned_text_to_decider() {
    let desktop = Arc::new(Desktop {
        entry_source: Some(InterventionSource::Win32LowLevelHook),
        unavailable_window: Some(WindowIdentity {
            id: "43".into(),
            app: Some("Files".into()),
            process_id: None,
            lifetime: None,
        }),
        ..Default::default()
    });
    desktop.io.window.store(42, Ordering::Relaxed);
    let control = desktop.start(Arc::new(NoopDecider)).await;
    control.observe(Default::default()).await.unwrap();
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Protected);
    assert!(matches!(
        submit(&control, shift_insert()).await,
        ResultMsg::Failed(_)
    ));
    wait_for_handoff(&control).await;
    control.resume_local().await.unwrap();
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Unavailable);
    assert!(matches!(
        control.observe(Default::default()).await,
        Err(ControlError::Desktop(DesktopError::Preflight(
            RefusalCode::ProtectedEntry
        )))
    ));
    let result = submit(&control, Update::Ready(Action::Text("private".into()))).await;
    assert_eq!(result, ResultMsg::Failed("protected_entry".into()));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

async fn assert_observation_denied(control: &ControlHandle, desktop: &Desktop) {
    let captures = desktop.io.captures.load(Ordering::Relaxed);
    assert!(matches!(
        control.observe(Default::default()).await,
        Err(ControlError::Desktop(DesktopError::Preflight(
            RefusalCode::ProtectedEntry
        )))
    ));
    assert_eq!(desktop.io.captures.load(Ordering::Relaxed), captures);
    assert_eq!(control.status().await.unwrap().observation_id, None);
}

#[tokio::test]
async fn a_protected_probe_without_a_prior_capture_is_scoped_to_its_window() {
    let desktop = Arc::new(Desktop {
        entry_source: Some(InterventionSource::Win32LowLevelHook),
        entry: Mutex::new(Some(TextEntryEvidence::Protected)),
        ..Default::default()
    });
    desktop.io.window.store(42, Ordering::Relaxed);
    let control = desktop.start(Arc::new(NoopDecider)).await;
    assert_eq!(
        submit(&control, shift_insert()).await,
        ResultMsg::Failed("protected_entry".into())
    );
    assert_eq!(desktop.io.captures.load(Ordering::Relaxed), 0);
    wait_for_handoff(&control).await;
    control.resume_local().await.unwrap();
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Unavailable);
    desktop.io.window.store(43, Ordering::Relaxed);
    control.observe(Default::default()).await.unwrap();
    desktop.io.window.store(42, Ordering::Relaxed);
    assert_observation_denied(&control, &desktop).await;
}

#[tokio::test]
async fn protection_cancels_the_live_exchange_and_retires_replay_before_clear() {
    let desktop = Arc::new(Desktop {
        entry_source: Some(InterventionSource::Win32LowLevelHook),
        ..Default::default()
    });
    desktop.io.window.store(42, Ordering::Relaxed);
    let control = desktop.start(Arc::new(NoopDecider)).await;
    control
        .command("Describe the current document".into())
        .await
        .unwrap();
    let (context, events) = desktop.io.brains.lock().unwrap().last().unwrap().clone();
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Protected);
    assert_observation_denied(&control, &desktop).await;
    wait_for_handoff(&control).await;
    assert!(context.cancellation_token.is_cancelled());
    assert_eq!(*desktop.io.retired.lock().unwrap(), [context.session_id]);
    *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Clear);
    control.resume_local().await.unwrap();
    let frame = control.observe(Default::default()).await.unwrap();
    assert!(
        events
            .unbounded_send(BrainEvent::TextDelta("old reply".into()))
            .is_err()
    );
    assert_eq!(
        control.status().await.unwrap().observation_id,
        Some(frame.observation_id)
    );
}

#[tokio::test]
async fn positive_protection_survives_unavailable_entry_evidence_for_the_same_window() {
    for source in [
        InterventionSource::Win32LowLevelHook,
        #[cfg(target_os = "linux")]
        InterventionSource::XInput2,
    ] {
        let desktop = Arc::new(Desktop {
            entry_source: Some(source),
            ..Default::default()
        });
        desktop.io.window.store(42, Ordering::Relaxed);
        let control = desktop.start(Arc::new(NoopDecider)).await;
        // Establish a clean baseline before protection is detected on the input edge.
        control.observe(Default::default()).await.unwrap();
        *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Protected);
        assert_eq!(
            submit(&control, shift_insert()).await.wire_payload(),
            serde_json::json!({"status":"failed", "reason":"protected_entry"})
        );

        assert_eq!(desktop.io.captures.load(Ordering::Relaxed), 1);
        let resume = || async {
            let status = control.status().await.unwrap();
            assert_eq!(status.state, SessionState::Paused);
            let review = status.supervision.unwrap().handoff.unwrap();
            assert!(review.local_resume_required);
            assert_eq!(review.handoff_ready, Some(true));
            assert!(control.resume().await.is_err());
            let captures = desktop.io.captures.load(Ordering::Relaxed);
            control.resume_local().await.unwrap();
            assert_eq!(desktop.io.captures.load(Ordering::Relaxed), captures);
        };
        resume().await;
        // Unavailable is the adapter's result when its protection probe times out.
        *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Unavailable);
        assert_observation_denied(&control, &desktop).await;
        for update in text_inputs() {
            assert!(matches!(submit(&control, update).await,
                ResultMsg::Failed(reason) if reason == "protected_entry"));
            assert_eq!(control.status().await.unwrap().review_id, None);
            resume().await;
        }
        assert!(desktop.io.applied.lock().unwrap().is_empty());

        // Ordinary optional evidence is still sufficient for a different window.
        desktop.io.window.store(43, Ordering::Relaxed);
        control.observe(Default::default()).await.unwrap();
        assert!(matches!(
            submit(&control, shift_insert()).await,
            ResultMsg::AppliedUnverified { .. }
        ));
        desktop.io.window.store(42, Ordering::Relaxed);
        assert_observation_denied(&control, &desktop).await;
        assert!(matches!(submit(&control, shift_insert()).await,
            ResultMsg::Failed(reason) if reason == "protected_entry"));
        *desktop.entry.lock().unwrap() = Some(TextEntryEvidence::Clear);
        resume().await;
        assert!(matches!(
            submit(&control, shift_insert()).await,
            ResultMsg::AppliedUnverified { .. }
        ));
        assert_eq!(desktop.io.applied.lock().unwrap().len(), 2);
    }
}

fn display(id: &str, x: i32) -> MonitorInfo {
    MonitorInfo {
        id: id.into(),
        primary: x < 0,
        bounds: Rect {
            x,
            y: -50,
            width: 100,
            height: 100,
        },
        scale_factor: if x < 0 { 2.0 } else { 1.0 },
        work_area: None,
    }
}

async fn spatial_control() -> (Arc<FakeDesktop>, ControlHandle) {
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![display("left", -100)]).unwrap());
    let mut cfg = config();
    cfg.boundaries
        .blocked_regions
        .push(deskdive::config::BlockedRegion {
            display: "primary".into(),
            x: 40,
            y: 40,
            width: 20,
            height: 20,
        });
    cfg.session_events.enabled = true;
    let io = Arc::new(Harness::default());
    let owner = start_control(
        cfg,
        desktop.clone(),
        io.clone(),
        None,
        ModelBundle {
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    (desktop, owner)
}

#[tokio::test]
async fn blocked_regions_deny_drag_segment_and_pointer_approaches_before_any_motion() {
    let (desktop, owner) = spatial_control().await;
    let events = owner.session_events().await.unwrap();
    let point = |x, y| Target::Point(NormPoint { x, y });
    for action in [
        Action::Drag {
            from: point(0.1, 0.5),
            to: point(0.9, 0.5),
        },
        Action::Move {
            target: point(0.9, 0.9),
        },
        Action::Click {
            target: point(0.9, 0.9),
            button: MouseButton::Left,
            count: 1,
        },
        Action::Scroll {
            target: point(0.5, 0.5),
            delta: 1,
        },
    ] {
        let result = submit(&owner, Update::Ready(action)).await;
        assert_eq!(result, ResultMsg::Failed("policy_denied".into()));
    }
    let block = ActionBlock::new(vec![
        ActionBlockStep::Wait { ms: 1 },
        ActionBlockStep::Click {
            target: point(0.5, 0.5),
            button: MouseButton::Left,
            count: 1,
        },
        ActionBlockStep::TypeText {
            text: "tail".into(),
        },
    ])
    .unwrap();
    assert!(matches!(
        submit(&owner, Update::Block(block)).await,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 1,
            planned_steps: 2,
            ..
        })
    ));
    assert!(desktop.recorded().is_empty());
    assert!(desktop.held_buttons().is_empty());
    let frame = owner.observe(CaptureRequest::default()).await.unwrap();
    assert_eq!(frame.pointer.unwrap().point, NormPoint { x: 0.0, y: 0.0 });
    assert!(events.read_after(0).iter().any(|event| matches!(
        event.fact,
        SessionFact::PolicyEvaluated {
            decision: BoundaryDecision::Deny(PolicyReason::RegionBlocked),
            ..
        }
    )));
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn continuous_move_stops_before_crossing_a_region_between_ticks() {
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![display("left", -100)]).unwrap());
    let mut cfg = config();
    // Both ticks and both rays from the original pointer miss the rectangle.
    // Only the segment joining the ticks crosses it.
    cfg.boundaries
        .blocked_regions
        .push(deskdive::config::BlockedRegion {
            display: "left".into(),
            x: 45,
            y: 48,
            width: 5,
            height: 6,
        });
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let row = |x, ms| TimedPointerState {
        offset: Duration::from_millis(ms),
        state: PointerState {
            point: NormPoint { x, y: 0.5 },
            left: false,
            right: false,
            scroll: 0,
        },
    };
    *io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Samples {
        observation_id: 1,
        timed_pointer_states: vec![row(0.1, 10), row(0.9, 80)],
    }]);
    let owner = start_control(
        cfg,
        desktop.clone(),
        io.clone(),
        None,
        ModelBundle {
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let result = submit(
        &owner,
        Update::Ready(Action::Move {
            target: Target::Query("target".into()),
        }),
    )
    .await;
    assert!(
        matches!(&result, ResultMsg::AppliedUnverified { reason, .. } if reason == "policy_denied"),
        "{result:?}"
    );
    assert_eq!(
        desktop.recorded(),
        [Primitive::Move {
            point: NormPoint { x: 0.1, y: 0.5 }
        }]
    );
    assert!(desktop.held_buttons().is_empty());
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn monitor_resize_returns_boundary_unresolved_until_the_bound_size_returns() {
    let (desktop, owner) = spatial_control().await;
    let screen = display("left", -100);
    let mut resized = screen.clone();
    resized.bounds.height += 1;
    owner.observe(Default::default()).await.unwrap();
    desktop.set_monitors(vec![resized]).unwrap();
    owner.observe(Default::default()).await.unwrap();
    let nearby = Update::Ready(Action::Move {
        target: Target::Point(NormPoint { x: 0.05, y: 0.0 }),
    });
    assert_eq!(
        submit(&owner, nearby.clone()).await,
        ResultMsg::Failed("boundary_unresolved".into())
    );
    assert!(desktop.recorded().is_empty());
    desktop.set_monitors(vec![screen]).unwrap();
    owner.observe(Default::default()).await.unwrap();
    assert!(matches!(
        submit(&owner, nearby).await,
        ResultMsg::Executed { .. }
    ));
    assert_eq!(desktop.recorded().len(), 1);
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn button_hold_obeys_the_same_spatial_boundaries() {
    use deskdive::host::{ExternalAction, RequestState};
    let (desktop, owner) = spatial_control().await;
    let action = ExternalAction::Hold(HoldSpec {
        duration_ms: 50.try_into().unwrap(),
        inputs: HeldGroup::Button {
            button: MouseButton::Left,
            anchor: NormPoint { x: 0.5, y: 0.5 },
        },
    });
    let (_, result) = correlated_action(&owner, action).await;
    assert!(
        matches!(result, RequestState::Refused(RefusalCode::PolicyDenied)),
        "{result:?}"
    );
    assert!(desktop.held_buttons().is_empty());
    assert!(desktop.recorded().is_empty());
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn password_manager_preset_is_display_scoped_and_separate_from_privacy() {
    let left = display("left", -100);
    let right = display("right", 0);
    let desktop = FakeDesktop::with_monitors(vec![left.clone(), right.clone()]).unwrap();
    let privacy = deskdive::config::PrivacyConfig::default();
    let mut boundaries = deskdive::config::BoundariesConfig::default();
    assert!(boundaries.protect_password_managers);
    desktop.configure_visibility(&privacy).unwrap();
    desktop.configure_boundaries(&boundaries);
    let revision = desktop.visibility_revision();
    let window = VisibleWindow {
        app: "org.keepassxc.KeePassXC",
        bounds: Some(right.bounds),
        visible: true,
        minimized: false,
        cloaked: false,
    };
    assert!(window.protects(right.bounds));
    assert!(!window.protects(left.bounds));
    for hidden in [
        VisibleWindow {
            visible: false,
            ..window
        },
        VisibleWindow {
            minimized: true,
            ..window
        },
        VisibleWindow {
            cloaked: true,
            ..window
        },
        VisibleWindow {
            app: "NotKeePassXC",
            ..window
        },
    ] {
        assert!(!hidden.protects(right.bounds));
    }
    desktop.set_active_window(Some(WindowInfo {
        id: "vault".into(),
        title: "Private".into(),
        app: Some(window.app.into()),
        editable: None,
        bounds: window.bounds,
    }));
    let capture = |id: &str| CaptureRequest {
        monitor_id: Some(id.into()),
        ..Default::default()
    };
    let clear = desktop.observe(capture("left")).await.unwrap();
    assert!(clear.active_window.is_none());
    assert!(desktop.observe(capture("right")).await.is_err());
    assert!(desktop.observe_passive(capture("right")).await.is_err());
    assert_eq!(
        desktop.app_coverage(right.bounds, &[]),
        AppCoverage::Excluded
    );
    assert_eq!(desktop.app_coverage(left.bounds, &[]), AppCoverage::Covered);
    assert!(privacy.excluded_apps.is_empty());
    boundaries.protect_password_managers = false;
    desktop.configure_boundaries(&boundaries);
    assert_ne!(desktop.visibility_revision(), revision);
    assert!(desktop.observations().is_empty());
    assert!(desktop.observe(capture("right")).await.is_ok());
}

#[tokio::test]
async fn windows_private_app_blocks_capture_and_input_by_executable_identity() {
    let desktop = Arc::new(Desktop {
        entry_source: Some(InterventionSource::Win32LowLevelHook),
        focus: Some(("EDITOR.exe", "Draft", Some(true))),
        ..Default::default()
    });
    let mut cfg = config();
    cfg.boundaries.private_apps.push("Editor".into());
    let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
    assert!(matches!(
        control.observe(Default::default()).await,
        Err(ControlError::Desktop(DesktopError::Preflight(
            RefusalCode::PolicyDenied
        )))
    ));
    assert_eq!(control.status().await.unwrap().observation_id, None);
    assert_eq!(
        submit(&control, shift_insert()).await,
        ResultMsg::Failed("policy_denied".into())
    );
    assert!(desktop.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn local_denials_prevent_dispatch() {
    for rule in [
        "private_apps",
        "blocked_apps",
        "blocked_actions",
        "only_apps",
        "open_url_hosts",
    ] {
        let mut cfg = config();
        let mut update = Update::Ready(Action::Text("private-proposal".into()));
        match rule {
            "private_apps" => cfg.boundaries.private_apps.push("Editor".into()),
            "blocked_apps" => cfg.boundaries.blocked_apps.push("Editor".into()),
            "blocked_actions" => cfg
                .boundaries
                .blocked_actions
                .push(policy::ActionClass::Text),
            "only_apps" => cfg.boundaries.only_apps.push("Browser".into()),
            _ => {
                cfg.boundaries.open_url_hosts.push("allowed.example".into());
                update = Update::SemanticAction {
                    intent: "open_url".into(),
                    target: "https://other.example".into(),
                    expected_effect: "Page opens".into(),
                };
            }
        }
        let desktop = Arc::new(Desktop::default());
        let control = desktop.start_with(cfg, Arc::new(NoopDecider)).await;
        assert_eq!(
            submit(&control, update).await,
            ResultMsg::Failed("policy_denied".into()),
            "{rule}"
        );
        assert!(desktop.io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn local_denial_precedes_missing_confirmation_for_a_reviewable_key() {
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.boundaries.only_apps = vec!["Browser".into()];
    let control = io
        .start_with_overlay(cfg, Arc::new(NoopOverlay::new()))
        .await;
    assert_eq!(
        submit(&control, press("Delete")).await,
        ResultMsg::Failed("policy_denied".into())
    );
    assert_eq!(control.status().await.unwrap().review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn elevated_preflight_keeps_the_input_unavailable_code_and_specific_detail() {
    let io = Arc::new(Harness::default());
    io.preflight
        .lock()
        .unwrap()
        .push_back(CheckResult::Elevated);
    let mut cfg = config();
    cfg.session_events.enabled = true;
    let control = io.start_with_config(cfg).await;
    assert_eq!(
        submit(&control, press("Tab")).await,
        ResultMsg::Failed("elevated_target".into())
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(
        control
            .session_events()
            .await
            .unwrap()
            .read_after(0)
            .iter()
            .any(|event| matches!(
                event.fact,
                SessionFact::ActuationSettled {
                    dispatch: DispatchDisposition::NotDispatched,
                    reason: Some(RefusalCode::InputUnavailable),
                    ..
                }
            ))
    );
}

#[tokio::test]
async fn popup_detected_at_the_dispatch_preflight_never_reaches_the_actuator() {
    let io = Arc::new(Harness::default());
    io.preflight.lock().unwrap().push_back(CheckResult::Changed);
    let mut cfg = config();
    cfg.session_events.enabled = true;
    let control = io.start_with_config(cfg).await;
    let point = NormPoint { x: 0.5, y: 0.5 };
    assert!(matches!(submit(&control, Update::Ready(Action::Click {
        target: Target::Point(point), button: MouseButton::Left, count: 1,
    })).await, ResultMsg::Failed(reason) if reason == "stale_target"));
    assert_eq!(
        *io.probes.lock().unwrap(),
        [Some(
            point
                .to_pixel(Rect {
                    x: -20,
                    y: 10,
                    width: 640,
                    height: 480,
                })
                .unwrap()
        )]
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());
    assert!(control.session_events().await.unwrap().read_after(0).iter().any(|event| matches!(
        event.fact, SessionFact::ActuationSettled { dispatch: DispatchDisposition::NotDispatched,
            reason: Some(RefusalCode::StaleTarget), evidence, held_inputs, .. }
        if evidence.dispatched_against.is_none() && held_inputs == (&HeldInputs::default()).into()
    )));
}

async fn stall(
    io: &Harness,
    control: &ControlHandle,
) -> tokio::task::JoinHandle<Result<ResultMsg, ControlError>> {
    let owner = control.clone();
    let header = envelope(&control.status().await.unwrap());
    let job = tokio::spawn(async move {
        owner
            .submit(header, Update::Ready(Action::Text("slow".into())))
            .await
    });
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    job
}

#[tokio::test(start_paused = true)]
async fn escape_cancels_active_and_queued_steps_and_stops_through_350_ms() {
    for (gap, state) in [(350, SessionState::Terminated), (351, SessionState::Paused)] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let active = stall(&io, &control).await;
        let header = envelope(&control.status().await.unwrap());
        let owner = control.clone();
        let queued = tokio::spawn(async move { owner.submit(header, press("a")).await });
        tokio::task::yield_now().await;
        io.physical(key("Escape"));
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        assert!(matches!(
            active.await.unwrap(),
            Err(ControlError::Blocked(SessionState::Paused))
        ));
        assert!(matches!(queued.await.unwrap(), Ok(ResultMsg::Nack { .. })));
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        tokio::time::advance(Duration::from_millis(gap)).await;
        io.physical(key("Escape"));
        assert_eq!(control.status().await.unwrap().state, state);
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn double_escape_uses_server_intervals_even_when_delivery_is_batched() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let escape = |ms| {
        io.input.push(InputEvent {
            source: InputSource::Physical,
            at: Instant::now(),
            server_time_ms: Some(ms),
            kind: key("Escape"),
        })
    };
    escape(u32::MAX - 451);
    escape(u32::MAX - 100);
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    escape(249);
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test]
async fn monitor_loss_requires_reconnection_but_no_physical_input() {
    for active in [true, false] {
        for error in [true, false] {
            let desktop = Arc::new(Desktop::default());
            let (tx, rx) = mpsc::unbounded();
            desktop.monitors.lock().unwrap().push(rx);
            let control = desktop.start(Arc::new(NoopDecider)).await;
            let job = if active {
                Some(stall(&desktop.io, &control).await)
            } else {
                None
            };
            if error {
                tx.unbounded_send(Err(DesktopError::Backend("device lost".into())))
                    .unwrap();
            }
            drop(tx);
            assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
            if let Some(job) = job {
                assert!(job.await.unwrap().is_err());
                assert!(desktop.io.tokens.lock().unwrap()[0].is_cancelled());
            }
            assert!(
                matches!(control.resume().await,Err(ControlError::Desktop(DesktopError::Unavailable(s))) if s.contains("monitor"))
            );
            assert!(control.begin_edit().await.is_err());
            control.reconnect_monitor().await.unwrap();
            control.resume().await.unwrap();
            assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn russian_commands_and_chatter_use_unicode_words() {
    use AddressabilityVerdict::{Command, Ignore, Uncertain};
    let ctx = Ctx {
        budget: None,
        task_kind: TaskKind::Run,
        command_origin: None,
        memory: Default::default(),
        session_id: "ru".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: CancellationToken::new(),
    };
    let local = LocalDecider::default();
    let classify = |text: &str| local.addressability(ctx.clone(), text.into());
    for word in ["Привет!", "СПАСИБО", "хорошо", "ладно", "угу"] {
        assert_eq!(classify(word).await.unwrap(), Ignore);
    }
    for verb in [
        "нажми",
        "кликни",
        "открой",
        "закрой",
        "введи",
        "напечатай",
        "прокрути",
        "переключи",
        "сохрани",
        "удали",
        "стоп",
        "отмени",
        "скопируй",
        "вставь",
        "перетащи",
    ] {
        let phrase = format!("Пожалуйста, {} файл.", verb.to_uppercase());
        assert_eq!(classify(&phrase).await.unwrap(), Command, "{phrase}");
    }
    assert_eq!(
        classify("Можешь, пожалуйста, нажми сюда").await.unwrap(),
        Command
    );
    assert_eq!(classify("стопка").await.unwrap(), Uncertain);
}

#[tokio::test]
async fn invalid_steps_and_zero_timeout_are_rejected_before_desktop_work() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for step in [
        ActionBlockStep::Scroll {
            target: Target::Query("list".into()),
            delta: 21,
        },
        ActionBlockStep::PressKey {
            chord: vec![" ".into()],
        },
        ActionBlockStep::Move {
            target: Target::Point(NormPoint { x: f64::NAN, y: 0. }),
        },
    ] {
        assert!(ActionBlock::new(vec![step.clone()]).is_err());
        assert!(matches!(
            control
                .submit(
                    envelope(&control.status().await.unwrap()),
                    Update::Ready(step.into())
                )
                .await,
            Err(ControlError::InvalidRequest(_))
        ));
    }
    assert!(ActionBlock::new(vec![ActionBlockStep::Wait { ms: 1 }; 4]).is_err());
    assert!(ControlValidation::model_timeout_secs(Some(0)).is_err());
    let invalid = ControlConfig {
        model_timeout: Duration::ZERO,
        ..config()
    };
    assert!(
        matches!(start_control(invalid,io.clone(),io.clone(),None,ModelBundle {
        decider: Arc::new(NoopDecider), speech:io.clone(), brain:io.clone(), motor:io.clone(), verify:io.clone(), capabilities:io.capabilities,
    }).await, Err(ControlError::InvalidRequest(reason)) if reason.contains("model_timeout_secs"))
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn hud_resume_reconnects_a_live_monitor_without_a_synthetic_or_physical_key() {
    let desktop = Arc::new(Desktop::default());
    let (tx1, rx1) = mpsc::unbounded();
    let (tx2, rx2) = mpsc::unbounded();
    desktop.monitors.lock().unwrap().extend([rx2, rx1]);
    let control = desktop.start(Arc::new(NoopDecider)).await;
    drop(tx1);
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    desktop.io.hud.push(OverlayEvent::ResumeClicked {
        verified_origin: true,
    });
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Ready {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(tx2);
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn candidate_selection_is_bound_to_the_observation_and_preserves_ambiguity() {
    let first = NormPoint { x: 0.1, y: 0.5 };
    let second = NormPoint { x: 0.9, y: 0.5 };
    for (label, id, selected) in [("File", 1, true), ("Save", 1, false), ("File", 2, false)] {
        let desktop = Arc::new(Desktop::default());
        let candidate = |s: &str, point| GroundingCandidate {
            label: s.into(),
            point,
            bounds: None,
        };
        *desktop.io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Candidates {
            observation_id: id,
            candidates: vec![candidate(label, first), candidate("Save", second)],
        }]);
        let control = desktop.start(Arc::new(LocalDecider::default())).await;
        let update = support::query_click("Save");
        let result = control
            .submit(envelope(&control.status().await.unwrap()), update)
            .await;
        if selected {
            assert!(matches!(result, Ok(ResultMsg::Verified(_))));
            assert!(
                matches!(desktop.io.applied.lock().unwrap()[0].1, Primitive::Click { point, .. } if point == second)
            );
        } else {
            assert!(matches!(
                result,
                Err(ControlError::Model(ModelError::Protocol(_))) | Ok(ResultMsg::Nack { .. })
            ));
            assert!(desktop.io.applied.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn localized_title_does_not_hide_an_already_focused_application() {
    let desktop = Arc::new(Desktop {
        focus: Some(("Editor", "未命名文档", None)),
        ..Default::default()
    });
    let control = desktop.start(Arc::new(NoopDecider)).await;
    let result = submit(
        &control,
        Update::SemanticAction {
            intent: "focus_window".into(),
            target: "editor".into(),
            expected_effect: "focus editor".into(),
        },
    )
    .await;
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    assert!(desktop.io.applied.lock().unwrap().is_empty());
    assert!(desktop.io.checks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn excluded_apps_reject_the_full_source_before_roi_or_differential_publication() {
    let desktop = Arc::new(FakeDesktop::new());
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.privacy.excluded_apps = vec!["private".into()];
    cfg.session_events.enabled = true;
    let editor = FocusCandidate {
        id: "1".into(),
        title: "Draft".into(),
        app: Some("editor".into()),
        class: None,
    };
    let private = FocusCandidate {
        id: "2".into(),
        title: "Private document".into(),
        app: Some("private".into()),
        class: None,
    };
    let unknown = FocusCandidate {
        id: "3".into(),
        title: "Unknown document".into(),
        app: None,
        class: None,
    };
    let foreground = WindowInfo {
        id: editor.id.clone(),
        title: editor.title.clone(),
        app: editor.app.clone(),
        bounds: Some(Rect {
            x: 0,
            y: 0,
            width: 128,
            height: 128,
        }),
        editable: None,
    };
    desktop.set_active_window(Some(foreground.clone()));
    desktop.set_windows(Some(vec![editor.clone()]));
    let control = start_control(
        cfg,
        desktop.clone(),
        io.clone(),
        None,
        ModelBundle {
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let host = LocalHost::new(control.clone());
    let roi = Rect {
        x: 0,
        y: 0,
        width: 10,
        height: 10,
    };
    let ObserveResult::Full(mut initial) = host
        .observe_since(Default::default(), Some(roi), None)
        .await
        .unwrap()
    else {
        panic!("missing initial full observation")
    };
    let token = initial.take_observe_token().unwrap();
    assert_eq!(initial.observation_id, 1);

    // A visible background window participates in whole-display coverage even
    // when only the editor's small ROI is requested. Unknown identity also fails closed.
    for windows in [
        Some(vec![editor.clone(), private.clone()]),
        Some(vec![editor.clone(), unknown]),
        None,
    ] {
        desktop.set_windows(windows.clone());
        assert!(matches!(control.observe_roi(Default::default(), roi).await,
            Err(ControlError::Desktop(DesktopError::Unavailable(reason)))
            if reason.contains("App exclusion coverage")));
        assert!(
            host.observe_since(Default::default(), Some(roi), Some(token.clone()))
                .await
                .is_err()
        );
        assert!(desktop.observe_passive(Default::default()).await.is_err());
        if windows.is_some() {
            assert_eq!(
                desktop.list_windows().await.unwrap().unwrap().as_slice(),
                std::slice::from_ref(&editor)
            );
        }
        assert_eq!(desktop.observation_metadata().len(), 1);
        assert_eq!(host.jpeg_encodes(), 1);
    }

    // Even a known excluded foreground entirely outside the ROI withholds the source.
    desktop.set_windows(Some(vec![editor.clone(), private.clone()]));
    desktop.set_active_window(Some(WindowInfo {
        id: private.id,
        title: private.title,
        app: private.app,
        editable: None,
        bounds: Some(Rect {
            x: 500,
            y: 500,
            width: 100,
            height: 100,
        }),
    }));
    assert!(host.observe(Default::default(), Some(roi)).await.is_err());
    assert_eq!(desktop.observation_metadata().len(), 1);

    desktop.set_windows(Some(vec![editor]));
    desktop.set_active_window(Some(foreground));
    let recovered = host.observe(Default::default(), Some(roi)).await.unwrap();
    assert_eq!(recovered.observation_id, 2);
    assert_eq!(recovered.active_window.unwrap().title, "Draft");
    assert_eq!(desktop.observation_metadata().len(), 2);
    let published = control
        .session_events()
        .await
        .unwrap()
        .read_after(0)
        .into_iter()
        .filter_map(|event| match event.fact {
            SessionFact::ObservationPublished { observation, .. } => {
                Some(observation.observation_id.get())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(published, [1, 2]);

    let unconfigured = FakeDesktop::new();
    assert_eq!(
        unconfigured.check_app_exclusion(roi, &["private".into()]),
        CheckResult::Unavailable
    );
    assert!(unconfigured.observe(Default::default()).await.is_ok());
}

#[test]
fn excluded_or_unidentified_application_cannot_start_semantic_traversal() {
    use deskdive::desktop::semantic::{SnapshotBuilder, SnapshotLimits};
    let binding = FakeDesktop::new().binding().reference;
    let limits = SnapshotLimits {
        nodes: 8,
        depth: 2,
        string_bytes: 256,
        timeout: Duration::from_secs(1),
    };
    let exclusions = ["Private".to_owned()];
    for app in [None, Some(""), Some("PRIVATE"), Some("editor")] {
        let builder = SnapshotBuilder::new(
            binding,
            1,
            WindowIdentity {
                id: "focus".into(),
                app: app.map(str::to_owned),
                process_id: None,
                lifetime: None,
            },
            &exclusions,
            limits,
            Instant::now(),
        );
        if app == Some("editor") {
            assert!(builder.is_ok());
        } else {
            assert!(
                matches!(builder, Err(DesktopError::Unavailable(reason)) if reason == "Application excluded")
            );
        }
    }
}
