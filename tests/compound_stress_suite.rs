//! Exercise real Owner, IPC, MCP, inference, logging and daemon boundaries.
//! The desktop and the event clock are synthetic except in the X11 kill queue.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "fixtures/fault/mod.rs"]
mod fault;
#[path = "fixtures/surface/mod.rs"]
pub mod fixtures;
#[path = "models_motor_fixtures.rs"]
pub mod grounding;
#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    control::{ControlHandle, PauseCause, SessionState},
    desktop::{InputEvent, InputKind, InputSource},
};
use std::{
    sync::Arc,
    time::{Duration, Instant as Wall},
};
use support::Harness;
use tokio::time::Instant;

fn motion(io: &Harness, at: Instant, server_time_ms: Option<u32>, dx: f64) {
    io.input.push(InputEvent {
        at,
        server_time_ms,
        source: InputSource::Physical,
        kind: InputKind::Motion { dx, dy: 0. },
    });
}

async fn actuating() -> (Arc<Harness>, ControlHandle) {
    let io = Arc::new(Harness::default());
    let owner = io.start().await;
    let active = owner.clone();
    let source = support::envelope(&owner.status().await.unwrap());
    tokio::spawn(async move {
        use deskdive::control::{Action, Update};
        active
            .submit(source, Update::Ready(Action::Text("slow".into())))
            .await
    });
    fixtures::until(|| io.trace.lock().unwrap().contains(&"holding")).await;
    (io, owner)
}

