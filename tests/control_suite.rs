#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use deskdive::{
    audio::{AudioBackend, AudioError, Pcm},
    control::*,
    desktop::{
        Capabilities, CaptureRequest, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate,
        InputEvent, InputKind, InputSource, MonitorInfo, MouseButton, NormPoint, Observation,
        PointerState, Primitive, Receipt, Rect, TextEntryEvidence, WindowInfo,
    },
    models::{
        BrainEvent, BrainInput, Ctx, Input, ModelBundle, ModelCapabilities, ModelError, MotorEvent,
        MotorGoal, MotorStatus, NoopDecider, Output, ProfileConfig, Target, TimedPointerState,
        Verdict, verify,
    },
    overlay::{OverlayEvent, OverlayShape, PillState},
};
use futures::{Stream, StreamExt, future::BoxFuture, stream::BoxStream};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout};

use support::*;

fn withdraw(command_id: impl Into<String>) -> BrainEvent {
    BrainEvent::ToolWithdrawn {
        command_id: command_id.into(),
        turn_id: 1,
    }
}

#[tokio::test]
async fn stale_generation_or_scene_is_rejected_without_side_effects() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let status = control.status().await.unwrap();
    let trace = io.trace.lock().unwrap().clone();
    let mut generation = envelope(&status);
    generation.generation_id += 1;
    let mut scene = envelope(&status);
    scene.scene_revision += 1;
    for (header, update) in [
        (generation, Update::Ready(Action::Text("stale".into()))),
        (scene, Update::Ready(Action::Clear)),
        (
            envelope(&status),
            Update::SceneDelta {
                base_revision: status.scene_revision + 1,
                changes: vec![],
            },
        ),
    ] {
        let result = control.submit(header, update).await.unwrap();
        assert!(
            matches!(result, ResultMsg::Nack { current_generation, current_revision, .. }
            if current_generation == status.generation_id && current_revision == status.scene_revision)
        );
    }
    assert_eq!(control.status().await.unwrap(), status);
    assert_eq!(*io.trace.lock().unwrap(), trace);
}

#[tokio::test]
async fn capture_excludes_the_hud_and_restores_even_after_a_backend_error() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let frame = control.observe(CaptureRequest::default()).await.unwrap();
    let result = control
        .observe(CaptureRequest {
            monitor_id: Some("missing".into()),
            max_size: None,
            full_desktop: false,
        })
        .await;
    assert!(matches!(
        result,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(
        control.status().await.unwrap().observation_id,
        Some(frame.observation_id)
    );
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["hide", "observe", "restore", "hide", "observe", "restore"])
    );
}

#[tokio::test]
async fn explicit_client_monitor_overrides_the_default_until_removed() {
    use deskdive::host::{Host, LocalHost, SubmitOptions};
    let display = |id: &str, x| MonitorInfo {
        id: id.into(),
        primary: x == 0,
        scale_factor: 1.,
        work_area: None,
        bounds: Rect {
            x,
            y: 0,
            width: 160,
            height: 120,
        },
    };
    let a = display("A", 0);
    let b = display("B", 160);
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![a.clone(), b.clone()]).unwrap());
    let io = Arc::new(Harness::default());
    let mut cfg = config();
    cfg.capture.monitor_id = Some(a.id.clone());
    let c = start_control(
        cfg,
        desktop.clone(),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let host = LocalHost::new(c.clone()).with_monitor(Some(a.id.clone()));
    let request = CaptureRequest {
        monitor_id: Some(b.id.clone()),
        max_size: Some((80, 60)),
        full_desktop: false,
    };
    assert_eq!(host.capture(request, None).await.unwrap().bounds, b.bounds);
    let reply = host
        .submit_with_options(
            Some(GrantOwner::Mcp),
            envelope(&c.status().await.unwrap()),
            Update::Ready(Action::Move {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            }),
            SubmitOptions {
                return_observation: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(reply.observation.unwrap().bounds, b.bounds);
    desktop.set_monitors(vec![a]).unwrap();
    assert!(matches!(
        submit(&c, Update::Ready(Action::Inspect { target: None })).await,
        Err(ControlError::Desktop(_))
    ));
    assert_eq!(desktop.recorded().len(), 1);
}

// A single voiced packet larger than the onset gate (300 ms at 16 kHz).
// Once awake the dialogue receives raw PCM of any size.
fn voiced_onset() -> Pcm {
    vec![2_048; 4_800]
}

fn duplex_harness() -> Arc<Harness> {
    Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            ..Default::default()
        },
        ..Default::default()
    })
}

fn redirect_voice() -> BrainEvent {
    BrainEvent::InputTranscript("open settings".into())
}

async fn dormant_control() -> (Arc<Harness>, ControlHandle) {
    use deskdive::models::{ConnectionId, brain::history::EpochId};
    let io = duplex_harness();
    let control = io.start().await;
    control
        .command("describe the display".into())
        .await
        .unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: ConnectionId(1),
            prompt_epoch: EpochId(1),
        })
        .unwrap();
    brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    until_state(&control, SessionState::Listening).await;
    (io, control)
}

#[tokio::test]
async fn instant_commands_accept_client_captures_during_dormancy() {
    for command in ["scroll down", "clear"] {
        let (io, control) = dormant_control().await;
        let before = control.status().await.unwrap();
        let frame = control.observe(CaptureRequest::default()).await.unwrap();
        assert_ne!(before.observation_id, Some(frame.observation_id));
        control.command(command.into()).await.unwrap();
        until_state(&control, SessionState::Listening).await;
        if command == "scroll down" {
            assert!(matches!(
                io.applied.lock().unwrap().as_slice(),
                [(_, Primitive::Scroll { delta: -3, .. })]
            ));
        } else {
            assert!(control.status().await.unwrap().scene_revision > before.scene_revision);
        }
        assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn dormant_wake_drains_hidden_capture_before_presenting_the_next_turn() {
    for voice in [false, true] {
        let (io, control) = dormant_control().await;

        io.trace.lock().unwrap().clear();
        io.stall_capture.store(true, Ordering::Relaxed);
        let observer = control.clone();
        let capture =
            tokio::spawn(async move { observer.observe(CaptureRequest::default()).await });
        until_logged(&io, "capturing").await;
        io.stall_capture.store(false, Ordering::Relaxed);
        if voice {
            io.microphones.lock().unwrap()[0]
                .unbounded_send(voiced_onset())
                .unwrap();
            tokio::task::yield_now().await;
            assert!(!capture.is_finished());
            assert_eq!(
                control.status().await.unwrap().state,
                SessionState::Listening
            );
            assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
            control.stop().await.unwrap();
            continue;
        } else {
            control.command("describe again".into()).await.unwrap();
        }
        let result = timeout(Duration::from_secs(2), capture)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(ControlError::Model(ModelError::Cancelled))
        ));
        until_inputs(&io, 4).await;
        assert_eq!(io.microphones.lock().unwrap().len(), 1);
        assert_eq!(
            matches!(io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(_)),
            voice
        );
        let trace = io.trace.lock().unwrap();
        let hud: Vec<_> = trace
            .iter()
            .copied()
            .filter(|event| matches!(*event, "hide" | "restore" | "present"))
            .collect();
        assert_eq!(hud, ["hide", "restore", "present", "hide", "restore"]);
    }
}

#[tokio::test]
async fn capture_errors_reach_the_console_before_prompt_and_proposal() {
    for phase in ["voice", "command", "proposal"] {
        let io = duplex_harness();
        let control = io.start().await;
        let mut events = control.events().await.unwrap();
        let fail_capture = || io.fail_capture.store(true, Ordering::Relaxed);
        let result = match phase {
            "voice" => {
                fail_capture();
                io.microphones.lock().unwrap()[0]
                    .unbounded_send(vec![3])
                    .unwrap();
                None
            }
            "command" => {
                fail_capture();
                control.command("go".into()).await.err()
            }
            _ => {
                fail_capture();
                submit(&control, delete()).await.err()
            }
        };
        if phase != "voice" {
            assert!(matches!(
                result,
                Some(ControlError::Desktop(DesktopError::Unavailable(_)))
            ));
        }
        if phase != "proposal" {
            let error = timeout(Duration::from_secs(2), async {
                loop {
                    if let SessionEvent::Error(error) = events.recv().await.unwrap() {
                        return error;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(error, "Desktop unavailable: missing monitor", "{phase}");
        }
        until_state(&control, SessionState::Listening).await;
        assert!(io.applied.lock().unwrap().is_empty());
        assert!(io.brains.lock().unwrap().is_empty());
    }
}

fn semantic(intent: &str, target: &str) -> Update {
    Update::SemanticAction {
        intent: intent.into(),
        target: target.into(),
        expected_effect: "Done".into(),
    }
}

async fn submit(control: &ControlHandle, update: Update) -> Result<ResultMsg, ControlError> {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
}

#[tokio::test]
async fn native_focus_and_paste_bypass_motor_and_use_the_source_observation() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    let id = control.status().await.unwrap().observation_id.unwrap();
    let result = submit(&control, semantic("clipboard_paste", "hello"))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(id, Primitive::Text("hello".into()))]
    );
    let trace = io.trace.lock().unwrap();
    assert!(!trace.contains(&"motor"));
    assert!(trace.contains(&"verify"));
}

/// A desktop that can be captured but not driven, such as native Wayland for
/// now, has no physical-takeover monitoring and no HUD. Nothing may reach the
/// desktop from it: not input, and not the launchers behind semantic actions.
#[tokio::test]
async fn a_capture_only_desktop_can_be_watched_but_never_driven() {
    let io = Arc::new(Harness::default());
    io.capture_only.store(true, Ordering::Relaxed);
    let control = io.start().await;
    control.observe(CaptureRequest::default()).await.unwrap();
    let before = control.status().await.unwrap();
    let query = || Target::Query("OK".into());
    let point = NormPoint { x: 0.5, y: 0.5 };
    let acting = [
        Update::Ready(Action::Move { target: query() }),
        Update::Ready(Action::Click {
            target: query(),
            button: MouseButton::Left,
            count: 1,
        }),
        Update::Ready(Action::Drag {
            from: query(),
            to: query(),
        }),
        Update::Ready(Action::Scroll {
            target: query(),
            delta: 3,
        }),
        Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "a".into()],
        }),
        Update::Ready(Action::Text("hello".into())),
        // Each of these would start a process or send input.
        semantic("open_url", "deskdive-test://never"),
        semantic("launch_app", "deskdive-no-such-app"),
        semantic("focus_window", "Editor"),
        semantic("clipboard_paste", "hello"),
        semantic("click", "OK"),
        // Even one that would otherwise be held for review first.
        Update::SemanticAction {
            intent: "click".into(),
            target: "OK".into(),
            expected_effect: "Submit payment".into(),
        },
    ];
    for update in acting {
        let result = submit(&control, update.clone()).await;
        assert!(
            matches!(&result, Err(ControlError::Desktop(DesktopError::Unavailable(m)))
                if m.contains("not available")),
            "{update:?} -> {result:?}"
        );
    }
    let after = control.status().await.unwrap();
    assert_eq!(
        (after.state, after.next_seq),
        (before.state, before.next_seq)
    );
    assert!(io.applied.lock().unwrap().is_empty() && io.goals.lock().unwrap().is_empty());
    assert!(!matches!(
        io.scenes
            .lock()
            .unwrap()
            .last()
            .map(|scene| scene.pill.clone()),
        Some(PillState::Reviewing(_))
    ));

    // Looking, drawing and stopping stay available.
    let drawn = submit(
        &control,
        Update::Ready(Action::Circle {
            center: point,
            radius_px: 10.0,
        }),
    )
    .await;
    assert!(drawn.is_ok(), "{drawn:?}");
    let waited = submit(
        &control,
        Update::Ready(Action::Wait(Duration::from_millis(1))),
    )
    .await;
    assert!(waited.is_ok(), "{waited:?}");
    control.observe(CaptureRequest::default()).await.unwrap();
    let stopped = submit(&control, Update::Ready(Action::Stop)).await;
    assert!(stopped.is_ok(), "{stopped:?}");
}

/// The same updates are not refused where input is available.
#[tokio::test]
async fn the_capture_only_check_leaves_a_driveable_desktop_alone() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for update in [
        semantic("clipboard_paste", "hello"),
        Update::Ready(Action::Text("typed".into())),
    ] {
        let result = submit(&control, update).await;
        assert!(result.is_ok(), "{result:?}");
    }
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

async fn until_state(control: &ControlHandle, state: SessionState) -> ControlStatus {
    timeout(Duration::from_secs(2), async {
        loop {
            let status = control.status().await.unwrap();
            if status.state == state {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("state transition timed out")
}

async fn until_logged(io: &Harness, entry: &str) {
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&entry) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event timed out")
}

#[tokio::test]
async fn only_physical_motion_over_the_deadband_cancels_even_a_blocked_actuator() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(
        &control,
        Update::Ready(Action::Circle {
            center: NormPoint { x: 0.5, y: 0.25 },
            radius_px: 8.,
        }),
    )
    .await
    .unwrap();
    let before = control.status().await.unwrap();
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    let active = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&active, Update::Ready(Action::Text("slow".into()))).await },
        );
    until_logged(&io, "holding").await;
    io.input.push(InputEvent {
        server_time_ms: None,
        source: InputSource::Synthetic,
        at: Instant::now(),
        kind: InputKind::Motion { dx: 300., dy: 300. },
    });
    io.physical(InputKind::Motion { dx: 6., dy: 0. });
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    io.physical(InputKind::Motion { dx: 5., dy: 5. });
    let paused = until_state(&control, SessionState::Paused).await;
    assert!(paused.generation_id > before.generation_id);
    assert!(paused.scene_revision > before.scene_revision);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(pending.await.unwrap().is_err());
    assert!(matches!(
        control
            .submit(envelope(&before), Update::Ready(Action::Clear))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

async fn stall_input(io: &Arc<Harness>, control: &ControlHandle) {
    let active = control.clone();
    tokio::spawn(async move { submit(&active, Update::Ready(Action::Text("slow".into()))).await });
    until_logged(io, "holding").await;
}

#[tokio::test(start_paused = true)]
async fn slow_motion_crosses_the_deadband_only_on_net_displacement() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    stall_input(&io, &control).await;
    for dx in [3., -3., -3., 3., 2., 2., 2.] {
        io.physical(InputKind::Motion { dx, dy: 0. });
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        tokio::time::advance(Duration::from_millis(10)).await;
    }
    io.physical(InputKind::Motion { dx: 0., dy: 1. });
    let paused = control.status().await.unwrap();
    assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
    assert!(io.trace.lock().unwrap().contains(&"release"));
}

#[tokio::test(start_paused = true)]
async fn external_motion_cannot_trigger_or_mask_physical_takeover() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    stall_input(&io, &control).await;
    io.physical(InputKind::Motion { dx: 4., dy: 0. });
    for dx in [10., -4.] {
        io.input.push(InputEvent {
            source: InputSource::ExternalInjected,
            at: Instant::now(),
            server_time_ms: None,
            kind: InputKind::Motion { dx, dy: 0. },
        });
    }
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    io.physical(InputKind::Motion { dx: 4., dy: 0. });
    assert_eq!(
        control.status().await.unwrap().pause_cause,
        Some(PauseCause::PhysicalTakeover)
    );
}

#[tokio::test(start_paused = true)]
async fn motion_window_uses_elapsed_time_including_fractional_milliseconds() {
    for (times, server, crosses) in [
        ([0, 125_500, 249_999], [None; 3], true),
        ([0, 125_500, 250_000], [None; 3], false),
        ([0, 10, 250_010], [None; 3], false),
        ([0, 100, 99], [None; 3], false),
        ([0; 3], [Some(u32::MAX - 10), Some(5), Some(8)], true),
        ([0; 3], [Some(1), Some(125), Some(251)], false),
        ([0; 3], [Some(20), Some(30), Some(29)], false),
        ([0; 3], [Some(20), Some(30), None], false),
        ([0; 3], [None, None, Some(30)], false),
    ] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        stall_input(&io, &control).await;
        let base = Instant::now();
        for ((us, server_time_ms), dx) in times.into_iter().zip(server).zip([3., 3., 1.]) {
            io.input.push(InputEvent {
                source: InputSource::Physical,
                at: base + Duration::from_micros(us),
                server_time_ms,
                kind: InputKind::Motion { dx, dy: 0. },
            });
        }
        let state = control.status().await.unwrap().state;
        assert_eq!(
            state,
            if crosses {
                SessionState::Paused
            } else {
                SessionState::Running
            },
            "local {times:?}, server {server:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn motion_has_no_sample_cap_and_preserves_large_opposing_steps() {
    for final_dx in [0.125, -7.] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        stall_input(&io, &control).await;
        for _ in 0..768 {
            io.physical(InputKind::Motion {
                dx: 1. / 128.,
                dy: 0.,
            });
        }
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        for source in [InputSource::Synthetic, InputSource::ExternalInjected] {
            io.input.push(InputEvent {
                source,
                at: Instant::now(),
                server_time_ms: Some(0),
                kind: InputKind::Motion { dx: -100., dy: 0. },
            });
        }
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        io.physical(InputKind::Motion {
            dx: final_dx,
            dy: 0.,
        });
        assert_eq!(
            control.status().await.unwrap().pause_cause,
            Some(PauseCause::PhysicalTakeover)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn motion_does_not_carry_across_turns_cancel_pause_or_resume() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let edge = || io.physical(InputKind::Motion { dx: 6., dy: 0. });
    control.command("watch".into()).await.unwrap();
    until_inputs(&io, 2).await;
    edge();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::UtteranceComplete)
        .unwrap();
    until_state(&control, SessionState::Ready).await;
    control.command("continue".into()).await.unwrap();
    edge();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    submit(&control, Update::Cancelled("cancel".into()))
        .await
        .unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    control.pause().await.unwrap();
    for _ in 0..2 {
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        edge();
        control.resume().await.unwrap();
        control.command("continue".into()).await.unwrap();
        edge();
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        control.pause().await.unwrap();
    }
    control.resume().await.unwrap();
    control.command("watch".into()).await.unwrap();
    edge();
    io.physical(key("Escape"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    edge();
    io.physical(key("Escape"));
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
}

#[tokio::test(start_paused = true)]
async fn an_idle_grant_does_not_capture_pointer_motion() {
    let io = Arc::new(Harness::default());
    let control = io.start_with_config(config()).await;
    let grant = control
        .acquire_grant(GrantOwner::Mcp, None)
        .await
        .unwrap()
        .unwrap();
    io.physical(InputKind::Motion { dx: 6., dy: 0. });
    control.release_grant(grant.id).await.unwrap();
    io.physical(InputKind::Motion { dx: 20., dy: 0. });
    let _grant = control
        .acquire_grant(GrantOwner::Mcp, None)
        .await
        .unwrap()
        .unwrap();
    let external = || {
        io.input.push(InputEvent {
            source: InputSource::ExternalInjected,
            at: Instant::now(),
            server_time_ms: None,
            kind: InputKind::Motion { dx: 4., dy: 0. },
        })
    };
    external();
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    external();
    assert_eq!(control.status().await.unwrap().pause_cause, None);
}

fn key(key: &str) -> InputKind {
    InputKind::Key {
        key: key.into(),
        pressed: true,
    }
}

#[tokio::test(start_paused = true)]
async fn double_escape_ignores_synthetic_keys_and_escapes_outside_the_window() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    io.physical(key("Escape"));
    io.input.push(InputEvent {
        server_time_ms: None,
        kind: key("Escape"),
        source: InputSource::Synthetic,
        at: Instant::now(),
    });
    tokio::time::advance(config().double_escape_window + Duration::from_millis(1)).await;
    io.physical(key("Escape"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Paused))
    ));
    io.physical(key("Escape"));
    until_state(&control, SessionState::Terminated).await;
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Terminated))
    ));
    assert!(io.trace.lock().unwrap().contains(&"flush"));
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(matches!(
        submit(&control, Update::Ready(Action::Text("blocked".into()))).await,
        Err(ControlError::Blocked(SessionState::Terminated))
    ));
    assert!(matches!(
        control.command("blocked".into()).await,
        Err(ControlError::Blocked(SessionState::Terminated))
    ));
    assert!(control.begin_edit().await.is_err());
    assert!(io.applied.lock().unwrap().is_empty());
    control.resume().await.unwrap();
    submit(&control, Update::Ready(Action::Text("allowed".into())))
        .await
        .unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    io.hud.push(OverlayEvent::StopClicked);
    until_state(&control, SessionState::Terminated).await;
}

#[tokio::test]
async fn cancelling_pill_edit_returns_to_ready_and_discards_late_submission() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::CancelEdit);
    until_state(&control, SessionState::Ready).await;
    io.hud.push(OverlayEvent::SubmitCommand("stale".into()));
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert!(io.brains.lock().unwrap().is_empty());
}

#[tokio::test]
async fn begin_edit_releases_before_focus_and_locks_execution_until_submit_or_resume() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    assert_eq!(
        io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Editing
    );
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["release", "flush", "present"])
    );
    assert!(matches!(
        submit(&control, Update::Ready(Action::Clear)).await,
        Err(ControlError::Blocked(SessionState::Editing))
    ));
    io.hud.push(OverlayEvent::ResumeClicked {
        verified_origin: true,
    });
    until_state(&control, SessionState::Ready).await;
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    io.physical(key("a"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

fn delete() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Shift".into(), "Delete".into()],
    })
}

#[tokio::test]
async fn target_errors_are_bounded_and_cannot_echo_a_query() {
    for reason in ["empty", "miss"] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let before = control.observe(CaptureRequest::default()).await.unwrap();
        let id = before.observation_id;
        *io.motor_events.lock().unwrap() = Some(vec![if reason == "empty" {
            MotorEvent::Candidates {
                observation_id: id,
                candidates: vec![],
            }
        } else {
            MotorEvent::Finished {
                status: MotorStatus::TargetNotFound,
            }
        }]);
        let error = submit(&control, query_click("private OCR and title 秘密"))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!("Invalid model response: Target not found (click/query, {reason}, obs={id}).")
        );
        assert!(error.is_ascii() && error.len() <= 96);
        assert!(io.applied.lock().unwrap().is_empty());
        control.stop().await.unwrap();
    }
}

#[tokio::test]
async fn grounded_click_reports_ambiguous_pixels_without_a_visual_worker() {
    let io = Arc::new(Harness::default());
    let profile: ProfileConfig =
        toml::from_str("adapter='systemone'\nendpoint='http://127.0.0.1:1'").unwrap();
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: verify::build(&profile, None).unwrap(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let before = control.observe(CaptureRequest::default()).await.unwrap();
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: before.observation_id,
            point: NormPoint { x: 0.7, y: 0.5 },
            bounds: Some(Rect {
                x: 290,
                y: 240,
                width: 140,
                height: 30,
            }),
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    // The changed pixel at (31, 23) lies inside the target box, over 80
    // desktop pixels left of the click on this downscaled capture.
    io.pixel.store(255, Ordering::Relaxed);
    let result = submit(&control, query_click("Downloads")).await.unwrap();
    assert!(
        matches!(&result, ResultMsg::AppliedUnverified { reason, .. }
        if reason.contains("Target pixels changed")),
        "{result:?}"
    );
    assert_eq!(result.wire_payload()["retryable"], false);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn drag_verifies_both_target_boxes_clipped_to_the_captured_display() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.observe(CaptureRequest::default()).await.unwrap();
    let target = |point, bounds| MotorEvent::Target {
        observation_id: before.observation_id,
        point,
        bounds: Some(bounds),
    };
    *io.motor_events.lock().unwrap() = Some(vec![
        target(
            NormPoint { x: 0., y: 0. },
            Rect {
                x: -40,
                y: 0,
                width: 70,
                height: 60,
            },
        ),
        target(
            NormPoint { x: 0.5, y: 0.5 },
            Rect {
                x: 260,
                y: 220,
                width: 60,
                height: 80,
            },
        ),
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let action = Action::Drag {
        from: Target::Query("handle".into()),
        to: Target::Query("panel".into()),
    };
    let result = submit(&control, Update::Ready(action)).await.unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: -20,
            y: 10,
            width: 340,
            height: 290
        })
    );
}

#[tokio::test]
async fn confirmed_drag_verifies_the_full_union_of_both_pinned_boxes() {
    let io = Arc::new(Harness::default());
    let control = io.start_with_config(config()).await;
    let before = control.observe(Default::default()).await.unwrap();
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: before.observation_id,
            point: NormPoint::from_pixel(before.bounds, 50, 335).unwrap(),
            bounds: Some(Rect {
                x: 10,
                y: 310,
                width: 81,
                height: 51,
            }),
        },
        MotorEvent::Target {
            observation_id: before.observation_id,
            point: NormPoint::from_pixel(before.bounds, 360, 100).unwrap(),
            bounds: Some(Rect {
                x: 300,
                y: 60,
                width: 121,
                height: 81,
            }),
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let drag = Update::Ready(Action::Drag {
        from: Target::Query(r#"{"bounds":{"x":10,"y":310,"width":81,"height":51}}"#.into()),
        to: Target::Query(r#"{"bounds":{"x":300,"y":60,"width":121,"height":81}}"#.into()),
    });
    let result = submit(&control, drag).await.unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: 10,
            y: 60,
            width: 411,
            height: 301,
        })
    );
}

#[tokio::test]
async fn stale_motor_observation_cannot_inject_into_a_different_frame() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: 77,
            point: NormPoint { x: 0., y: 0. },
            bounds: None,
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let result = submit(
        &control,
        Update::Ready(Action::Move {
            target: Target::Query("icon".into()),
        }),
    )
    .await;
    assert!(matches!(result, Ok(ResultMsg::Nack { .. })));
    assert!(io.applied.lock().unwrap().is_empty());
}

fn samples() -> Vec<MotorEvent> {
    let row = |ms, x, left, scroll| TimedPointerState {
        offset: Duration::from_millis(ms),
        state: PointerState {
            point: NormPoint { x, y: 0.5 },
            left,
            right: false,
            scroll,
        },
    };
    vec![
        MotorEvent::Samples {
            observation_id: 1,
            timed_pointer_states: vec![row(0, 0.2, true, 0), row(500, 0.9, false, 3)],
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]
}

async fn trajectory() -> (
    Arc<Harness>,
    ControlHandle,
    tokio::task::JoinHandle<Result<ResultMsg, ControlError>>,
) {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        motor_events: std::sync::Mutex::new(Some(samples())),
        ..Default::default()
    });
    let control = io.start().await;
    let active = control.clone();
    let pending = tokio::spawn(async move {
        submit(
            &active,
            Update::Ready(Action::Drag {
                from: Target::Query("handle".into()),
                to: Target::Query("panel".into()),
            }),
        )
        .await
    });
    timeout(Duration::from_secs(1), async {
        while io.applied.lock().unwrap().len() < 2 {
            assert!(
                !pending.is_finished(),
                "trajectory ended before button down"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (io, control, pending)
}

#[tokio::test(start_paused = true)]
async fn timed_trajectory_applies_button_edges_and_scroll_once_at_capture_offsets() {
    let (io, _control, pending) = trajectory().await;
    // Let each scheduled checkpoint run before the final millisecond.
    tokio::time::sleep(Duration::from_millis(499)).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    assert_eq!(io.probes.lock().unwrap().len(), 9);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(matches!(
        pending.await.unwrap().unwrap(),
        ResultMsg::Verified(_)
    ));
    let end = NormPoint { x: 0.9, y: 0.5 };
    // Both anchors are bound before pickup. While held only the destination
    // is monitored, independently of the two motion samples.
    let source = Some((108, 250));
    let destination = Some((555, 250));
    let probes = io.probes.lock().unwrap();
    assert_eq!(probes[..4], [source, destination, source, destination]);
    assert_eq!(probes[4..7], [destination; 3]);
    assert_eq!(probes[7..], [source, destination]);
    drop(probes);
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: 108,
            y: 250,
            width: 448,
            height: 1
        })
    );
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (
                1,
                Primitive::Move {
                    point: NormPoint { x: 0.2, y: 0.5 }
                }
            ),
            (
                1,
                Primitive::Press {
                    button: MouseButton::Left
                }
            ),
            (1, Primitive::Move { point: end }),
            (
                1,
                Primitive::Release {
                    button: MouseButton::Left
                }
            ),
            (
                1,
                Primitive::Scroll {
                    target: end,
                    delta: 3
                }
            ),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn physical_takeover_drops_remaining_motor_rows_during_held_drag() {
    let (io, control, pending) = trajectory().await;
    io.physical(InputKind::Motion { dx: -10., dy: 0. });
    until_state(&control, SessionState::Paused).await;
    assert!(pending.await.unwrap().is_err());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(
        io.tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token.is_cancelled())
    );
    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    assert!(!io.trace.lock().unwrap().contains(&"verify"));
}

async fn until_inputs(io: &Harness, count: usize) {
    timeout(Duration::from_secs(2), async {
        while io.brain_inputs.lock().unwrap().len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("brain input timed out");
}

async fn queue_brain_update(io: &Harness, control: &ControlHandle, update: Update) -> String {
    let envelope = envelope(&control.status().await.unwrap());
    let command_id = envelope.command_id.clone();
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    command_id
}

async fn brain_submit(io: &Harness, control: &ControlHandle, update: Update) -> ResultMsg {
    let offset = io.brain_inputs.lock().unwrap().len();
    let id = queue_brain_update(io, control, update).await;
    until_inputs(io, offset + 2).await;
    let status = control.status().await.unwrap();
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { command_id, result } = &inputs[offset] else {
        panic!("expected Brain tool result");
    };
    assert_eq!(command_id, &id);
    assert!(matches!(&inputs[offset + 1],
        BrainInput::Observation { observation, scene_revision }
        if Some(observation.observation_id) == status.observation_id
            && *scene_revision == status.scene_revision));
    result.clone()
}

#[tokio::test]
async fn brain_waits_can_repeat_without_injecting_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("wait".into()).await.unwrap();
    until_inputs(&io, 2).await;
    for _ in 0..6 {
        let update = Update::Ready(Action::Wait(Duration::from_millis(1)));
        assert!(matches!(
            brain_submit(&io, &control, update).await,
            ResultMsg::Executed { .. }
        ));
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
}

#[tokio::test(start_paused = true)]
async fn task_seam_five_active_waits_outlive_response_timeout_and_finish_once() {
    let mut capabilities = ModelCapabilities::default();
    capabilities.declared.structured_tools = deskdive::models::StructuredTools::Declared;
    let io = Arc::new(Harness {
        capabilities,
        ..Default::default()
    });
    let control = io
        .start_with_config(ControlConfig {
            model_timeout: Duration::from_secs(2),
            ..config()
        })
        .await;
    let client = control.clone();
    let terminal = tokio::spawn(async move {
        client
            .command_with_origin(CommandOrigin::Cli, "watch this animation".into())
            .await
    });
    until_inputs(&io, 2).await;
    let generation = control.status().await.unwrap().generation_id;
    let events = io.brains.lock().unwrap()[0].1.clone();
    events
        .unbounded_send(BrainEvent::TextDelta("Watching.".into()))
        .unwrap();
    events
        .unbounded_send(BrainEvent::UtteranceComplete)
        .unwrap();
    until_inputs(&io, 4).await;
    assert!(matches!(
        io.brain_inputs.lock().unwrap()[2],
        BrainInput::Continue
    ));
    for i in 0..5 {
        queue_brain_update(
            &io,
            &control,
            Update::Ready(Action::Wait(Duration::from_secs(5))),
        )
        .await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(5)).await;
        until_inputs(&io, 6 + i * 2).await;
        let status = control.status().await.unwrap();
        assert_eq!(
            (status.state, status.generation_id),
            (SessionState::Running, generation)
        );
        assert!(!terminal.is_finished());
    }
    assert_eq!(io.captures.load(Ordering::Relaxed), 6);
    events
        .unbounded_send(BrainEvent::TaskFinish(TaskFinish {
            status: FinishDisposition::Completed,
            summary: "Observed the animation.".into(),
        }))
        .unwrap();
    assert_eq!(terminal.await.unwrap().unwrap(), TaskOutcome::Completed);
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 14);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn task_seam_timeline_correlates_real_dispatch_and_verified_capture() {
    use ControlTimelineEvent::*;
    for confirmed in [false, true] {
        let io = Arc::new(Harness::default());
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let events = recorded.clone();
        let desktop: Arc<dyn DesktopBackend> = if confirmed {
            Arc::new(AdvancingDesktop(io.clone()))
        } else {
            io.clone()
        };
        let c = ControlHandle::start_with_runtime(
            config(),
            desktop,
            io.clone(),
            None,
            ModelBundle {
                decider: Arc::new(NoopDecider),
                speech: io.clone(),
                brain: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
            ControlRuntime {
                timeline: Some(Arc::new(move |e| events.lock().unwrap().push(e))),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let source = c.observe(Default::default()).await.unwrap();
        let result = submit(&c, Update::Ready(Action::Text("hello".into())))
            .await
            .unwrap();
        let events = recorded.lock().unwrap();
        let (step, sent) = events
            .iter()
            .find_map(|e| match e {
                ActionDispatched {
                    step,
                    observation_id,
                    at_ns,
                } if *observation_id == source.observation_id => Some((step, *at_ns)),
                _ => None,
            })
            .expect("input receipt");
        let effect = events.iter().find_map(|e| match e {
            FirstEffect {
                step: same, at_ns, ..
            } if same == step => Some(*at_ns),
            _ => None,
        });
        if confirmed {
            let ResultMsg::Verified(evidence) = result else {
                panic!("expected verification")
            };
            let captured = events
                .iter()
                .find_map(|e| match e {
                    ObservationCaptured {
                        observation_id,
                        started_ns,
                    } if *observation_id == evidence.observation_id => Some(*started_ns),
                    _ => None,
                })
                .unwrap();
            assert!(captured > sent);
            assert_eq!(effect, Some(captured));
        } else {
            assert!(matches!(result, ResultMsg::AppliedUnverified { .. }));
            assert!(effect.is_none());
        }
    }
}

struct AdvancingDesktop(Arc<Harness>);

impl DesktopBackend for AdvancingDesktop {
    fn held_inputs(&self) -> Option<HeldInputs> {
        let mut held = HeldInputs::default();
        if matches!(self.0.applied.lock().unwrap().last(), Some((_, Primitive::Text(text))) if text == "unresolved")
        {
            held.state = HeldInputState::Unknown;
        }
        Some(held)
    }

    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        self.0.text_entry_evidence()
    }
    fn preflight<'a>(
        &'a self,
        target: &'a deskdive::desktop::TargetBinding,
    ) -> BoxFuture<'a, deskdive::desktop::CheckResult> {
        self.0.preflight(target)
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.0.observe(request)
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let inner = self.0.clone();
        Box::pin(async move {
            let receipt = inner.apply(id, primitive, token).await?;
            inner.pixel.fetch_add(37, Ordering::Relaxed);
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.0.as_ref())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.0.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

async fn start_responsive(io: &Arc<Harness>) -> ControlHandle {
    start_control(
        config(),
        Arc::new(AdvancingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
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

#[tokio::test]
async fn monitor_loss_after_capability_downgrade_still_releases_unresolved_backend_input() {
    for unresolved in [false, true] {
        let io = Arc::new(Harness::default());
        let control = start_responsive(&io).await;
        if unresolved {
            io.applied
                .lock()
                .unwrap()
                .push((1, Primitive::Text("unresolved".into())));
        }
        io.capture_only.store(true, Ordering::Relaxed);
        io.input.disconnect();
        if unresolved {
            assert_eq!(
                until_state(&control, SessionState::Paused)
                    .await
                    .pause_cause,
                Some(PauseCause::MonitorLost)
            );
            assert!(io.trace.lock().unwrap().contains(&"release"));
        } else {
            assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
            control.observe(Default::default()).await.unwrap();
        }
        let stopped = control.stop().await;
        if unresolved {
            assert!(
                matches!(stopped, Err(ControlError::Desktop(DesktopError::Unavailable(reason))) if reason == "release_pending")
            );
        } else {
            stopped.unwrap();
        }
    }
}

#[tokio::test]
async fn exact_alias_precedes_agent_routing_and_cannot_escape_to_the_brain() {
    use deskdive::daemon::{IpcResponse, ShellRequest};
    let app = deskdive::config::AppConfig::from_toml_str(
        r#"
        [routing]
        prompt_target = "agent_shell"
        [shell]
        selected = "work"
        [shells.work]
        kind = "codex"
        desktop = "required"
        [aliases.phrases]
        "move the page" = { action = "scroll_down" }
    "#,
    )
    .unwrap();
    let io = Arc::new(Harness::default());
    let overlay = Arc::new(Recorder::default());
    let control = io.start_with_overlay((&app).into(), overlay.clone()).await;
    assert!(overlay.last().1.foreground.is_some());
    for origin in [
        CommandOrigin::Mcp,
        CommandOrigin::Companion,
        CommandOrigin::Model,
        CommandOrigin::ProvisionalSpeech,
        CommandOrigin::CommittedSpeech,
    ] {
        assert!(
            control
                .command_with_origin(origin, "move the page".into())
                .await
                .is_err()
        );
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(!control.routes_to_shell(CommandOrigin::Cli, "Move the page"));
    control
        .command_with_origin(CommandOrigin::Cli, "Move the page".into())
        .await
        .unwrap();
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Scroll { delta: -3, .. })]
    ));
    assert!(
        overlay
            .shown
            .lock()
            .unwrap()
            .iter()
            .all(|(_, view)| view.command.is_none())
    );
    assert!(io.brains.lock().unwrap().is_empty());
    let request_id = uuid::Uuid::new_v4();
    assert_eq!(
        control
            .shell(ShellRequest::Start {
                request_id,
                prompt: "move the page".into()
            })
            .await
            .unwrap(),
        IpcResponse::Accepted
    );
    let read = || control.shell(ShellRequest::Read { request_id });
    let result = timeout(Duration::from_secs(2), async {
        loop {
            let r = read().await.unwrap();
            if !matches!(r, IpcResponse::Shell { outcome: None, .. }) {
                break r;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(
            result,
            IpcResponse::Shell {
                outcome: Some(CommandOutcome::Completed | CommandOutcome::AppliedUnverified),
                ..
            }
        ),
        "{result:?}"
    );
    assert_eq!(read().await.unwrap(), result);
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    assert_eq!(
        control
            .shell(ShellRequest::Select {
                profile: String::new()
            })
            .await
            .unwrap(),
        IpcResponse::Accepted
    );
    assert!(
        control
            .shell_status()
            .await
            .unwrap()
            .unwrap()
            .selected
            .is_none()
    );
    control.stop().await.unwrap();
}

struct CornerTickDesktop {
    inner: Arc<Harness>,
    tick: std::sync::atomic::AtomicU8,
}

impl CornerTickDesktop {
    fn new(inner: Arc<Harness>) -> Self {
        Self {
            inner,
            tick: std::sync::atomic::AtomicU8::new(0),
        }
    }
}

impl DesktopBackend for CornerTickDesktop {
    fn held_inputs(&self) -> Option<HeldInputs> {
        Some(HeldInputs::default())
    }
    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        self.inner.text_entry_evidence()
    }
    fn preflight<'a>(
        &'a self,
        target: &'a deskdive::desktop::TargetBinding,
    ) -> BoxFuture<'a, deskdive::desktop::CheckResult> {
        self.inner.preflight(target)
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let fut = self.inner.observe(request);
        let value = self.tick.load(Ordering::Relaxed).wrapping_mul(37);
        Box::pin(async move {
            let mut obs = fut.await?;
            let frame = Arc::make_mut(&mut obs.frame);
            let (w, h) = frame.dimensions();
            for y in h.saturating_sub(4)..h {
                for x in w.saturating_sub(4)..w {
                    frame.put_pixel(x, y, image::Rgba([value, value, value, 255]));
                }
            }
            Ok(obs)
        })
    }
    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let receipt = self.inner.apply(id, primitive, token);
        self.tick.fetch_add(1, Ordering::Relaxed);
        receipt
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.inner.as_ref())
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.inner.release_all_inputs()
    }
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
}

#[tokio::test]
async fn brain_can_repeat_nearby_clicks_and_identical_text_after_a_refusal() {
    let clicks = [0.25, 0.254, 0.258, 0.262].map(|x| {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        })
    });
    let texts = ["repeat"; 4].map(|text| Update::Ready(Action::Text(text.into())));
    for (is_text, [first, second, third, fourth]) in [(false, clicks), (true, texts)] {
        let io = Arc::new(Harness::default());
        let control = if is_text {
            start_responsive(&io).await
        } else {
            start_control(
                config(),
                Arc::new(CornerTickDesktop::new(io.clone())),
                io.clone(),
                Some(io.clone()),
                ModelBundle {
                    decider: Arc::new(NoopDecider),
                    speech: io.clone(),
                    brain: io.clone(),
                    motor: io.clone(),
                    verify: io.clone(),
                    capabilities: io.capabilities,
                },
            )
            .await
            .unwrap()
        };
        control.command("repeat".into()).await.unwrap();
        until_inputs(&io, 2).await;
        for (index, update) in [first, second, third].into_iter().enumerate() {
            let res = brain_submit(&io, &control, update).await;
            assert!(
                matches!(res, ResultMsg::Verified(_)),
                "is_text={is_text} idx={index}: {res:?}"
            );
            assert_eq!(io.applied.lock().unwrap().len(), index + 1);
        }
        for action in [Action::Inspect { target: None }, Action::Clear] {
            assert!(matches!(
                brain_submit(&io, &control, Update::Ready(action)).await,
                ResultMsg::Executed { .. }
            ));
        }
        let invalid = Update::Ready(Action::Key { chord: vec![] });
        assert_eq!(
            brain_submit(&io, &control, invalid).await,
            ResultMsg::Failed("Empty key chord".into())
        );
        let before = control.status().await.unwrap();
        assert!(matches!(
            brain_submit(&io, &control, fourth).await,
            ResultMsg::Verified(_)
        ));
        assert_eq!(io.applied.lock().unwrap().len(), 4);
        let after = control.status().await.unwrap();
        assert_eq!(after.state, SessionState::Running);
        assert_eq!(after.generation_id, before.generation_id);
        assert!(after.observation_id >= before.observation_id);

        let different = Update::Ready(Action::Text("different".into()));
        assert!(matches!(
            brain_submit(&io, &control, different).await,
            ResultMsg::Verified(_)
        ));
        assert_eq!(io.applied.lock().unwrap().len(), 5);
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    }
}

#[tokio::test]
async fn new_commands_can_repeat_text_across_generations() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let update = Update::Ready(Action::Text("repeat".into()));
    for command in ["first", "second"] {
        let inputs = io.brain_inputs.lock().unwrap().len();
        let before = control.status().await.unwrap().generation_id;
        control.command(command.into()).await.unwrap();
        until_inputs(&io, inputs + 2).await;
        assert!(control.status().await.unwrap().generation_id > before);
        for _ in 0..3 {
            assert!(matches!(
                brain_submit(&io, &control, update.clone()).await,
                ResultMsg::Verified(_)
            ));
        }
    }
    assert_eq!(io.applied.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn direct_desktop_submissions_can_repeat_text() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    for _ in 0..6 {
        assert!(matches!(
            submit(&control, Update::Ready(Action::Text("repeat".into()))).await,
            Ok(ResultMsg::Verified(_))
        ));
    }
    assert_eq!(io.applied.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn new_command_fences_old_brain_and_tool_result_returns_to_active_stream() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let old = control.status().await.unwrap();
    let first = io.brains.lock().unwrap()[0].0.clone();
    assert_eq!(old.generation_id, first.generation_id);
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    assert!(first.cancellation_token.is_cancelled());
    io.hud.push(OverlayEvent::SubmitCommand("second".into()));
    until_inputs(&io, 4).await;
    let current = control.status().await.unwrap();
    assert!(current.generation_id > old.generation_id);
    assert_eq!(current.state, SessionState::Running);
    assert!(matches!(io.brain_inputs.lock().unwrap().as_slice(),
        [BrainInput::Text(a), BrainInput::Observation { .. }, BrainInput::Text(b),
         BrainInput::Observation { observation, scene_revision }]
        if a == "first" && b == "second" && Some(observation.observation_id) == current.observation_id
        && *scene_revision == current.scene_revision));
    let (ctx, events) = io.brains.lock().unwrap()[1].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&old),
            update: Update::Ready(Action::Text("stale".into())),
        })
        .unwrap();
    until_inputs(&io, 5).await;
    assert!(matches!(
        io.brain_inputs.lock().unwrap()[4],
        BrainInput::ToolResult {
            result: ResultMsg::Nack { .. },
            ..
        }
    ));
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&current),
            update: Update::Ready(Action::Text("written".into())),
        })
        .unwrap();
    until_logged(&io, "apply").await;
    timeout(Duration::from_secs(2), async {
        while !io.brain_inputs.lock().unwrap().iter().any(|i| {
            matches!(
                i,
                BrainInput::ToolResult {
                    result: ResultMsg::AppliedUnverified { .. },
                    ..
                }
            )
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    events.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    io.physical(key("Space"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!ctx.cancellation_token.is_cancelled());
    control.pause().await.unwrap();
    assert!(ctx.cancellation_token.is_cancelled());
}

#[tokio::test]
async fn duplex_speech_forwards_pcm_and_unconfirmed_speech_keeps_playback() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    mic.unbounded_send(vec![7, 6]).unwrap();
    until_inputs(&io, 3).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(pcm) if pcm == &[7, 6])
    );
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Audio(vec![4])).unwrap();
    until_logged(&io, "play").await;
    io.trace.lock().unwrap().clear();
    let generation = control.status().await.unwrap().generation_id;
    mic.unbounded_send(vec![1]).unwrap();
    mic.unbounded_send(vec![2]).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    events.unbounded_send(BrainEvent::Interrupted).unwrap();
    mic.unbounded_send(vec![7]).unwrap();
    until_inputs(&io, 4).await;
    assert!(!ctx.cancellation_token.is_cancelled());
    assert!(!io.trace.lock().unwrap().contains(&"flush"));
    assert_eq!(control.status().await.unwrap().generation_id, generation);
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
    assert!(
        io.speech_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.is_cancelled())
    );
}

#[tokio::test]
async fn brain_barge_in_keeps_both_halves_of_the_utterance_on_one_dialogue() {
    let io = duplex_harness();
    let control = addressed_duplex(&io).await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let before = control.status().await.unwrap();
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![4])).unwrap();
    until_logged(&io, "play").await;
    // The server hears the start of the utterance before reporting interruption.
    mic.unbounded_send(vec![6]).unwrap();
    until_inputs(&io, 3).await;
    io.trace.lock().unwrap().clear();
    let mut events = control.events().await.unwrap();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    tokio::task::yield_now().await;
    assert_eq!(
        control.status().await.unwrap().generation_id,
        before.generation_id
    );
    brain.unbounded_send(redirect_voice()).unwrap();
    until_logged(&io, "flush").await;
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert!(events.try_recv().is_err());
    assert!(!ctx.cancellation_token.is_cancelled());
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.observation_id, None);
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    mic.unbounded_send(vec![7]).unwrap();
    until_inputs(&io, 4).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(matches!(&io.brain_inputs.lock().unwrap()[2..],
        [BrainInput::Audio(first), BrainInput::Audio(rest)] if first == &[6] && rest == &[7]));
    assert!(matches!(
        control
            .submit(
                envelope(&before),
                Update::Ready(Action::Text("late".into()))
            )
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
    io.physical(key("Key"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!ctx.cancellation_token.is_cancelled());
    control.pause().await.unwrap();
    assert!(ctx.cancellation_token.is_cancelled());
    assert!(io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

#[tokio::test]
async fn interrupted_stream_cannot_rebind_a_retired_tool_to_the_replacement_turn() {
    let io = duplex_harness();
    let control = addressed_duplex(&io).await;
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let mut retired = envelope(&control.status().await.unwrap());
    retired.command_id = "retired".into();
    retired.observation_id = None;
    retired.scene_revision = 0;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    io.trace.lock().unwrap().clear();
    brain.unbounded_send(redirect_voice()).unwrap();
    until_logged(&io, "flush").await;
    let current = envelope(&control.status().await.unwrap());
    assert_ne!(current.generation_id, retired.generation_id);
    for (envelope, text) in [(retired, "stale"), (current, "fresh")] {
        brain
            .unbounded_send(BrainEvent::Update {
                envelope,
                update: Update::Ready(Action::Text(text.into())),
            })
            .unwrap();
    }
    brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "fresh"));
    control.stop().await.unwrap();
}

#[tokio::test]
async fn brain_barge_in_without_a_microphone_cannot_cancel_a_task() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    io.trace.lock().unwrap().clear();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    brain
        .unbounded_send(BrainEvent::TextDelta("still running".into()))
        .unwrap();
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!ctx.cancellation_token.is_cancelled());
    assert!(!io.trace.lock().unwrap().contains(&"flush"));
    control.command("next".into()).await.unwrap();
    until_inputs(&io, 4).await;
}

#[tokio::test(start_paused = true)]
async fn live_interruption_or_tool_cancellation_preempts_a_blocked_action() {
    for cancel_tool in [false, true] {
        let io = duplex_harness();
        let control = addressed_duplex(&io).await;
        control.command("go".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
        let envelope = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: envelope.clone(),
                update: Update::Ready(Action::Text("slow".into())),
            })
            .unwrap();
        until_logged(&io, "holding").await;
        let token = io.tokens.lock().unwrap()[0].clone();
        let mut events = control.events().await.unwrap();
        brain
            .unbounded_send(BrainEvent::TextDelta("queued text".into()))
            .unwrap();
        brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: Envelope {
                    command_id: "queued".into(),
                    seq: envelope.seq + 1,
                    ..envelope.clone()
                },
                update: Update::Ready(Action::Text("sibling".into())),
            })
            .unwrap();
        brain
            .unbounded_send(if cancel_tool {
                withdraw(envelope.command_id)
            } else {
                redirect_voice()
            })
            .unwrap();
        timeout(Duration::from_secs(1), token.cancelled())
            .await
            .unwrap();
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        assert!(!ctx.cancellation_token.is_cancelled());
        if cancel_tool {
            until_inputs(&io, 4).await;
            assert!(
                matches!(events.try_recv(), Ok(SessionEvent::Text(text)) if text == "queued text")
            );
            assert!(matches!(&io.brain_inputs.lock().unwrap()[2],
                BrainInput::ToolResult {command_id, ..} if command_id == "queued"));
            assert!(matches!(io.applied.lock().unwrap().as_slice(),
                [(_, Primitive::Text(text))] if text == "sibling"));
        } else {
            // Playback may advance until the transcript is confirmed.
            assert!(io.trace.lock().unwrap().contains(&"flush"));
            assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
            assert!(io.applied.lock().unwrap().is_empty());
        }
        assert!(events.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn ordinary_brain_events_resume_in_order_after_a_busy_job() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let mut events = control.events().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    queue_brain_update(
        &io,
        &control,
        Update::Ready(Action::Wait(Duration::from_secs(1))),
    )
    .await;
    for text in ["one", "two", "three"] {
        brain
            .unbounded_send(BrainEvent::TextDelta(text.into()))
            .unwrap();
    }
    tokio::task::yield_now().await;
    assert!(events.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    for expected in ["one", "two", "three"] {
        assert!(matches!(events.recv().await, Ok(SessionEvent::Text(s)) if s == expected));
    }
}

#[tokio::test]
async fn ordinary_brain_cancellation_returns_an_audio_gateway_to_listening() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    queue_brain_update(&io, &control, Update::Cancelled("abort".into())).await;
    until_state(&control, SessionState::Listening).await;
    assert!(
        io.brains.lock().unwrap()[0]
            .0
            .cancellation_token
            .is_cancelled()
    );
}

struct StalledAudio {
    io: Arc<Harness>,
    capture: Events<Result<Pcm, AudioError>>,
    fail_flush: bool,
}

impl AudioBackend for StalledAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        Box::pin(self.capture.stream())
    }
    fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.io.log("play");
        Box::pin(std::future::pending())
    }
    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            self.io.log("flushing");
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.fail_flush {
                return Err(AudioError::Playback("device lost".into()));
            }
            Ok(())
        })
    }
    fn is_playing(&self) -> bool {
        false
    }
}

async fn with_stalled_audio(
    io: &Arc<Harness>,
    fail_flush: bool,
) -> (ControlHandle, Arc<StalledAudio>) {
    let audio = Arc::new(StalledAudio {
        io: io.clone(),
        capture: Events::default(),
        fail_flush,
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio.clone()),
        ModelBundle {
            decider: Arc::new(deskdive::models::LocalDecider::default()),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    (control, audio)
}

#[tokio::test(start_paused = true)]
async fn physical_input_during_speech_cleanup_keeps_listening() {
    for kind in [
        key("Key"),
        InputKind::Motion { dx: 10., dy: 0. },
        InputKind::Button {
            button: MouseButton::Left,
            pressed: true,
            on_overlay: false,
        },
        InputKind::Scroll { delta: 1 },
    ] {
        let io = Arc::new(Harness {
            capabilities: ModelCapabilities {
                speech_input: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let (control, audio) = with_stalled_audio(&io, false).await;
        audio.capture.push(Ok(vec![3]));
        until_inputs(&io, 2).await;
        let status = control.status().await.unwrap();
        io.brains.lock().unwrap()[0]
            .1
            .unbounded_send(BrainEvent::Update {
                envelope: envelope(&status),
                update: Update::Cancelled("cancel".into()),
            })
            .unwrap();
        until_logged(&io, "flushing").await;
        tokio::time::advance(Duration::from_millis(50)).await;
        io.physical(kind);
        assert_eq!(
            control.status().await.unwrap().state,
            SessionState::Listening
        );
        assert!(
            io.brains.lock().unwrap()[0]
                .0
                .cancellation_token
                .is_cancelled()
        );
        assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    }
}

#[tokio::test]
async fn microphone_capture_errors_reach_subscribers_but_normal_eof_is_quiet() {
    let io = duplex_harness();
    let (control, audio) = with_stalled_audio(&io, false).await;
    let mut events = control.events().await.unwrap();
    audio
        .capture
        .push(Err(AudioError::Capture("device lost".into())));
    until_state(&control, SessionState::Ready).await;
    assert!(
        matches!(events.try_recv(), Ok(SessionEvent::Error(s)) if s == "Audio capture failed: device lost")
    );
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Ready))
    ));
    assert!(events.try_recv().is_err());

    let io = duplex_harness();
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    io.microphones.lock().unwrap().clear();
    until_state(&control, SessionState::Ready).await;
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Ready))
    ));
    assert!(events.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn failed_flush_during_barge_in_reports_the_backend_error_and_returns_to_listening() {
    let io = duplex_harness();
    let (control, audio) = with_stalled_audio(&io, true).await;
    audio.capture.push(Ok(vec![3]));
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    let mut events = control.events().await.unwrap();
    brain.unbounded_send(BrainEvent::Audio(vec![43])).unwrap();
    brain
        .unbounded_send(BrainEvent::TextDelta("stale".into()))
        .unwrap();
    brain.unbounded_send(redirect_voice()).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Error(error) if error == "Audio playback failed: device lost"
    ));
    assert!(matches!(
        events.recv().await,
        Ok(SessionEvent::State(SessionState::Listening))
    ));
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn continuous_motor_supplies_fresh_frames_after_a_slow_reader_drains_the_queue() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let update = Update::Ready(Action::Move {
        target: Target::Query("icon".into()),
    });
    let result = timeout(Duration::from_secs(1), submit(&control, update))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, ResultMsg::Executed { .. }));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            3,
            Primitive::Move {
                point: NormPoint { x: 0.4, y: 0.5 }
            }
        )]
    );
}

#[tokio::test]
async fn stop_preempts_capture_before_desktop_dispatch() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.stall_capture.store(true, Ordering::Relaxed);
    let active = control.clone();
    let proposal = tokio::spawn(async move { submit(&active, delete()).await });
    until_logged(&io, "capturing").await;
    io.hud.push(OverlayEvent::StopClicked);
    until_state(&control, SessionState::Terminated).await;
    assert!(proposal.await.unwrap().is_err());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn start_subscribes_to_both_sources_before_returning_the_handle() {
    let io = Arc::new(Harness::default());
    let _control = io.start().await;
    let trace = io.trace.lock().unwrap();
    assert!(trace.contains(&"monitor") && trace.contains(&"hud"));
}

#[tokio::test(start_paused = true)]
async fn deadline_cancels_a_stalled_backend_and_releases_held_inputs() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(&control, Update::Ready(Action::Text("slow".into()))).await;
    assert!(matches!(
        result,
        Err(ControlError::Model(ModelError::DeadlineExceeded))
    ));
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn task_seam_wait_can_outlive_the_action_budget() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(
        &control,
        Update::Ready(Action::Wait(Duration::from_secs(120))),
    )
    .await;
    assert!(matches!(result, Ok(ResultMsg::Executed { .. })));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn keyboard_does_not_interrupt_a_canvas_update_but_stop_does() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.stall_canvas.store(true, Ordering::Relaxed);
    let active = control.clone();
    let draw = tokio::spawn(async move {
        submit(
            &active,
            Update::Ready(Action::Label {
                at: NormPoint { x: 0.5, y: 0.4 },
                text: "here".into(),
            }),
        )
        .await
    });
    until_logged(&io, "canvas").await;
    io.physical(key("a"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
    assert!(draw.await.unwrap().is_err());
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
}

#[tokio::test]
async fn finishing_a_voice_turn_retires_its_generation_before_the_next_utterance() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![3])
        .unwrap();
    until_inputs(&io, 2).await;
    let first = control.status().await.unwrap();
    let (old, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::UtteranceComplete)
        .unwrap();
    let idle = until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(old.cancellation_token.is_cancelled());
    assert!(idle.generation_id > first.generation_id);
    io.microphones
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .unbounded_send(vec![3])
        .unwrap();
    until_inputs(&io, 4).await;
    let mut stale = envelope(&first);
    stale.observation_id = None;
    assert!(matches!(
        control
            .submit(stale, Update::Ready(Action::Text("old".into())))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_command_supersedes_in_flight_and_queued_work_from_other_handles() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let first = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&first, Update::Ready(Action::Text("slow".into()))).await },
        );
    until_logged(&io, "holding").await;
    let header = envelope(&control.status().await.unwrap());
    let queued = control.submit(header, Update::Ready(Action::Text("queued".into())));
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());
    control.command("replace both".into()).await.unwrap();
    let status = control.status().await.unwrap();
    assert!(matches!(
        pending.await.unwrap(),
        Err(ControlError::Model(ModelError::Cancelled))
    ));
    assert!(
        matches!(queued.await, Ok(ResultMsg::Nack { current_generation, .. }) if current_generation == status.generation_id)
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn receipt_includes_the_time_spent_behind_another_request() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let previous = control.clone();
    let wait = tokio::spawn(async move {
        submit(
            &previous,
            Update::Ready(Action::Wait(Duration::from_millis(200))),
        )
        .await
    });
    let status = until_state(&control, SessionState::Running).await;
    let queued = control.submit(
        envelope(&status),
        Update::Ready(Action::Move {
            target: Target::Point(NormPoint { x: 0.3, y: 0.4 }),
        }),
    );
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());
    tokio::time::advance(Duration::from_millis(199)).await;
    assert!(io.applied.lock().unwrap().is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    wait.await.unwrap().unwrap();
    assert!(
        matches!(queued.await.unwrap(), ResultMsg::Executed { timings, .. }
        if timings.queued >= Duration::from_millis(200))
    );
}