#[tokio::test(start_paused = true)]
async fn slow_motion_259b() {
    // Sample at the end of each period. Measure physical onset and threshold
    // on the event clock, and threshold -> settled Owner on the wall clock.
    let base = Instant::now();
    for speed in [45_u64, 50, 55, 89] {
        for khz in [1, 2, 4, 8] {
            let (io, owner) = actuating().await;
            let onset = Instant::now();
            let hz = khz * 1000;
            let period = Duration::from_micros(1_000_000 / hz);
            let expected = 6 * hz / speed + 1;
            let mut crossed = None;
            for index in 1..=expected {
                tokio::time::advance(period).await;
                let start = Wall::now();
                // Derive deltas from absolute positions so the 50 units/s
                // samples land exactly on six, without accumulated input drift.
                let x = |i| (speed * i) as f64 / hz as f64;
                motion(&io, Instant::now(), None, x(index) - x(index - 1));
                let state = owner.status().await.unwrap();
                if state.state == SessionState::Paused {
                    let release = start.elapsed();
                    assert_eq!(state.pause_cause, Some(PauseCause::PhysicalTakeover));
                    assert!(io.trace.lock().unwrap().contains(&"release"));
                    assert!(release <= Duration::from_millis(100));
                    crossed = Some(index);
                    println!(
                        "259b speed={speed} hz={hz} onset_us={} event={index} crossing_us={} relinquish_us={}",
                        (onset - base).as_micros(),
                        (Instant::now() - onset).as_micros(),
                        release.as_micros()
                    );
                    break;
                }
                assert_eq!(state.state, SessionState::Running);
            }
            assert_eq!(crossed, Some(expected), "{speed} units/s at {hz} Hz");
            owner.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn jitter_opposition_expiry_wrap_and_backlog() {
    let (io, owner) = actuating().await;
    let base = Instant::now();
    for i in 1..=1500 {
        motion(
            &io,
            base + Duration::from_millis(i),
            None,
            if i % 2 == 0 { -1. } else { 1. },
        );
    }
    // A stalled single-thread executor has not consumed any of the queue.
    tokio::time::advance(Duration::from_millis(1500)).await;
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    for dx in [6., -6., 6.] {
        io.physical(InputKind::Motion { dx, dy: 0. });
        assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    }
    // Net displacement -1, but the individual step is outside the deadband.
    io.physical(InputKind::Motion { dx: -7., dy: 0. });
    assert_eq!(
        owner.status().await.unwrap().pause_cause,
        Some(PauseCause::PhysicalTakeover)
    );
    owner.stop().await.unwrap();

    for (us, server, crosses) in [
        ([0, 125_500, 249_999], [None; 3], true),
        ([0, 125_500, 250_000], [None; 3], false),
        ([0, 0, 0], [Some(u32::MAX - 10), Some(5), Some(8)], true),
        ([0, 0, 0], [Some(u32::MAX - 10), Some(5), Some(239)], false),
    ] {
        let (io, owner) = actuating().await;
        let start = Instant::now();
        for ((offset, t), dx) in us.into_iter().zip(server).zip([3., 3., 1.]) {
            motion(&io, start + Duration::from_micros(offset), t, dx);
        }
        tokio::time::advance(Duration::from_millis(500)).await;
        let status = owner.status().await.unwrap();
        assert_eq!(
            status.state,
            if crosses {
                SessionState::Paused
            } else {
                SessionState::Running
            },
            "{us:?} {server:?}"
        );
        owner.stop().await.unwrap();
    }
    let (io, owner) = actuating().await;
    let start = Instant::now();
    for index in 1..=1100 {
        motion(
            &io,
            start + Duration::from_micros(index * 125),
            None,
            45. / 8000.,
        );
    }
    tokio::time::advance(Duration::from_millis(650)).await;
    assert_eq!(
        owner.status().await.unwrap().pause_cause,
        Some(PauseCause::PhysicalTakeover)
    );
    owner.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn motion_resets_on_pause_resume_and_physical_f8() {
    use deskdive::{
        control::start_control,
        desktop::FakeDesktop,
        models::{
            BrainEvent, ConnectionId, ModelCapabilities,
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
    let desktop = Arc::new(FakeDesktop::new());
    let mut cfg = support::config();
    cfg.conversational_pointing = true;
    let owner = start_control(
        cfg,
        desktop.clone(),
        io.clone(),
        None,
        fixtures::models(&io),
    )
    .await
    .unwrap();
    let edge = |dx| desktop.inject_physical(InputKind::Motion { dx, dy: 0. });
    owner.command("watch".into()).await.unwrap();
    edge(6.);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    owner.pause().await.unwrap();
    assert_eq!(owner.status().await.unwrap().state, SessionState::Paused);
    owner.resume().await.unwrap();
    owner.command("describe this".into()).await.unwrap();
    fixtures::until(|| {
        io.brains.lock().unwrap().len() >= 2 && io.brain_inputs.lock().unwrap().len() >= 4
    })
    .await;
    let sender = io.brains.lock().unwrap().last().unwrap().1.clone();
    let epoch = PromptEpoch {
        connection_id: ConnectionId(1),
        prompt_epoch: EpochId(1),
    };
    let frame = desktop.observations().pop().unwrap();
    sender
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: epoch.connection_id,
            prompt_epoch: epoch.prompt_epoch,
        })
        .unwrap();
    sender
        .unbounded_send(BrainEvent::FrameDelivery {
            epoch,
            delivery: deskdive::frame::FrameDelivery::Sent(frame.observation_id),
        })
        .unwrap();
    let mut events = owner.events().await.unwrap();
    sender
        .unbounded_send(BrainEvent::TextDelta("visible".into()))
        .unwrap();
    tokio::time::timeout(fixtures::WAIT, events.recv())
        .await
        .unwrap()
        .unwrap();
    edge(6.);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    desktop.inject_physical(fixtures::key("F8"));
    fixtures::until(|| io.pointing_cue.lock().unwrap().is_some()).await;
    edge(18.);
    desktop.inject_physical(InputKind::Key {
        key: "F8".into(),
        pressed: false,
    });
    fixtures::until(|| io.pointing_cue.lock().unwrap().is_none()).await;
    edge(6.);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    edge(1.);
    assert_eq!(owner.status().await.unwrap().state, SessionState::Running);
    assert!(desktop.recorded().is_empty());
    owner.stop().await.unwrap();
}

#[path = "fixtures/stress/mod.rs"]
mod stress;

#[tokio::test]
async fn log_flood_and_storage() {
    use stress::metrics;
    if let Some(role) = metrics::worker() {
        return metrics::logging_case(&role);
    }
    for role in ["flood", "rotate", "rename", "exit"] {
        let out = metrics::child("log_flood_and_storage", role, Duration::from_secs(15)).await;
        if role == "flood" {
            metrics::check_drops(&out.stderr);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn log_write_limit_during_physical_takeover() {
    use std::{
        fs,
        io::{Seek, SeekFrom, Write},
        sync::atomic::{AtomicBool, Ordering},
    };
    use stress::metrics;

    // Keep the file-size limit, signal disposition and global subscriber
    // confined to this worker. No disk space needs to be exhausted.
    if metrics::worker().as_deref() != Some("write-limit") {
        metrics::child(
            "log_write_limit_during_physical_takeover",
            "write-limit",
            Duration::from_secs(10),
        )
        .await;
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("active");
    let (io, owner) = actuating().await;
    let before = owner.status().await.unwrap();
    assert_eq!(before.state, SessionState::Running);
    io.trace.lock().unwrap().clear();
    let guard = metrics::install("warn", &path, 4096);
    assert!(guard.warning().is_none());
    let limit = libc::rlimit {
        rlim_cur: 1,
        rlim_max: 1,
    };
    // SAFETY: SIG_IGN is a valid disposition. setrlimit reads only the live
    // rlimit value. The child exits after this one test.
    unsafe {
        assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let flood = std::thread::spawn(move || {
        let start = Wall::now();
        while !stop.load(Ordering::Acquire) && start.elapsed() < fixtures::WAIT {
            tracing::warn!(name:"disk_full", target:"deskdive::logging", phase="write");
            std::thread::yield_now();
        }
    });
    // The worker's first record has made a partial write. Subsequent writes
    // fail with EFBIG, including the remainder of this record.
    fixtures::until(|| path.metadata().unwrap().len() == 1).await;
    let mut probe = fs::OpenOptions::new().append(true).open(&path).unwrap();
    probe.seek(SeekFrom::End(0)).unwrap();
    assert_eq!(
        probe.write_all(b"x").unwrap_err().raw_os_error(),
        Some(libc::EFBIG)
    );
    let start = Wall::now();
    io.physical(fixtures::key("a"));
    let paused = owner.status().await.unwrap();
    let takeover = start.elapsed();
    assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
    assert!(paused.execution_epoch > before.execution_epoch && paused.grant_owner.is_none());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(
        takeover <= Duration::from_millis(100),
        "takeover {takeover:?}"
    );
    assert!(!flood.is_finished());
    done.store(true, Ordering::Release);
    flood.join().unwrap();
    owner.stop().await.unwrap();
    let drain_us = metrics::drain(guard);
    assert!(drain_us <= 250_000, "log drain {drain_us} us");
    assert_eq!(path.metadata().unwrap().len(), 1);
    println!(
        "stress write-limit takeover_us={} drain_us={drain_us}",
        takeover.as_micros()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sigkill_recovery_queue() {
    use deskdive::{
        control::{HeldGroup, HeldKeys, HoldSpec},
        daemon::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient},
        host::{
            ExternalAction, ExternalReply, ExternalRequest as R, Host, IpcHost, RequestId,
            RequestState,
        },
    };
    use std::{
        fs,
        os::unix::{
            fs::{FileTypeExt, MetadataExt},
            process::ExitStatusExt,
        },
        process::Stdio,
    };
    use tokio::{io::AsyncReadExt, process::Command, time::timeout};
    use x11rb::{
        connection::Connection,
        protocol::{
            xproto::{
                AtomEnum, BUTTON_RELEASE_EVENT, ConnectionExt as _, CreateWindowAux, InputFocus,
                KEY_RELEASE_EVENT, KeyButMask, PropMode, WindowClass,
            },
            xtest::ConnectionExt as _,
        },
        wrapper::ConnectionExt as _,
    };

    // Keep an authenticated client connected across death so an X reset cannot hide a down.
    let server = fault::process::linux::Display::start().await;
    let display = &server.name;
    let x = server.connect();
    let root = x.setup().roots[0].root;
    let window = x.generate_id().unwrap();
    x.create_window(
        0,
        window,
        root,
        0,
        0,
        640,
        480,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(0x164572),
    )
    .unwrap()
    .check()
    .unwrap();
    x.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"fixture\0Editor\0",
    )
    .unwrap()
    .check()
    .unwrap();
    x.map_window(window).unwrap().check().unwrap();
    let state = || {
        (
            x.query_keymap().unwrap().reply().unwrap().keys,
            x.query_pointer(root).unwrap().reply().unwrap().mask,
        )
    };
    let clean = ([0_u8; 32], KeyButMask::default());
    let mut leaks = 0;
    for round in 1..=5 {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let config = home.path().join(".config/deskdive");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("deskdive.toml"),
            "version=1\n[routing]\nspeech='disabled'\n[control]\nmax_hold_ms=1000\n[logging]\nmax_file_bytes=0\n",
        ).unwrap();
        let paths = deskdive::runtime_scope::RuntimePaths::for_root(
            deskdive::runtime_scope::RuntimePaths::resolve()
                .unwrap()
                .root
                .clone(),
            deskdive::runtime_scope::RuntimeScope::from_display(display),
        );
        let socket = paths.endpoint;
        let client = Arc::new(LocalIpcClient::new(&socket));
        let daemon = || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_deskdive"));
            cmd.env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", home.path())
                .env("XDG_RUNTIME_DIR", home.path())
                .args(["daemon", "run", "--session", "x11", "--json"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            server.attach(&mut cmd);
            cmd
        };
        let start = || async {
            let mut child = daemon().spawn().unwrap();
            let host = IpcHost::new(client.clone());
            let ready = timeout(Duration::from_secs(20), async {
                loop {
                    if let Some(exit) = child.try_wait().unwrap() {
                        panic!("daemon startup {exit}");
                    }
                    if let Ok(status) = host.daemon_status().await {
                        let instance = status.instance.unwrap();
                        assert_eq!(Some(instance.pid), child.id());
                        return instance;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("daemon ready");
            (child, host, ready)
        };
        assert_eq!(state(), clean);
        let (mut process, host, first) = start().await;
        let lock = fs::File::open(paths.scoped.join("deskdive.sock.lock")).unwrap();
        let runtime = fs::File::open(paths.scoped.join("runtime.lock")).unwrap();
        let inode = socket.metadata().unwrap().ino();
        for f in [&lock, &runtime] {
            assert!(matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)));
        }
        let contender = timeout(fixtures::WAIT, daemon().stderr(Stdio::piped()).output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(contender.status.code(), Some(5), "{contender:?}");
        assert!(String::from_utf8_lossy(&contender.stdout).contains("runtime.lock"));
        assert_eq!(socket.metadata().unwrap().ino(), inode);
        assert_eq!(
            host.daemon_status().await.unwrap().instance.as_ref(),
            Some(&first)
        );

        x.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let ExternalReply::Registered(caps) = fixtures::call(&host, R::RegisterClient).await else {
            panic!()
        };
        let id = caps.client_scope;
        assert!(matches!(
            fixtures::call(
                &host,
                R::BeginTurn {
                    client: id,
                    request_id: RequestId(1)
                }
            )
            .await,
            ExternalReply::Result(RequestState::Begun(_))
        ));
        let ExternalReply::Image { viewport, .. } =
            fixtures::call(&host, fixtures::observe(id)).await
        else {
            panic!()
        };
        let inputs = HeldGroup::Keys {
            keys: HeldKeys::One(["f2".into()]),
            modifier: None,
        };
        let request = fixtures::act(
            id,
            2,
            viewport.source,
            ExternalAction::Hold(HoldSpec {
                inputs,
                duration_ms: 1000.try_into().unwrap(),
            }),
        );
        let rss = stress::metrics::rss_kib(first.pid);
        let fds = fs::read_dir(format!("/proc/{}/fd", first.pid))
            .unwrap()
            .count();
        let active = host.clone();
        let mut job =
            tokio::spawn(async move { active.external().unwrap().request(request).await });
        let pressed = timeout(fixtures::WAIT, async {
            loop {
                let now = state();
                if now.0 != clean.0 {
                    assert_eq!(now.1, clean.1);
                    break now;
                }
                tokio::select! {
                    outcome=&mut job=>panic!("Hold ended before SIGKILL: {outcome:?}"),
                    _=tokio::task::yield_now()=>{}
                }
            }
        })
        .await
        .unwrap();
        process.start_kill().unwrap();
        assert_eq!(
            timeout(fixtures::WAIT, process.wait())
                .await
                .unwrap()
                .unwrap()
                .signal(),
            Some(libc::SIGKILL)
        );
        let (keys, mask) = state();
        let keys_down: u32 = keys.iter().map(|b| b.count_ones()).sum();
        let buttons = u16::from(mask) & 0x1f00;
        println!(
            "SIGKILL round={round} rss_kib={rss} fds={fds} before_cleanup_keys={keys_down} button_mask={buttons}"
        );
        // Record any residual state *before* an independent XTEST fallback.
        if (keys, mask) != clean {
            leaks += 1;
            assert_eq!((keys, mask), pressed);
            for code in 8u8..=255 {
                if keys[usize::from(code / 8)] & (1 << (code % 8)) != 0 {
                    x.xtest_fake_input(KEY_RELEASE_EVENT, code, 0, root, 0, 0, 0)
                        .unwrap()
                        .check()
                        .unwrap();
                }
            }
            if mask.contains(KeyButMask::BUTTON1) {
                x.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0)
                    .unwrap()
                    .check()
                    .unwrap();
            }
        }
        assert_eq!(state(), clean);
        let mut bytes = Vec::new();
        timeout(
            Duration::from_secs(1),
            process.stdout.take().unwrap().read_to_end(&mut bytes),
        )
        .await
        .expect("orphan retained daemon stdout")
        .unwrap();
        assert!(
            timeout(fixtures::WAIT, job)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(socket.symlink_metadata().unwrap().file_type().is_socket());
        for f in [&lock, &runtime] {
            f.try_lock().unwrap();
            f.unlock().unwrap();
        }
        let recovery = Wall::now();
        let (mut next, replacement, second) = start().await;
        assert_ne!(first.nonce, second.nonce);
        assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
        assert!(
            host.external()
                .unwrap()
                .request(R::RegisterClient)
                .await
                .is_err()
        );
        assert_eq!(
            replacement.status().await.unwrap().state,
            SessionState::Ready
        );
        println!(
            "SIGKILL round={round} recovered_ms={} stdout_eof=true",
            recovery.elapsed().as_millis()
        );
        assert_eq!(
            client.request(IpcRequest::Shutdown).await.unwrap(),
            IpcResponse::Accepted
        );
        assert!(
            timeout(fixtures::WAIT, next.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
    println!("SIGKILL rounds=5 fallback_required={leaks}");
    drop(x);
    drop(server);
}

#[tokio::test]
async fn compound_stress_matrix() {
    use stress::metrics;
    if let Some(level) = metrics::worker() {
        return stress::matrix(&level).await;
    }
    let run = |level| metrics::child("compound_stress_matrix", level, Duration::from_secs(120));
    tokio::join!(run("warn"), run("trace"));
}

mod compound {
    use super::*;
    use deskdive::{config::AppConfig, control::TaskKind, desktop::FakeDesktop};
    use fixtures::{Path, Rig, WAIT, app, until};
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        time::timeout,
    };

    #[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
    enum Load {
        Light,
        Burst,
    }

    impl Load {
        fn count(self) -> usize {
            match self {
                Self::Light => 1,
                Self::Burst => 32,
            }
        }
    }

    fn desktop() -> Arc<FakeDesktop> {
        use deskdive::desktop::{MonitorInfo, Rect};
        Arc::new(
            FakeDesktop::with_monitors(vec![MonitorInfo {
                id: "primary".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 96,
                    height: 64,
                },
                scale_factor: 1.,
                primary: true,
                work_area: None,
            }])
            .unwrap(),
        )
    }

    async fn queue_hold_wait_cancel_takeover(config: AppConfig, load: Load) {
        use deskdive::{control::start_control, mcp::serve_rw};

        let io = Arc::new(Harness::default());
        let desktop = desktop();
        let owner = start_control(
            (&config).into(),
            desktop.clone(),
            io.clone(),
            None,
            fixtures::models(&io),
        )
        .await
        .unwrap();
        let before = owner.status().await.unwrap();

        let (client, server) = tokio::io::duplex(65536);
        let (reader, writer) = tokio::io::split(server);
        let server = tokio::spawn(serve_rw(owner.clone(), BufReader::new(reader), writer));
        let (reader, mut writer) = tokio::io::split(client);
        let mut replies = BufReader::new(reader).lines();
        let call = |id, name: &str, args: Value| {
            json!({
                "jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}
            })
        };
        for request in [
            call(
                1,
                "desktop_act",
                json!({"request_id":"1","action":{"begin_turn":{}}}),
            ),
            call(2, "desktop_observe", json!({})),
        ] {
            writer
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let reply: Value =
                serde_json::from_str(&replies.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(reply["result"]["isError"], false, "{reply}");
        }
        let hold = call(
            3,
            "desktop_act",
            json!({"request_id":"2","action":{
                "hold":{"duration_ms":1000,"inputs":{"keys":{"keys":["f2"]}}}
            }}),
        );
        writer
            .write_all(format!("{hold}\n").as_bytes())
            .await
            .unwrap();
        until(|| !desktop.held_keys().is_empty()).await;
        let lookup = |id, ms| call(id, "session_status", json!({"get_result":"2","wait_ms":ms}));
        let mut pipeline = vec![
            lookup(4, 10000),
            lookup(5, 10000),
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}),
        ];
        let queued = 10..10 + load.count();
        pipeline.extend(
            queued
                .clone()
                .map(|id| json!({"jsonrpc":"2.0","id":id,"method":"ping"})),
        );
        // This priority lookup proves the previous lines passed the parser
        // while the ordinary queue was still blocked behind the Hold.
        pipeline.push(lookup(6, 0));
        for packet in pipeline {
            writer
                .write_all(format!("{packet}\n").as_bytes())
                .await
                .unwrap();
        }
        let pending: Value =
            serde_json::from_str(&replies.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(pending["id"], 6, "{pending}");
        assert!(pending["result"]["structuredContent"]["state"]["in_flight"].is_object());
        assert_eq!(desktop.held_keys(), ["f2"]);
        let start = Wall::now();
        desktop.inject_physical(fixtures::key("a"));
        let paused = owner.status().await.unwrap();
        assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
        assert!(paused.execution_epoch > before.execution_epoch && paused.grant_owner.is_none());
        assert!(desktop.held_keys().is_empty());
        assert!(start.elapsed() <= Duration::from_millis(100));
        let review = paused.supervision.unwrap().handoff.unwrap();
        assert!(!review.local_resume_required);
        let mut replies_by_id = std::collections::BTreeMap::new();
        for _ in 0..load.count() + 2 {
            let reply: Value =
                serde_json::from_str(&replies.next_line().await.unwrap().unwrap()).unwrap();
            assert!(reply.get("result").is_some(), "{reply}");
            let id = reply["id"].as_u64().unwrap() as usize;
            assert!(replies_by_id.insert(id, reply).is_none());
        }
        assert!(
            replies_by_id
                .keys()
                .copied()
                .eq([3, 5].into_iter().chain(queued))
        );
        assert_eq!(replies_by_id[&3]["result"], replies_by_id[&5]["result"]);
        writer.shutdown().await.unwrap();
        server.await.unwrap().unwrap();
        assert!(replies.next_line().await.unwrap().is_none());
        owner.stop().await.unwrap();
    }

    async fn voice_stream_log_fault_exit(load: Load) {
        use fixtures::inference::{Dialect, Peer, read, send};

        let dir = tempfile::tempdir().unwrap();
        let guard = stress::metrics::install("warn", &dir.path().join("active"), 0);
        let peer = Peer::new(Dialect::OpenAi, false).await;
        let config = peer.app.clone();
        let io = Arc::new(Harness::default());
        let mut models = peer.models();
        models.capabilities.speech_input = false;
        let rig = Rig::start(
            Path::Local,
            config,
            io.clone(),
            io.clone(),
            io.clone(),
            models,
        )
        .await;
        rig.register().await;
        let (command, (mut ws, _)) = tokio::join!(
            rig.owner.command("describe the screen".into()),
            peer.accept()
        );
        command.unwrap();
        while read(&mut ws).await["type"] != "response.create" {}
        send(
            &mut ws,
            json!({"type":"response.created","response":{"id":"voice"}}),
        )
        .await;
        for _ in 0..load.count() {
            send(&mut ws, json!({"type":"response.output_audio.delta","response_id":"voice","delta":"AQD//w=="})).await;
        }
        until(|| {
            io.trace
                .lock()
                .unwrap()
                .iter()
                .filter(|&&e| e == "play")
                .count()
                == load.count()
        })
        .await;
        io.trace.lock().unwrap().clear();
        // Hold the real stderr sink across transport loss and shutdown.
        let blocked = std::io::stderr().lock();
        for n in 0..load.count() * 32 {
            tracing::warn!(name:"stream_drop",target:"deskdive::logging",index=n);
        }
        drop(ws);
        let ready = tokio::time::timeout(fixtures::WAIT, async {
            loop {
                let status = rig.owner.status().await.unwrap();
                if status.state == SessionState::Ready {
                    break status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!ready.error_pause && ready.grant_owner.is_none());
        assert!(io.trace.lock().unwrap().contains(&"flush"));
        assert!(io.applied.lock().unwrap().is_empty());
        rig.close().await;
        let drain_us = stress::metrics::drain(guard);
        drop(blocked);
        let drain_limit_us = if std::env::var_os("CI").is_some() {
            1_000_000
        } else {
            250_000
        };
        assert!(drain_us <= drain_limit_us, "log drain {drain_us} us");
    }

    #[tokio::test]
    async fn task_fault_matrix() {
        use stress::metrics;

        // A fresh process gives each load its own logging worker
        // and makes its successful process exit observable to the parent.
        if let Some(role) = metrics::worker() {
            let load = serde_json::from_str(&role).unwrap();
            return voice_stream_log_fault_exit(load).await;
        }
        let mut rounds = 0;
        for load in [Load::Light, Load::Burst] {
            let config = app(TaskKind::Run);
            timeout(WAIT, queue_hold_wait_cancel_takeover(config, load))
                .await
                .expect("queue/Hold");
            rounds += 1;
            metrics::child(
                "compound::task_fault_matrix",
                &serde_json::to_string(&load).unwrap(),
                WAIT,
            )
            .await;
            rounds += 1;
            println!("stress {load:?}: {rounds}/4");
        }
        assert_eq!(rounds, 4);
    }
}

mod v052_compound {
    use super::*;
    use deskdive::{
        audio::{AudioBackend, PlaybackPosition},
        config::{AppConfig, BackgroundConfig, EnvFileStore},
        control::*,
        desktop::{DesktopError, EntryEvidence, SemanticSnapshot, semantic::*},
        mcp::serve_rw,
        models::{
            BrainEvent, BrainInput, Catalog, Ctx, ModelBundle, ModelError, NoopDecider, Pcm,
            PlaybackKey, PlaybackPrecision, RoutePlan, SessionMeter,
            voice_output::{self, VoiceOutput},
        },
        session_events::{SessionEventStream, SessionFact},
    };
    use futures::{SinkExt, StreamExt, future::BoxFuture};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf},
        net::TcpListener,
        sync::Notify,
        time::timeout,
    };
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    async fn send_rpc(writer: &mut WriteHalf<DuplexStream>, msg: Value) {
        writer
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn recv_rpc(lines: &mut Lines<BufReader<ReadHalf<DuplexStream>>>) -> Value {
        serde_json::from_str(
            &timeout(Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    }

    #[derive(Default)]
    struct HangingButtons {
        entered: Notify,
        release: Notify,
        presses: AtomicUsize,
    }

    impl SemanticProvider for HangingButtons {
        fn snapshot<'a>(
            &'a self,
            _: SurfaceBindingRef,
            _: u64,
            _: &'a [String],
            _: SnapshotLimits,
        ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
            Box::pin(async { Err(DesktopError::Unavailable("unused".into())) })
        }

        fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
            Box::pin(async { Err(DesktopError::Unavailable("unused".into())) })
        }

        fn discover_buttons<'a>(
            &'a self,
            app: &'a str,
            _: &'a [String],
        ) -> BoxFuture<'a, Result<BackgroundDiscovery, DesktopError>> {
            let app = app.to_owned();
            Box::pin(async move {
                Ok(BackgroundDiscovery {
                    application: app,
                    labels: vec![],
                    truncated: false,
                })
            })
        }

        fn resolve_press<'a>(
            &'a self,
            app: &'a str,
            label: &'a str,
            _: &'a [String],
        ) -> BoxFuture<'a, Result<BackgroundTargetBinding, DesktopError>> {
            let app = app.to_owned();
            let label = label.to_owned();
            Box::pin(async move {
                Ok(BackgroundTargetBinding {
                    application: app,
                    pid: 7,
                    label,
                    window_id: Some("w-1".into()),
                    element_token: "tok-1".into(),
                    destructive_or_ambiguous: false,
                    webview_interior: false,
                })
            })
        }

        fn recheck_press<'a>(
            &'a self,
            _: &'a BackgroundTargetBinding,
            _: &'a [String],
        ) -> BoxFuture<'a, Result<(), DesktopError>> {
            Box::pin(async { Ok(()) })
        }

        fn press<'a>(
            &'a self,
            _: &'a BackgroundTargetBinding,
            _: &'a [String],
        ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
            self.presses.fetch_add(1, SeqCst);
            Box::pin(async { Ok(BackgroundPressOutcome::AppliedUnverified) })
        }

        fn press_fenced<'a>(
            &'a self,
            pin: &'a BackgroundTargetBinding,
            excluded: &'a [String],
            fence: PressFence,
        ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                if !fence.enter() {
                    return Ok(BackgroundPressOutcome::NotDispatched);
                }
                self.press(pin, excluded).await
            })
        }
    }

    #[tokio::test]
    async fn v052_hung_background_helper_during_takeover_keeps_under_100ms() {
        let io = Arc::new(Harness::default());
        let buttons = Arc::new(HangingButtons::default());
        let mut cfg = support::config();
        cfg.background = BackgroundConfig {
            apps: vec!["Player".into()],
        };
        cfg.session_events.enabled = true;
        let owner = ControlHandle::start_with_background_provider(
            cfg,
            io.clone(),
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
            buttons.clone(),
        )
        .await
        .unwrap();
        let events = owner.session_events().await.unwrap();
        let env = support::envelope(&owner.status().await.unwrap());
        let submitter = owner.clone();
        let job = tokio::spawn(async move {
            submitter
                .submit(
                    env,
                    Update::SemanticAction {
                        intent: "press_button".into(),
                        target: "Player/Pause".into(),
                        expected_effect: "Pause playback".into(),
                    },
                )
                .await
        });
        timeout(Duration::from_secs(2), buttons.entered.notified())
            .await
            .unwrap();
        let t0 = Instant::now();
        io.input.push(InputEvent {
            at: t0,
            server_time_ms: None,
            source: InputSource::Physical,
            kind: InputKind::Key {
                key: "Escape".into(),
                pressed: true,
            },
        });
        let paused = loop {
            let status = owner.status().await.unwrap();
            if status.state == SessionState::Paused {
                break status;
            }
            tokio::task::yield_now().await;
        };
        let elapsed = t0.elapsed();
        assert!(
            elapsed <= Duration::from_millis(100),
            "takeover {elapsed:?}"
        );
        assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
        assert!(io.trace.lock().unwrap().contains(&"release"));
        buttons.release.notify_one();
        let outcome = timeout(Duration::from_secs(2), job).await.unwrap().unwrap();
        assert!(
            matches!(
                outcome,
                Ok(ResultMsg::AppliedUnverified { .. } | ResultMsg::Failed(_)) | Err(_)
            ),
            "{outcome:?}"
        );
        assert_eq!(buttons.presses.load(SeqCst), 0);
        let has_dispatched = events.read_after(0).iter().any(|e| {
            matches!(
                e.fact,
                SessionFact::ActuationSettled {
                    dispatch: DispatchDisposition::Dispatched,
                    ..
                }
            )
        });
        assert!(!has_dispatched);
        owner.stop().await.unwrap();
    }

    #[tokio::test]
    async fn v052_mcp_2026_pooled_handles_cancel_and_owner_pause() {
        let io = Arc::new(Harness::default());
        let owner = io.start().await;
        let (client, server) = tokio::io::duplex(65536);
        let (reader, writer) = tokio::io::split(server);
        let task = tokio::spawn(serve_rw(owner.clone(), BufReader::new(reader), writer));
        let (reader, mut writer) = tokio::io::split(client);
        let mut lines = BufReader::new(reader).lines();
        let call = |id: Value, name: &str, mut args: Value, handle: Option<&Value>| {
            if let Some(h) = handle {
                args["state_handle"] = h.clone();
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": name,
                    "arguments": args,
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            })
        };
        send_rpc(
            &mut writer,
            call(json!(1), "desktop_observe", json!({}), None),
        )
        .await;
        let first = recv_rpc(&mut lines).await;
        let h1 = first["result"]["_meta"]["state_handle"].clone();
        assert!(h1.is_string(), "{first}");
        send_rpc(
            &mut writer,
            call(json!(2), "desktop_observe", json!({}), None),
        )
        .await;
        let second = recv_rpc(&mut lines).await;
        let h2 = second["result"]["_meta"]["state_handle"].clone();
        assert!(h2.is_string() && h2 != h1, "{second}");

        send_rpc(
            &mut writer,
            call(json!(3), "session_status", json!({}), Some(&h1)),
        )
        .await;
        let s1 = recv_rpc(&mut lines).await;
        assert_eq!(s1["result"]["isError"], false, "{s1}");

        // Cross-handle cancel must not disrupt h1 or leak into h2.
        let wrong_cancel = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {
                "requestId": 3,
                "state_handle": h2,
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        });
        send_rpc(
            &mut writer,
            call(
                json!(20),
                "desktop_act",
                json!({"request_id":"1","action":{"begin_turn":{}}}),
                Some(&h1),
            ),
        )
        .await;
        let turn = recv_rpc(&mut lines).await;
        assert_eq!(turn["result"]["isError"], false, "{turn}");
        send_rpc(&mut writer, wrong_cancel).await;
        let t0 = Instant::now();
        io.input.push(InputEvent {
            at: t0,
            server_time_ms: None,
            source: InputSource::Physical,
            kind: InputKind::Key {
                key: "Escape".into(),
                pressed: true,
            },
        });
        let paused = timeout(Duration::from_secs(5), async {
            loop {
                let status = owner.status().await.unwrap();
                if status.state == SessionState::Paused {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(paused.pause_cause, Some(PauseCause::PhysicalTakeover));
        assert!(t0.elapsed() <= Duration::from_millis(100));
        send_rpc(
            &mut writer,
            call(json!(4), "session_status", json!({}), Some(&h2)),
        )
        .await;
        let s2 = recv_rpc(&mut lines).await;
        assert_eq!(s2["result"]["structuredContent"]["state"], "paused", "{s2}");
        assert_eq!(
            s2["result"]["structuredContent"]["pause_cause"], "physical_takeover",
            "{s2}"
        );
        writer.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
        owner.stop().await.unwrap();
    }

    struct BurstVoice {
        started: Notify,
        calls: AtomicUsize,
    }

    impl VoiceOutput for BurstVoice {
        fn stream_sentences(&self) -> bool {
            true
        }
        fn synthesize<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Pcm, ModelError>> {
            Box::pin(async { Ok(vec![10; 480]) })
        }
        fn play_stream<'a>(
            &'a self,
            _: &'a str,
            audio: &'a dyn AudioBackend,
            key: PlaybackKey,
        ) -> BoxFuture<'a, Result<usize, ModelError>> {
            self.calls.fetch_add(1, SeqCst);
            Box::pin(async move {
                audio
                    .play_keyed_24k(key, vec![10; 480])
                    .await
                    .map_err(|_| ModelError::Unavailable("audio".into()))?;
                self.started.notify_one();
                std::future::pending::<()>().await;
                unreachable!()
            })
        }
    }

    #[tokio::test]
    async fn v052_streaming_tts_late_tool_delta_closes_speech_and_flushes() {
        struct UnknownAudio {
            flushes: AtomicUsize,
        }
        impl AudioBackend for UnknownAudio {
            fn playback_precision(&self) -> PlaybackPrecision {
                PlaybackPrecision::Unknown
            }
            fn playback_position(&self) -> Option<PlaybackPosition> {
                None
            }
            fn is_playing(&self) -> bool {
                false
            }
            fn play_24k<'a>(
                &'a self,
                _: Pcm,
            ) -> BoxFuture<'a, Result<(), deskdive::audio::AudioError>> {
                Box::pin(async { Ok(()) })
            }
            fn play_keyed_24k<'a>(
                &'a self,
                _: PlaybackKey,
                _: Pcm,
            ) -> BoxFuture<'a, Result<(), deskdive::audio::AudioError>> {
                Box::pin(async { Ok(()) })
            }
            fn interrupted(&self, _: PlaybackPosition) {}
            fn flush_playback<'a>(
                &'a self,
            ) -> BoxFuture<'a, Result<(), deskdive::audio::AudioError>> {
                self.flushes.fetch_add(1, SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn capture_16k(
                &self,
            ) -> futures::stream::BoxStream<'static, Result<Pcm, deskdive::audio::AudioError>>
            {
                Box::pin(futures::stream::empty())
            }
        }
        let voice = Arc::new(BurstVoice {
            started: Notify::new(),
            calls: AtomicUsize::new(0),
        });
        let audio = Arc::new(UnknownAudio {
            flushes: AtomicUsize::new(0),
        });
        let mut speech = voice_output::stream_sentences(
            Some(voice.clone()),
            false,
            audio.clone(),
            PlaybackKey {
                epoch: deskdive::models::brain::history::EpochId(1),
                output_id: deskdive::models::OutputId(9),
            },
            false,
        )
        .unwrap()
        .unwrap();
        speech.on_visible_text("First sentence. ");
        timeout(Duration::from_secs(2), voice.started.notified())
            .await
            .unwrap();
        let heard = speech.on_late_tool_delta().await.unwrap();
        assert_eq!(heard.position.precision, PlaybackPrecision::Unknown);
        assert!(heard.text.is_empty());
        assert_eq!(audio.flushes.load(SeqCst), 1);
        speech.on_visible_text("Second sentence must never speak. ");
        tokio::task::yield_now().await;
        assert_eq!(voice.calls.load(SeqCst), 1);
        // strict_confirmed_playback must be rejected on Linux Unknown precision.
        assert!(
            voice_output::stream_sentences(
                Some(voice),
                false,
                audio,
                PlaybackKey {
                    epoch: deskdive::models::brain::history::EpochId(1),
                    output_id: deskdive::models::OutputId(10),
                },
                true,
            )
            .is_err()
        );
    }

    async fn advance_clock(ms: u64) {
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(ms)).await;
        tokio::time::resume();
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn v052_silent_loopback_stall_emits_wait_then_retires_without_replay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ready = Arc::new(Notify::new());
        let created = ready.clone();
        let done = Arc::new(Notify::new());
        let finish = done.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            ws.send(Message::Text(
                json!({"type":"session.created"}).to_string().into(),
            ))
            .await
            .unwrap();
            let update: Value =
                serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            assert_eq!(update["type"], "session.update");
            ws.send(Message::Text(
                json!({"type":"session.updated","session":update["session"]})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let mut creates = 0usize;
            while let Some(Ok(frame)) = ws.next().await {
                let Message::Text(text) = frame else { continue };
                let msg: Value = serde_json::from_str(&text).unwrap();
                if msg["type"] == "response.create" {
                    creates += 1;
                    let _ = ws
                        .send(Message::Text(
                            json!({"type":"rate_limits.updated","usage":{"input_tokens":1}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = ws.send(Message::Ping(vec![1].into())).await;
                    created.notify_one();
                    break;
                }
            }
            finish.notified().await;
            creates
        });
        let app = AppConfig::from_toml_str(&format!(
            r#"
            version=1
            [routing]
            brain="peer"
            [providers.peer]
            kind="vllm-omni"
            protocol="openai-realtime"
            endpoint="ws://{addr}/v1"
            model="vision"
            vision_max_edge=16
            timeout_secs=1
        "#
        ))
        .unwrap();
        let plan = RoutePlan::resolve(&app, &Catalog::builtin()).unwrap();
        let home = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(home.path().join("env"));
        let models = plan
            .bind(&app, &store, Some(SessionMeter::new(None)))
            .unwrap();
        let (input, source) = futures::channel::mpsc::unbounded();
        let (tx, mut events) = futures::channel::mpsc::unbounded();
        let mut raw_events = models.brain.open(
            Ctx {
                budget: None,
                memory: Default::default(),
                task_kind: TaskKind::Run,
                command_origin: None,
                session_id: "compound-stall".into(),
                generation_id: 1,
                deadline: Instant::now() + Duration::from_secs(20),
                cancellation_token: Default::default(),
            },
            source.boxed(),
        );
        tokio::spawn(async move {
            while let Some(event) = raw_events.next().await {
                if tx.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
        assert!(matches!(
            timeout(Duration::from_secs(2), events.next())
                .await
                .unwrap(),
            Some(Ok(BrainEvent::EpochStarted { .. }))
        ));
        input
            .unbounded_send(BrainInput::Text("status".into()))
            .unwrap();
        timeout(Duration::from_secs(2), ready.notified())
            .await
            .unwrap();
        advance_clock(2_100).await;
        let wait_event = timeout(Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            wait_event,
            BrainEvent::WaitingOnModel { elapsed_ms } if (2000..3000).contains(&elapsed_ms)
        ));
        advance_clock(6_100).await;
        let err = timeout(Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(err, ModelError::NoProgress(ref r) if r == "model_stalled"),
            "{err:?}"
        );
        assert!(events.next().await.is_none());
        done.notify_one();
        let creates = server.await.unwrap();
        assert_eq!(creates, 1);
    }
}