#[tokio::test]
async fn locate_is_read_only_and_scene_deltas_append_until_a_clear() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: Some(Target::Query("icon".into())),
        }),
    )
    .await
    .unwrap();
    let first = control.status().await.unwrap();
    let arrow = OverlayShape::Arrow {
        from: NormPoint { x: 0., y: 0. },
        to: NormPoint { x: 0.25, y: 0.75 },
    };
    let delta = Update::SceneDelta {
        base_revision: first.scene_revision,
        changes: vec![arrow.clone()],
    };
    control
        .submit(envelope(&first), delta.clone())
        .await
        .unwrap();
    let second = control.status().await.unwrap();
    assert_eq!(second.scene_revision, first.scene_revision + 1);
    let scene = io.scenes.lock().unwrap().last().unwrap().clone();
    assert_eq!(scene.bounds.x, -20);
    assert!(matches!(&scene.shapes[..], [OverlayShape::Circle {..}, shape] if *shape == arrow));
    assert!(matches!(
        control.submit(envelope(&second), delta).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    submit(&control, Update::Ready(Action::Clear))
        .await
        .unwrap();
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn grounded_direct_actions_keep_normalized_coordinates_and_button_details() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let p = NormPoint { x: 0., y: 1. };
    let q = NormPoint { x: 0.85, y: 0.25 };
    for action in [
        Action::Move {
            target: Target::Point(p),
        },
        Action::Click {
            target: Target::Point(q),
            button: MouseButton::Right,
            count: 2,
        },
        Action::Drag {
            from: Target::Point(p),
            to: Target::Point(q),
        },
        Action::Scroll {
            target: Target::Point(p),
            delta: -3,
        },
    ] {
        submit(&control, Update::Ready(action)).await.unwrap();
    }
    // Each primitive, including Move, uses the preceding post-action frame.
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (1, Primitive::Move { point: p }),
            (
                2,
                Primitive::Click {
                    point: q,
                    button: MouseButton::Right,
                    count: 2
                }
            ),
            (
                3,
                Primitive::Drag {
                    from: p,
                    to: q,
                    button: MouseButton::Left
                }
            ),
            (
                4,
                Primitive::Scroll {
                    target: p,
                    delta: -3
                }
            ),
        ]
    );
    let invalid = Action::Move {
        target: Target::Point(NormPoint { x: 1.1, y: 0.5 }),
    };
    assert!(matches!(
        submit(&control, Update::Ready(invalid)).await,
        Err(ControlError::InvalidRequest(_))
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn fragments_do_not_inject_and_cancellation_and_stop_invalidate_the_generation() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.status().await.unwrap();
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    submit(&control, Update::Delta("rm -rf".into()))
        .await
        .unwrap();
    submit(&control, Update::Cancelled("abort".into()))
        .await
        .unwrap();
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Ready);
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.next_seq, before.next_seq + 3);
    submit(&control, Update::Ready(Action::Stop)).await.unwrap();
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn duplex_audio_cannot_displace_an_outstanding_tool_result() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let old = control.status().await.unwrap();
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&old),
            update: Update::Ready(Action::Wait(Duration::from_secs(1))),
        })
        .unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
        if control.status().await.unwrap().next_seq != old.next_seq {
            break;
        }
    }
    assert!(control.status().await.unwrap().next_seq > old.next_seq);
    for _ in 0..64 {
        mic.unbounded_send(vec![9]).unwrap();
    }
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let history = io.brain_inputs.lock().unwrap();
    assert!(history.iter().any(|input| matches!(
        input,
        BrainInput::ToolResult {
            result: ResultMsg::Executed { .. },
            ..
        }
    )));
    assert_eq!(
        history
            .iter()
            .filter(|i| matches!(i, BrainInput::Audio(_)))
            .count(),
        64
    );
}

#[tokio::test]
async fn unconfirmed_chat_keyboard_actions_stay_unverified_after_the_final_answer() {
    for action in [
        Action::Key {
            chord: vec!["Tab".into()],
        },
        Action::Text("input".into()),
    ] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let handle = control.clone();
        let terminal = tokio::spawn(async move {
            handle
                .command_with_origin(CommandOrigin::Cli, "write".into())
                .await
        });
        until_inputs(&io, 2).await;
        for _ in 0..4 {
            let before = control.status().await.unwrap().observation_id.unwrap();
            let result = brain_submit(&io, &control, Update::Ready(action.clone())).await;
            assert!(
                matches!(&result, ResultMsg::AppliedUnverified { receipt, reason }
                if receipt.observation_id == before && reason == "No confirmed target change")
            );
            assert_eq!(result.wire_payload()["retryable"], false);
            assert!(control.status().await.unwrap().observation_id.unwrap() > before);
        }
        let (_, brain) = io.brains.lock().unwrap()[0].clone();
        brain
            .unbounded_send(BrainEvent::TextDelta("Done".into()))
            .unwrap();
        brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
        assert_eq!(
            terminal.await.unwrap().unwrap(),
            CommandOutcome::AppliedUnverified
        );
        assert_eq!(io.applied.lock().unwrap().len(), 4);
    }
}

#[tokio::test(start_paused = true)]
async fn local_key_and_text_confirmation_requires_fresh_target_progress() {
    for action in [
        Action::Key {
            chord: vec!["Tab".into()],
        },
        Action::Text("once".into()),
    ] {
        for case in [
            "edit",
            "title",
            "unchanged",
            "blink",
            "moving caret",
            "antialiased caret",
            "two new strokes",
            "caret and edit",
            "outside",
            "stale",
            "failed",
            "focus drift",
        ] {
            let io = Arc::new(Harness::default());
            let c = io.start().await;
            let mut before = io.observe(Default::default()).await.unwrap();
            before.bounds = Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 48,
            };
            before.active_window.as_mut().unwrap().bounds = Some(Rect {
                width: 48,
                ..before.bounds
            });
            let bar = |obs: &mut Observation, x| {
                for y in 10..30 {
                    Arc::make_mut(&mut obs.frame).get_pixel_mut(x, y).0[1] = 255;
                }
            };
            let mut after = before.clone();
            match case {
                "edit" => Arc::make_mut(&mut after.frame).get_pixel_mut(23, 16).0[1] = 255,
                "title" => after.active_window.as_mut().unwrap().title = "Next tab".into(),
                "unchanged" => {}
                "blink" => bar(&mut after, 22),
                "antialiased caret" => {
                    for (obs, x, edge) in [(&mut before, 12, 11), (&mut after, 22, 23)] {
                        bar(obs, x);
                        for y in 11..29 {
                            Arc::make_mut(&mut obs.frame).get_pixel_mut(edge, y).0[1] = 96;
                        }
                    }
                }
                "two new strokes" => {
                    bar(&mut after, 12);
                    bar(&mut after, 22);
                }
                "moving caret" | "caret and edit" => {
                    bar(&mut before, 12);
                    bar(&mut after, 22);
                    if case == "caret and edit" {
                        Arc::make_mut(&mut after.frame).get_pixel_mut(35, 40).0[0] = 170;
                    }
                }
                "outside" => Arc::make_mut(&mut after.frame).get_pixel_mut(55, 16).0[1] = 255,
                "stale" => {
                    after.captured_at -= Duration::from_secs(1);
                    Arc::make_mut(&mut after.frame).get_pixel_mut(23, 16).0[1] = 255;
                }
                "failed" => io.fail_capture.store(true, Ordering::Relaxed),
                "focus drift" => after.active_window.as_mut().unwrap().id = "popup".into(),
                _ => unreachable!(),
            }
            io.observations.lock().unwrap().push_back(before);
            if case != "failed" {
                io.observations.lock().unwrap().push_back(after.clone());
                if case == "stale" {
                    io.observations.lock().unwrap().push_back(after);
                }
            }
            let result = submit(&c, Update::Ready(action.clone())).await.unwrap();
            assert_eq!(io.applied.lock().unwrap().len(), 1);
            assert!(io.checks.lock().unwrap().is_empty());
            if matches!(case, "edit" | "caret and edit" | "two new strokes") {
                assert!(
                    matches!(&result, ResultMsg::Verified(Evidence {
                    observation_id: 3, verdict: Verdict::Confirmed { reason }, ..
                }) if reason == "Observed target change"),
                    "{action:?}: {result:?}"
                );
            } else {
                assert!(
                    matches!(result, ResultMsg::AppliedUnverified { .. }),
                    "{action:?} {case}: {result:?}"
                );
                assert_eq!(result.wire_payload()["retryable"], false);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn keyboard_confirmation_requires_stable_valid_visible_bounds() {
    use deskdive::desktop::WindowGeometry;
    let outer = Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 48,
    };
    let visible = Rect {
        x: 4,
        y: 4,
        width: 56,
        height: 40,
    };
    let invalid = Rect {
        width: 64,
        ..visible
    };
    for (old, new, confirmed) in [
        (Some(visible), Some(Rect { x: 5, ..visible }), false),
        (Some(visible), None, false),
        (None, Some(visible), false),
        (Some(invalid), Some(invalid), false),
        (Some(visible), Some(visible), true),
    ] {
        let io = Arc::new(Harness::default());
        let c = io.start().await;
        let mut before = io.observe(Default::default()).await.unwrap();
        before.bounds = outer;
        before.active_window.as_mut().unwrap().bounds = Some(outer);
        before.monitors.push(MonitorInfo {
            id: "A".into(),
            bounds: outer,
            scale_factor: 1.,
            primary: true,
            work_area: None,
        });
        let mut after = before.clone();
        if old.is_none() {
            after.active_window.as_mut().unwrap().title = "Changed title".into();
        } else {
            Arc::make_mut(&mut after.frame).get_pixel_mut(20, 20).0[1] = 255;
        }
        io.observations.lock().unwrap().extend([before, after]);
        for (id, visible_frame_bounds) in [(2, old), (3, new)] {
            io.geometry.lock().unwrap().insert(
                id,
                WindowGeometry {
                    outer_bounds: outer,
                    visible_frame_bounds,
                },
            );
        }
        let result = submit(&c, Update::Ready(Action::Text("once".into())))
            .await
            .unwrap();
        if confirmed {
            assert!(matches!(
                result,
                ResultMsg::Verified(Evidence {
                    verdict: Verdict::Confirmed { .. },
                    ..
                })
            ));
        } else {
            assert!(
                matches!(result, ResultMsg::AppliedUnverified { .. }),
                "{old:?} -> {new:?}: {result:?}"
            );
        }
    }
}

#[tokio::test]
async fn visible_edit_with_unresolved_inputs_cannot_confirm_text() {
    let io = Arc::new(Harness::default());
    let c = start_responsive(&io).await;
    let result = submit(&c, Update::Ready(Action::Text("unresolved".into())))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::AppliedUnverified { .. }));
    assert_eq!(result.wire_payload()["retryable"], false);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(io.checks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn post_action_capture_failure_invalidates_the_old_frame_without_repeating_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.observe(CaptureRequest::default()).await.unwrap();
    let old = envelope(&control.status().await.unwrap());
    io.fail_capture.store(true, Ordering::Relaxed);
    let result = control
        .submit(old.clone(), semantic("clipboard_paste", "once"))
        .await;
    assert!(
        matches!(result, Ok(ResultMsg::AppliedUnverified { receipt, reason })
        if Some(receipt.observation_id) == old.observation_id && reason.contains("executed"))
    );
    assert_eq!(control.status().await.unwrap().observation_id, None);
    assert!(matches!(
        control
            .submit(old, Update::Ready(Action::Text("retry".into())))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["hide", "observe", "restore", "present"])
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
}

// Keep the adapter's last delivered ID even when Owner has discarded its frame.
async fn brain_at(
    io: &Harness,
    control: &ControlHandle,
    envelope: Envelope,
    update: Update,
) -> ResultMsg {
    let offset = io.brain_inputs.lock().unwrap().len();
    let id = envelope.command_id.clone();
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    until_inputs(io, offset + 1).await;
    let status = control.status().await.unwrap();
    if status.observation_id.is_some() {
        until_inputs(io, offset + 2).await;
    }
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { command_id, result } = &inputs[offset] else {
        panic!("expected tool feedback")
    };
    assert_eq!(command_id, &id);
    match (&inputs[offset + 1..], status.observation_id) {
        ([], None) => {}
        (
            [
                BrainInput::Observation {
                    observation,
                    scene_revision,
                },
            ],
            Some(current),
        ) => {
            assert_eq!(observation.observation_id, current);
            assert_eq!(*scene_revision, status.scene_revision);
        }
        _ => panic!("feedback must contain only the current frame, if any"),
    }
    result.clone()
}

#[tokio::test]
async fn brain_recovers_after_capture_loss_only_through_bare_inspect_or_wait() {
    use deskdive::models::{
        ConnectionId,
        brain::{PromptEpoch, history::EpochId},
    };

    for recovery in [
        Action::Inspect { target: None },
        Action::Wait(Duration::ZERO),
    ] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        control.command("write once".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let old = envelope(&control.status().await.unwrap());
        let first = old.observation_id.unwrap();
        let (ctx, tx) = io.brains.lock().unwrap()[0].clone();
        let epoch = PromptEpoch {
            connection_id: ConnectionId(1),
            prompt_epoch: EpochId(1),
        };
        let delivered = |id| {
            tx.unbounded_send(BrainEvent::FrameDelivery {
                epoch,
                delivery: deskdive::frame::FrameDelivery::Sent(id),
            })
            .unwrap()
        };
        tx.unbounded_send(BrainEvent::EpochStarted {
            connection_id: epoch.connection_id,
            prompt_epoch: epoch.prompt_epoch,
        })
        .unwrap();
        delivered(first);
        io.fail_capture.store(true, Ordering::Relaxed);
        let text = Update::Ready(Action::Text("once".into()));
        let receipt = brain_at(&io, &control, old, text.clone()).await;
        assert!(
            matches!(&receipt, ResultMsg::AppliedUnverified { receipt, .. }
            if receipt.observation_id == first)
        );
        assert_eq!(control.status().await.unwrap().observation_id, None);
        let stale = |status: &ControlStatus| Envelope {
            observation_id: Some(first),
            ..envelope(status)
        };
        let header = stale(&control.status().await.unwrap());
        let refresh = Update::Ready(recovery);
        tx.unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: Update::Cancelled("stale".into()),
        })
        .unwrap();
        assert!(
            matches!(control.submit(header.clone(), refresh.clone()).await.unwrap(),
            ResultMsg::Nack { reason, .. } if reason == "Stale observation")
        );
        let failed = brain_at(&io, &control, header, refresh.clone()).await;
        assert!(matches!(
            failed,
            ResultMsg::Failed(_) | ResultMsg::AppliedUnverified { .. }
        ));
        assert_eq!(control.status().await.unwrap().observation_id, None);
        io.fail_capture.store(false, Ordering::Relaxed);
        let header = stale(&control.status().await.unwrap());
        for update in [
            text,
            Update::Ready(Action::Key {
                chord: vec!["Tab".into()],
            }),
            Update::Ready(Action::Move {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            }),
            Update::Ready(Action::Inspect {
                target: Some(Target::Query("old".into())),
            }),
            semantic("clipboard_paste", "old"),
        ] {
            assert!(
                matches!(brain_at(&io, &control, header.clone(), update).await,
                ResultMsg::Nack { reason, .. } if reason == "Stale observation")
            );
        }
        let mut retired = header.clone();
        retired.generation_id += 1;
        let mut other = header.clone();
        other.session_id.push_str("-other");
        let mut changed = header.clone();
        changed.scene_revision += 1;
        for (invalid, expected) in [
            (other, "Stale session or generation"),
            (retired, "Stale session or generation"),
            (changed, "Stale scene revision"),
        ] {
            assert!(
                matches!(brain_at(&io, &control, invalid, refresh.clone()).await,
                ResultMsg::Nack { reason, .. } if reason == expected)
            );
        }
        assert!(matches!(
            brain_at(&io, &control, header, refresh.clone()).await,
            ResultMsg::Executed { .. }
        ));
        let fresh = control.status().await.unwrap();
        assert!(fresh.observation_id.unwrap() > first);
        // Offering a frame is insufficient. The recipient must acknowledge it.
        let clear = Update::Ready(Action::Clear);
        assert!(
            matches!(brain_at(&io, &control, envelope(&fresh), clear.clone()).await,
            ResultMsg::Nack { reason, .. } if reason == "Stale observation")
        );
        delivered(fresh.observation_id.unwrap());
        assert!(
            matches!(brain_at(&io, &control, stale(&fresh), refresh).await,
            ResultMsg::Nack { reason, .. } if reason == "Stale observation")
        );
        assert!(matches!(
            brain_at(&io, &control, envelope(&fresh), clear).await,
            ResultMsg::Executed { .. }
        ));
        let current = control.status().await.unwrap();
        tx.unbounded_send(BrainEvent::Update {
            envelope: Envelope {
                observation_id: None,
                ..envelope(&current)
            },
            update: Update::Cancelled("cancel".into()),
        })
        .unwrap();
        until_state(&control, SessionState::Ready).await;
        assert!(ctx.cancellation_token.is_cancelled());
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        assert_eq!(receipt.wire_payload()["retryable"], false);
    }
}

#[tokio::test(start_paused = true)]
async fn targeted_live_cancellation_prunes_deferred_call_without_interrupting_active_call() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header_a = envelope(&control.status().await.unwrap());
    let header_b = Envelope {
        command_id: "command-b".into(),
        seq: header_a.seq + 1,
        ..header_a.clone()
    };
    let cancel_b = withdraw(header_b.command_id.clone());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_a.clone(),
            update: Update::Ready(Action::Wait(Duration::from_secs(1))),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_b,
            update: Update::Ready(Action::Text("never".into())),
        })
        .unwrap();
    tokio::task::yield_now().await;
    brain.unbounded_send(cancel_b).unwrap();
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    tokio::time::advance(Duration::from_secs(1)).await;
    until_inputs(&io, 4).await;
    let inputs = io.brain_inputs.lock().unwrap();
    assert!(inputs.iter().any(|item| matches!(
        item,
        BrainInput::ToolResult { command_id, result: ResultMsg::Executed { .. } }
            if command_id == &header_a.command_id
    )));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn idle_speech_wins_over_simultaneous_brain_completion() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let _control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    // Both streams become ready while the owner is idle: speech must win so
    // the new utterance starts instead of being dropped by generation retirement.
    brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    timeout(Duration::from_secs(2), until_inputs(&io, 4))
        .await
        .expect("idle speech must not be dropped by simultaneous BrainEvent::UtteranceComplete");
    assert_eq!(io.brains.lock().unwrap().len(), 2);
}

fn passthrough_speech() -> Arc<dyn deskdive::models::Speech> {
    deskdive::models::speech::build(
        &ProfileConfig {
            adapter: "passthrough".into(),
            model: None,
            endpoint: None,
            api_key_env: None,
            thinking: None,
            reasoning_effort: None,
            cache: None,
            timeout_secs: None,
            vision_max_edge: None,
            ..Default::default()
        },
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn duplex_speech_keeps_bounded_deadline_and_passthrough_ignores_idle_deadline() {
    let expired = Ctx {
        budget: None,
        task_kind: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: "p".into(),
        generation_id: 1,
        deadline: Instant::now() - Duration::from_secs(1),
        cancellation_token: tokio_util::sync::CancellationToken::new(),
    };
    let cancel = expired.cancellation_token.clone();
    let pass = passthrough_speech();
    let (tx, rx) = futures::channel::mpsc::unbounded();
    let mut stream = pass.open(expired, Box::pin(rx));
    tx.unbounded_send(vec![7, 8]).unwrap();
    assert_eq!(
        futures::TryStreamExt::try_next(&mut stream).await.unwrap(),
        Some(deskdive::models::SpeechEvent::Audio(vec![7, 8]))
    );
    cancel.cancel();
    assert!(matches!(
        futures::TryStreamExt::try_next(&mut stream).await,
        Err(ModelError::Cancelled)
    ));

    struct SpeechDeadlineRecorder {
        io: Arc<Harness>,
        deadlines: Arc<std::sync::Mutex<Vec<Instant>>>,
    }
    impl deskdive::models::Speech for SpeechDeadlineRecorder {
        fn open(
            &self,
            ctx: Ctx,
            input: deskdive::models::Input<Pcm>,
        ) -> deskdive::models::Output<deskdive::models::SpeechEvent> {
            self.deadlines.lock().unwrap().push(ctx.deadline);
            self.io.open(ctx, input)
        }
    }
    let io = duplex_harness();
    let deadlines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cfg = config();
    let max_expected = Instant::now() + cfg.model_timeout + Duration::from_secs(5);
    let _control = start_control(
        cfg,
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: Arc::new(SpeechDeadlineRecorder {
                io: io.clone(),
                deadlines: deadlines.clone(),
            }),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let recorded = *deadlines.lock().unwrap().first().unwrap();
    assert!(
        recorded <= max_expected,
        "speech deadline must remain bounded near model_timeout"
    );
}

#[tokio::test]
async fn targeted_live_cancellation_during_playback_keeps_sibling_deferred_call() {
    struct GatedPlaybackAudio {
        io: Arc<Harness>,
        gate: Arc<tokio::sync::Notify>,
    }
    impl AudioBackend for GatedPlaybackAudio {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.io.capture_16k()
        }
        fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            let io = self.io.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                io.log("play");
                gate.notified().await;
                Ok(())
            })
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            self.io.flush_playback()
        }
        fn is_playing(&self) -> bool {
            false
        }
    }

    let io = duplex_harness();
    let gate = Arc::new(tokio::sync::Notify::new());
    let audio = Arc::new(GatedPlaybackAudio {
        io: io.clone(),
        gate: gate.clone(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    io.trace.lock().unwrap().clear();

    let mut header_a = envelope(&control.status().await.unwrap());
    header_a.command_id = "call-a".into();
    let header_b = Envelope {
        command_id: "call-b".into(),
        seq: header_a.seq + 1,
        ..header_a.clone()
    };
    let cancel_b = withdraw(header_b.command_id.clone());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_a,
            update: Update::Ready(Action::Text("keep".into())),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_b,
            update: Update::Ready(Action::Text("drop".into())),
        })
        .unwrap();
    brain.unbounded_send(cancel_b).unwrap();
    tokio::task::yield_now().await;
    assert!(!io.trace.lock().unwrap().contains(&"flush"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    gate.notify_waiters();
    until_inputs(&io, 4).await;
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(matches!(
        &io.applied.lock().unwrap()[0].1,
        Primitive::Text(text) if text == "keep"
    ));
}

#[tokio::test]
async fn brain_finished_preserves_active_microphone_recognizer() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 4).await;
    assert_eq!(io.brains.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn brain_eof_during_playback_preserves_active_microphone_recognizer() {
    struct GatedAudio {
        io: Arc<Harness>,
        gate: Arc<tokio::sync::Notify>,
    }
    impl AudioBackend for GatedAudio {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.io.capture_16k()
        }
        fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            let io = self.io.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                io.log("play");
                gate.notified().await;
                Ok(())
            })
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            self.io.flush_playback()
        }
        fn is_playing(&self) -> bool {
            false
        }
    }
    struct ClosingBrain {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        drop_first: Arc<tokio::sync::Notify>,
    }
    impl deskdive::models::Brain for ClosingBrain {
        fn open(
            &self,
            _ctx: Ctx,
            mut input: deskdive::models::Input<BrainInput>,
        ) -> deskdive::models::Output<BrainEvent> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            let drop_first = self.drop_first.clone();
            if call == 0 {
                let (tx, rx) = futures::channel::mpsc::unbounded();
                tokio::spawn(async move {
                    let _ = futures::StreamExt::next(&mut input).await;
                    let _ = tx.unbounded_send(Ok(BrainEvent::Audio(vec![42])));
                    drop_first.notified().await;
                    drop(input);
                    drop(tx);
                });
                Box::pin(rx)
            } else {
                tokio::spawn(async move {
                    while futures::StreamExt::next(&mut input).await.is_some() {}
                });
                Box::pin(futures::stream::pending())
            }
        }
    }

    let io = duplex_harness();
    let gate = Arc::new(tokio::sync::Notify::new());
    let drop_first = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(Arc::new(GatedAudio {
            io: io.clone(),
            gate: gate.clone(),
        })),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: Arc::new(ClosingBrain {
                calls: calls.clone(),
                drop_first: drop_first.clone(),
            }),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    control.command("first".into()).await.unwrap();
    until_logged(&io, "play").await;
    drop_first.notify_waiters();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );

    gate.notify_waiters();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());

    mic.unbounded_send(vec![3]).unwrap();
    until_state(&control, SessionState::Running).await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn duplex_quiet_mic_stays_listening_and_voiced_pcm_carries_recent_preroll() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![9, 8]).unwrap();
    mic.unbounded_send(vec![0; 200]).unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    io.physical(InputKind::Motion { dx: 50., dy: 50. });
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(!io.trace.lock().unwrap().contains(&"observe"));

    mic.unbounded_send(vec![23; 4_500]).unwrap();
    mic.unbounded_send(vec![17; 250]).unwrap();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 1).await;
    let expected = [vec![0; 50], vec![23; 4_500], vec![17; 250], voiced_onset()].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Audio(pcm)
        if pcm == &expected && pcm.len() <= 9_600)
    );

    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    tokio::task::yield_now().await;
    until_state(&control, SessionState::Listening).await;
    let mic = io.microphones.lock().unwrap().last().unwrap().clone();
    mic.unbounded_send([vec![12; 300], vec![19; 4_800]].concat())
        .unwrap();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    let expected = [vec![19; 4_800], voiced_onset()].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[1], BrainInput::Audio(pcm) if pcm == &expected)
    );
}

#[tokio::test(start_paused = true)]
async fn duplex_onset_requires_sustained_voice_across_capture_chunks() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    // A loud impulse and a short burst separated by quiet must never add up.
    mic.unbounded_send([vec![i16::MIN], vec![0; 4_799]].concat())
        .unwrap();
    mic.unbounded_send(vec![2_048; 800]).unwrap();
    mic.unbounded_send(vec![0; 4_800]).unwrap();
    for n in [17, 501, 1_081] {
        mic.unbounded_send(vec![2_048; n]).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(1)).await;
    io.physical(InputKind::Motion { dx: 50., dy: 50. });
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
    assert!(io.brains.lock().unwrap().is_empty());

    // The final sample starts recognition. Keep the tail of that packet exactly once.
    mic.unbounded_send(vec![2_048, 17, 25]).unwrap();
    until_inputs(&io, 1).await;
    let expected = [vec![0; 4_800], vec![2_048; 1_600], vec![17, 25]].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Audio(pcm) if pcm == &expected)
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[derive(Default)]
struct DuplexEvents(std::sync::Mutex<Events<Result<BrainEvent, ModelError>>>);

impl DuplexEvents {
    fn push(&self, event: Result<BrainEvent, ModelError>) {
        self.0.lock().unwrap().push(event);
    }
}

struct GatedDuplex {
    io: Arc<Harness>,
    events: DuplexEvents,
    played: Events<Pcm>,
    release_audio: Semaphore,
    playing: std::sync::atomic::AtomicBool,
    opens: std::sync::atomic::AtomicUsize,
    finished: Arc<Semaphore>,
    text_read: Arc<Semaphore>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
}

impl GatedDuplex {
    async fn read_opening(&self) -> Input<BrainInput> {
        let mut input = self.input.lock().unwrap().take().unwrap();
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        input
    }

    async fn read_single_result(&self) {
        let mut input = self.read_opening().await;
        timeout(Duration::from_secs(2), async {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult { .. })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        })
        .await
        .unwrap();
    }

    async fn until_text_read(&self) {
        timeout(Duration::from_secs(2), self.text_read.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }

    async fn start(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        let (duplex, control) = Self::connect(io).await;
        control.command("explain the frame".into()).await.unwrap();
        (duplex, control)
    }

    async fn start_responsive(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        let (duplex, control) =
            Self::connect_with(io.clone(), Arc::new(AdvancingDesktop(io.clone())), io).await;
        control.command("explain the frame".into()).await.unwrap();
        (duplex, control)
    }

    async fn connect(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        Self::connect_with(io.clone(), io.clone(), io).await
    }

    async fn connect_with(
        io: Arc<Harness>,
        desktop: Arc<dyn DesktopBackend>,
        speech: Arc<dyn deskdive::models::Speech>,
    ) -> (Arc<Self>, ControlHandle) {
        let duplex = Arc::new(Self {
            io: io.clone(),
            events: DuplexEvents::default(),
            played: Events::default(),
            release_audio: Semaphore::new(0),
            playing: Default::default(),
            opens: Default::default(),
            finished: Arc::new(Semaphore::new(0)),
            text_read: Arc::new(Semaphore::new(0)),
            input: Default::default(),
        });
        let control = start_control(
            config(),
            desktop,
            io.clone(),
            Some(duplex.clone()),
            ModelBundle {
                decider: Arc::new(deskdive::models::LocalDecider::default()),
                brain: duplex.clone(),
                speech,
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        (duplex, control)
    }
}

impl deskdive::models::Brain for GatedDuplex {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        *self.input.lock().unwrap() = Some(input);
        let mut events = self.events.0.lock().unwrap();
        if self.opens.fetch_add(1, Ordering::Relaxed) > 0 {
            *events = Events::default();
        }
        let finished = self.finished.clone();
        let text_read = self.text_read.clone();
        let projection = deskdive::models::exchange::ExchangeContext::current();
        events
            .stream()
            .inspect(move |event| {
                if matches!(event, Ok(BrainEvent::EpochStarted { .. })) {
                    assert!(projection.as_ref().unwrap().latest().is_some());
                } else if matches!(event, Ok(BrainEvent::UtteranceComplete)) {
                    finished.add_permits(1);
                } else if matches!(event, Ok(BrainEvent::TextDelta(_))) {
                    text_read.add_permits(1);
                }
            })
            .boxed()
    }
}

impl AudioBackend for GatedDuplex {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        self.io.capture_16k()
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async move {
            self.played.push(pcm);
            self.release_audio.acquire().await.unwrap().forget();
            self.io.log("audio submitted");
            Ok(())
        })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        self.io.flush_playback()
    }

    fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }
}

async fn next_played(played: &mut (impl Stream<Item = Pcm> + Unpin)) -> Pcm {
    timeout(Duration::from_secs(2), played.next())
        .await
        .expect("playback did not start")
        .unwrap()
}

fn queue_text(duplex: &GatedDuplex, status: &ControlStatus, ids: std::ops::RangeInclusive<u64>) {
    for id in ids {
        let mut header = envelope(status);
        header.observation_id = None;
        header.seq = id;
        header.command_id = format!("command-{id}");
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: header,
            update: Update::Ready(Action::Text(format!("text-{id}"))),
        }));
    }
}

#[tokio::test]
async fn task_seam_burst_of_ten_tools_preserves_order_without_overflow_nacks() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start_responsive(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let held = io.actuator.lock().await;
    let mut session = control.events().await.unwrap();
    queue_text(&duplex, &control.status().await.unwrap(), 1..=10);
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("queued".into())));
    duplex.until_text_read().await;
    drop(held);
    assert!(matches!(
        timeout(Duration::from_secs(2), session.recv())
            .await
            .unwrap(),
        Ok(SessionEvent::Text(_))
    ));
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        for id in 1..=10 {
            let Some(BrainInput::ToolResult { command_id, result }) = input.next().await else {
                panic!("missing tool result {id}");
            };
            assert_eq!(command_id, format!("command-{id}"));
            assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        }
    })
    .await
    .unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 10);
}

#[tokio::test]
async fn task_seam_backpressure_keeps_stop_available_at_32_queued_tools() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    queue_text(&duplex, &status, 2..=35);
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn two_finished_markers_bind_queued_tools_to_turn_three() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let status = control.status().await.unwrap();
    let first = envelope(&status);
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: first.clone(),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    queue_text(&duplex, &status, 2..=3);
    for (id, turn_id) in [(2, 3), (3, 2)] {
        duplex.events.push(Ok(BrainEvent::ToolWithdrawn {
            command_id: format!("command-{id}"),
            turn_id,
        }));
    }
    duplex.events.push(Ok(withdraw(first.command_id)));
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    duplex.read_single_result().await;
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "text-3"));
}

#[tokio::test]
async fn finished_then_interrupted_binds_the_replacement_tool_to_turn_three() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    for (id, turn_id) in [("A", 1), ("B", 3)] {
        io.trace.lock().unwrap().clear();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: Envelope {
                command_id: id.into(),
                ..envelope(&control.status().await.unwrap())
            },
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        let token = io.tokens.lock().unwrap().last().unwrap().clone();
        if turn_id == 1 {
            duplex.events.push(Ok(BrainEvent::UtteranceComplete));
            duplex.events.push(Ok(redirect_voice()));
        } else {
            duplex.events.push(Ok(BrainEvent::ToolWithdrawn {
                command_id: id.into(),
                turn_id,
            }));
        }
        timeout(Duration::from_secs(2), token.cancelled())
            .await
            .expect("tool still active");
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_tool_withdrawal_preserves_newer_playing_and_queued_audio() {
    for old_playing in [true, false] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let _input = duplex.read_opening().await;
        let mut played = duplex.played.stream();
        let first = envelope(&control.status().await.unwrap());
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: first.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        io.trace.lock().unwrap().clear();
        if old_playing {
            duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
            assert_eq!(next_played(&mut played).await, vec![1]);
            duplex.events.push(Ok(BrainEvent::Audio(vec![11])));
        }
        duplex.events.push(Ok(BrainEvent::UtteranceComplete));
        duplex.events.push(Ok(BrainEvent::Audio(vec![2])));
        if !old_playing {
            assert_eq!(next_played(&mut played).await, vec![2]);
        }
        duplex.events.push(Ok(BrainEvent::Audio(vec![3])));
        duplex.events.push(Ok(withdraw(first.command_id)));
        until_logged(&io, "release").await;
        assert_eq!(io.trace.lock().unwrap().contains(&"flush"), old_playing);
        if old_playing {
            assert_eq!(next_played(&mut played).await, vec![2]);
        }
        duplex.release_audio.add_permits(1);
        assert_eq!(next_played(&mut played).await, vec![3]);
        duplex.release_audio.add_permits(1);
        duplex.events.push(Ok(BrainEvent::UtteranceComplete));
        until_state(&control, SessionState::Listening).await;
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn withdrawal_flushes_submitted_audio_only_while_its_turn_owns_the_sink() {
    for playing_turn in [1, 2] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        let first = envelope(&control.status().await.unwrap());
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: first.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.playing.store(true, Ordering::Relaxed);
        for sample in 1..=playing_turn {
            io.trace.lock().unwrap().clear();
            if sample == 2 {
                duplex.events.push(Ok(BrainEvent::UtteranceComplete));
            }
            duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
            assert_eq!(next_played(&mut played).await, vec![sample]);
            duplex.release_audio.add_permits(1);
            until_logged(&io, "audio submitted").await;
        }
        duplex.events.push(Ok(withdraw(first.command_id)));
        until_logged(&io, "release").await;
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        assert_eq!(
            io.trace.lock().unwrap().contains(&"flush"),
            playing_turn == 1
        );
    }
}

#[tokio::test]
async fn duplex_interruptions_and_brain_errors_preempt_work_and_playback() {
    for event in [Ok(redirect_voice()), Err(ModelError::DeadlineExceeded)] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);

        let status = control.status().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&status),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        io.trace.lock().unwrap().clear();
        let mut session = control.events().await.unwrap();
        queue_text(&duplex, &status, 2..=10);
        let is_error = event.is_err();
        duplex.events.push(event);

        until_logged(&io, "flush").await;
        let after = control.status().await.unwrap();
        assert_eq!(
            after.state,
            if is_error {
                SessionState::Listening
            } else {
                SessionState::Running
            }
        );
        assert!(after.generation_id > status.generation_id);
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        assert!(io.trace.lock().unwrap().contains(&"flush"));
        assert!(io.applied.lock().unwrap().is_empty());
        if is_error {
            assert!(matches!(session.try_recv(), Ok(SessionEvent::Error(text))
                if text == ModelError::DeadlineExceeded.to_string()));
        }
    }
}

#[tokio::test]
async fn fresh_cancellation_after_barge_in_works_before_a_replacement_frame() {
    use deskdive::models::{ConnectionId, brain::history::EpochId};
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let _input = duplex.read_opening().await;
    let mut opening = envelope(&control.status().await.unwrap());
    opening.observation_id = None;
    opening.scene_revision = 0;
    duplex.events.push(Ok(BrainEvent::EpochStarted {
        connection_id: ConnectionId(1),
        prompt_epoch: EpochId(1),
    }));
    io.trace.lock().unwrap().clear();
    duplex.events.push(Ok(redirect_voice()));
    until_logged(&io, "flush").await;
    assert_ne!(
        opening.generation_id,
        control.status().await.unwrap().generation_id
    );
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: opening,
        update: Update::Cancelled("cancel".into()),
    }));
    until_state(&control, SessionState::Listening).await;
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn brain_stop_and_cancel_preempt_a_held_actuator() {
    for (update, state) in [
        (Update::Cancelled("cancel".into()), SessionState::Listening),
        (Update::Ready(Action::Stop), SessionState::Terminated),
    ] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update,
        }));
        until_state(&control, state).await;
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn cancellation_during_actuation_checks_frame_and_scene() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("manage files".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    let origin = envelope(&control.status().await.unwrap());
    assert!(origin.observation_id.is_some());
    events
        .unbounded_send(BrainEvent::Update {
            envelope: origin.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until_logged(&io, "holding").await;
    let cancel = Update::Cancelled("cancel".into());
    for wrong in [
        Envelope {
            observation_id: Some(999),
            ..origin.clone()
        },
        Envelope {
            scene_revision: origin.scene_revision + 1,
            ..origin.clone()
        },
    ] {
        assert!(matches!(
            control.submit(wrong, cancel.clone()).await.unwrap(),
            ResultMsg::Nack { .. }
        ));
    }
    events
        .unbounded_send(BrainEvent::Update {
            envelope: origin,
            update: cancel,
        })
        .unwrap();
    timeout(Duration::from_secs(2), ctx.cancellation_token.cancelled())
        .await
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn full_brain_input_allows_barge_in_and_prioritizes_feedback_over_recent_audio() {
    for barge_in in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mic = io.microphones.lock().unwrap()[0].clone();
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        // Two initial inputs plus 126 chunks fill the channel. Only the last 64 queued chunks survive.
        for sample in 100..296 {
            mic.unbounded_send(vec![sample]).unwrap();
        }
        let mut session = control.events().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("done".into())),
        }));
        duplex
            .events
            .push(Ok(BrainEvent::TextDelta("processed".into())));
        assert!(matches!(
            timeout(Duration::from_secs(2), session.recv())
                .await
                .unwrap(),
            Ok(SessionEvent::Text(_))
        ));
        if barge_in {
            mic.unbounded_send(vec![1]).unwrap();
            tokio::task::yield_now().await;
            assert_eq!(control.status().await.unwrap().state, SessionState::Running);
            assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
            continue;
        }
        timeout(Duration::from_secs(2), async {
            assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            for sample in 100..226 {
                assert!(
                    matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [sample])
                );
            }
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult {
                    result: ResultMsg::AppliedUnverified { .. },
                    ..
                })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            for sample in 232..296 {
                assert!(
                    matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [sample])
                );
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn simultaneous_finished_and_speech_keep_the_recognizer_and_start_a_new_turn() {
    for final_text in [true, false] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("first".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let mic = io.microphones.lock().unwrap()[0].clone();
        let (ctx, events) = io.brains.lock().unwrap()[0].clone();
        events
            .unbounded_send(BrainEvent::UtteranceComplete)
            .unwrap();
        mic.unbounded_send(if final_text { vec![3] } else { voiced_onset() })
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while io.brains.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        until_inputs(&io, if final_text { 4 } else { 3 }).await;
        assert!(ctx.cancellation_token.is_cancelled());
        assert_eq!(io.microphones.lock().unwrap().len(), 1);
        assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
        let history = io.brain_inputs.lock().unwrap();
        assert_eq!(
            matches!(history.last(), Some(BrainInput::Observation { .. })),
            final_text
        );
        let prompt = &history[2];
        if final_text {
            assert!(matches!(prompt, BrainInput::Text(text) if text == "draft"));
        } else {
            assert!(matches!(prompt, BrainInput::Audio(pcm) if pcm == &voiced_onset()));
        }
    }
}

#[tokio::test]
async fn terminal_deferred_withdrawal_preserves_only_already_completed_steps() {
    for typed in [false, true] {
        for acted in [false, true] {
            let io = Arc::new(Harness::default());
            let (duplex, control) = GatedDuplex::connect(io.clone()).await;
            let handle = control.clone();
            let terminal = tokio::spawn(async move {
                handle
                    .command_with_origin(CommandOrigin::Cli, "inspect".into())
                    .await
            });
            until_state(&control, SessionState::Running).await;
            let mut input = duplex.read_opening().await;
            if acted {
                queue_text(&duplex, &control.status().await.unwrap(), 1..=1);
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::ToolResult {
                        result: ResultMsg::AppliedUnverified { .. },
                        ..
                    })
                ));
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::Observation { .. })
                ));
            }
            let mut playing = duplex.played.stream();
            duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
            assert_eq!(next_played(&mut playing).await, [1]);
            let header = envelope(&control.status().await.unwrap());
            duplex.events.push(Ok(BrainEvent::Update {
                envelope: header.clone(),
                update: Update::Ready(Action::Text("queued".into())),
            }));
            duplex.events.push(Ok(if typed {
                withdraw(header.command_id)
            } else {
                BrainEvent::Update {
                    envelope: header,
                    update: Update::Cancelled("withdrawn".into()),
                }
            }));
            duplex.events.push(Ok(BrainEvent::UtteranceComplete));
            timeout(Duration::from_secs(2), duplex.finished.acquire())
                .await
                .unwrap()
                .unwrap()
                .forget();
            assert!(!terminal.is_finished());
            duplex.release_audio.add_permits(1);
            let outcome = timeout(Duration::from_secs(2), terminal)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(io.applied.lock().unwrap().len(), usize::from(acted));
            assert_eq!(
                outcome,
                if acted {
                    CommandOutcome::AppliedUnverified
                } else {
                    CommandOutcome::Cancelled
                },
                "typed={typed}, acted={acted}"
            );
        }
    }
}

#[tokio::test]
async fn withdrawal_cancels_an_inflight_dry_run_preview() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            task_kind: TaskKind::Plan,
            ..config()
        })
        .await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "inspect".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    let held = io.preview_gate.lock().await;
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: Update::Ready(Action::Move {
                target: Target::Point(NormPoint { x: 0.25, y: 0.75 }),
            }),
        })
        .unwrap();
    until_logged(&io, "preview queued").await;
    brain.unbounded_send(withdraw(header.command_id)).unwrap();
    brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    drop(held);
    let outcome = timeout(Duration::from_secs(2), terminal)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome, CommandOutcome::Cancelled);
    assert!(!io.trace.lock().unwrap().contains(&"preview drawn"));
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn withdrawing_a_committed_preview_allows_the_next_turn_before_ack() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            task_kind: TaskKind::Plan,
            ..config()
        })
        .await;
    control.command("inspect".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let preview = |header, x| BrainEvent::Update {
        envelope: header,
        update: Update::Ready(Action::Move {
            target: Target::Point(NormPoint { x, y: 0.5 }),
        }),
    };
    let first = envelope(&control.status().await.unwrap());
    let ack = io.preview_ack.lock().await;
    brain.unbounded_send(preview(first.clone(), 0.25)).unwrap();
    until_logged(&io, "preview drawn").await;
    // Queue the second turn while the first receipt is still outstanding.
    let second = envelope(&control.status().await.unwrap());
    io.trace.lock().unwrap().clear();
    brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    brain.unbounded_send(preview(second.clone(), 0.75)).unwrap();
    brain.unbounded_send(withdraw(first.command_id)).unwrap();
    until_logged(&io, "release").await;
    drop(ack);
    until_inputs(&io, 4).await;
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { command_id, result } = &inputs[2] else {
        panic!("missing preview result")
    };
    assert_eq!(command_id, &second.command_id);
    assert!(
        matches!(
            result,
            ResultMsg::Planned {
                preview: Some(_),
                ..
            }
        ),
        "{result:?}"
    );
    assert!(io.trace.lock().unwrap().contains(&"preview drawn"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn terminal_stop_during_an_inflight_job_is_stopped() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "inspect".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    io.stall_capture.store(true, Ordering::Relaxed);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Inspect { target: None }),
        })
        .unwrap();
    until_logged(&io, "capturing").await;
    control.stop().await.unwrap();
    assert_eq!(terminal.await.unwrap().unwrap(), CommandOutcome::Stopped);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stop_during_client_post_click_capture_returns_non_retryable_receipt() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let frame = control.observe(CaptureRequest::default()).await.unwrap();
    io.stall_capture.store(true, Ordering::Relaxed);
    let handle = control.clone();
    let call = tokio::spawn(async move { submit(&handle, query_click("inbox")).await });
    until_logged(&io, "capturing").await;
    control.stop().await.unwrap();
    let message = call.await.unwrap().unwrap();
    assert_eq!(message.wire_payload()["retryable"], false);
    assert!(
        matches!(message, ResultMsg::AppliedUnverified { receipt, .. }
        if receipt.observation_id == frame.observation_id)
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn terminal_withdrawal_of_sole_active_tool_is_cancelled() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let handle = control.clone();
    let outcome = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "write".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until_logged(&io, "holding").await;
    brain.unbounded_send(withdraw(header.command_id)).unwrap();
    brain.unbounded_send(BrainEvent::UtteranceComplete).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), outcome)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        CommandOutcome::Cancelled
    );
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn terminal_stream_cancellation_and_failure_have_distinct_outcomes() {
    for (error, expected) in [
        (ModelError::Cancelled, CommandOutcome::Cancelled),
        (
            ModelError::Transport("offline".into()),
            CommandOutcome::Failed,
        ),
    ] {
        let io = Arc::new(Harness::default());
        let (duplex, control) = GatedDuplex::connect(io.clone()).await;
        let handle = control.clone();
        let terminal = tokio::spawn(async move {
            handle
                .command_with_origin(CommandOrigin::Cli, "inspect".into())
                .await
        });
        until_state(&control, SessionState::Running).await;
        let _input = duplex.read_opening().await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.events.push(Err(error));
        assert_eq!(
            timeout(Duration::from_secs(2), terminal)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            expected
        );
        assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    }
}

#[tokio::test]
async fn terminal_retirement_does_not_wait_for_unread_microphone_audio() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.read_opening().await;
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![9])
        .unwrap();
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("heard".into())));
    duplex.until_text_read().await;
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [9]));
}

#[tokio::test]
async fn terminal_feedback_must_be_consumed_even_without_backpressure() {
    for disconnect in [false, true] {
        let io = Arc::new(Harness::default());
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut input = duplex.read_opening().await;
        let mut events = control.events().await.unwrap();
        let held = io.actuator.lock().await;
        queue_text(&duplex, &control.status().await.unwrap(), 1..=1);
        duplex.events.push(Ok(BrainEvent::UtteranceComplete));
        duplex.finished.acquire().await.unwrap().forget();
        drop(held);
        until_logged(&io, "apply").await;
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        if disconnect {
            drop(input);
        } else {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult { .. })
            ));
            assert_eq!(control.status().await.unwrap().state, SessionState::Running);
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        }
        // No status request may wake the reactor after the final read or disconnect.
        timeout(Duration::from_secs(2), async {
            while !matches!(
                events.recv().await.unwrap(),
                SessionEvent::State(SessionState::Ready)
            ) {}
        })
        .await
        .expect("feedback drain did not wake the owner");
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_output_only_waits_for_playback_to_drain() {
    let io = Arc::new(Harness::default());
    let (duplex, control) = GatedDuplex::connect(io.clone()).await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "read".into())
            .await
    });
    until_state(&control, SessionState::Running).await;
    let _input = duplex.read_opening().await;
    assert!(io.microphones.lock().unwrap().is_empty());
    duplex.playing.store(true, Ordering::Relaxed);
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    duplex.release_audio.add_permits(1);
    until_logged(&io, "audio submitted").await;
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    duplex.finished.acquire().await.unwrap().forget();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!terminal.is_finished());
    duplex.playing.store(false, Ordering::Relaxed);
    assert_eq!(
        timeout(Duration::from_millis(100), terminal)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        CommandOutcome::Completed
    );
}

#[tokio::test]
async fn finished_waits_for_backpressured_feedback_until_delivery_or_disconnect() {
    for disconnect in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        let held = io.actuator.lock().await;
        let status = control.status().await.unwrap();
        let mic = io.microphones.lock().unwrap()[0].clone();
        for _ in 0..126 {
            mic.unbounded_send(vec![9]).unwrap();
        }
        queue_text(&duplex, &status, 1..=1);
        duplex.events.push(Ok(BrainEvent::UtteranceComplete));
        timeout(Duration::from_secs(2), duplex.finished.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        drop(held);
        until_logged(&io, "apply").await;
        let waiting = control.status().await.unwrap();
        assert_ne!(waiting.observation_id, status.observation_id);
        assert_eq!(waiting.state, SessionState::Running);
        if disconnect {
            drop(input);
        } else {
            timeout(Duration::from_secs(2), async {
                assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::Observation { .. })
                ));
                for _ in 0..126 {
                    assert!(matches!(input.next().await, Some(BrainInput::Audio(_))));
                }
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::ToolResult {
                        result: ResultMsg::AppliedUnverified { .. },
                        ..
                    })
                ));
                assert!(
                    matches!(input.next().await, Some(BrainInput::Observation { observation, .. })
                    if Some(observation.observation_id) == waiting.observation_id)
                );
            })
            .await
            .unwrap();
        }
        until_state(&control, SessionState::Listening).await;
    }
}

#[tokio::test]
async fn finished_socket_still_handles_interruption_during_playback() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![4])));
    assert_eq!(next_played(&mut played).await, vec![4]);
    io.trace.lock().unwrap().clear();
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    duplex.events.push(Ok(redirect_voice()));
    until_logged(&io, "flush").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert!(io.trace.lock().unwrap().contains(&"flush"));
}

#[tokio::test]
async fn duplex_finished_waits_for_work_and_playback_in_either_order() {
    for audio_first in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);
        for sample in 2..=5 {
            duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
        }

        let mut session = control.events().await.unwrap();
        let mut held = Some(io.actuator.lock().await);
        let status = control.status().await.unwrap();
        let mut header = envelope(&status);
        header.observation_id = None;
        for text in ["first", "second"] {
            duplex.events.push(Ok(BrainEvent::Update {
                envelope: header.clone(),
                update: Update::Ready(Action::Text(text.into())),
            }));
            header.seq += 1;
        }
        duplex
            .events
            .push(Ok(BrainEvent::TextDelta("queued".into())));
        duplex.events.push(Ok(BrainEvent::UtteranceComplete));
        duplex.until_text_read().await;
        // Reading the text proves both tools arrived. Allow the owner to check
        // for an immediately queued withdrawal before dispatching the first one.
        timeout(Duration::from_secs(2), async {
            while control.status().await.unwrap().next_seq == status.next_seq {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            control.status().await.unwrap().next_seq,
            status.next_seq + 1
        );

        timeout(Duration::from_secs(2), duplex.finished.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        duplex.playing.store(true, Ordering::Relaxed);
        io.microphones.lock().unwrap()[0]
            .unbounded_send(vec![512, 512])
            .unwrap();
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        timeout(Duration::from_secs(2), async {
            assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            assert!(
                matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [512, 512])
            );
        })
        .await
        .unwrap();
        duplex.playing.store(false, Ordering::Relaxed);

        if !audio_first {
            drop(held.take());
            timeout(Duration::from_secs(2), async {
                while io.applied.lock().unwrap().len() < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        // Queued chunks retain their full sequence aligned with playback.
        duplex.release_audio.add_permits(4);
        for sample in 2..=5 {
            assert_eq!(next_played(&mut played).await, vec![sample]);
        }
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        duplex.release_audio.add_permits(1);
        if let Some(held) = held {
            timeout(Duration::from_secs(2), async {
                while duplex.release_audio.available_permits() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(control.status().await.unwrap().state, SessionState::Running);
            drop(held);
        }

        assert!(
            matches!(timeout(Duration::from_secs(2), session.recv()).await.unwrap(),
            Ok(SessionEvent::Text(text)) if text == "queued")
        );
        for _ in 0..2 {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult {
                    result: ResultMsg::AppliedUnverified { .. },
                    ..
                })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        }
        let idle = until_state(&control, SessionState::Listening).await;
        assert!(idle.generation_id > status.generation_id);
        assert!(matches!(io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Text(first)), (_, Primitive::Text(second))]
            if first == "first" && second == "second"));
    }
}

struct SwitchingDesktop(Arc<Harness>);

impl DesktopBackend for SwitchingDesktop {
    fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
        self.0.text_entry_evidence()
    }
    fn preflight<'a>(
        &'a self,
        target: &'a deskdive::desktop::TargetBinding,
    ) -> BoxFuture<'a, deskdive::desktop::CheckResult> {
        self.0.preflight(target)
    }
    fn paste_chord(&self) -> Vec<String> {
        vec!["Meta".into(), "v".into()]
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            let mut frame = self.0.observe(request).await?;
            let window = frame.active_window.as_mut().unwrap();
            match window.id.as_str() {
                "0" => window.app = Some("Chrome".into()),
                "1" => window.title = "Edge Case Handling — VS Code".into(),
                "2" => window.app = Some("Firefox".into()),
                id => {
                    let (app, title) = match id {
                        "3" => ("Chrome_WidgetWin_1", "main.rs — Visual Studio Code"),
                        "4" => ("Chrome_WidgetWin_1", "Inbox — Google Chrome"),
                        "5" => ("Chrome_WidgetWin_1", "Inbox — Microsoft Edge"),
                        "6" => ("MozillaWindowClass", "Docs — Mozilla Firefox"),
                        "7" => ("MozillaWindowClass", "Notes"),
                        _ => unreachable!(),
                    };
                    window.app = Some(app.into());
                    window.title = title.into();
                }
            }
            Ok(frame)
        })
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.0.apply(id, primitive, token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.0.as_ref())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.0.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

#[tokio::test]
async fn clipboard_paste_preserves_the_desktop_chord_through_action_feedback() {
    for modifier in ["Ctrl", "Meta"] {
        let io = Arc::new(Harness::default());
        let desktop: Arc<dyn DesktopBackend> = if modifier == "Meta" {
            Arc::new(SwitchingDesktop(io.clone()))
        } else {
            io.clone()
        };
        let control = start_control(
            config(),
            desktop,
            io.clone(),
            None,
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        submit(&control, semantic("clipboard_paste", ""))
            .await
            .unwrap();
        assert!(matches!(io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Key { chord })] if chord == &[modifier, "v"]
        ));
    }
}

#[tokio::test]
async fn next_tab_uses_the_live_foreground_on_first_command_and_after_focus_changes() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("next tab".into()).await.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    io.window.store(1, Ordering::Relaxed);
    control.command("next tab".into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "next tab")
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);

    io.window.store(2, Ordering::Relaxed);
    control.command("next tab".into()).await.unwrap();
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    let applied = io.applied.lock().unwrap();
    assert_eq!(applied.len(), 2);
    for (_, primitive) in applied.iter() {
        assert!(matches!(primitive, Primitive::Key { chord } if chord == &["Ctrl", "Tab"]));
    }
}

#[tokio::test]
async fn instant_commands_use_the_desktop_and_leave_brain_for_other_prompts() {
    let io = duplex_harness();
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    control.command("scroll down 5".into()).await.unwrap();
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(matches!(io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Scroll { target, delta: -5 })] if *target == NormPoint { x: 0.5, y: 0.5 }));
    for expected in [SessionState::Running, SessionState::Listening] {
        assert!(
            matches!(timeout(Duration::from_secs(2), events.recv()).await.unwrap(), Ok(SessionEvent::State(state)) if state == expected)
        );
    }
    assert!(
        io.scenes
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.pill == PillState::Running)
    );

    submit(
        &control,
        Update::Ready(Action::Label {
            at: NormPoint { x: 0.5, y: 0.5 },
            text: "label".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    let before = control.status().await.unwrap();
    assert!(before.observation_id.is_some());
    io.capture_only.store(true, Ordering::Relaxed);
    assert!(matches!(
        control.command("scroll down".into()).await,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(control.status().await.unwrap(), before);
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    control.command("clear".into()).await.unwrap();
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );

    let captures = io.captures.load(Ordering::Relaxed);
    assert!(matches!(
        control.command("scroll down".into()).await,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), captures);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    let prompt = "clear and scroll down";
    control.command(prompt.into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == prompt)
    );
}

#[tokio::test]
async fn closing_brain_input_does_not_suppress_interruption_during_a_held_job() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    mic.unbounded_send(vec![9]).unwrap();
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [9]));
    })
    .await
    .unwrap();
    for _ in 0..140 {
        mic.unbounded_send(vec![9]).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(input);
    tokio::time::sleep(Duration::from_millis(10)).await;
    mic.unbounded_send(vec![2_048]).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!io.tokens.lock().unwrap()[0].is_cancelled());

    io.trace.lock().unwrap().clear();
    duplex.events.push(Ok(redirect_voice()));
    until_logged(&io, "flush").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn trailing_silence_after_voiced_pcm_does_not_restart_a_finished_dialogue() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 1).await;
    mic.unbounded_send(vec![2_048]).unwrap();
    mic.unbounded_send(vec![0; 4_800]).unwrap();
    until_inputs(&io, 3).await;
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::UtteranceComplete)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelling_a_queued_or_stale_other_tool_leaves_the_active_action_running() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let held = io.actuator.lock().await;
    let mut origin = envelope(&control.status().await.unwrap());
    origin.command_id = "tool-a".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: origin.clone(),
        update: delete(),
    }));
    until_state(&control, SessionState::Running).await;

    let mut queued = origin.clone();
    queued.seq += 1;
    queued.command_id = "tool-b".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: queued.clone(),
        update: Update::Ready(Action::Text("after-b".into())),
    }));
    // Stale cancellation of an unqueued tool C must also avoid interrupting A or sending a ToolResult.
    duplex.events.push(Ok(withdraw("tool-c")));
    duplex.events.push(Ok(withdraw(queued.command_id)));
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("still-running".into())));
    let mut session = control.events().await.unwrap();
    duplex.until_text_read().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    drop(held);
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    assert!(
        matches!(timeout(Duration::from_secs(2), session.recv()).await.unwrap(), Ok(SessionEvent::Text(text)) if text == "still-running")
    );

    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult {
                command_id,
                result: ResultMsg::AppliedUnverified { .. },
            }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Key { .. })]
    ));
}

#[tokio::test]
async fn cancelling_a_fragmented_queued_tool_after_finished_drops_all_fragments_and_retires() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&control.status().await.unwrap());
    first.command_id = "tool-a".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: first.clone(),
        update: Update::Ready(Action::Text("keep".into())),
    }));

    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;
    for update in [
        Update::Begin(Kind::Action),
        Update::Delta("partial".into()),
        Update::Ready(Action::Text("never".into())),
    ] {
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: second.clone(),
            update,
        }));
    }
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    duplex.events.push(Ok(withdraw(second.command_id)));
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(held);

    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

#[tokio::test(start_paused = true)]
async fn cancelling_the_last_deferred_live_call_after_job_completion_finishes_the_turn() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let mut session = control.events().await.unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    queue_text(&duplex, &status, 1..=2);
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    io.trace.lock().unwrap().clear();
    drop(held);
    assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
    assert!(matches!(
        input.next().await,
        Some(BrainInput::Observation { .. })
    ));
    assert!(
        matches!(input.next().await, Some(BrainInput::ToolResult { command_id, .. }) if command_id == "command-1")
    );
    duplex.events.push(Ok(withdraw("command-2")));
    assert!(matches!(
        input.next().await,
        Some(BrainInput::Observation { .. })
    ));
    // No status poll or extra brain event should be needed to retire the turn.
    assert!(matches!(
        timeout(Duration::from_secs(2), session.recv())
            .await
            .unwrap(),
        Ok(SessionEvent::State(SessionState::Listening))
    ));
    assert!(!io.trace.lock().unwrap().contains(&"flush"));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

struct WakingBrain {
    events: Events<Result<BrainEvent, ModelError>>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
    phase: Arc<std::sync::atomic::AtomicU8>,
    ordinary_polls: Arc<std::sync::atomic::AtomicUsize>,
    cancel: Arc<std::sync::Mutex<Option<BrainEvent>>>,
}

impl deskdive::models::Brain for WakingBrain {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        *self.input.lock().unwrap() = Some(input);
        let mut rx = self.events.stream();
        let phase = self.phase.clone();
        let ordinary_polls = self.ordinary_polls.clone();
        let cancel = self.cancel.clone();
        futures::stream::poll_fn(move |cx| {
            use futures::StreamExt as _;
            use std::task::Poll;
            if let Poll::Ready(item) = rx.poll_next_unpin(cx) {
                ordinary_polls.store(0, Ordering::SeqCst);
                return Poll::Ready(item);
            }
            if phase
                .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if phase
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Poll::Ready(Some(Ok(cancel.lock().unwrap().take().expect("withdrawal"))));
            }
            if phase
                .compare_exchange(3, 4, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Poll::Ready(Some(Ok(BrainEvent::UtteranceComplete)));
            }
            ordinary_polls.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        })
        .boxed()
    }
}

#[tokio::test]
async fn ready_cancellation_beats_draining_a_queued_tool_when_active_job_completes() {
    let io = duplex_harness();
    let phase = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let ordinary_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let brain = Arc::new(WakingBrain {
        events: Events::default(),
        input: Default::default(),
        phase: phase.clone(),
        ordinary_polls: ordinary_polls.clone(),
        cancel: Default::default(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: brain.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    control.command("explain the frame".into()).await.unwrap();
    let mut input = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(rx) = brain.input.lock().unwrap().take() {
                break rx;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&status);
    first.command_id = "tool-a".into();
    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;

    brain.events.push(Ok(BrainEvent::Update {
        envelope: first,
        update: Update::Ready(Action::Text("keep".into())),
    }));
    brain.events.push(Ok(BrainEvent::Update {
        envelope: second.clone(),
        update: Update::Ready(Action::Text("never".into())),
    }));
    timeout(Duration::from_secs(2), async {
        while ordinary_polls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Trigger wake+Pending on first poll after `tool-a` completes, then withdraw tool-b on the next poll.
    *brain.cancel.lock().unwrap() = Some(withdraw(second.command_id));
    phase.store(1, Ordering::SeqCst);
    drop(held);
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(input.next().await.is_none());
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;

    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

struct CoopBrain {
    tx: tokio::sync::mpsc::Sender<Result<BrainEvent, ModelError>>,
    rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<Result<BrainEvent, ModelError>>>>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
    phase: Arc<std::sync::atomic::AtomicU8>,
    cancel: Arc<std::sync::Mutex<Option<BrainEvent>>>,
    budget_exhausted: Arc<std::sync::atomic::AtomicBool>,
}

impl deskdive::models::Brain for CoopBrain {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        use futures::{FutureExt as _, stream};
        use std::task::Poll;

        *self.input.lock().unwrap() = Some(input);
        let rx = self.rx.lock().unwrap().take().unwrap();
        let tx = self.tx.clone();
        let phase = self.phase.clone();
        let cancel = self.cancel.clone();
        let budget_exhausted = self.budget_exhausted.clone();
        let (btx, mut brx) = tokio::sync::mpsc::channel(256);
        for _ in 0..256 {
            btx.try_send(()).unwrap();
        }
        let driver = async move {
            std::future::poll_fn(|cx| {
                if phase
                    .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    tx.try_send(Ok(cancel.lock().unwrap().take().expect("withdrawal")))
                        .unwrap();
                    tx.try_send(Ok(BrainEvent::UtteranceComplete)).unwrap();
                    while tokio::task::coop::has_budget_remaining() {
                        match brx.poll_recv(cx) {
                            Poll::Ready(Some(())) => {}
                            Poll::Ready(None) | Poll::Pending => break,
                        }
                    }
                    budget_exhausted
                        .store(!tokio::task::coop::has_budget_remaining(), Ordering::SeqCst);
                }
                Poll::<()>::Pending
            })
            .await
        }
        .fuse()
        .boxed();

        stream::unfold(Some((rx, driver)), |state| async move {
            let (mut rx, mut driver) = state?;
            let item = tokio::select! {
                biased;
                item = rx.recv() => item,
                () = &mut driver => rx.recv().await,
            };
            item.map(|value| (value, Some((rx, driver))))
        })
        .boxed()
    }
}

#[tokio::test]
async fn exhausted_coop_budget_cancellation_still_beats_draining_a_queued_tool() {
    let io = duplex_harness();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let phase = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let budget_exhausted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let brain = Arc::new(CoopBrain {
        tx: tx.clone(),
        rx: std::sync::Mutex::new(Some(rx)),
        input: Default::default(),
        phase: phase.clone(),
        cancel: Default::default(),
        budget_exhausted: budget_exhausted.clone(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: brain.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    control.command("explain the frame".into()).await.unwrap();
    let mut input = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(rx) = brain.input.lock().unwrap().take() {
                break rx;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&status);
    first.command_id = "tool-a".into();
    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;

    tx.send(Ok(BrainEvent::Update {
        envelope: first,
        update: Update::Ready(Action::Text("keep".into())),
    }))
    .await
    .unwrap();
    tx.send(Ok(BrainEvent::Update {
        envelope: second.clone(),
        update: Update::Ready(Action::Text("never".into())),
    }))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    *brain.cancel.lock().unwrap() = Some(withdraw(second.command_id));
    phase.store(1, Ordering::SeqCst);
    drop(held);
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(input.next().await.is_none());
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;

    assert!(budget_exhausted.load(Ordering::SeqCst));
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

#[tokio::test]
async fn task_seam_feedback_drains_without_a_task_step_cap() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start_responsive(io.clone()).await;
    let mut input = duplex.read_opening().await;
    let base = control.status().await.unwrap();
    queue_text(&duplex, &base, 1..=100);
    timeout(Duration::from_secs(10), async {
        for id in 1..=100 {
            assert!(matches!(input.next().await, Some(BrainInput::ToolResult { command_id, result: ResultMsg::Verified(_) })
                if command_id == format!("command-{id}")));
            assert!(matches!(input.next().await, Some(BrainInput::Observation { .. })));
        }
    }).await.unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(io.applied.lock().unwrap().len(), 100);
}

#[tokio::test]
async fn instant_tab_switch_invalidates_stale_pre_tab_observation() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("next tab".into()).await.unwrap();
    assert_eq!(control.status().await.unwrap().observation_id, None);
    let mut next = envelope(&control.status().await.unwrap());
    next.observation_id = Some(1);
    assert!(matches!(
        control
            .submit(next, Update::Ready(Action::Text("x".into())))
            .await
            .unwrap(),
        ResultMsg::Nack { reason, .. } if reason == "Stale observation"
    ));
}

#[tokio::test(start_paused = true)]
async fn ambient_noise_adapts_speech_onset_floor_and_real_speech_opens_brain() {
    let ambient: Vec<i16> = (0..320)
        .map(|i| {
            let t = std::f64::consts::TAU * i as f64 / 320.0;
            (207.0 * (3.0 * t).cos() + 143.0 * (7.0 * t).cos() + 91.0 * (31.0 * t).cos()).round()
                as i16
        })
        .collect();
    let cold_ambient: Vec<i16> = ambient
        .iter()
        .map(|&s| (f32::from(s) * 2.65).round() as i16)
        .collect();
    let speech: Vec<i16> = (0..4_800)
        .map(|i| (4_417.0 * (std::f64::consts::TAU * i as f64 / 80.0).cos()).round() as i16)
        .collect();

    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    for _ in 0..200 {
        mic.unbounded_send(ambient.clone()).unwrap();
    }
    for _ in 0..100 {
        mic.unbounded_send(cold_ambient.clone()).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(io.brains.lock().unwrap().is_empty());

    mic.unbounded_send(speech).unwrap();
    until_inputs(&io, 1).await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
    let brain = io.brains.lock().unwrap()[0].1.clone();
    brain.unbounded_send(redirect_voice()).unwrap();
    until_inputs(&io, 3).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[1], BrainInput::Text(s) if s == "open settings")
    );
}

#[tokio::test]
async fn interrupted_or_failed_brain_during_dispatch_flushes_playback() {
    for fail in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);
        duplex.events.push(Ok(BrainEvent::Audio(vec![2])));

        let status = control.status().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&status),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;

        io.trace.lock().unwrap().clear();
        if fail {
            duplex.events.push(Err(ModelError::Protocol("boom".into())));
        } else {
            duplex.events.push(Ok(redirect_voice()));
        }
        until_logged(&io, "flush").await;
        duplex.release_audio.add_permits(4);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            control.status().await.unwrap().state,
            if fail {
                SessionState::Listening
            } else {
                SessionState::Running
            }
        );
        assert!(played.try_recv().is_err());

        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn dialogue_stays_alive_for_barge_in_while_audio_is_playing_after_finished() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    duplex.playing.store(true, Ordering::Relaxed);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![2_048, 7]).unwrap();
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [2_048, 7]));
    })
    .await
    .unwrap();

    let mut events = control.events().await.unwrap();
    duplex.playing.store(false, Ordering::Relaxed);
    timeout(Duration::from_secs(2), async {
        while !matches!(
            events.recv().await,
            Ok(SessionEvent::State(SessionState::Listening))
        ) {}
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn excessive_queued_audio_fails_turn_and_flushes_playback() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut events = control.events().await.unwrap();
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    for sample in 2..=514 {
        duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
    }
    timeout(Duration::from_secs(2), async {
        while !matches!(
            events.recv().await,
            Ok(SessionEvent::Error(reason)) if reason == "Too many queued audio chunks"
        ) {}
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(io.trace.lock().unwrap().contains(&"flush"));
}

#[tokio::test]
async fn first_voiced_packets_after_playback_drain_are_not_lost_to_retiring_dialogue() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let _input = duplex.read_opening().await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    duplex.playing.store(true, Ordering::Relaxed);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    duplex.playing.store(false, Ordering::Relaxed);
    let mic = io.microphones.lock().unwrap()[0].clone();
    for _ in 0..15 {
        mic.unbounded_send(vec![2_048; 320]).unwrap();
    }
    timeout(Duration::from_secs(2), async {
        while duplex.opens.load(Ordering::Relaxed) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let mut input2 = duplex.input.lock().unwrap().take().unwrap();
    let opening = timeout(Duration::from_secs(2), async {
        let mut samples = 0;
        while let Some(item) = input2.next().await {
            if let BrainInput::Audio(pcm) = item {
                samples += pcm.len();
                if samples >= 15 * 320 {
                    return samples;
                }
            }
        }
        panic!("second turn closed without opening audio");
    })
    .await
    .unwrap();
    assert_eq!(opening, 15 * 320);
}

#[tokio::test]
async fn instant_tab_switch_rechecks_live_focus_before_sending_key() {
    struct FocusShiftDesktop {
        io: Arc<Harness>,
        observes: std::sync::atomic::AtomicUsize,
    }

    impl DesktopBackend for FocusShiftDesktop {
        fn preflight<'a>(
            &'a self,
            target: &'a deskdive::desktop::TargetBinding,
        ) -> BoxFuture<'a, deskdive::desktop::CheckResult> {
            self.io.preflight(target)
        }
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            Box::pin(async move {
                let n = self.observes.fetch_add(1, Ordering::Relaxed);
                let mut frame = self.io.observe(request).await?;
                let window = frame.active_window.as_mut().unwrap();
                if n == 0 {
                    window.app = Some("Chrome".into());
                } else {
                    window.app = Some("Code".into());
                    window.title = "main.rs — Visual Studio Code".into();
                }
                Ok(frame)
            })
        }

        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: tokio_util::sync::CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            self.io.apply(id, primitive, token)
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            DesktopBackend::events(self.io.as_ref())
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.io.release_all_inputs()
        }

        fn capabilities(&self) -> Capabilities {
            self.io.capabilities()
        }
    }

    let io = duplex_harness();
    let desktop = Arc::new(FocusShiftDesktop {
        io: io.clone(),
        observes: Default::default(),
    });
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let err = control.command("next tab".into()).await.unwrap_err();
    assert!(
        matches!(err, ControlError::InvalidRequest(reason) if reason == "Focused window is no longer a browser")
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(desktop.observes.load(Ordering::Relaxed) >= 2);

    desktop.observes.store(0, Ordering::Relaxed);
    let err = control.command("select all".into()).await.unwrap_err();
    assert!(
        matches!(err, ControlError::InvalidRequest(reason) if reason == "Focused window is no longer a browser")
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.brains.lock().unwrap().is_empty());
}

#[tokio::test]
async fn voice_tab_switch_from_listening_retires_generation() {
    struct NextTabSpeech;

    impl deskdive::models::Speech for NextTabSpeech {
        fn open(&self, _ctx: Ctx, input: Input<Pcm>) -> Output<deskdive::models::SpeechEvent> {
            input
                .map(|_| Ok(deskdive::models::SpeechEvent::Final("next tab".into())))
                .boxed()
        }
    }

    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: Arc::new(NextTabSpeech),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let before = control.status().await.unwrap();
    let mut stale = envelope(&before);
    stale.observation_id = None;

    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![9])
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty()
            || control.status().await.unwrap().state != SessionState::Listening
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let after = control.status().await.unwrap();
    assert!(after.generation_id > before.generation_id);
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Key { chord })] if chord == &["Ctrl", "Tab"]
    ));
    assert!(matches!(
        control
            .submit(stale, Update::Ready(Action::Text("x".into())))
            .await
            .unwrap(),
        ResultMsg::Nack { reason, .. } if reason == "Stale session or generation"
    ));
}

#[tokio::test]
async fn audio_stays_fifo_when_new_audio_arrives_during_a_job() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    let held = io.actuator.lock().await;
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: delete(),
    }));
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    until_state(&control, SessionState::Running).await;

    duplex.events.push(Ok(BrainEvent::Audio(vec![2])));
    assert_eq!(next_played(&mut played).await, vec![1]);
    duplex.release_audio.add_permits(1);
    assert_eq!(next_played(&mut played).await, vec![2]);

    drop(held);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::UtteranceComplete));
    duplex.read_single_result().await;
    until_state(&control, SessionState::Listening).await;
}

#[tokio::test]
async fn browser_shortcuts_use_platform_chords_locally_only_when_driveable() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mac = cfg!(target_os = "macos");
    let modifier = if mac { "Cmd" } else { "Ctrl" };
    let cases: &[(&[&str], [&str; 2])] = &[
        (&["select all", "全选"], [modifier, "a"]),
        (
            &["reload", "refresh", "刷新", "刷新页面", "重新加载"],
            [modifier, "r"],
        ),
        (
            &["back", "go back", "后退", "返回上一页"],
            if mac { ["Cmd", "["] } else { ["Alt", "Left"] },
        ),
        (
            &["forward", "go forward", "前进"],
            if mac { ["Cmd", "]"] } else { ["Alt", "Right"] },
        ),
        (&["find", "查找", "页内查找"], [modifier, "f"]),
    ];
    for &(phrases, expected) in cases {
        for &phrase in phrases {
            control.command(phrase.into()).await.unwrap();
            let applied = std::mem::take(&mut *io.applied.lock().unwrap());
            assert!(
                matches!(applied.as_slice(),[(_, Primitive::Key {chord})] if chord==&expected),
                "{phrase}: {applied:?}"
            );
        }
    }
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    // Without injection capability the owner keeps the ordinary prompt path.
    io.capture_only.store(true, Ordering::Relaxed);
    control.command("reload".into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[0],BrainInput::Text(text) if text=="reload"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn windows_browser_classes_require_a_browser_title_for_local_shortcuts() {
    for (id, browser) in [(3, false), (4, true), (5, true), (6, true), (7, false)] {
        let io = duplex_harness();
        io.window.store(id, Ordering::Relaxed);
        let control = start_control(
            config(),
            Arc::new(SwitchingDesktop(io.clone())),
            io.clone(),
            Some(io.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        control.command("next tab".into()).await.unwrap();
        if browser {
            assert!(
                matches!(io.applied.lock().unwrap().as_slice(), [(_, Primitive::Key { chord })] if chord == &["Ctrl","Tab"])
            );
            assert!(io.brains.lock().unwrap().is_empty());
        } else {
            until_inputs(&io, 2).await;
            assert!(io.applied.lock().unwrap().is_empty());
            assert!(
                matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "next tab")
            );
        }
    }
}

#[tokio::test]
async fn switching_to_standard_during_dry_run_admission_never_actuates_the_tail() {
    let key = ActionBlockStep::PressKey {
        chord: vec!["a".into()],
    };
    for update in [
        Update::Ready(key.clone().into()),
        Update::Block(ActionBlock::new(vec![ActionBlockStep::Wait { ms: 0 }, key]).unwrap()),
    ] {
        let io = Arc::new(Harness::default());
        let control = io
            .start_with_config(ControlConfig {
                task_kind: TaskKind::Plan,
                ..config()
            })
            .await;
        io.stall_capture.store(true, Ordering::Relaxed);
        let switch = async {
            until_logged(&io, "capturing").await;
            control.set_task_kind(TaskKind::Run).await.unwrap();
            io.stall_capture.store(false, Ordering::Relaxed);
            io.resume_capture.notify_one();
        };
        let (result, ()) = tokio::join!(submit(&control, update), switch);
        assert!(io.applied.lock().unwrap().is_empty());
        assert!(matches!(
            result.unwrap(),
            ResultMsg::Planned { .. }
                | ResultMsg::Block(BlockOutcome::Planned { planned_steps: 2 })
        ));
        control.stop().await.unwrap();
    }
}

#[tokio::test]
async fn dry_run_locates_and_returns_the_numbered_hud_preview_without_actuating() {
    use deskdive::overlay::HudPresentation;
    let io = Arc::new(Harness::default());
    io.capture_only.store(true, Ordering::Relaxed);
    let control = io
        .start_with_config(ControlConfig {
            task_kind: TaskKind::Plan,
            ..config()
        })
        .await;
    let result = submit(&control, query_click("Send")).await.unwrap();
    let ResultMsg::Planned {
        observation_id: 1,
        preview: Some(preview),
    } = result
    else {
        panic!("{result:?}")
    };
    assert_eq!(preview.step_index.unwrap().get(), 1);
    assert_eq!(
        io.preview_surface.presentation(),
        HudPresentation::Plan(vec![preview])
    );
    assert!(matches!(
        io.goals.lock().unwrap().as_slice(),
        [MotorGoal::Locate { .. }]
    ));
    let drag = Update::Ready(Action::Drag {
        from: Target::Query("handle".into()),
        to: Target::Query("folder".into()),
    });
    assert!(matches!(
        submit(&control, drag).await,
        Ok(ResultMsg::Planned {
            preview: Some(_),
            ..
        })
    ));
    assert_eq!(io.goals.lock().unwrap().len(), 3);
    for update in [
        semantic("launch_app", "never-launch"),
        semantic("clipboard_paste", "hello"),
        delete(),
    ] {
        assert!(matches!(
            submit(&control, update).await,
            Ok(ResultMsg::Planned { preview: None, .. })
        ));
        assert_eq!(
            io.preview_surface.presentation(),
            HudPresentation::Plan(vec![])
        );
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(control.status().await.unwrap().review_id.is_none());
}

#[tokio::test]
async fn invalid_locations_cannot_authorize_a_query() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.observe(Default::default()).await.unwrap();
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: before.observation_id,
            point: NormPoint { x: 1.1, y: 0.5 },
            bounds: None,
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    assert!(matches!(
        submit(&control, query_click("Send")).await,
        Err(ControlError::Model(ModelError::Protocol(_)))
    ));
    assert!(control.status().await.unwrap().review_id.is_none());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wake_filters_pcm_and_background_before_provisional_and_committed_commands() {
    use deskdive::models::SpeechEvent::*;
    let recorder = Recorder::listening(true);
    let io = &recorder.io;
    let control = start_control(
        ControlConfig {
            voice_transcript: true,
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..config()
        },
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder.recognition.push(Ok(Audio(voiced_onset())));
    recorder
        .recognition
        .push(Ok(Final("Diver in the room".into())));
    recorder.recognition.push(Ok(Partial("Dive, draft".into())));
    timeout(Duration::from_secs(1), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(io.brains.lock().unwrap().is_empty());
    recorder.recognition.push(Ok(Final("Dive, draft".into())));
    until_inputs(io, 2).await;
    assert_eq!(recorder.partials(), ["", ""]);
    assert!(matches!(&io.brain_inputs.lock().unwrap()[0],BrainInput::Text(t) if t=="draft"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    recorder.recognition.push(Ok(Partial("Dive, stop".into())));
    until_state(&control, SessionState::Terminated).await;
}

#[tokio::test]
async fn dictated_text_is_sliced_only_from_committed_asr() {
    use deskdive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    recorder
        .recognition
        .push(Ok(Partial("type delete this".into())));
    recorder
        .recognition
        .push(Ok(Final("Type: MiXeD  字！  ".into())));
    timeout(Duration::from_secs(2), async {
        while recorder.io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(recorder.io.applied.lock().unwrap().as_slice(),[(_,Primitive::Text(t))] if t=="MiXeD  字！  ")
    );
    assert!(recorder.io.brains.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[test]
fn heard_prefix_requires_matching_playback_evidence() {
    use deskdive::{
        audio::{MockAudio, PlaybackPosition, heard_prefix},
        models::{OutputId, PlaybackKey, PlaybackPrecision::*, brain::history::EpochId},
    };
    let audio = MockAudio::new();
    let key = PlaybackKey {
        epoch: EpochId(1),
        output_id: OutputId(2),
    };
    let prefix = || heard_prefix(key, 4800, audio.playback_position());
    assert_eq!(prefix().precision, Unknown);
    for precision in [Confirmed, Estimated] {
        audio.set_playback_position(Some(PlaybackPosition {
            key,
            samples: 1200,
            precision,
        }));
        assert_eq!(prefix().samples, 1200);
        assert_eq!(prefix().precision, precision);
    }
    audio.set_playback_position(Some(PlaybackPosition {
        key: PlaybackKey {
            epoch: EpochId(2),
            ..key
        },
        samples: 1200,
        precision: Confirmed,
    }));
    assert_eq!(prefix().precision, Unknown);
    assert_eq!(prefix().samples, 0);
}

#[tokio::test]
async fn barge_in_samples_the_active_output_before_flushing() {
    use deskdive::{
        audio::{MockAudio, PlaybackPosition},
        models::PlaybackPrecision::*,
    };
    let io = duplex_harness();
    let audio = Arc::new(MockAudio::new());
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio.clone()),
        ModelBundle {
            decider: Arc::new(deskdive::models::LocalDecider::default()),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let brain = io.brains.lock().unwrap()[0].1.clone();
    for precision in [Confirmed, Estimated, Unknown] {
        brain
            .unbounded_send(BrainEvent::Audio(vec![7; 4800]))
            .unwrap();
        let key = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(key) = audio.playback_key() {
                    break key;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        audio.set_playback_position((precision != Unknown).then_some(PlaybackPosition {
            key,
            samples: 1200,
            precision,
        }));
        brain.unbounded_send(redirect_voice()).unwrap();
        timeout(Duration::from_secs(2), async {
            while audio.is_playing() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            audio.heard_prefix(),
            Some(PlaybackPosition {
                key,
                samples: if precision == Unknown { 0 } else { 1200 },
                precision
            })
        );
    }
    control.stop().await.unwrap();
}

#[tokio::test]
async fn streaming_previews_skip_addressability_and_only_finals_reach_the_decider() {
    use deskdive::models::{decider::*, speech};
    use tokio::{io::AsyncWriteExt, net::TcpListener};
    type Request = (Ctx, String, Vec<String>);
    struct Decisions(tokio::sync::mpsc::UnboundedSender<Request>);
    impl Decider for Decisions {
        fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
            panic!("missing context")
        }
        fn addressability_with_context(
            &self,
            ctx: Ctx,
            text: String,
            recent: Vec<String>,
        ) -> Decision<AddressabilityVerdict> {
            let ignore = text == "background";
            self.0.send((ctx, text, recent)).unwrap();
            Box::pin(async move {
                if ignore {
                    Ok(AddressabilityVerdict::Ignore)
                } else {
                    Ok(AddressabilityVerdict::Command)
                }
            })
        }
        fn verify_frames(&self, ctx: Ctx, input: VerifyFramesInput) -> Decision<Verdict> {
            NoopDecider.verify_frames(ctx, input)
        }
        fn rerank_candidates(&self, ctx: Ctx, input: RerankInput) -> Decision<RerankVerdict> {
            NoopDecider.rerank_candidates(ctx, input)
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = toml::from_str(&format!(
        "adapter='openai-stt'\nmodel='base'\nendpoint='http://{}/v1'",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let control = start_control(
        ControlConfig {
            voice_transcript: true,
            early_asr_ms: 600,
            ..config()
        },
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(Decisions(tx)),
            speech: speech::build(&profile, None).unwrap(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    let utterance = async || {
        mic.unbounded_send([vec![2200; 3200], vec![0; 9600]].concat())
            .unwrap();
        let (mut socket, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        socket
    };
    let mut socket = utterance().await;
    for (index, delta) in ["draft", &"词".repeat(600)].into_iter().enumerate() {
        socket
            .write_all(
                format!("data: {{\"type\":\"transcript.text.delta\",\"delta\":\"{delta}\"}}\n\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while recorder.partials().len() <= index {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(rx.try_recv().is_err(), "preview triggered addressability");
    }
    let previews = recorder.partials();
    assert_eq!(
        previews,
        ["", ""],
        "unclassified speech shows only a listening indicator"
    );
    let committed = "final ".repeat(100);
    socket
        .write_all(
            format!("data: {{\"type\":\"transcript.text.done\",\"text\":\"{committed}\"}}\n\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    until_inputs(io, 2).await;
    let (ctx, text, recent) = rx.try_recv().unwrap();
    assert_eq!(ctx.command_origin, Some(CommandOrigin::CommittedSpeech));
    assert_eq!(text, committed);
    assert!(recent.is_empty() && rx.try_recv().is_err());
    assert_eq!(recorder.partials().last().unwrap(), "");
    assert!(recorder.cues.lock().unwrap().iter().any(|cue| matches!(&cue.kind,
        deskdive::overlay::HudCueKind::Voice(Some(line))
            if line.phase == deskdive::overlay::VoicePhase::Final
            && line.label(deskdive::i18n::Locale::En).is_some_and(|s| !s.is_empty() && s.chars().count() <= 96))));
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::UtteranceComplete)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    // Local verbatim input never becomes a user message for addressability.
    control
        .command_with_origin(
            CommandOrigin::CommittedSpeech,
            "Type: private literal".into(),
        )
        .await
        .unwrap();
    assert!(matches!(io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "private literal"));
    let mut socket = utterance().await;
    socket
        .write_all(b"data: {\"type\":\"transcript.text.done\",\"text\":\"background\"}\n\n")
        .await
        .unwrap();
    let (_, text, recent) = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(text, "background");
    assert_eq!(recent, [format!("user: {committed}")]);
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn queued_speech_supersedes_a_ready_decision_but_speech_ended_preserves_it() {
    use deskdive::models::SpeechEvent::*;
    for onset in [false, true] {
        let recorder = Recorder::listening(false);
        let control = recorder.start().await;
        let send = |event| recorder.recognition.push(Ok(event));
        // Queue both finals without yielding. The local Decider is ready on first poll.
        send(Final("scroll down".into()));
        send(SpeechEnded);
        if onset {
            send(SpeechStarted);
        }
        send(Final("describe the display".into()));
        send(SpeechEnded);
        until_inputs(&recorder.io, 2).await;
        assert!(recorder.io.applied.lock().unwrap().is_empty());
        assert!(matches!(&recorder.io.brain_inputs.lock().unwrap()[0],
            BrainInput::Text(text) if text == "describe the display"));
        control.stop().await.unwrap();
    }
}

#[tokio::test]
async fn wake_disabled_interruption_preserves_only_whole_command_stop() {
    use deskdive::models::SpeechEvent::*;
    for text in ["Stop", "Stop the video"] {
        let recorder = Recorder::listening(false);
        let control = recorder.start().await;
        control
            .command("describe the display".into())
            .await
            .unwrap();
        until_inputs(&recorder.io, 2).await;
        recorder.recognition.push(Ok(SpeechStarted));
        recorder.recognition.push(Ok(Final(text.into())));
        recorder.recognition.push(Ok(SpeechEnded));
        if text == "Stop" {
            until_state(&control, SessionState::Terminated).await;
            assert_eq!(recorder.io.brains.lock().unwrap().len(), 1);
        } else {
            tokio::task::yield_now().await;
            assert_eq!(control.status().await.unwrap().state, SessionState::Running);
            assert_eq!(recorder.io.brains.lock().unwrap().len(), 1);
            assert!(
                !recorder.io.brains.lock().unwrap()[0]
                    .0
                    .cancellation_token
                    .is_cancelled()
            );
            control.stop().await.unwrap();
        }
    }
}

#[tokio::test]
async fn replaced_utterance_cannot_commit_after_a_local_command() {
    use deskdive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start_with_voice_transcript().await;
    recorder.recognition.push(Ok(Partial("type stale".into())));
    timeout(Duration::from_secs(2), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(recorder.partials(), [""]);
    control.command("new turn".into()).await.unwrap();
    until_inputs(&recorder.io, 2).await;
    recorder.recognition.push(Ok(Final("type stale".into())));
    recorder.recognition.push(Ok(SpeechEnded));
    recorder.recognition.push(Err(ModelError::Cancelled));
    let token = recorder.microphone.lock().unwrap().clone().unwrap();
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    assert!(recorder.io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn standalone_transcript_distinguishes_ignored_failed_and_retired_speech() {
    use deskdive::models::{SpeechEvent::*, decider::*};
    use deskdive::session_events::SessionEventStream;
    struct Decisions;
    impl Decider for Decisions {
        fn addressability(&self, _: Ctx, text: String) -> Decision<AddressabilityVerdict> {
            Box::pin(async move {
                match text.as_str() {
                    "Dive ignore" => Ok(AddressabilityVerdict::Ignore),
                    "Dive failure" => Err(ModelError::Protocol("private error".into())),
                    "Dive deadline" => Err(ModelError::DeadlineExceeded),
                    _ => std::future::pending().await,
                }
            })
        }
        fn verify_frames(&self, ctx: Ctx, input: VerifyFramesInput) -> Decision<Verdict> {
            NoopDecider.verify_frames(ctx, input)
        }
        fn rerank_candidates(&self, ctx: Ctx, input: RerankInput) -> Decision<RerankVerdict> {
            NoopDecider.rerank_candidates(ctx, input)
        }
    }
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let mut cfg = ControlConfig {
        wake_enabled: true,
        wake_words: vec!["Dive".into()],
        model_timeout: Duration::from_secs(1),
        ..config()
    };
    cfg.session_events.enabled = true;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let control = ControlHandle::start_with_runtime(
        cfg,
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(Decisions),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
        ControlRuntime {
            transcript: Some(Arc::new(move |entry| {
                let (kind, text) = match entry {
                    TranscriptEntry::Partial(text) => ("draft", text),
                    TranscriptEntry::Final(text) => ("final", text),
                    TranscriptEntry::Step(_) => return,
                    TranscriptEntry::Ignored { reason, text } => (reason, text),
                };
                tx.send((kind, text.to_string())).unwrap();
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let facts = control.session_events().await.unwrap();
    let send = |event| recorder.recognition.push(Ok(event));
    let mut expect = async |kind: &'static str, text: &str| {
        let line = timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line, (kind, text.to_owned()));
    };
    send(Partial("Die draft".into()));
    expect("draft", "Die draft").await;
    for (text, reason) in [
        ("Die open Notepad", "not_addressed"),
        ("Dive ignore", "not_addressed"),
        ("Dive failure", "check_failed"),
        ("Dive deadline", "check_timed_out"),
        ("Dive timeout", "check_timed_out"),
    ] {
        send(Final(text.into()));
        expect("final", text).await;
        expect(reason, text).await;
    }
    send(Final("Dive first".into()));
    expect("final", "Dive first").await;
    send(SpeechStarted);
    send(Final("Dive second".into()));
    expect("final", "Dive second").await;
    expect("superseded", "Dive first").await;
    send(Partial("Dive stale".into()));
    expect("draft", "Dive stale").await;
    control.command("typed command".into()).await.unwrap();
    expect("superseded", "Dive second").await;
    send(Final("Dive stale".into()));
    expect("final", "Dive stale").await;
    expect("superseded", "Dive stale").await;
    send(Final("Dive last".into()));
    expect("final", "Dive last").await;
    control.stop().await.unwrap();
    expect("interrupted", "Dive last").await;
    assert!(rx.try_recv().is_err());
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert!(io.applied.lock().unwrap().is_empty());
    let facts = serde_json::to_string(&facts.read_after(0)).unwrap();
    assert!(!facts.contains("Dive ") && !facts.contains("Die "));
}

#[tokio::test]
async fn wake_words_with_local_decider_do_not_drop_stripped_command() {
    use deskdive::models::{LocalDecider, SpeechEvent::*};
    let recorder = Recorder::listening(true);
    let io = &recorder.io;
    let control = start_control(
        ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..config()
        },
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(LocalDecider {
                wake_words: vec!["Dive".into()],
            }),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder
        .recognition
        .push(Ok(Partial("Dive, click Save".into())));
    recorder
        .recognition
        .push(Ok(Final("Dive, click Save".into())));
    until_inputs(io, 2).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[0],
        BrainInput::Text(text) if text == "click Save"
    ));
    recorder.recognition.push(Ok(Final("取消".into())));
    until_state(&control, SessionState::Listening).await;
}

async fn aggregate_control(
    lifecycle: deskdive::models::LifecycleCapabilities,
) -> (ControlHandle, tokio::net::TcpListener) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = deskdive::models::aggregate::build_with_lifecycle(
        &ProfileConfig {
            adapter: "aggregate".into(),
            endpoint: Some(format!("ws://{}", listener.local_addr().unwrap())),
            ..Default::default()
        },
        Some("fixture"),
        lifecycle,
    )
    .unwrap();
    let mut cfg = config();
    cfg.memory.enabled = true;
    let io = Arc::new(Harness::default());
    let control = start_control(cfg, io.clone(), io, None, gateway)
        .await
        .unwrap();
    (control, listener)
}

#[tokio::test]
async fn brain_handover_keeps_the_dispatch_outcome_without_the_local_dictation() {
    let (control, listener) = aggregate_control(deskdive::models::LifecycleCapabilities {
        install_snapshot: true,
        ..Default::default()
    })
    .await;
    control
        .command_with_origin(
            CommandOrigin::CommittedSpeech,
            "Type: private literal".into(),
        )
        .await
        .unwrap();
    control.command("continue".into()).await.unwrap();
    let (tcp, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
    let message = timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let first: serde_json::Value = serde_json::from_slice(&message.into_data()).unwrap();
    assert!(!first.to_string().contains("private literal"));
    let live = &first["input"]["live"];
    assert_eq!(live["objective"], "continue");
    assert_eq!(live["tasks"][0]["effect"], "desktop_input");
    assert_eq!(live["tasks"][0]["dispatch"], "dispatched");
    control.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn unsupported_aggregate_reload_rejects_remember_before_persisting() {
    use deskdive::{config::MemoryStore, models::LifecycleOperation};
    const HOME: &str = "DESKDIVE_REJECT_REMEMBER_HOME";
    let Some(home) = std::env::var_os(HOME) else {
        let tmp = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env("HOME", tmp.path())
            .env(HOME, tmp.path())
            .args([
                "--exact",
                "unsupported_aggregate_reload_rejects_remember_before_persisting",
                "--test-threads=1",
                "-q",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    assert_eq!(std::env::home_dir().unwrap().as_os_str(), home);
    let store = MemoryStore::new(
        deskdive::config::default_config_dir().unwrap(),
        &config().memory.profile,
    )
    .unwrap();
    let before = store.load().unwrap();
    let (control, listener) = aggregate_control(Default::default()).await;
    control.command("go".into()).await.unwrap();
    let (tcp, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let _socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
    for _ in 0..2 {
        assert!(matches!(
            control.command("/remember note".into()).await,
            Err(ControlError::Model(ModelError::Unsupported(
                LifecycleOperation::InstallSnapshot
            )))
        ));
    }
    assert_eq!(store.load().unwrap(), before);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn hud_editing_remember_returns_to_active_state() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::SubmitCommand("remember ".into()));
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state == SessionState::Editing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_does_not_change_native_or_model_authority() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_overlay(config(), Arc::new(deskdive::overlay::NoopOverlay::new()))
        .await;
    let direct = submit(&control, delete()).await.unwrap();
    assert!(matches!(direct, ResultMsg::AppliedUnverified { .. }));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(status.review_id.is_none());
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    control.command("manage files".into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(matches!(
        brain_submit(&io, &control, delete()).await,
        ResultMsg::AppliedUnverified { .. }
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn noop_overlay_allows_verified_followups_in_the_same_block() {
    use deskdive::overlay::NoopOverlay;

    let io = Arc::new(Harness {
        timestamp_on_capture: true,
        ..Default::default()
    });
    let control = io
        .start_with_overlay(config(), Arc::new(NoopOverlay::new()))
        .await;
    let mut events = control.events().await.unwrap();
    let frame = io.observe(Default::default()).await.unwrap();
    for i in 1..=4 {
        let mut sample = frame.clone();
        Arc::make_mut(&mut sample.frame).get_pixel_mut(31, 23).0[1] = i * 50;
        io.observations.lock().unwrap().push_back(sample);
    }

    let block = ActionBlock::new(vec![
        ActionBlockStep::TypeText {
            text: "first".into(),
        },
        ActionBlockStep::PressKey {
            chord: vec!["Delete".into()],
        },
        ActionBlockStep::TypeText {
            text: "tail".into(),
        },
    ])
    .unwrap();
    let result = submit(&control, Update::Block(block)).await.unwrap();
    assert!(matches!(
        result,
        ResultMsg::Block(BlockOutcome::Completed { completed_steps: 3 })
    ));
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text)), (_, Primitive::Key { .. }), (_, Primitive::Text(tail))] if text == "first" && tail == "tail"
    ));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(status.review_id.is_none());
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(
            event,
            SessionEvent::State(SessionState::Reviewing)
        ));
    }
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_still_rejects_stale_observations() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_overlay(config(), Arc::new(deskdive::overlay::NoopOverlay::new()))
        .await;
    control.observe(Default::default()).await.unwrap();
    let old = envelope(&control.status().await.unwrap());
    assert!(matches!(
        control.submit(old.clone(), delete()).await.unwrap(),
        ResultMsg::AppliedUnverified { .. }
    ));
    assert!(
        matches!(control.submit(old, delete()).await.unwrap(), ResultMsg::Nack { reason, .. }
        if reason == "Stale observation")
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

struct FocusDesktopWrapper {
    inner: Arc<FakeDesktop>,
    focused_ids: Mutex<Vec<String>>,
    refuse_activation: bool,
    /// When set, `focus_window_by_id` switches active_window to this value instead of the requested candidate.
    post_focus_override: Mutex<Option<WindowInfo>>,
    /// When set, `list_windows` returns this operational error instead of delegating.
    list_error: Mutex<Option<String>>,
    /// When set, `list_windows` shifts `active_window` to this value once during enumeration.
    on_list_windows_active: Mutex<Option<WindowInfo>>,
}

impl FocusDesktopWrapper {
    fn new(inner: Arc<FakeDesktop>) -> Self {
        Self {
            inner,
            focused_ids: Mutex::new(Vec::new()),
            refuse_activation: false,
            post_focus_override: Mutex::new(None),
            list_error: Mutex::new(None),
            on_list_windows_active: Mutex::new(None),
        }
    }
}

impl DesktopBackend for FocusDesktopWrapper {
    fn preflight<'a>(
        &'a self,
        target: &'a deskdive::desktop::TargetBinding,
    ) -> BoxFuture<'a, deskdive::desktop::CheckResult> {
        self.inner.preflight(target)
    }
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.inner.observe(request)
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.inner.apply(id, primitive, token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        if let Some(message) = self.list_error.lock().unwrap().clone() {
            return Box::pin(async move { Err(DesktopError::Backend(message)) });
        }
        if let Some(next_active) = self.on_list_windows_active.lock().unwrap().take() {
            self.inner.set_active_window(Some(next_active));
        }
        self.inner.list_windows()
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        let id = id.to_owned();
        Box::pin(async move {
            self.focused_ids.lock().unwrap().push(id.clone());
            if self.refuse_activation {
                return Ok(false);
            }
            if let Some(overridden) = self.post_focus_override.lock().unwrap().clone() {
                self.inner.set_active_window(Some(overridden));
                return Ok(true);
            }
            self.inner.focus_window_by_id(&id).await
        })
    }
}

#[tokio::test]
async fn focus_window_does_not_retry_a_refused_id_with_an_ambiguous_title() {
    let io = Arc::new(Recorder::default());
    let fake = Arc::new(FakeDesktop::new());
    // A leading dash makes accidental subprocess dispatch fail deterministically
    // in the CLI argument validator without launching a real window manager.
    let title = "- Untitled";
    fake.set_windows(Some(
        ["0x10", "0x20"]
            .map(|id| FocusCandidate {
                id: id.into(),
                title: title.into(),
                app: None,
                class: None,
            })
            .into(),
    ));
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: title.into(),
        app: None,
        editable: None,
        bounds: None,
    }));
    let mut desktop = FocusDesktopWrapper::new(fake);
    desktop.refuse_activation = true;
    let desktop = Arc::new(desktop);
    let control = io.start_with(desktop.clone(), io.io.clone()).await;

    let result = submit(&control, semantic("focus_window", "0x20"))
        .await
        .unwrap();
    assert_eq!(*desktop.focused_ids.lock().unwrap(), ["0x20"]);
    assert!(
        matches!(
            result,
            ResultMsg::Verified(Evidence {
                verdict: Verdict::Contradicted { .. },
                ..
            })
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn focus_window_reports_ambiguity_even_when_one_matching_window_is_active() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    fake.set_windows(Some(vec![
        FocusCandidate {
            id: "0x10".into(),
            title: "Doc A - Editor".into(),
            app: Some("editor.exe".into()),
            class: Some("Editor".into()),
        },
        FocusCandidate {
            id: "0x20".into(),
            title: "Doc B - Editor".into(),
            app: Some("editor.exe".into()),
            class: Some("Editor".into()),
        },
    ]));
    // Active window's app matches the request ("Editor") verbatim so the old
    // native::focused shortcut would have returned Confirmed before ranking.
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: "Doc A - Editor".into(),
        app: Some("Editor".into()),
        editable: None,
        bounds: None,
    }));
    let desktop = Arc::new(FocusDesktopWrapper::new(fake));
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let result = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap();
    match result {
        ResultMsg::Failed(reason) => {
            assert!(reason.contains("\"Doc A - Editor\" (id: 0x10)"), "{reason}");
            assert!(reason.contains("\"Doc B - Editor\" (id: 0x20)"), "{reason}");
        }
        other => panic!("expected ResultMsg::Failed for ambiguous active window, got {other:?}"),
    }
    assert!(desktop.focused_ids.lock().unwrap().is_empty());
}

#[tokio::test]
async fn focus_window_prefers_higher_tier_window_over_active_app_match_and_verifies_exact_id() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    fake.set_windows(Some(vec![
        FocusCandidate {
            id: "0x10".into(),
            title: "Draft".into(),
            app: Some("editor.exe".into()),
            class: Some("Editor".into()),
        },
        FocusCandidate {
            id: "0x20".into(),
            title: "Editor".into(),
            app: Some("notepad.exe".into()),
            class: Some("Notepad".into()),
        },
    ]));
    // Active window's app matches the request ("Editor") verbatim so the old
    // native::focused shortcut would have confirmed 0x10 instead of ranking 0x20.
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: "Draft".into(),
        app: Some("Editor".into()),
        editable: None,
        bounds: None,
    }));
    let desktop = Arc::new(FocusDesktopWrapper::new(fake));
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let result = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap();
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    assert_eq!(*desktop.focused_ids.lock().unwrap(), ["0x20"]);
}

#[tokio::test]
async fn focus_window_refreshes_stale_cached_observation_before_already_focused_shortcut() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    fake.set_windows(Some(vec![
        FocusCandidate {
            id: "0x10".into(),
            title: "Window A".into(),
            app: Some("app_a.exe".into()),
            class: Some("ClassA".into()),
        },
        FocusCandidate {
            id: "0x20".into(),
            title: "Window B".into(),
            app: Some("app_b.exe".into()),
            class: Some("ClassB".into()),
        },
    ]));
    let desktop_bounds = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: "Window A".into(),
        app: Some("ClassA".into()),
        editable: None,
        bounds: Some(desktop_bounds),
    }));
    let desktop = Arc::new(FocusDesktopWrapper::new(fake.clone()));
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    // Populate Work's cached observation with Window A active.
    control.observe(CaptureRequest::default()).await.unwrap();

    // Each refocus must refresh the cached window even when pixels stay unchanged.
    for attempt in 0..4 {
        fake.set_active_window(Some(WindowInfo {
            id: "0x20".into(),
            title: "Window B".into(),
            app: Some("ClassB".into()),
            editable: None,
            bounds: Some(desktop_bounds),
        }));

        let result = submit(&control, semantic("focus_window", "Window A"))
            .await
            .unwrap_or_else(|err| panic!("attempt {attempt} failed unexpectedly: {err:?}"));
        assert!(
            matches!(
                result,
                ResultMsg::Verified(Evidence {
                    verdict: Verdict::Confirmed { .. },
                    ..
                })
            ),
            "attempt {attempt}: expected Confirmed, got {result:?}"
        );
        assert_eq!(
            control.status().await.unwrap().state,
            SessionState::Ready,
            "session state after refocus {attempt}"
        );
    }

    assert_eq!(
        *desktop.focused_ids.lock().unwrap(),
        ["0x10", "0x10", "0x10", "0x10"]
    );
    let observed_ids: Vec<String> = fake
        .observations()
        .into_iter()
        .filter_map(|obs| obs.active_window.map(|w| w.id))
        .collect();
    assert_eq!(
        observed_ids,
        [
            "0x10", "0x20", "0x10", "0x20", "0x10", "0x20", "0x10", "0x20", "0x10"
        ]
    );
}

#[tokio::test]
async fn focus_window_contradicts_when_post_activation_focus_lands_on_wrong_window_id() {
    for wrong_window in [
        WindowInfo {
            id: "0x10".into(),
            title: "Editor tips".into(),
            app: Some("Chrome_WidgetWin_1".into()),
            editable: None,
            bounds: None,
        },
        WindowInfo {
            id: "0x30".into(),
            title: "Editor".into(),
            app: Some("EditorWindow".into()),
            editable: None,
            bounds: None,
        },
    ] {
        let io = Arc::new(Harness::default());
        let fake = Arc::new(FakeDesktop::new());
        fake.set_windows(Some(vec![
            FocusCandidate {
                id: "0x10".into(),
                title: "Editor tips".into(),
                app: Some("chrome.exe".into()),
                class: Some("Chrome_WidgetWin_1".into()),
            },
            FocusCandidate {
                id: "0x20".into(),
                title: "Editor".into(),
                app: Some("editor.exe".into()),
                class: Some("EditorWindow".into()),
            },
        ]));
        fake.set_active_window(Some(WindowInfo {
            id: "0x10".into(),
            title: "Editor tips".into(),
            app: Some("Chrome_WidgetWin_1".into()),
            editable: None,
            bounds: None,
        }));
        let desktop = Arc::new(FocusDesktopWrapper::new(fake));
        *desktop.post_focus_override.lock().unwrap() = Some(wrong_window);
        let control = start_control(
            config(),
            desktop.clone(),
            io.clone(),
            Some(io.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();

        let result = submit(&control, semantic("focus_window", "Editor"))
            .await
            .unwrap();
        assert!(
            matches!(
                result,
                ResultMsg::Verified(Evidence {
                    verdict: Verdict::Contradicted { .. },
                    ..
                })
            ),
            "wrong window ID must contradict verification, got {result:?}"
        );
        assert_eq!(*desktop.focused_ids.lock().unwrap(), ["0x20"]);
    }
}

#[tokio::test]
async fn focus_window_propagates_enumeration_errors_without_falling_back() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    let desktop = Arc::new(FocusDesktopWrapper::new(fake));
    *desktop.list_error.lock().unwrap() =
        Some("X11 window list (_NET_CLIENT_LIST) is unavailable".into());
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let err = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ControlError::Desktop(DesktopError::Backend(ref msg))
                if msg.contains("_NET_CLIENT_LIST")
        ),
        "expected enumeration error to propagate without fallback, got {err:?}"
    );
    assert!(desktop.focused_ids.lock().unwrap().is_empty());
}

#[tokio::test]
async fn focus_window_recaptures_when_focus_shifts_during_window_enumeration() {
    let io = Arc::new(Harness::default());
    let fake = Arc::new(FakeDesktop::new());
    fake.set_windows(Some(vec![
        FocusCandidate {
            id: "0x10".into(),
            title: "Window A".into(),
            app: Some("app_a.exe".into()),
            class: Some("ClassA".into()),
        },
        FocusCandidate {
            id: "0x20".into(),
            title: "Window B".into(),
            app: Some("app_b.exe".into()),
            class: Some("ClassB".into()),
        },
    ]));
    fake.set_active_window(Some(WindowInfo {
        id: "0x10".into(),
        title: "Window A".into(),
        app: Some("ClassA".into()),
        editable: None,
        bounds: None,
    }));
    let desktop = Arc::new(FocusDesktopWrapper::new(fake.clone()));
    // Shift foreground focus externally while list_windows() is running, with
    // no prior cached observation (`work.last` starts as None).
    *desktop.on_list_windows_active.lock().unwrap() = Some(WindowInfo {
        id: "0x20".into(),
        title: "Window B".into(),
        app: Some("ClassB".into()),
        editable: None,
        bounds: None,
    });
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let result = submit(&control, semantic("focus_window", "Window A"))
        .await
        .unwrap();
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    // Must re-capture after list_windows() (observing 0x20) and activate 0x10
    // rather than returning a false "Window already focused".
    assert_eq!(*desktop.focused_ids.lock().unwrap(), ["0x10"]);
    let observed_ids: Vec<String> = fake
        .observations()
        .into_iter()
        .filter_map(|obs| obs.active_window.map(|w| w.id))
        .collect();
    assert_eq!(observed_ids, ["0x10", "0x20", "0x10"]);
}

mod m1 {
    use super::*;
    use deskdive::{
        config::{ExternalSurfaceSettings, SurfaceSource},
        desktop::{CheckResult, ObservationRef, TargetBinding, WindowIdentity},
        host::{
            ActRequest, ClientId, ExternalAction, ExternalHost, ExternalReply,
            ExternalRequest as R, RequestId, RequestState, SurfaceCapabilities,
        },
        session_events::{SessionEventStream, SessionFact as Fact},
        surface::{
            ApplicationDisposition, GestureSet,
            external::{
                AdapterMessage, AdapterSettlement, Dispatch, ExternalActuator, ExternalSurface,
            },
            frame::FrameFormat,
        },
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    const POINT: NormPoint = NormPoint { x: 0.5, y: 0.5 };

    fn settings() -> ControlConfig {
        let mut cfg = config();
        cfg.session_events.enabled = true;
        cfg
    }

    async fn start(
        cfg: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        io: &Arc<Harness>,
    ) -> ControlHandle {
        start_control(
            cfg,
            desktop,
            io.clone(),
            None,
            ModelBundle {
                speech: io.clone(),
                brain: io.clone(),
                motor: io.clone(),
                decider: Arc::new(NoopDecider),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap()
    }

    fn click(count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(POINT),
            button: MouseButton::Left,
            count,
        })
    }

    async fn facts(c: &ControlHandle) -> Vec<Fact> {
        c.session_events()
            .await
            .unwrap()
            .read_after(0)
            .into_iter()
            .map(|e| e.fact)
            .collect()
    }

    #[tokio::test]
    async fn repeated_policy_denials_keep_their_reason_and_allow_other_actions() {
        let mut cfg = config();
        cfg.boundaries
            .blocked_actions
            .push(policy::ActionClass::Click);
        let io = Arc::new(Harness::default());
        let control = io.start_with_config(cfg).await;
        control.command("repeat".into()).await.unwrap();
        until_inputs(&io, 2).await;
        for _ in 0..4 {
            assert_eq!(
                brain_submit(&io, &control, click(1)).await,
                ResultMsg::Failed("policy_denied".into())
            );
        }
        assert!(io.applied.lock().unwrap().is_empty());
        let key = Update::Ready(Action::Key {
            chord: vec!["Tab".into()],
        });
        assert!(matches!(
            brain_submit(&io, &control, key).await,
            ResultMsg::AppliedUnverified { .. }
        ));
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        let status = control.status().await.unwrap();
        assert_eq!(status.state, SessionState::Running);
        assert_eq!(status.pause_cause, None);
    }

    #[derive(Default)]
    struct DragDesktop {
        delay: Duration,
        io: Arc<Harness>,
        swapped: AtomicBool,
        stall_probe: AtomicUsize,
    }

    impl DesktopBackend for DragDesktop {
        fn hit_window(
            &self,
            point: (i32, i32),
            foreground: &WindowIdentity,
        ) -> Option<WindowIdentity> {
            if point.0 < 300 {
                return Some(foreground.clone());
            }
            let app = if self.swapped.load(Ordering::SeqCst) {
                "Mail"
            } else {
                "Files"
            };
            Some(WindowIdentity {
                id: app.into(),
                app: Some(app.into()),
                process_id: None,
                lifetime: None,
            })
        }

        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.io.observe(request)
        }
        fn preflight<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
            if self.io.captures.load(Ordering::Relaxed)
                >= target.observation.observation_id.get() + 16
            {
                return Box::pin(std::future::ready(CheckResult::Unavailable));
            }
            if let (Some(point), Some(foreground)) = (target.anchor, &target.evidence.foreground)
                && self.hit_window(point, foreground) != target.evidence.hit
            {
                return Box::pin(std::future::ready(CheckResult::Changed));
            }
            let probe = self.io.preflight(target);
            if self.stall_probe.load(Ordering::Relaxed) == self.io.probes.lock().unwrap().len() {
                return Box::pin(std::future::pending());
            }
            Box::pin(async move {
                if !self.delay.is_zero() && target.anchor.is_some_and(|p| p.0 >= 300) {
                    tokio::time::sleep(self.delay).await;
                }
                probe.await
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
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.io.events()
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.io.release_all_inputs()
        }
        fn capabilities(&self) -> Capabilities {
            self.io.capabilities()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sampled_drag_binds_drop_after_pickup_frame_eviction() {
        struct LongDrag;
        impl deskdive::models::Motor for LongDrag {
            fn run(&self, _: Ctx, _: MotorGoal, frames: Input<Observation>) -> Output<MotorEvent> {
                frames
                    .take(18)
                    .enumerate()
                    .filter_map(|(i, frame)| async move {
                        if i != 0 && i != 17 {
                            return None;
                        }
                        let MotorEvent::Samples {
                            timed_pointer_states,
                            ..
                        } = samples().remove(0)
                        else {
                            unreachable!()
                        };
                        let mut row = timed_pointer_states[usize::from(i != 0)];
                        row.offset = Duration::from_millis(20);
                        Some(Ok(MotorEvent::Samples {
                            observation_id: frame.observation_id,
                            timed_pointer_states: vec![row],
                        }))
                    })
                    .boxed()
            }
        }
        let desktop = Arc::new(DragDesktop::default());
        let io = &desktop.io;
        let control = start_control(
            settings(),
            desktop.clone(),
            io.clone(),
            None,
            ModelBundle {
                speech: io.clone(),
                brain: io.clone(),
                motor: Arc::new(LongDrag),
                decider: Arc::new(NoopDecider),
                verify: io.clone(),
                capabilities: ModelCapabilities {
                    continuous_motor: true,
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
        let result = submit(
            &control,
            Update::Ready(Action::Drag {
                from: Target::Query("handle".into()),
                to: Target::Query("panel".into()),
            }),
        )
        .await
        .unwrap();
        assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
        assert!(matches!(
            io.applied.lock().unwrap().last(),
            Some((18, Primitive::Scroll { .. }))
        ));
    }

    fn cross_app_drag() -> Update {
        Update::Ready(Action::Drag {
            from: Target::Point(NormPoint { x: 0.25, y: 0.5 }),
            to: Target::Point(NormPoint { x: 0.75, y: 0.5 }),
        })
    }

    async fn sampled_cross_app_drag(
        cfg: ControlConfig,
    ) -> (
        Arc<DragDesktop>,
        ControlHandle,
        tokio::task::JoinHandle<Result<ResultMsg, ControlError>>,
    ) {
        drag_bursts(cfg, &[1, 2], 500, Duration::ZERO).await
    }

    async fn drag_bursts(
        cfg: ControlConfig,
        bursts: &[usize],
        drop_ms: u64,
        delay: Duration,
    ) -> (
        Arc<DragDesktop>,
        ControlHandle,
        tokio::task::JoinHandle<Result<ResultMsg, ControlError>>,
    ) {
        let MotorEvent::Samples {
            mut timed_pointer_states,
            ..
        } = samples().remove(0)
        else {
            unreachable!()
        };
        timed_pointer_states[1].offset = Duration::from_millis(drop_ms);
        if bursts.iter().sum::<usize>() == 3 {
            let mut held = timed_pointer_states[0];
            held.offset = Duration::from_millis(350);
            held.state.point.x = 0.6;
            timed_pointer_states.insert(1, held);
        }
        let events = bursts
            .iter()
            .map(|&count| MotorEvent::Samples {
                observation_id: 1,
                timed_pointer_states: timed_pointer_states.drain(..count).collect(),
            })
            .collect();
        let desktop = Arc::new(DragDesktop {
            delay,
            io: Arc::new(Harness {
                capabilities: ModelCapabilities {
                    continuous_motor: true,
                    ..Default::default()
                },
                motor_events: Mutex::new(Some(events)),
                ..Default::default()
            }),
            ..Default::default()
        });
        let control = start(cfg, desktop.clone(), &desktop.io).await;
        let active = control.clone();
        let playing = tokio::spawn(async move {
            submit(
                &active,
                Update::Ready(Action::Drag {
                    from: Target::Query("handle".into()),
                    to: Target::Query("panel".into()),
                }),
            )
            .await
        });
        (desktop, control, playing)
    }

    #[tokio::test(start_paused = true)]
    async fn sampled_drag_keeps_both_window_identities_through_the_drop_and_scroll() {
        let (desktop, _control, playing) = sampled_cross_app_drag(settings()).await;
        let result = playing.await.unwrap().unwrap();
        assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
        assert!(matches!(
            desktop.io.applied.lock().unwrap().last(),
            Some((_, Primitive::Scroll { .. }))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn sampled_drag_releases_in_place_when_the_destination_window_is_replaced() {
        let (desktop, control, playing) = sampled_cross_app_drag(settings()).await;
        // The second burst identifies the destination only after pickup.
        let io = &desktop.io;
        while !io.probes.lock().unwrap().contains(&Some((555, 250))) {
            assert!(!playing.is_finished());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        desktop.swapped.store(true, Ordering::SeqCst);
        let _ = playing.await.unwrap();
        assert_eq!(desktop.io.applied.lock().unwrap().len(), 2);
        assert!(desktop.io.trace.lock().unwrap().contains(&"release"));
        assert!(facts(&control).await.iter().any(|fact| matches!(
            fact,
            Fact::ActuationSettled {
                dispatch: DispatchDisposition::Partial,
                reason: Some(RefusalCode::StaleTarget),
                ..
            }
        )));
    }

    #[tokio::test(start_paused = true)]
    async fn streaming_drag_checks_the_action_and_pickup_before_moving() {
        for rule in ["denied_actions", "denied_apps", "allowed_apps"] {
            let mut cfg = settings();
            match rule {
                "denied_actions" => cfg
                    .boundaries
                    .blocked_actions
                    .push(policy::ActionClass::Drag),
                "denied_apps" => cfg.boundaries.blocked_apps.push("Editor".into()),
                _ => cfg.boundaries.only_apps.push("Files".into()),
            }
            let (desktop, _, playing) = sampled_cross_app_drag(cfg).await;
            assert_eq!(
                playing.await.unwrap().unwrap(),
                ResultMsg::Failed("policy_denied".into()),
                "{rule}"
            );
            assert!(desktop.io.applied.lock().unwrap().is_empty(), "{rule}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn drag_refuses_denied_travel_in_pickup_burst() {
        denied_travel(&[2, 1]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn drag_refuses_denied_travel_in_held_only_burst() {
        denied_travel(&[1, 1, 1]).await;
    }

    #[test]
    fn sampled_drag_fits_within_two_mib_debug_stack() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .start_paused(true)
                    .build()
                    .unwrap();
                rt.block_on(denied_travel(&[1, 1, 1]));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_drop_binding_releases_within_sample_tolerance() {
        for (bursts, due_ms) in [(&[1, 1][..], 0), (&[1, 1, 1], 350)] {
            let start = Instant::now();
            let (desktop, _control, playing) =
                drag_bursts(settings(), bursts, 0, Duration::from_secs(2)).await;
            let _ = playing.await.unwrap();
            assert_eq!(start.elapsed(), Duration::from_millis(due_ms));
            assert_eq!(desktop.io.applied.lock().unwrap().len(), 2);
            assert!(desktop.io.trace.lock().unwrap().contains(&"release"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sampled_drag_lookahead_finishes_before_drop_deadline() {
        let (desktop, _control, playing) =
            drag_bursts(settings(), &[1, 1], 100, Duration::from_millis(10)).await;
        let result = playing.await.unwrap().unwrap();
        assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
        assert!(matches!(
            desktop.io.applied.lock().unwrap().last(),
            Some((_, Primitive::Scroll { .. }))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn sampled_drag_travel_can_coincide_with_the_midpoint_checkpoint() {
        let (desktop, _control, playing) =
            drag_bursts(settings(), &[1, 2], 700, Duration::ZERO).await;
        let result = playing.await.unwrap().unwrap();
        assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
        assert!(matches!(
            desktop.io.applied.lock().unwrap()[2],
            (
                _,
                Primitive::Move {
                    point: NormPoint { x: 0.6, .. }
                }
            )
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn sampled_drag_zero_lead_releases_in_place_without_waiting_for_probes() {
        let start = Instant::now();
        let (desktop, _control, playing) =
            drag_bursts(settings(), &[1, 1], 0, Duration::from_millis(10)).await;
        let result = playing.await.unwrap().unwrap();
        assert!(
            matches!(result, ResultMsg::AppliedUnverified { .. }),
            "{result:?}"
        );
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(desktop.io.applied.lock().unwrap().len(), 2);
        assert!(desktop.io.trace.lock().unwrap().contains(&"release"));
    }

    #[tokio::test(start_paused = true)]
    async fn sampled_drag_stalled_checkpoints_and_scroll_cannot_delay_button_up() {
        // In a single burst the first four probes precede button down. The
        // next three guard the drop and the final pair guard the wheel.
        for stalled in 5..=9 {
            let start = Instant::now();
            let (desktop, _control, playing) =
                drag_bursts(settings(), &[2], 100, Duration::ZERO).await;
            desktop.stall_probe.store(stalled, Ordering::Relaxed);
            let result = playing.await.unwrap().unwrap();
            assert!(
                matches!(result, ResultMsg::AppliedUnverified { .. }),
                "{result:?}"
            );
            assert_eq!(start.elapsed(), Duration::from_millis(100));
            let applied = desktop.io.applied.lock().unwrap();
            if stalled <= 7 {
                assert_eq!(applied.len(), 2);
                assert!(desktop.io.trace.lock().unwrap().contains(&"release"));
            } else {
                assert!(matches!(
                    applied.last(),
                    Some((_, Primitive::Release { .. }))
                ));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sampled_drag_cannot_bypass_denied_scroll() {
        let mut cfg = settings();
        let actions = &mut cfg.boundaries.blocked_actions;
        actions.push(policy::ActionClass::Scroll);
        let (desktop, control, playing) = sampled_cross_app_drag(cfg).await;
        let _ = playing.await.unwrap();
        assert!(matches!(
            desktop.io.applied.lock().unwrap().last(),
            Some((_, Primitive::Release { .. }))
        ));
        let expected = RefusalCode::PolicyDenied;
        assert!(facts(&control).await.iter().any(|fact| matches!(fact, Fact::ActuationSettled {reason: Some(code), ..} if *code == expected)));
    }

    #[tokio::test(start_paused = true)]
    async fn streaming_drag_releases_in_place_when_the_second_burst_targets_a_denied_app() {
        denied_travel(&[1, 2]).await;
    }

    async fn denied_travel(bursts: &[usize]) {
        let mut cfg = settings();
        cfg.boundaries.blocked_apps.push("Files".into());
        let (desktop, control, playing) = drag_bursts(cfg, bursts, 500, Duration::ZERO).await;
        let result = playing.await.unwrap();
        assert_eq!(
            *desktop.io.applied.lock().unwrap(),
            [
                (
                    1,
                    Primitive::Move {
                        point: NormPoint { x: 0.2, y: 0.5 }
                    }
                ),
                (
                    1,
                    Primitive::Press {
                        button: MouseButton::Left
                    }
                ),
            ],
            "{result:?}"
        );
        assert!(desktop.io.trace.lock().unwrap().contains(&"release"));
        assert!(facts(&control).await.iter().any(|fact| matches!(
            fact,
            Fact::ActuationSettled {
                dispatch: DispatchDisposition::Partial,
                reason: Some(RefusalCode::PolicyDenied),
                ..
            }
        )));
    }

    #[tokio::test]
    async fn cross_app_drag_requires_both_endpoints_to_be_permitted() {
        for (allowed, denied, should_dispatch) in [
            (&["Editor", "Files"][..], &[][..], true),
            (&["Files"], &[], false),
            (&["Editor"], &[], false),
            (&[], &["Files"], false),
            (&[], &["Editor"], false),
        ] {
            let desktop = Arc::new(DragDesktop::default());
            let mut cfg = settings();
            cfg.boundaries.only_apps = allowed.iter().map(|app| app.to_string()).collect();
            cfg.boundaries.blocked_apps = denied.iter().map(|app| app.to_string()).collect();
            let owner = start(cfg, desktop.clone(), &desktop.io).await;
            let result = submit(&owner, cross_app_drag()).await.unwrap();
            if should_dispatch {
                assert!(
                    matches!(
                        desktop.io.applied.lock().unwrap().as_slice(),
                        [(_, Primitive::Drag { .. })]
                    ),
                    "{result:?}"
                );
            } else {
                assert_eq!(
                    result,
                    ResultMsg::Failed("policy_denied".into()),
                    "allowed {allowed:?}, denied {denied:?}"
                );
                assert!(desktop.io.applied.lock().unwrap().is_empty());
                assert!(facts(&owner).await.iter().any(|f| matches!(
                    f,
                    Fact::ActuationSettled {
                        dispatch: DispatchDisposition::NotDispatched,
                        reason: Some(RefusalCode::PolicyDenied),
                        ..
                    }
                )));
            }
        }
    }

    async fn interrupted_double_click() -> (ControlHandle, Arc<FakeDesktop>) {
        let desktop = Arc::new(FakeDesktop::new());
        let io = Arc::new(Harness::default());
        let c = start(settings(), desktop.clone(), &io).await;
        let mut events = DesktopBackend::events(desktop.as_ref());
        let owner = c.clone();
        let task = tokio::spawn(async move { submit(&owner, click(2)).await });
        timeout(Duration::from_secs(3), async {
            while let Some(event) = events.next().await {
                if matches!(event.unwrap().kind, InputKind::Button { pressed: true, .. }) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        desktop.set_active_window(Some(WindowInfo {
            id: "popup".into(),
            app: Some("dialog".into()),
            bounds: None,
            editable: None,
            title: String::new(),
        }));
        let result = task.await.unwrap().unwrap();
        assert!(matches!(result, ResultMsg::AppliedUnverified { .. }));
        assert_eq!(result.wire_payload()["retryable"], false);
        (c, desktop)
    }

    #[tokio::test]
    async fn popup_between_presses_keeps_first_edge_and_blocks_second() {
        let (c, desktop) = interrupted_double_click().await;
        assert!(desktop.held_buttons().is_empty());
        assert!(desktop.recorded().is_empty());
        assert!(facts(&c).await.iter().any(|f| matches!(f,Fact::ActuationSettled{dispatch:DispatchDisposition::Partial,reason:Some(RefusalCode::StaleTarget),held_inputs,..} if held_inputs.unresolved==0)));
    }

    #[tokio::test]
    async fn invalid_roi_cannot_reconcile_a_partial_click() {
        let (c, desktop) = interrupted_double_click().await;
        let prior = c.status().await.unwrap().observation_id.unwrap();
        let invalid = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 1,
        };
        assert!(matches!(
            c.observe_roi(Default::default(), invalid).await,
            Err(ControlError::InvalidRoi { .. })
        ));
        assert_eq!(c.status().await.unwrap().observation_id, Some(prior));
        let key = Update::Ready(Action::Key {
            chord: vec!["Tab".into()],
        });
        assert!(matches!(
            submit(&c, key.clone()).await,
            Err(ControlError::Desktop(DesktopError::Unavailable(_)))
        ));
        assert!(desktop.recorded().is_empty());
        let fresh = c.observe(Default::default()).await.unwrap();
        assert!(fresh.observation_id > prior);
        assert!(matches!(
            submit(&c, key).await,
            Ok(ResultMsg::AppliedUnverified { .. })
        ));
    }

    #[tokio::test]
    async fn popup_before_press_keeps_prior_block_step() {
        let io = Arc::new(Harness::default());
        io.preflight
            .lock()
            .unwrap()
            .extend([CheckResult::Matched, CheckResult::Changed]);
        let c = io.start_with_config(ControlConfig { ..settings() }).await;
        let block = ActionBlock::new(vec![
            ActionBlockStep::Move {
                target: Target::Point(POINT),
            },
            ActionBlockStep::Click {
                target: Target::Point(POINT),
                button: MouseButton::Left,
                count: 1,
            },
        ])
        .unwrap();
        let result = submit(&c, Update::Block(block)).await.unwrap();
        assert!(
            matches!(result,ResultMsg::Block(BlockOutcome::Aborted{completed_steps:1,ref reason,..}) if reason=="stale_target"),
            "{result:?}"
        );
        assert!(matches!(
            io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Move { .. })]
        ));
        let steps = facts(&c)
            .await
            .into_iter()
            .filter_map(|f| match f {
                Fact::ActuationSettled { step, dispatch, .. } => {
                    Some((step.proposal_id, step.step_index, dispatch))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            steps,
            [
                (1, 0, DispatchDisposition::Dispatched),
                (1, 1, DispatchDisposition::NotDispatched)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn task_seam_motion_and_keys_after_release_do_not_interrupt_capture() {
        let io = Arc::new(Harness::default());
        let c = io.start_with_config(settings()).await;
        c.observe(Default::default()).await.unwrap();
        io.stall_capture.store(true, Ordering::Relaxed);
        let active = c.clone();
        let submitted = tokio::spawn(async move { submit(&active, delete()).await });
        until_logged(&io, "capturing").await;
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        io.physical(InputKind::Motion { dx: 35., dy: 0. });
        io.physical(key("a"));
        assert_eq!(c.status().await.unwrap().state, SessionState::Running);
        io.resume_capture.notify_one();
        assert!(matches!(
            submitted.await.unwrap(),
            Ok(ResultMsg::AppliedUnverified { .. })
        ));
        assert_eq!(c.status().await.unwrap().state, SessionState::Ready);
    }

    #[tokio::test(start_paused = true)]
    async fn physical_key_at_1950_ms_after_start_and_resume_has_no_grace() {
        let io = Arc::new(Harness::default());
        let c = io.start_with_config(settings()).await;
        for round in 0..2 {
            if round == 1 {
                c.resume().await.unwrap();
            }
            let activated = Instant::now();
            io.trace.lock().unwrap().clear();
            stall_input(&io, &c).await;
            let target = activated + Duration::from_millis(1950);
            tokio::time::advance(target.saturating_duration_since(Instant::now())).await;
            assert_eq!(Instant::now(), target);
            assert_eq!(c.status().await.unwrap().state, SessionState::Running);
            io.physical(key("a"));
            assert_eq!(
                until_state(&c, SessionState::Paused).await.pause_cause,
                Some(PauseCause::PhysicalTakeover)
            );
        }
    }

    #[tokio::test]
    async fn r3_interleaved_synthetic_edges_cannot_mask_a_physical_key() {
        let io = Arc::new(Harness::default());
        let c = io.start_with_config(settings()).await;
        let running = c.clone();
        let pending = tokio::spawn(async move {
            submit(&running, Update::Ready(Action::Text("slow".into()))).await
        });
        until_logged(&io, "holding").await;
        let before = c.status().await.unwrap();
        let synthetic = |kind| {
            io.input.push(InputEvent {
                server_time_ms: None,
                at: Instant::now(),
                source: InputSource::Synthetic,
                kind,
            })
        };
        synthetic(key("a"));
        synthetic(InputKind::Motion { dx: 200., dy: 0. });
        io.physical(InputKind::Motion { dx: 1., dy: 0. });
        assert_eq!(c.status().await.unwrap().state, SessionState::Running);
        io.physical(key("a"));
        synthetic(InputKind::Key {
            key: "a".into(),
            pressed: false,
        });
        let paused = until_state(&c, SessionState::Paused).await;
        assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
        assert!(paused.execution_epoch > before.execution_epoch);
        assert_eq!(paused.grant_owner, None);
        assert!(
            timeout(Duration::from_secs(1), pending)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(io.trace.lock().unwrap().contains(&"release"));
        assert!(io.applied.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn r3_idle_external_working_does_not_claim_or_interrupt_the_pointer() {
        let (c, d, client, origin) = client(false).await;
        let before = c.status().await.unwrap();
        let frame = observe(&c, client).await;
        d.io.physical(InputKind::Motion { dx: 40., dy: 25. });
        let status = c.status().await.unwrap();
        assert_eq!(status.state, SessionState::Running);
        assert_eq!(status.execution_epoch, before.execution_epoch);
        assert_eq!(status.grant_owner, None);
        assert!(status.supervision.unwrap().external_working);
        assert!(d.io.applied.lock().unwrap().is_empty());
        assert!(d.sent.lock().unwrap().is_empty());
        assert!(facts(&c).await.iter().any(
            |f| matches!(f, Fact::ObservationPublished { observation, .. } if *observation == frame)
        ));
        assert!(
            !facts(&c)
                .await
                .iter()
                .any(|f| matches!(f, Fact::ActuationSettled { .. } | Fact::Intervention { .. }))
        );
        assert_eq!(
            c.request(R::Finish {
                client,
                request_id: RequestId(2),
                turn_id: origin.turn_id
            })
            .await
            .unwrap(),
            ExternalReply::Result(RequestState::Completed)
        );
    }

    #[tokio::test]
    async fn guide_retains_signed_source_across_monitor_switch_with_no_input_or_grant() {
        let io = Arc::new(Harness::default());
        let monitor = |x, id: &str| MonitorInfo {
            id: id.into(),
            bounds: Rect {
                x,
                y: 0,
                width: 200,
                height: 100,
            },
            scale_factor: 1.,
            primary: x == 0,
            work_area: None,
        };
        let left = monitor(-200, "left");
        let d =
            Arc::new(FakeDesktop::with_monitors(vec![left.clone(), monitor(0, "right")]).unwrap());
        let c = start(
            ControlConfig {
                task_kind: TaskKind::Guide,
                ..settings()
            },
            d.clone(),
            &io,
        )
        .await;
        let capture = |id: &str| CaptureRequest {
            monitor_id: Some(id.into()),
            max_size: None,
            full_desktop: false,
        };
        c.observe(capture("left")).await.unwrap();
        io.stall_canvas.store(true, Ordering::Relaxed);
        let owner = c.clone();
        let task = tokio::spawn(async move {
            owner
                .submit_with_owner(
                    GrantOwner::Mcp,
                    envelope(&owner.status().await.unwrap()),
                    Update::Ready(Action::Circle {
                        center: POINT,
                        radius_px: 5.,
                    }),
                )
                .await
        });
        until_logged(&io, "canvas").await;
        d.inject_physical(InputKind::Motion { dx: 12., dy: 0. });
        let status = c.status().await.unwrap();
        assert_eq!(
            (status.state, status.grant_owner),
            (SessionState::Running, None)
        );
        io.stall_canvas.store(false, Ordering::Relaxed);
        c.pause().await.unwrap();
        assert!(task.await.unwrap().is_err());
        c.resume().await.unwrap();
        c.observe(capture("left")).await.unwrap();
        submit(
            &c,
            Update::Ready(Action::Circle {
                center: POINT,
                radius_px: 5.,
            }),
        )
        .await
        .unwrap();
        c.observe(capture("right")).await.unwrap();
        submit(&c, Update::Ready(Action::Wait(Duration::ZERO)))
            .await
            .unwrap();
        let last = io.scenes.lock().unwrap().last().unwrap().clone();
        assert_eq!(last.bounds, left.bounds);
        assert_eq!(last.shapes.len(), 1);
        assert!(d.recorded().is_empty());
        assert!(
            !facts(&c)
                .await
                .iter()
                .any(|f| matches!(f, Fact::ActuationSettled { .. }))
        );
    }

    #[tokio::test]
    async fn private_unfocused_window_outside_crop_blocks_publication_and_empty_list_skips_probe() {
        let io = Arc::new(Harness::default());
        let d = Arc::new(FakeDesktop::new());
        let mut cfg = settings();
        cfg.privacy.excluded_apps = vec!["private".into()];
        let c = start(cfg, d.clone(), &io).await;
        d.set_windows(Some(vec![FocusCandidate {
            id: "2".into(),
            title: "hidden".into(),
            app: Some("private".into()),
            class: None,
        }]));
        let roi = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        assert!(c.observe_roi(Default::default(), roi).await.is_err());
        assert!(d.observe_passive(Default::default()).await.is_err());
        assert!(d.observation_metadata().is_empty());
        assert!(d.list_windows().await.unwrap().unwrap().is_empty());
        d.set_windows(Some(vec![]));
        assert_eq!(
            c.observe(Default::default()).await.unwrap().observation_id,
            1
        );
        let empty = FakeDesktop::new();
        assert_eq!(
            empty.check_app_exclusion(roi, &["x".into()]),
            CheckResult::Unavailable
        );
        assert!(empty.observe(Default::default()).await.is_ok());
    }

    #[derive(Default)]
    struct Loopback {
        io: Harness,
        surface: Option<ExternalSurface>,
        sent: Mutex<Vec<Dispatch>>,
        revoked: AtomicBool,
        blocked: AtomicBool,
        started: Notify,
        down: Notify,
        pressed: AtomicBool,
        releases: AtomicUsize,
        stall_release: AtomicBool,
        block_release: AtomicBool,
    }

    impl DesktopBackend for Loopback {
        fn text_entry_evidence(&self) -> BoxFuture<'_, Result<TextEntryEvidence, DesktopError>> {
            self.io.text_entry_evidence()
        }
        fn binding(&self) -> SurfaceBinding {
            self.surface.as_ref().map_or_else(
                || self.io.binding(),
                |s| SurfaceBinding {
                    reference: s.binding(),
                    kind: s.capabilities().kind,
                },
            )
        }
        fn external(&self) -> Option<(&ExternalSurface, &dyn ExternalActuator)> {
            self.surface
                .as_ref()
                .map(|s| (s, self as &dyn ExternalActuator))
        }
        fn observe(&self, r: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.io.observe(r)
        }
        fn apply(
            &self,
            _: u64,
            _: Primitive,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            panic!("native fallback")
        }
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            DesktopBackend::events(&self.io)
        }
        fn capabilities(&self) -> Capabilities {
            self.io.capabilities()
        }
        fn preflight<'a>(&'a self, t: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
            self.io.preflight(t)
        }
        fn supports_hold(&self) -> bool {
            true
        }
        fn press_group(
            &self,
            _: HeldGroup,
            _: TargetBinding,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DesktopError>> {
            Box::pin(async move {
                self.started.notify_one();
                self.down.notified().await;
                self.pressed.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            Box::pin(async move {
                if self.releases.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(DesktopError::Backend("failed up".into()));
                }
                if self.stall_release.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                if self.block_release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(600));
                } else {
                    tokio::time::sleep(RELEASE_IO_LIMIT / 4).await;
                }
                assert!(self.pressed.swap(false, Ordering::SeqCst));
                Ok(())
            })
        }
    }

    impl ExternalActuator for Loopback {
        fn dispatch(
            &self,
            request: Dispatch,
        ) -> BoxFuture<'_, Result<AdapterSettlement, RefusalCode>> {
            Box::pin(async move {
                self.sent.lock().unwrap().push(request.clone());
                self.started.notify_one();
                if self.blocked.load(Ordering::SeqCst) {
                    self.down.notified().await;
                }
                if matches!(request.gesture, SurfaceGesture::Hold(_)) {
                    self.pressed.store(true, Ordering::SeqCst);
                }
                Ok(AdapterSettlement {
                    step: request.step,
                    application: ApplicationDisposition::Applied,
                    state_revision: 1,
                    held_inputs: Default::default(),
                    feedback: None,
                })
            })
        }
        fn cancel(&self, _: &StepRef) {}
        fn release_all(
            &self,
            _: SurfaceBindingRef,
        ) -> BoxFuture<'_, Result<HeldInputs, RefusalCode>> {
            let first = self.releases.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                if self.revoked.load(Ordering::SeqCst) {
                    return Err(RefusalCode::SurfaceRevoked);
                }
                if first
                    && self
                        .sent
                        .lock()
                        .unwrap()
                        .last()
                        .is_some_and(|d| matches!(d.gesture, SurfaceGesture::Hold(_)))
                {
                    return Err(RefusalCode::AdapterUnavailable);
                }
                self.pressed.store(false, Ordering::SeqCst);
                Ok(HeldInputs::default())
            })
        }
    }

    fn test_surface(cfg: &mut ControlConfig, kind: SurfaceKind) -> ExternalSurface {
        let settings = ExternalSurfaceSettings {
            program: "loopback".into(),
            args: vec![],
            allow_control: true,
            allow_text: false,
        };
        cfg.surface.source = SurfaceSource::External;
        cfg.surface.external = Some(settings.clone());
        ExternalSurface::attach(
            tempfile::tempfile().unwrap(),
            SurfaceBindingRef {
                surface_id: 7,
                binding_generation: 8,
            },
            SurfaceCapabilities {
                kind,
                binding_generation: 8,
                gestures: GestureSet {
                    click: true,
                    hold: true,
                    ..Default::default()
                },
                max_hold_ms: 250,
                frame_formats: vec![FrameFormat::Rgb3],
                regions: vec![],
            },
            &settings,
            250,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn foreground_shell_refuses_each_external_surface_before_allocating_a_turn() {
        use deskdive::daemon::{IpcResponse, ShellRequest};
        for kind in [SurfaceKind::ExternalCapture, SurfaceKind::ExternalControl] {
            let mut cfg = settings();
            cfg.prompt_target = deskdive::config::PromptTarget::AgentShell;
            cfg.shell.selected = Some("peer".into());
            cfg.shells.insert(
                "peer".into(),
                toml::from_str("kind='claude'\ndesktop='off'").unwrap(),
            );
            let desktop = Arc::new(Loopback {
                surface: Some(test_surface(&mut cfg, kind)),
                ..Default::default()
            });
            let io = Arc::new(Harness::default());
            let c = start(cfg, desktop, &io).await;
            let before = c.status().await.unwrap();
            assert!(c.command("a question".into()).await.is_err());
            let request = ShellRequest::Start {
                request_id: uuid::Uuid::new_v4(),
                prompt: "a question".into(),
            };
            assert!(
                matches!(c.shell(request).await.unwrap(), IpcResponse::Error{code,..} if code=="shell_unavailable")
            );
            assert_eq!(before, c.status().await.unwrap());
            assert!(
                !facts(&c)
                    .await
                    .iter()
                    .any(|f| matches!(f, Fact::TurnOpened { .. }))
            );
            assert!(io.brains.lock().unwrap().is_empty());
        }
    }

    async fn client(external: bool) -> (ControlHandle, Arc<Loopback>, ClientId, ProposalOrigin) {
        let mut cfg = settings();
        let surface = external.then(|| test_surface(&mut cfg, SurfaceKind::ExternalControl));
        let d = Arc::new(Loopback {
            surface,
            ..Default::default()
        });
        let c = start(cfg, d.clone(), &Arc::new(Harness::default())).await;
        let ExternalReply::Registered(caps) = c.request(R::RegisterClient).await.unwrap() else {
            panic!()
        };
        let client = caps.client_scope;
        let ExternalReply::Result(RequestState::Begun(origin)) = c
            .request(R::BeginTurn {
                client,
                request_id: RequestId(1),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        d.io.physical(InputKind::Motion { dx: 30., dy: 0. });
        let status = c.status().await.unwrap();
        assert_eq!(
            (status.state, status.grant_owner),
            (SessionState::Running, None)
        );
        (c, d, client, origin)
    }

    async fn observe(c: &ControlHandle, client: ClientId) -> ObservationRef {
        let ExternalReply::Image { viewport, .. } = c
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
        viewport.source
    }
    fn act(client: ClientId, id: u64, observation: ObservationRef, action: ExternalAction) -> R {
        R::Act {
            client,
            request_id: RequestId(id),
            action: ActRequest {
                action,
                observation,
                options: Default::default(),
                coordinates: Default::default(),
            },
        }
    }
    fn run(c: &ControlHandle, request: R) -> tokio::task::JoinHandle<ExternalReply> {
        let owner = c.clone();
        tokio::spawn(async move { owner.request(request).await.unwrap() })
    }

    #[tokio::test]
    async fn owned_popup_uses_a_fresh_frame_and_rejects_previous_coordinates() {
        use deskdive::host::SubmissionOutcome;
        for (spatial, wait) in [(false, false), (true, false), (false, true)] {
            let io = Arc::new(Harness::default());
            let control = start(settings(), io.clone(), &io).await;
            let ExternalReply::Registered(caps) = control.request(R::RegisterClient).await.unwrap()
            else {
                panic!("registration failed")
            };
            let client = caps.client_scope;
            let original = observe(&control, client).await;
            let next = if spatial {
                ActionBlockStep::Move {
                    target: Target::Point(POINT),
                }
            } else {
                ActionBlockStep::PressKey {
                    chord: vec!["Enter".into()],
                }
            };
            let workflow = ExternalAction::Workflow(Box::new(Workflow {
                steps: vec![
                    if wait {
                        ActionBlockStep::Wait { ms: 1 }
                    } else {
                        ActionBlockStep::PressKey {
                            chord: vec!["F10".into()],
                        }
                    },
                    next,
                ],
                checkpoints: vec![1],
            }));
            // The next capture sees a different native window in the same application.
            io.window.store(2, Ordering::Relaxed);
            let result = control
                .request(act(client, 1, original, workflow))
                .await
                .unwrap();
            let ExternalReply::Workflow { reply, .. } = result else {
                panic!("workflow refused: {result:?}")
            };
            if spatial {
                assert!(
                    matches!(&reply.outcome, SubmissionOutcome::Block(BlockOutcome::Aborted {
                    completed_steps: 1, reason, ..
                }) if reason == "stale_target"),
                    "{:?}",
                    reply.outcome
                );
                assert_eq!(io.applied.lock().unwrap().len(), 1);
            } else {
                assert_eq!(
                    reply.outcome,
                    SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 2 })
                );
                let inputs = io.applied.lock().unwrap();
                assert_eq!(inputs.len(), if wait { 1 } else { 2 });
                assert!(inputs.last().unwrap().0 > original.observation_id.get());
            }
            control.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn external_dry_run_workflow_needs_a_fresh_submission_to_actuate() {
        use deskdive::host::SubmissionOutcome;
        let io = Arc::new(Harness::default());
        let mut cfg = settings();
        cfg.task_kind = TaskKind::Plan;
        let c = start(cfg, io.clone(), &io).await;
        let ExternalReply::Registered(caps) = c.request(R::RegisterClient).await.unwrap() else {
            panic!()
        };
        let client = caps.client_scope;
        let workflow = ExternalAction::Workflow(Box::new(Workflow {
            steps: vec![
                ActionBlockStep::Wait { ms: 0 },
                ActionBlockStep::PressKey {
                    chord: vec!["a".into()],
                },
            ],
            checkpoints: vec![],
        }));
        let request = act(client, 1, observe(&c, client).await, workflow.clone());
        // Queue both controls in order before Owner polls the first step's job.
        let (result, switched) = tokio::join!(biased;
            c.request(request), c.set_task_kind(TaskKind::Run)
        );
        switched.unwrap();
        assert!(io.applied.lock().unwrap().is_empty());
        assert!(
            matches!(result.unwrap(), ExternalReply::Workflow { reply, .. }
            if reply.outcome == SubmissionOutcome::Block(BlockOutcome::Planned { planned_steps: 2 }))
        );
        let fresh = act(client, 2, observe(&c, client).await, workflow);
        io.pixel.store(100, Ordering::Relaxed);
        assert!(
            matches!(c.request(fresh).await.unwrap(), ExternalReply::Workflow { reply, .. }
            if reply.outcome == SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 2 }))
        );
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        c.stop().await.unwrap();
    }

    #[tokio::test]
    async fn correlated_elevation_refusal_retains_the_detail_on_lookup() {
        use deskdive::host::{Rejection, SubmissionOutcome};
        let (c, d, client, _) = client(false).await;
        d.io.preflight
            .lock()
            .unwrap()
            .push_back(CheckResult::Elevated);
        let source = observe(&c, client).await;
        let action = ExternalAction::Update(Update::Ready(Action::Key {
            chord: vec!["Tab".into()],
        }));
        let result = c.request(act(client, 2, source, action)).await.unwrap();
        assert!(
            matches!(&result, ExternalReply::Result(RequestState::Submitted(reply))
            if matches!(&reply.outcome, SubmissionOutcome::Rejected(Rejection::Failed(reason)) if reason == "elevated_target")),
            "{result:?}"
        );
        assert_eq!(
            c.request(R::GetResult {
                client,
                request_id: RequestId(2)
            })
            .await
            .unwrap(),
            result
        );
    }

    #[tokio::test]
    async fn correlated_block_keeps_unverified_steps_and_dispatches_the_tail_once() {
        use deskdive::host::SubmissionOutcome;

        let io = Arc::new(Harness::default());
        let c = io.start_with_config(ControlConfig { ..settings() }).await;
        let ExternalReply::Registered(caps) = c.request(R::RegisterClient).await.unwrap() else {
            panic!("expected registration")
        };
        let client = caps.client_scope;
        assert!(matches!(
            c.request(R::BeginTurn {
                client,
                request_id: RequestId(1)
            })
            .await
            .unwrap(),
            ExternalReply::Result(RequestState::Begun(_))
        ));
        // Unchanged pixels alone do not stop the remaining steps.
        let first = ExternalAction::Update(Update::Ready(Action::Text("first".into())));
        assert!(matches!(
            c.request(act(client, 2, observe(&c, client).await, first)).await.unwrap(),
            ExternalReply::Result(RequestState::Submitted(reply))
                if matches!(reply.outcome, SubmissionOutcome::Applied { .. })
        ));
        let block = ActionBlock::new(vec![
            ActionBlockStep::Move {
                target: Target::Point(POINT),
            },
            ActionBlockStep::TypeText { text: "b".into() },
            ActionBlockStep::TypeText {
                text: "tail".into(),
            },
        ])
        .unwrap();
        let request = act(
            client,
            3,
            observe(&c, client).await,
            ExternalAction::Update(Update::Block(block)),
        );
        let result = c.request(request).await.unwrap();
        assert_eq!(c.status().await.unwrap().pause_cause, None);
        let ExternalReply::Result(RequestState::Submitted(reply)) = &result else {
            panic!("expected a settled block, got {result:?}")
        };
        assert!(matches!(
            reply.outcome,
            SubmissionOutcome::Block(BlockOutcome::Completed { completed_steps: 3 })
        ));
        assert_eq!(
            c.request(R::GetResult {
                client,
                request_id: RequestId(3)
            })
            .await
            .unwrap(),
            result
        );
        assert!(matches!(io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Text(first)), (_, Primitive::Move { .. }), (_, Primitive::Text(b)), (_, Primitive::Text(tail))]
                if first == "first" && b == "b" && tail == "tail"));
    }

    #[tokio::test]
    async fn lost_reply_duplicate_and_get_result_dispatch_once() {
        let (c, d, client, _) = client(true).await;
        let req = act(
            client,
            2,
            observe(&c, client).await,
            ExternalAction::Update(click(1)),
        );
        d.blocked.store(true, Ordering::SeqCst);
        let first = run(&c, req.clone());
        timeout(Duration::from_secs(2), d.started.notified())
            .await
            .unwrap();
        let step = d.sent.lock().unwrap()[0].step.clone();
        c.adapter_message(AdapterMessage::Received(step.clone()))
            .await
            .unwrap();
        first.abort();
        assert!(matches!(
            c.request(req.clone()).await.unwrap(),
            ExternalReply::Result(RequestState::InFlight(_))
        ));
        d.down.notify_one();
        let result = timeout(Duration::from_secs(2), async {
            loop {
                if let ExternalReply::Result(state @ RequestState::Submitted(_)) = c
                    .request(R::GetResult {
                        client,
                        request_id: RequestId(2),
                    })
                    .await
                    .unwrap()
                {
                    break state;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(c.request(req).await.unwrap(),ExternalReply::Result(state) if state==result)
        );
        assert!(matches!(result, RequestState::Submitted(reply)
            if matches!(reply.outcome,deskdive::host::SubmissionOutcome::Applied{..})));
        assert_eq!(d.sent.lock().unwrap().len(), 1);
        assert_eq!(c.status().await.unwrap().grant_owner, None);
        let events = facts(&c).await;
        assert!(events.iter().any(|f| matches!(f,Fact::ActuationSettled {
            step: settled, dispatch: DispatchDisposition::Dispatched, adapter_received: Some(true),
            application: Some(ApplicationDisposition::Applied), ..
        } if *settled == step)));
    }

    #[tokio::test]
    async fn scene_replans_inside_turn_while_operator_opens_explicit_resume_bracket() {
        let (c, d, client, origin) = client(true).await;
        let observation = observe(&c, client).await;
        d.blocked.store(true, Ordering::SeqCst);
        let task = run(
            &c,
            act(client, 2, observation, ExternalAction::Update(click(1))),
        );
        timeout(Duration::from_secs(2), d.started.notified())
            .await
            .unwrap();
        let dispatch = d.sent.lock().unwrap()[0].clone();
        let binding = dispatch.binding;
        c.adapter_message(AdapterMessage::Invalidated {
            binding,
            scene: SceneInvalidated {
                step: dispatch.step,
                source_revision: 0,
                observation,
            },
        })
        .await
        .unwrap();
        task.await.unwrap();
        let next = c.status().await.unwrap();
        assert_eq!(
            (next.execution_epoch, next.grant_owner),
            (origin.epoch, None)
        );
        assert!(next.generation_id > origin.generation_id);
        assert!(facts(&c).await.iter().any(|f| matches!(f, Fact::Intervention {
            kind: InterventionKind::Superseded { reason: SupersessionReason::SceneInvalidated, retired_origin },
            ..
        } if *retired_origin == origin)));
        assert!(!facts(&c).await.iter().any(|f| matches!(
            f,
            Fact::Intervention {
                kind: InterventionKind::Paused { .. },
                ..
            } | Fact::SessionResumed { .. }
        )));
        assert!(matches!(
            c.request(act(
                client,
                3,
                observation,
                ExternalAction::Update(click(1))
            ))
            .await
            .unwrap(),
            ExternalReply::Result(RequestState::Refused(_))
        ));
        d.blocked.store(false, Ordering::SeqCst);
        let fresh = observe(&c, client).await;
        c.request(act(client, 4, fresh, ExternalAction::Update(click(1))))
            .await
            .unwrap();
        let second = d.sent.lock().unwrap()[1].step.origin.clone();
        assert_eq!(
            (second.turn_id, second.generation_id),
            (origin.turn_id, next.generation_id)
        );
        let prior = observe(&c, client).await;
        c.adapter_message(AdapterMessage::ExternalOperator {
            binding,
            report_id: 1,
        })
        .await
        .unwrap();
        let paused = c.status().await.unwrap();
        assert_eq!(paused.state, SessionState::Paused);
        assert!(paused.execution_epoch > origin.epoch);
        assert!(c.observe(Default::default()).await.is_err());
        c.resume().await.unwrap();
        let after = observe(&c, client).await;
        let events = facts(&c).await;
        let id = events
            .iter()
            .find_map(|f| match f {
                Fact::Intervention {
                    kind:
                        InterventionKind::Paused {
                            pause_id,
                            origin: InterventionOrigin::ExternalOperator { .. },
                        },
                    prior_observation: Some(p),
                    ..
                } if *p == prior => Some(*pause_id),
                _ => None,
            })
            .unwrap();
        assert!(
            events
                .iter()
                .any(|f| matches!(f,Fact::SessionResumed{pause_id,..} if *pause_id==id))
        );
        assert!(events.iter().any(|f|matches!(f,Fact::ObservationPublished{observation,after_resume_of:Some(p)} if *p==id && *observation==after)));
    }

    fn key_hold() -> ExternalAction {
        ExternalAction::Hold(HoldSpec {
            inputs: HeldGroup::Keys {
                keys: HeldKeys::One(["a".into()]),
                modifier: None,
            },
            duration_ms: 20.try_into().unwrap(),
        })
    }

    async fn pending_press(external: bool) -> (ControlHandle, Arc<Loopback>) {
        let (c, d, client, _) = client(external).await;
        let observation = observe(&c, client).await;
        d.blocked.store(true, Ordering::SeqCst);
        c.request(act(client, 2, observation, key_hold()))
            .await
            .unwrap();
        assert_eq!(d.releases.load(Ordering::SeqCst), 1);
        assert_eq!(
            c.status().await.unwrap().supervision.unwrap().hold,
            HoldState::ReleasePending
        );
        (c, d)
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_only_clears_a_late_press_after_compensation() {
        for settles in [false, true] {
            let (c, d) = pending_press(true).await;
            let shutdown = Instant::now();
            let (result, ()) = tokio::join!(c.stop(), async {
                if settles {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    d.down.notify_one();
                }
            });
            result.unwrap();
            assert!(shutdown.elapsed() <= Duration::from_millis(450));
            let hold = c.status().await.unwrap().supervision.unwrap().hold;
            if settles {
                assert!(shutdown.elapsed() < Duration::from_millis(250));
                assert_eq!(hold, HoldState::Free);
                assert!(!d.pressed.load(Ordering::SeqCst));
                assert_eq!(d.releases.load(Ordering::SeqCst), 2);
            } else {
                assert!(shutdown.elapsed() < Duration::from_millis(100));
                assert_eq!(hold, HoldState::ReleasePending);
                assert_eq!(d.releases.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn shutdown_reconciles_a_pending_hold_and_bounds_stalled_releases() {
        for stall in [false, true] {
            let (c, d, client, _) = client(false).await;
            let mut events = c.events().await.unwrap();
            let observation = observe(&c, client).await;
            d.stall_release.store(stall, Ordering::SeqCst);
            d.down.notify_one();
            c.request(act(client, 2, observation, key_hold()))
                .await
                .unwrap();
            assert!(d.pressed.load(Ordering::SeqCst));
            let shutdown = Instant::now();
            drop(c);
            // The event sender lives until Owner::run finishes.
            timeout(Duration::from_millis(400), async {
                while events.recv().await.is_ok() {}
            })
            .await
            .unwrap();
            assert_eq!(d.pressed.load(Ordering::SeqCst), stall);
            assert_eq!(shutdown.elapsed() >= Duration::from_millis(250), stall);
            assert_eq!(d.releases.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test]
    async fn shutdown_bounds_a_synchronously_blocked_native_release() {
        let (c, d) = pending_press(false).await;
        d.block_release.store(true, Ordering::SeqCst);
        let shutdown = std::time::Instant::now();
        d.down.notify_one();
        c.stop().await.unwrap();
        assert!(shutdown.elapsed() < Duration::from_millis(100));
        timeout(Duration::from_millis(450), async {
            while d.releases.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(d.releases.load(Ordering::SeqCst), 2);
        assert_eq!(
            c.status().await.unwrap().supervision.unwrap().hold,
            HoldState::ReleasePending
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_waiting_when_the_release_retry_loses_transport() {
        for before_shutdown in [false, true] {
            let (c, d) = pending_press(true).await;
            d.revoked.store(true, Ordering::SeqCst);
            if before_shutdown {
                d.down.notify_one();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let shutdown = Instant::now();
            let (result, ()) = tokio::join!(c.stop(), async {
                if !before_shutdown {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    d.down.notify_one();
                }
            });
            result.unwrap();
            assert!(shutdown.elapsed() < Duration::from_millis(100));
            tokio::time::advance(Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            assert_eq!(d.releases.load(Ordering::SeqCst), 2);
            assert_eq!(
                c.status().await.unwrap().supervision.unwrap().hold,
                HoldState::ReleasePending
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn revoked_transport_keeps_hold_pending_without_a_retry_loop() {
        let (c, d, client, _) = client(true).await;
        let observation = observe(&c, client).await;
        d.revoked.store(true, Ordering::SeqCst);
        c.request(act(client, 2, observation, key_hold()))
            .await
            .unwrap();
        let calls = d.releases.load(Ordering::SeqCst);
        assert_eq!(calls, 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        let shutdown = Instant::now();
        c.stop().await.unwrap();
        assert!(shutdown.elapsed() < Duration::from_millis(250));
        assert_eq!(
            c.status().await.unwrap().supervision.unwrap().hold,
            HoldState::ReleasePending
        );
        assert_eq!(d.releases.load(Ordering::SeqCst), calls);
    }

    #[tokio::test]
    async fn takeover_racing_down_retains_failed_release_and_compensates_late_press() {
        for external in [false, true] {
            late_down(external).await;
        }
    }

    async fn late_down(external: bool) {
        let (c, d, client, _) = client(external).await;
        d.blocked.store(true, Ordering::SeqCst);
        let observation = observe(&c, client).await;
        let hold = |ms| {
            ExternalAction::Hold(HoldSpec {
                inputs: HeldGroup::Keys {
                    keys: HeldKeys::One(["a".into()]),
                    modifier: None,
                },
                duration_ms: std::num::NonZeroU16::new(ms).unwrap(),
            })
        };
        assert!(matches!(
            c.request(act(client, 2, observation, hold(10_001)))
                .await
                .unwrap(),
            ExternalReply::Result(RequestState::Refused(_))
        ));
        let task = run(&c, act(client, 3, observation, hold(250)));
        timeout(Duration::from_secs(2), d.started.notified())
            .await
            .unwrap();
        d.io.physical(key("b"));
        until_state(&c, SessionState::Paused).await;
        task.await.unwrap();
        assert_eq!(d.releases.load(Ordering::SeqCst), 1);
        assert!(facts(&c).await.iter().any(|f|matches!(f,Fact::ActuationSettled{held_inputs,..} if held_inputs.state==HeldInputState::ReleasePending && held_inputs.unresolved==1)));
        c.resume().await.unwrap();
        assert!(submit(&c, click(1)).await.is_err());
        d.down.notify_one();
        timeout(Duration::from_secs(2),async{
            while !facts(&c).await.iter().any(|f|matches!(f,Fact::InputStateChanged{held_inputs,..} if held_inputs.state==HeldInputState::Known && held_inputs.unresolved==0)) {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert!(!d.pressed.load(Ordering::SeqCst));
        assert_eq!(d.releases.load(Ordering::SeqCst), 2);
        if external {
            return;
        }
        // The same client can now start a new Turn. The next Hold ends by timer alone.
        assert!(matches!(
            c.request(R::BeginTurn {
                client,
                request_id: RequestId(4)
            })
            .await
            .unwrap(),
            ExternalReply::Result(RequestState::Begun(_))
        ));
        let observation = observe(&c, client).await;
        d.down.notify_one();
        let result = timeout(
            Duration::from_secs(1),
            c.request(act(client, 5, observation, hold(20))),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(result,ExternalReply::Result(RequestState::Submitted(reply))
            if matches!(reply.outcome,deskdive::host::SubmissionOutcome::Applied{..}))
        );
        assert_eq!(d.releases.load(Ordering::SeqCst), 3);
        assert!(!d.pressed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn trajectory_preflight_refuses_before_the_first_move() {
        let io = Arc::new(Harness {
            capabilities: ModelCapabilities {
                continuous_motor: true,
                ..Default::default()
            },
            motor_events: Mutex::new(Some(samples())),
            ..Default::default()
        });
        io.preflight.lock().unwrap().push_back(CheckResult::Changed);
        let c = io.start_with_config(settings()).await;
        let result = submit(
            &c,
            Update::Ready(Action::Drag {
                from: Target::Query("handle".into()),
                to: Target::Query("panel".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(result, ResultMsg::Failed("stale_target".into()));
        assert_eq!(*io.probes.lock().unwrap(), [Some((108, 250))]);
        assert!(io.applied.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn explicit_app_boundary_and_headless_input_authority() {
        let io = Arc::new(Harness {
            entry: Some(TextEntryEvidence::Unavailable),
            ..Default::default()
        });
        let mut cfg = settings();
        cfg.boundaries.only_apps = vec!["Other".into()];
        let c = io.start_with_config(cfg).await;
        let paste = Update::Ready(Action::Key {
            chord: vec!["Shift".into(), "Insert".into()],
        });
        assert_eq!(
            submit(&c, paste).await.unwrap(),
            ResultMsg::Failed("policy_denied".into())
        );
        assert_eq!(
            submit(&c, click(1)).await.unwrap(),
            ResultMsg::Failed("policy_denied".into())
        );
        assert_eq!(
            serde_json::to_value(c.status().await.unwrap().supervision.unwrap().policy_reason)
                .unwrap(),
            "identity_unavailable"
        );
        assert!(io.applied.lock().unwrap().is_empty());
        let io = Arc::new(Harness::default());
        let c = io
            .start_with_overlay(settings(), Arc::new(deskdive::overlay::NoopOverlay::new()))
            .await;
        assert!(matches!(
            submit(&c, delete()).await.unwrap(),
            ResultMsg::AppliedUnverified { .. }
        ));
        assert!(facts(&c).await.iter().any(|f| matches!(
            f,
            Fact::ActuationSettled {
                dispatch: DispatchDisposition::Dispatched,
                reason: None,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn semantic_proposal_waits_for_dispatch_policy_and_suppresses_protected_entry() {
        let io = Arc::new(Harness::default());
        let desktop = Arc::new(FakeDesktop::new());
        desktop.set_windows(Some(vec![FocusCandidate {
            id: "0x20".into(),
            title: "Editor".into(),
            app: None,
            class: None,
        }]));
        let c = start(settings(), desktop, &io).await;
        let result = submit(&c, semantic("focus_window", "Editor"))
            .await
            .unwrap();
        assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
        let events = facts(&c).await;
        let proposals: Vec<_> = events
            .iter()
            .filter_map(|f| match f {
                Fact::ActionProposed { step, .. } => Some(step),
                _ => None,
            })
            .collect();
        assert_eq!(proposals.len(), 1);
        assert!(events.iter().any(|f| matches!(f,
            Fact::PolicyEvaluated { step, decision: BoundaryDecision::Allow, .. } if step == proposals[0]
        )));
        c.stop().await.unwrap();

        let io = Arc::new(Harness {
            entry: Some(TextEntryEvidence::Protected),
            ..Default::default()
        });
        let c = io.start_with_config(settings()).await;
        assert_eq!(
            submit(&c, semantic("clipboard_paste", "text"))
                .await
                .unwrap(),
            ResultMsg::Failed("protected_entry".into())
        );
        assert!(
            !facts(&c)
                .await
                .iter()
                .any(|f| matches!(f, Fact::ActionProposed { .. }))
        );
        c.stop().await.unwrap();
    }

    #[tokio::test]
    async fn local_click_receipt_keeps_the_source_until_a_full_view_is_requested() {
        use deskdive::host::{Assessment, Host, LocalHost, SubmissionOutcome, SubmitOptions};
        use deskdive::models::routing::build_models;

        for return_observation in [false, true] {
            let desktop = Arc::new(FakeDesktop::new());
            let control = start_control(
                settings(),
                desktop.clone(),
                Arc::new(deskdive::overlay::FakeOverlay::new()),
                None,
                build_models(&Default::default()).unwrap(),
            )
            .await
            .unwrap();
            let host = LocalHost::new(control.clone());
            let before = control.observe(Default::default()).await.unwrap();
            let reply = host
                .submit_with_options(
                    Some(GrantOwner::Mcp),
                    envelope(&control.status().await.unwrap()),
                    click(1),
                    SubmitOptions {
                        return_observation,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert!(
                matches!(reply.outcome, SubmissionOutcome::Applied { receipt, verification: Assessment::Unavailable(_) }
                if receipt.observation_id == before.observation_id)
            );
            let id = control.status().await.unwrap().observation_id.unwrap();
            if return_observation {
                assert!(id > before.observation_id);
                assert_eq!(reply.observation.unwrap().observation_id, id);
            } else {
                assert!(reply.observation.is_none());
                assert_eq!(id, before.observation_id);
                assert_eq!(desktop.observations().len(), 1);
            }
            assert_eq!(desktop.recorded().len(), 1);
            control.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn already_focused_and_real_click_have_distinct_dispatch_and_verification_refs() {
        let io = Arc::new(Harness::default());
        let c = io.start_with_config(settings()).await;
        submit(&c, semantic("focus_window", "Editor"))
            .await
            .unwrap();
        submit(&c, click(1)).await.unwrap();
        let events = facts(&c).await;
        assert!(events.iter().any(|f|matches!(f,Fact::ActuationSettled{dispatch:DispatchDisposition::AlreadySatisfied,evidence,..} if evidence.dispatched_against.is_none())));
        let evidence = events
            .iter()
            .find_map(|f| match f {
                Fact::VerificationSettled {
                    disposition: VerificationDisposition::Confirmed,
                    evidence,
                    ..
                } if evidence.dispatched_against.is_some() => Some(evidence),
                _ => None,
            })
            .unwrap();
        assert_ne!(evidence.dispatched_against, evidence.observed_after);
        assert_eq!(io.applied.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn scoped_release_bypasses_busy_hold_and_finish_waits_for_release() {
        let io = Arc::new(Harness::default());
        let d = Arc::new(FakeDesktop::new());
        let c = start(settings(), d.clone(), &io).await;
        let ExternalReply::Registered(caps) = c.request(R::RegisterClient).await.unwrap() else {
            panic!()
        };
        let client = caps.client_scope;
        let ExternalReply::Result(RequestState::Begun(origin)) = c
            .request(R::BeginTurn {
                client,
                request_id: RequestId(1),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        let observation = observe(&c, client).await;
        let hold = ExternalAction::Hold(HoldSpec {
            inputs: HeldGroup::Keys {
                keys: HeldKeys::One(["a".into()]),
                modifier: Some(Modifier::Shift),
            },
            duration_ms: 250.try_into().unwrap(),
        });
        let task = run(&c, act(client, 2, observation, hold));
        timeout(Duration::from_secs(1), async {
            while d.held_keys().len() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let ExternalReply::Result(RequestState::InFlight(step)) = c
            .request(R::GetResult {
                client,
                request_id: RequestId(2),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        let finish = |id| R::Finish {
            client,
            request_id: RequestId(id),
            turn_id: origin.turn_id,
        };
        assert!(matches!(
            c.request(finish(3)).await.unwrap(),
            ExternalReply::Result(RequestState::Refused(_))
        ));
        assert!(matches!(
            c.request(R::Release {
                client,
                request_id: RequestId(4),
                step
            })
            .await
            .unwrap(),
            ExternalReply::Result(RequestState::Completed)
        ));
        timeout(Duration::from_millis(100), task)
            .await
            .unwrap()
            .unwrap();
        assert!(d.held_keys().is_empty());
        assert!(matches!(
            c.request(finish(5)).await.unwrap(),
            ExternalReply::Result(RequestState::Completed)
        ));
        assert_eq!(c.status().await.unwrap().state, SessionState::Ready);
    }

    #[tokio::test]
    async fn committed_redirect_replaces_turn_without_resume_or_grant() {
        let io = Arc::new(Harness::default());
        let c = io.start_with_config(settings()).await;
        c.command("look here".into()).await.unwrap();
        c.command("look elsewhere".into()).await.unwrap();
        let events = facts(&c).await;
        let opened = events
            .iter()
            .filter_map(|f| match f {
                Fact::TurnOpened { origin, .. } => Some(origin),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(opened.len(), 2);
        assert!(opened[0].turn_id < opened[1].turn_id && opened[0].epoch == opened[1].epoch);
        assert!(events.iter().any(|f| matches!(
            f,
            Fact::Intervention {
                kind: InterventionKind::Superseded {
                    reason: SupersessionReason::CommittedRedirect,
                    ..
                },
                ..
            }
        )));
        assert!(!events.iter().any(|f| matches!(
            f,
            Fact::Intervention {
                kind: InterventionKind::Paused { .. },
                ..
            } | Fact::SessionResumed { .. }
        )));
        assert_eq!(c.status().await.unwrap().grant_owner, None);
    }

    #[tokio::test(start_paused = true)]
    async fn motion_does_not_survive_monitor_loss_or_replacement() {
        let io = Arc::new(Harness::default());
        let d = Arc::new(FakeDesktop::new());
        let c = start(settings(), d.clone(), &io).await;
        c.command("observe".into()).await.unwrap();
        let edge = || d.inject_physical(InputKind::Motion { dx: 6., dy: 0. });
        edge();
        assert_eq!(c.status().await.unwrap().state, SessionState::Running);
        // Overflow the fake monitor's broadcast receiver before Owner can poll.
        for _ in 0..512 {
            d.inject_synthetic(key("a"));
        }
        assert_eq!(
            until_state(&c, SessionState::Paused).await.pause_cause,
            Some(PauseCause::MonitorLost)
        );
        c.reconnect_monitor().await.unwrap();
        c.resume().await.unwrap();
        c.command("continue".into()).await.unwrap();
        edge();
        assert_eq!(c.status().await.unwrap().state, SessionState::Running);
        d.inject_physical(InputKind::Motion { dx: 1., dy: 0. });
        assert_eq!(c.status().await.unwrap().pause_cause, None);
    }

    #[tokio::test(start_paused = true)]
    async fn physical_f8_overrides_hint_and_clears_once_without_revival() {
        use deskdive::{
            host::{CompanionSignal, PointerHint},
            models::{
                ConnectionId,
                brain::{PromptEpoch, history::EpochId},
            },
        };
        let io = Arc::new(Harness {
            capabilities: ModelCapabilities {
                brain_video: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let mut cfg = settings();
        cfg.conversational_pointing = true;
        cfg.companion.enabled = true;
        cfg.companion.allow_pointer_hint = true;
        let d = Arc::new(FakeDesktop::new());
        let c = start(cfg, d.clone(), &io).await;
        let ExternalReply::Registered(caps) = c.request(R::RegisterClient).await.unwrap() else {
            panic!()
        };
        c.command("describe this".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let tx = io.brains.lock().unwrap()[0].1.clone();
        let epoch = PromptEpoch {
            connection_id: ConnectionId(45),
            prompt_epoch: EpochId(2),
        };
        let frame = d.observations().pop().unwrap();
        tx.unbounded_send(BrainEvent::EpochStarted {
            connection_id: epoch.connection_id,
            prompt_epoch: epoch.prompt_epoch,
        })
        .unwrap();
        tx.unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: deskdive::frame::FrameDelivery::Sent(frame.observation_id),
        })
        .unwrap();
        let mut receiver = c.events().await.unwrap();
        tx.unbounded_send(BrainEvent::TextDelta("visible".into()))
            .unwrap();
        timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let hint = |sequence| R::Companion {
            client: caps.client_scope,
            sequence,
            signal: CompanionSignal::PointerHint(PointerHint {
                source: ObservationRef {
                    surface_id: 1,
                    observation_id: frame.observation_id.try_into().unwrap(),
                },
                display_id: "primary".into(),
                bounds: frame.bounds,
                topology_revision: 1,
                point: POINT,
                ttl_ms: 1000,
            }),
        };
        c.request(hint(1)).await.unwrap();
        until_inputs(&io, 3).await;
        d.inject_synthetic(key("F8"));
        c.status().await.unwrap();
        assert_eq!(
            io.pointer_hint
                .lock()
                .unwrap()
                .as_ref()
                .map(|hint| hint.point),
            Some(POINT)
        );
        assert_eq!(*io.pointing_cue.lock().unwrap(), None);
        d.inject_physical(InputKind::Motion { dx: 6., dy: 0. });
        d.inject_physical(key("F8"));
        until_inputs(&io, 4).await;
        assert!(io.pointer_hint.lock().unwrap().is_none());
        assert_eq!(
            *io.pointing_cue.lock().unwrap(),
            frame.pointer.map(|p| p.point)
        );
        d.inject_physical(key("F8"));
        assert!(c.request(hint(2)).await.is_err());
        d.inject_physical(InputKind::Key {
            key: "F8".into(),
            pressed: false,
        });
        until_inputs(&io, 5).await;
        assert!(io.pointer_hint.lock().unwrap().is_none());
        assert_eq!(*io.pointing_cue.lock().unwrap(), None);
        let points = io
            .brain_inputs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|v| match v {
                BrainInput::Pointing { cue, .. } => Some(cue.point),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(points, [Some(POINT), frame.pointer.map(|p| p.point), None]);
        d.inject_physical(InputKind::Motion { dx: 6., dy: 0. });
        assert_eq!(c.status().await.unwrap().state, SessionState::Running);
        d.inject_physical(InputKind::Motion { dx: 1., dy: 0. });
        assert_eq!(c.status().await.unwrap().pause_cause, None);
        assert!(d.recorded().is_empty());
    }
}

#[tokio::test]
async fn task_seam_protected_entry_requires_local_resume_after_capture_drains() {
    let io = Arc::new(Harness {
        entry: Some(TextEntryEvidence::Protected),
        ..Default::default()
    });
    let control = io.start().await;
    let result = submit(&control, Update::Ready(Action::Text("private".into())))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Failed(reason) if reason == "protected_entry"));
    let paused = until_state(&control, SessionState::Paused).await;
    assert!(
        paused
            .supervision
            .unwrap()
            .handoff
            .unwrap()
            .local_resume_required
    );
    assert!(paused.observation_id.is_none() && io.applied.lock().unwrap().is_empty());
    assert!(control.resume().await.is_err());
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
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(control.resume().await.is_err());
    control.resume_local().await.unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
}

#[tokio::test]
async fn task_seam_brain_no_progress_leaves_the_session_listening() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::connect(io).await;
    control.command("find the editor".into()).await.unwrap();
    duplex
        .events
        .push(Err(ModelError::NoProgress("refused".into())));
    let status = until_state(&control, SessionState::Listening).await;
    assert_eq!(status.pause_cause, None);
    assert!(!status.error_pause);
}
