#[path = "models_motor_fixtures.rs"]
pub mod fixture;
#[cfg(target_os = "linux")]
#[path = "control_support.rs"]
pub mod support;

use deskdive::{
    bench,
    desktop::{
        Capabilities, CaptureRequest, DesktopBackend, DesktopError, InputEvent, Observation,
        Primitive, Receipt, WindowInfo,
    },
    models::{
        Brain, BrainEvent, BrainInput, Check, Ctx, Input, ModelBundle, ModelCapabilities,
        ModelError, NoopDecider, OsPredicate, Output, Pcm, Speech, SpeechEvent, Verdict, motor,
        verify,
    },
};
use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

use base64::{Engine, engine::general_purpose::STANDARD};
use fixture::{ctx, observation, profile};
use serde_json::{Value, json};

fn check(predicate: Option<OsPredicate>) -> Check {
    Check {
        target_roi: None,
        before: observation(31),
        after: observation(32),
        expected_effect: "Did the folder change to Downloads?".into(),
        stop_condition: Some("Is the download complete?".into()),
        predicate,
    }
}

fn window(id: &str, title: &str) -> WindowInfo {
    WindowInfo {
        editable: None,
        id: id.into(),
        title: title.into(),
        app: Some("Files".into()),
        bounds: None,
    }
}

#[cfg(target_os = "linux")]
mod launch {
    use super::*;
    use deskdive::{
        control::{Action, Evidence, ResultMsg, SessionState, Update, start_control},
        desktop::{FocusCandidate, InputKind, InterventionSource, win32_plan},
    };
    use std::{env, fs, os::unix::fs::PermissionsExt, time::Duration};
    use support::{Harness, config, envelope};

    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        Linux,
        Cold,
        Background,
        Focus,
        WrongWindow,
        ActivationFailed,
        BrainRecovery,
        Ambiguous,
        EnumerationFailed,
        Takeover,
        Interrupted,
    }

    struct Browser {
        io: Arc<Harness>,
        case: Case,
        enumerations: AtomicU64,
        activations: AtomicU64,
    }

    impl DesktopBackend for Browser {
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
                let mut frame = self.io.observe(request).await?;
                let mut active = window(
                    &format!("0x{:x}", self.io.window.load(Ordering::SeqCst)),
                    "Google Chrome",
                );
                active.app = Some("Chrome_WidgetWin_1".into());
                frame.active_window = Some(active);
                if self.case == Case::Takeover && self.enumerations.load(Ordering::SeqCst) > 0 {
                    // Pure mouse motion during non-actuating capture does not interrupt;
                    // physical Escape still cancels before window activation.
                    self.io.physical(InputKind::Key {
                        key: "Escape".into(),
                        pressed: true,
                    });
                }
                Ok(frame)
            })
        }

        fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
            Box::pin(async move {
                let first = self.enumerations.fetch_add(1, Ordering::SeqCst) == 0;
                if first && self.case != Case::Focus {
                    // The launcher has exited. Only the foreground deadline remains.
                    tokio::time::pause();
                }
                let candidate = |id: &str| FocusCandidate {
                    id: id.into(),
                    title: "Google Chrome".into(),
                    app: Some(
                        match self.case {
                            Case::Cold => "msedge.exe",
                            Case::Ambiguous => "Copilot.exe",
                            _ => "chrome.exe",
                        }
                        .into(),
                    ),
                    class: Some("Chrome_WidgetWin_1".into()),
                };
                match self.case {
                    Case::Cold if first => return Ok(Some(vec![])),
                    Case::Cold => self.io.window.store(0x20, Ordering::SeqCst),
                    Case::Ambiguous => return Ok(Some(vec![candidate("0x10"), candidate("0x20")])),
                    Case::EnumerationFailed => {
                        return Err(DesktopError::Backend("EnumWindows failed".into()));
                    }
                    _ => {}
                }
                Ok(Some(vec![candidate("0x20")]))
            })
        }

        fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
            assert_eq!(id, "0x20");
            self.activations.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                match self.case {
                    Case::Background | Case::Focus => self.io.window.store(0x20, Ordering::SeqCst),
                    Case::ActivationFailed | Case::BrainRecovery => {
                        return win32_plan::activation_result(0x20, true, 0x10);
                    }
                    Case::Interrupted => {
                        self.io.physical(InputKind::Key {
                            key: "Escape".into(),
                            pressed: true,
                        });
                        return std::future::pending().await;
                    }
                    _ => {}
                }
                Ok(true)
            })
        }

        fn apply(
            &self,
            _: u64,
            _: Primitive,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            panic!("a launch must not inject input")
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.io.input.stream().map(Ok).boxed()
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            Box::pin(async { Ok(()) })
        }

        fn capabilities(&self) -> Capabilities {
            let mut caps = DesktopBackend::capabilities(&*self.io);
            if self.case != Case::Linux {
                caps.intervention.as_mut().unwrap().source = InterventionSource::Win32LowLevelHook;
            }
            caps
        }
    }

    const LOG: &str = "DESKDIVE_TEST_LAUNCH_LOG";

    async fn in_launch_subprocess(expected_targets: &[&str]) -> bool {
        if env::var_os(LOG).is_none() {
            // Isolate PATH so the real control path cannot start a browser, and
            // the XDG data dirs so launch_app does not resolve against
            // whatever desktop entries the host has installed.
            let dir = tempfile::tempdir().unwrap();
            let launcher = dir.path().join("gtk-launch");
            fs::write(
                &launcher,
                "#!/bin/sh\necho \"$1\" >> \"$DESKDIVE_TEST_LAUNCH_LOG\"\n",
            )
            .unwrap();
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(dir.path().join("launches"), "").unwrap();
            let output = tokio::process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env("PATH", dir.path())
                .env("XDG_DATA_HOME", dir.path())
                .env("XDG_DATA_DIRS", dir.path())
                .env(LOG, dir.path().join("launches"))
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let log = fs::read_to_string(dir.path().join("launches")).unwrap();
            assert_eq!(log.lines().collect::<Vec<_>>(), expected_targets);
            return false;
        }
        true
    }

    const CALCULATOR: &str = "org.gnome.Calculator";

    fn desktop_entry(id: &str, name: &str) -> std::path::PathBuf {
        let apps = Path::new(&env::var_os("XDG_DATA_HOME").unwrap()).join("applications");
        fs::create_dir(&apps).unwrap();
        let entry = apps.join(format!("{id}.desktop"));
        fs::write(
            &entry,
            format!("[Desktop Entry]\nType=Application\nName={name}\n"),
        )
        .unwrap();
        entry
    }

    fn launch_app(target: &str) -> Update {
        Update::SemanticAction {
            intent: "launch_app".into(),
            target: target.into(),
            expected_effect: "Application is in front".into(),
        }
    }

    #[tokio::test]
    async fn linux_launch_dispatches_once_without_focus_polling_or_activation() {
        if !in_launch_subprocess(&[CALCULATOR]).await {
            return;
        }
        desktop_entry(CALCULATOR, "Calculator");
        let io = Arc::new(Harness::default());
        let desktop = Arc::new(Browser {
            io: io.clone(),
            case: Case::Linux,
            enumerations: AtomicU64::new(0),
            activations: AtomicU64::new(0),
        });
        let control = start_control(config(), desktop.clone(), io.clone(), None, offline())
            .await
            .unwrap();
        let result = control
            .submit(
                envelope(&control.status().await.unwrap()),
                launch_app("Calculator"),
            )
            .await
            .unwrap();
        assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
        assert_eq!(desktop.enumerations.load(Ordering::SeqCst), 0);
        assert_eq!(desktop.activations.load(Ordering::SeqCst), 0);
        assert!(io.checks.lock().unwrap().is_empty());
        control.stop().await.unwrap();
    }

    #[tokio::test]
    async fn denied_desktop_id_blocks_launch_by_display_name() {
        if !in_launch_subprocess(&[]).await {
            return;
        }
        desktop_entry(CALCULATOR, "Calculator");
        let mut cfg = config();
        cfg.boundaries.only_apps.push(CALCULATOR.into());
        cfg.boundaries.blocked_apps.push(CALCULATOR.into());
        let control = Arc::new(Harness::default()).start_with_config(cfg).await;
        let header = envelope(&control.status().await.unwrap());
        let result = control
            .submit(header, launch_app("Calculator"))
            .await
            .unwrap();
        assert_eq!(result, ResultMsg::Failed("policy_denied".into()),);
        control.stop().await.unwrap();
    }

    #[tokio::test]
    async fn focus_with_only_a_denylist_resolves_the_destination_app() {
        for (denied, permitted) in [("chrome", false), ("other", true)] {
            let io = Arc::new(Harness::default());
            io.window.store(0x10, Ordering::SeqCst);
            let desktop = Arc::new(Browser {
                io: io.clone(),
                case: Case::Focus,
                enumerations: AtomicU64::new(0),
                activations: AtomicU64::new(0),
            });
            let mut cfg = config();
            cfg.boundaries.blocked_apps.push(denied.into());
            let control = start_control(cfg, desktop.clone(), io, None, offline())
                .await
                .unwrap();
            let header = envelope(&control.status().await.unwrap());
            let update = Update::SemanticAction {
                intent: "focus_window".into(),
                target: "Google Chrome".into(),
                expected_effect: "Window focused".into(),
            };
            let result = control.submit(header, update).await.unwrap();
            if permitted {
                assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
            } else {
                assert_eq!(result, ResultMsg::Failed("policy_denied".into()));
            }
            assert_eq!(
                desktop.activations.load(Ordering::SeqCst),
                u64::from(permitted)
            );
            control.stop().await.unwrap();
        }
    }

    async fn exercise(case: Case) {
        let target = match case {
            Case::Cold => "Microsoft Edge",
            Case::Ambiguous => "Copilot",
            _ => "Google Chrome",
        };
        if !in_launch_subprocess(&[target]).await {
            return;
        }
        let io = Arc::new(Harness::default());
        io.window.store(0x10, Ordering::SeqCst);
        let desktop = Arc::new(Browser {
            io: io.clone(),
            case,
            enumerations: AtomicU64::new(0),
            activations: AtomicU64::new(0),
        });
        let mut models = offline();
        models.verify = io.clone();
        let launch = launch_app(target);
        if case == Case::BrainRecovery {
            models.brain = io.clone();
        }
        let control = start_control(config(), desktop.clone(), io.clone(), None, models)
            .await
            .unwrap();
        if case == Case::BrainRecovery {
            control
                .command("prepare the workspace".into())
                .await
                .unwrap();
            let feedback = async |count| {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while io.brain_inputs.lock().unwrap().len() < count {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .unwrap();
            };
            feedback(2).await;
            let tx = io.brains.lock().unwrap()[0].1.clone();
            let opening = envelope(&control.status().await.unwrap());
            let first = opening.observation_id.unwrap();
            tx.unbounded_send(BrainEvent::Update {
                envelope: opening,
                update: launch,
            })
            .unwrap();
            feedback(3).await;
            assert!(matches!(&io.brain_inputs.lock().unwrap()[2],
                BrainInput::ToolResult { result: ResultMsg::AppliedUnverified { receipt, reason }, .. }
                if receipt.observation_id == first && reason.contains("0x20")));
            let mut refresh = envelope(&control.status().await.unwrap());
            assert_eq!(refresh.observation_id, None);
            refresh.observation_id = Some(first);
            tx.unbounded_send(BrainEvent::Update {
                envelope: refresh,
                update: Update::Ready(Action::Inspect { target: None }),
            })
            .unwrap();
            feedback(5).await;
            let current = control.status().await.unwrap().observation_id.unwrap();
            assert!(current > first);
            assert!(matches!(&io.brain_inputs.lock().unwrap()[3..],
                [BrainInput::ToolResult { result: ResultMsg::Executed { receipt, .. }, .. },
                 BrainInput::Observation { observation, .. }]
                if receipt.observation_id == current && observation.observation_id == current));
            assert_eq!(desktop.activations.load(Ordering::SeqCst), 1);
            assert!(io.checks.lock().unwrap().is_empty());
            control.stop().await.unwrap();
            return;
        }
        let before = control.observe(Default::default()).await.unwrap();
        let result = control
            .submit(envelope(&control.status().await.unwrap()), launch)
            .await
            .unwrap();
        let expected_activations = matches!(
            case,
            Case::Background | Case::WrongWindow | Case::ActivationFailed | Case::Interrupted
        );
        assert_eq!(
            desktop.activations.load(Ordering::SeqCst),
            u64::from(expected_activations)
        );
        assert!(io.checks.lock().unwrap().is_empty());
        if matches!(case, Case::Cold | Case::Background) {
            assert!(
                matches!(result, ResultMsg::Verified(Evidence { observation_id, verdict: Verdict::Confirmed { .. }, .. })
                if observation_id > before.observation_id && observation_id == io.captures.load(Ordering::SeqCst)),
                "{result:?}"
            );
        } else {
            let ResultMsg::AppliedUnverified { receipt, reason } = &result else {
                panic!("{result:?}")
            };
            assert_eq!(receipt.observation_id, before.observation_id);
            assert_eq!(result.wire_payload()["retryable"], false);
            match case {
                Case::WrongWindow => {
                    assert!(reason.contains("deadline"), "{reason}");
                    assert!(receipt.completed_at.elapsed() < Duration::from_secs(6));
                }
                Case::Takeover | Case::Interrupted => {
                    assert!(reason.contains("cancel"), "{reason}");
                    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
                }
                Case::Ambiguous => assert!(reason.contains("Ambiguous"), "{reason}"),
                Case::EnumerationFailed => assert!(reason.contains("EnumWindows"), "{reason}"),
                Case::ActivationFailed => assert!(
                    reason.contains("0x20") && reason.contains("0x10"),
                    "{reason}"
                ),
                _ => unreachable!(),
            }
        }
        control.stop().await.unwrap();
    }

    #[tokio::test]
    async fn cold_edge_waits_for_its_window_without_relaunching() {
        exercise(Case::Cold).await;
    }

    #[tokio::test]
    async fn background_chrome_requires_a_fresh_foreground_match() {
        exercise(Case::Background).await;
    }

    #[tokio::test]
    async fn wrong_foreground_after_launch_preserves_receipt_without_replay() {
        exercise(Case::WrongWindow).await;
    }

    #[tokio::test]
    async fn unsettled_native_activation_keeps_the_launch_receipt() {
        exercise(Case::ActivationFailed).await;
    }

    #[tokio::test]
    async fn brain_inspects_with_the_opening_id_after_unverified_launch_without_replay() {
        exercise(Case::BrainRecovery).await;
    }

    #[tokio::test]
    async fn ambiguous_copilot_windows_are_never_activated() {
        exercise(Case::Ambiguous).await;
    }

    #[tokio::test]
    async fn failed_window_enumeration_preserves_the_launch_receipt() {
        exercise(Case::EnumerationFailed).await;
    }

    #[tokio::test]
    async fn physical_escape_during_activation_preserves_the_launch_receipt() {
        exercise(Case::Interrupted).await;
    }

    #[tokio::test]
    async fn takeover_during_capture_prevents_activation() {
        exercise(Case::Takeover).await;
    }
}

#[tokio::test]
async fn os_predicates_short_circuit_without_network_and_require_real_evidence() {
    for adapter in ["os", "os_then_vlx"] {
        let verifier =
            verify::build(&profile(adapter, Some("http://127.0.0.1:1".into())), None).unwrap();
        let mut focus = check(Some(OsPredicate::FocusChanged));
        focus.before.active_window = Some(window("one", "Files"));
        focus.after.active_window = Some(window("two", "Downloads"));
        assert!(matches!(
            verifier.assess(ctx(), focus.clone()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        focus.after.active_window = focus.before.active_window.clone();
        assert!(matches!(
            verifier.assess(ctx(), focus.clone()).await.unwrap(),
            Verdict::Contradicted { .. }
        ));
        focus.after.active_window.as_mut().unwrap().app = Some("Editor".into());
        assert!(matches!(
            verifier.assess(ctx(), focus.clone()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        focus.predicate = Some(OsPredicate::WindowTitleContains("FILES".into()));
        assert!(matches!(
            verifier.assess(ctx(), focus.clone()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        focus.predicate = Some(OsPredicate::WindowTitleContains("Calculator".into()));
        assert!(matches!(
            verifier.assess(ctx(), focus).await.unwrap(),
            Verdict::Contradicted { .. }
        ));

        for actual_digest in [1234567, 7654321] {
            let clip = check(Some(OsPredicate::ClipboardMatches {
                expected_digest: 1234567,
                actual_digest,
            }));
            let result = verifier.assess(ctx(), clip).await.unwrap();
            assert_eq!(
                matches!(result, Verdict::Confirmed { .. }),
                actual_digest == 1234567
            );
            assert_eq!(
                matches!(result, Verdict::Contradicted { .. }),
                actual_digest != 1234567
            );
            assert!(!format!("{result:?}").contains("1234567"));
        }
    }
    let verifier = verify::build(&profile("os", None), None).unwrap();
    for predicate in [
        None,
        Some(OsPredicate::FocusChanged),
        Some(OsPredicate::WindowTitleContains("".into())),
    ] {
        assert!(matches!(
            verifier.assess(ctx(), check(predicate)).await.unwrap(),
            Verdict::Uncertain { .. }
        ));
    }
}

#[tokio::test]
async fn pixel_change_hashes_only_the_requested_desktop_roi_and_requires_stable_geometry() {
    let roi = deskdive::desktop::Rect {
        x: -150,
        y: 70,
        width: 101,
        height: 61,
    };
    let verifier = verify::build_with_roi(&profile("os", None), None, roi).unwrap();
    let mut pixels = check(None);
    pixels.target_roi = Some(pixels.before.bounds);
    Arc::make_mut(&mut pixels.after.frame).put_pixel(24, 10, image::Rgba([255; 4]));
    assert!(matches!(
        verifier.assess(ctx(), pixels.clone()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    Arc::make_mut(&mut pixels.after.frame).put_pixel(25, 10, image::Rgba([255; 4]));
    assert!(matches!(
        verifier.assess(ctx(), pixels.clone()).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    pixels.after.bounds.x += 1;
    assert!(matches!(
        verifier.assess(ctx(), pixels).await.unwrap(),
        Verdict::Uncertain { .. }
    ));
}

fn systemone(effect: f64, stop: f64) -> Value {
    json!({
        "answers": {
            "effect":{"type":"noul","noul":effect},
            "stop":{"type":"noul","noul":stop}
        },
        "usage":{"latency_ms":4.125}
    })
}

#[tokio::test]
async fn automatic_target_changes_are_unverified_even_with_a_distant_status_change() {
    for adapter in ["os", "systemone", "os_then_vlx", "cloud-verify"] {
        let responses = match adapter {
            "os" => vec![],
            "cloud-verify" => vec![json!({"verdict":"confirmed","reason":"Folder visible"})],
            _ => vec![systemone(0.95, 0.3)],
        };
        let (url, requests) = fixture::http([responses.clone(), responses].concat()).await;
        let mut config = profile(adapter, Some(url));
        config.model = Some("vision".into());
        let verifier = verify::build(&config, None).unwrap();
        let mut input = check(None);
        input.target_roi = Some(deskdive::desktop::Rect {
            x: -150,
            y: 70,
            width: 101,
            height: 61,
        });
        // Only a distant 7x12 status indicator changes after the click.
        image::imageops::replace(
            Arc::make_mut(&mut input.after.frame),
            &image::RgbaImage::from_pixel(7, 12, image::Rgba([255; 4])),
            92,
            37,
        );
        let unchanged = verifier.assess(ctx(), input.clone()).await.unwrap();
        if adapter == "os" {
            assert!(matches!(unchanged,Verdict::Uncertain{reason} if reason.contains("outside")));
        } else {
            assert!(matches!(unchanged, Verdict::Confirmed { .. }));
        }
        let expected = [input.before.frame.clone(), input.after.frame.clone()];
        Arc::make_mut(&mut input.after.frame).put_pixel(25, 10, image::Rgba([255; 4]));
        assert!(
            matches!(
                verifier.assess(ctx(), input.clone()).await.unwrap(),
                Verdict::Uncertain { .. }
            ),
            "{adapter}"
        );
        input.after.bounds.x += 1;
        let verdict = verifier.assess(ctx(), input).await.unwrap();
        if adapter == "os" {
            assert!(matches!(verdict, Verdict::Uncertain { .. }));
        } else {
            assert!(matches!(verdict, Verdict::Confirmed { .. }), "{adapter}");
        }
        let requests = requests.await.unwrap();
        if adapter == "os" {
            assert!(requests.is_empty());
            continue;
        }
        assert_eq!(requests.len(), 2);
        let body = &requests[0].body;
        let images = if adapter == "cloud-verify" {
            let content = &body["messages"][0]["content"];
            [
                &content[1]["image_url"]["url"],
                &content[2]["image_url"]["url"],
            ]
        } else {
            assert!(
                requests[0]
                    .headers
                    .starts_with("POST /v1/systemone HTTP/1.1")
            );
            [&body["before"], &body["after"]]
        };
        for (data, frame) in images.into_iter().zip(expected) {
            let png = STANDARD
                .decode(
                    data.as_str()
                        .unwrap()
                        .strip_prefix("data:image/png;base64,")
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(image::load_from_memory(&png).unwrap().to_rgba8(), *frame);
        }
    }
}

#[tokio::test]
async fn aggregate_verifies_the_effective_roi_locally_and_forwards_it_only_when_uncertain() {
    use deskdive::models::routing::{RoutingConfig, build_models};

    let roi = deskdive::desktop::Rect {
        x: -150,
        y: 70,
        width: 101,
        height: 61,
    };
    for verify_roi in [None, Some(roi)] {
        let count = if verify_roi.is_some() { 1 } else { 2 };
        let (url, requests) = fixture::http(vec![
            json!({"confirmed":{"reason":"Folder visible"}});
            count
        ])
        .await;
        let mut gateway = profile("aggregate", Some(url));
        gateway.api_key_env = Some("CARGO_PKG_NAME".into());
        let mut config = RoutingConfig {
            verify_roi,
            ..Default::default()
        };
        config.routing.verify = "gateway".into();
        config.profiles.insert("gateway".into(), gateway);
        let verifier = build_models(&config).unwrap().verify;
        let mut input = check(None);
        input.target_roi = Some(if verify_roi.is_some() {
            input.before.bounds
        } else {
            roi
        });
        Arc::make_mut(&mut input.after.frame).put_pixel(24, 10, image::Rgba([255; 4]));
        let first = verifier.assess(ctx(), input.clone()).await.unwrap();
        if verify_roi.is_some() {
            assert!(matches!(first, Verdict::Contradicted { .. }));
        } else {
            assert_eq!(
                first,
                Verdict::Confirmed {
                    reason: "Folder visible".into()
                }
            );
        }
        Arc::make_mut(&mut input.after.frame).put_pixel(25, 10, image::Rgba([255; 4]));
        let changed = verifier.assess(ctx(), input.clone()).await.unwrap();
        if verify_roi.is_some() {
            assert!(matches!(changed, Verdict::Confirmed { .. }));
        } else {
            assert!(
                matches!(changed, Verdict::Uncertain { reason } if reason.contains("Target pixels changed"))
            );
        }
        input.after.bounds.x += 1;
        assert_eq!(
            verifier.assess(ctx(), input).await.unwrap(),
            Verdict::Confirmed {
                reason: "Folder visible".into()
            }
        );
        let requests = requests.await.unwrap();
        assert_eq!(requests.len(), count);
        assert!(requests[0].headers.starts_with("POST /verify HTTP/1.1"));
        assert_eq!(requests[0].body["input"]["target_roi"], json!(roi));
    }
}

#[tokio::test]
async fn hybrid_falls_back_to_systemone_with_ordered_screens_and_separate_stop_evidence() {
    let (url, requests) = fixture::http(vec![
        systemone(0.95, 0.25),
        systemone(0.05, 0.91),
        systemone(0.5, 0.5),
    ])
    .await;
    let verifier = verify::build(&profile("os_then_vlx", Some(url)), None).unwrap();
    let mut effect = check(Some(OsPredicate::FocusChanged));
    Arc::make_mut(&mut effect.after.frame).put_pixel(1, 1, image::Rgba([255; 4]));
    let result = verifier.assess(ctx(), effect.clone()).await.unwrap();
    let Verdict::Confirmed { reason } = result else {
        panic!("expected verified effect")
    };
    for value in ["0.95", "0.25", "4.125"] {
        assert!(reason.contains(value));
    }
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Uncertain { .. }
    ));

    let requests = requests.await.unwrap();
    let request = &requests[0];
    assert!(request.headers.starts_with("POST /v1/systemone HTTP/1.1"));
    let body = &request.body;
    assert!(body["state"].is_object());
    assert_eq!(body["questions"]["effect"]["noul"], effect.expected_effect);
    assert_eq!(
        body["questions"]["stop"]["noul"],
        effect.stop_condition.unwrap()
    );
    assert_eq!(body.as_object().unwrap().len(), 4);
    for (field, obs) in [("before", effect.before), ("after", effect.after)] {
        let data = body[field].as_str().unwrap();
        let png = STANDARD
            .decode(data.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        assert_eq!(
            image::load_from_memory(&png).unwrap().into_rgba8(),
            *obs.frame
        );
    }
}

#[tokio::test]
async fn cloud_verifier_requires_a_structured_verdict_and_keeps_clipboard_digests_local() {
    let (url, requests) = fixture::http(vec![
        json!({"choices":[{"message":{"content":r#"{"verdict":"confirmed","reason":"Folder visible"}"#}}]}),
        json!({"verdict":"contradicted","reason":"Still on desktop"}),
        json!({"verdict":"uncertain","reason":"Window is obscured"}),
        json!({"verdict":"probably","reason":"Maybe"}),
    ]).await;
    let mut config = profile("cloud-verify", Some(format!("{url}/v1/chat/completions")));
    config.model = Some("vision".into());
    let verifier = verify::build(&config, Some("test-token")).unwrap();
    let input = check(Some(OsPredicate::ClipboardMatches {
        expected_digest: 123456789123456,
        actual_digest: 123456789123457,
    }));
    assert!(matches!(
        verifier.assess(ctx(), input).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert_eq!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Confirmed {
            reason: "Folder visible".into()
        }
    );
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Uncertain { .. }
    ));
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await,
        Err(ModelError::Protocol(_))
    ));
    let requests = requests.await.unwrap();
    assert!(
        requests[0]
            .headers
            .to_lowercase()
            .contains("authorization: bearer test-token")
    );
    let body = &requests[0].body;
    assert!(!body.to_string().contains("12345678912345"));
    assert_eq!(body["model"], "vision");
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 3);
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(content[2]["type"], "image_url");
}

#[tokio::test]
async fn systemone_rejects_invalid_probabilities_and_negative_latency() {
    let mut invalid_latency = systemone(1., 1.);
    invalid_latency["usage"]["latency_ms"] = json!(-5);
    let (url, requests) = fixture::http(vec![
        systemone(1.1, 0.),
        systemone(1., -0.1),
        invalid_latency,
        json!({}),
    ])
    .await;
    let verifier = verify::build(&profile("systemone", Some(format!("{url}/v1"))), None).unwrap();
    for _ in 0..4 {
        assert!(matches!(
            verifier.assess(ctx(), check(None)).await,
            Err(ModelError::Protocol(_))
        ));
    }
    assert_eq!(requests.await.unwrap().len(), 4);
}

#[tokio::test]
async fn cancelled_or_expired_checks_never_publish_even_a_local_confirmation() {
    for adapter in ["systemone", "os", "os_then_vlx", "cloud-verify"] {
        let verifier =
            verify::build(&profile(adapter, Some("http://127.0.0.1:1".into())), None).unwrap();
        let input = check(Some(OsPredicate::ClipboardMatches {
            expected_digest: 3,
            actual_digest: 3,
        }));
        let cancelled = ctx();
        cancelled.cancellation_token.cancel();
        assert!(matches!(
            verifier.assess(cancelled, input.clone()).await,
            Err(ModelError::Cancelled)
        ));
        let mut expired = ctx();
        expired.deadline = tokio::time::Instant::now();
        assert!(matches!(
            verifier.assess(expired, input).await,
            Err(ModelError::DeadlineExceeded)
        ));
    }
}

#[derive(Default)]
struct TestDesktop(AtomicU64);

impl DesktopBackend for TestDesktop {
    fn observe(&self, _: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        async move {
            let id = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let mut obs = observation(id);
            obs.active_window = Some(window("editor", "Docs"));
            Ok(obs)
        }
        .boxed()
    }
    fn apply(
        &self,
        _: u64,
        _: Primitive,
        _: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        panic!("an offline benchmark cannot actuate the desktop")
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        stream::empty().boxed()
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        async { Ok(()) }.boxed()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            capture: true,
            ..Default::default()
        }
    }
}

struct Disabled;
impl Speech for Disabled {
    fn open(&self, _: Ctx, _: Input<Pcm>) -> Output<SpeechEvent> {
        stream::empty().boxed()
    }
}
impl Brain for Disabled {
    fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
        stream::empty().boxed()
    }
}

fn offline() -> ModelBundle {
    ModelBundle {
        decider: Arc::new(NoopDecider),
        speech: Arc::new(Disabled),
        brain: Arc::new(Disabled),
        motor: motor::build(&profile("direct", None), None).unwrap(),
        verify: verify::build(&profile("os", None), None).unwrap(),
        capabilities: ModelCapabilities::default(),
    }
}

fn read_samples(output: &Path) -> Vec<Value> {
    std::fs::read_to_string(output.join("samples.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn summary(output: &Path) -> Vec<Value> {
    serde_json::from_slice(&std::fs::read(output.join("summary.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn bench_writes_per_call_samples_and_matching_summaries_without_stub_timings() {
    let tmp = tempfile::tempdir().unwrap();
    let output = tmp.path().join("reports");
    let desktop = TestDesktop::default();
    bench::run_benchmarks(&output, &desktop, &offline(), None)
        .await
        .unwrap();
    let samples = read_samples(&output);
    let captures: Vec<_> = samples
        .iter()
        .filter(|s| s["metric"] == "capture")
        .collect();
    assert!(captures.len() > 1);
    assert_eq!(captures.len() as u64, desktop.0.load(Ordering::SeqCst));
    let mut times: Vec<_> = captures
        .iter()
        .map(|s| s["latency_ms"].as_f64().unwrap())
        .collect();
    times.sort_by(f64::total_cmp);
    let summaries = summary(&output);
    let capture = summaries.iter().find(|s| s["metric"] == "capture").unwrap();
    assert_eq!(capture["passed"], times.len());
    let os = summaries
        .iter()
        .find(|s| s["metric"] == "verify_os")
        .unwrap();
    assert_eq!(os["contradicted"], captures.len() - 1);
    assert_eq!(os["confirmed"], 0);
    assert_eq!(os["uncertain"], 0);
    assert_eq!(capture["p50_ms"], times[times.len().div_ceil(2) - 1]);
    assert_eq!(
        capture["p95_ms"],
        times[(times.len() * 95).div_ceil(100) - 1]
    );
    assert!(
        samples
            .iter()
            .any(|s| s["metric"] == "verify_os" && s["latency_ms"].is_number())
    );
    for metric in ["brain_ttft", "vla_step", "grounding", "os_gui_20"] {
        let row = samples.iter().find(|s| s["metric"] == metric).unwrap();
        assert_eq!(row["status"], "skipped");
        assert!(row["latency_ms"].is_null());
    }
    let mut csv = csv::Reader::from_path(output.join("summary.csv")).unwrap();
    assert!(csv.headers().unwrap().iter().any(|h| h == "p95_ms"));
    let records = csv.records().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(records.len(), summaries.len());
}

struct StreamingBrain;

impl Brain for StreamingBrain {
    fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
        stream::iter([
            Ok(BrainEvent::TextDelta(String::new())),
            Ok(BrainEvent::TextDelta("ready".into())),
        ])
        .chain(stream::pending())
        .boxed()
    }
}

#[tokio::test]
async fn bench_measures_real_grounder_error_systemone_usage_and_first_text_without_waiting_for_eof()
{
    let (ground_url, grounding) = fixture::http(vec![
        json!({"point":[0.25,0.2]}),
        json!({"point":[0.5,0.5]}),
        json!({"point":[0.25,0.8]}),
    ])
    .await;
    let (verify_url, verification) = fixture::http(vec![systemone(0.8, 0.1); 3]).await;
    let mut bundle = offline();
    let mut config = profile("openai-grounding", Some(ground_url));
    config.model = Some("LFM3-VL-2B".into());
    bundle.motor = motor::build(&config, None).unwrap();
    bundle.verify = verify::build(&profile("os_then_vlx", Some(verify_url)), None).unwrap();
    bundle.capabilities.visual_verification = true;
    bundle.brain = Arc::new(StreamingBrain);
    let tmp = tempfile::tempdir().unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        bench::run_benchmarks(tmp.path(), &TestDesktop::default(), &bundle, None),
    )
    .await
    .unwrap()
    .unwrap();
    let summaries = summary(tmp.path());
    let ground = summaries
        .iter()
        .find(|s| s["metric"] == "grounding")
        .unwrap();
    assert_eq!(ground["profile"], "LFM3-VL-2B");
    assert_eq!(ground["passed"], 2);
    assert_eq!(ground["failed"], 1);
    assert_eq!(ground["accuracy"], 2. / 3.);
    let samples = read_samples(tmp.path());
    let missed = samples
        .iter()
        .find(|s| s["metric"] == "grounding" && s["status"] == "failed")
        .unwrap();
    assert_eq!(missed["error_px"], 100.);
    let vlx = samples
        .iter()
        .find(|s| s["metric"] == "verify_systemone")
        .unwrap();
    assert_eq!(vlx["server_latency_ms"], 4.125);
    let visual_summary = summaries
        .iter()
        .find(|s| s["metric"] == "verify_systemone")
        .unwrap();
    assert_eq!(visual_summary["server_p50_ms"], 4.125);
    assert_eq!(visual_summary["confirmed"], 3);
    assert!(vlx["latency_ms"].is_number());
    assert!(
        samples
            .iter()
            .any(|s| s["metric"] == "brain_ttft" && s["latency_ms"].is_number())
    );
    assert_eq!(verification.await.unwrap().len(), 3);
    let requests = grounding.await.unwrap();
    let content = &requests[0].body["messages"][0]["content"];
    let data = content[1]["image_url"]["url"].as_str().unwrap();
    let png = STANDARD
        .decode(data.strip_prefix("data:image/png;base64,").unwrap())
        .unwrap();
    let frame = image::load_from_memory(&png).unwrap().into_rgba8();
    assert_eq!(frame.get_pixel(25, 10).0, [255, 0, 255, 255]);
}

#[tokio::test]
async fn vla_bench_separates_handshake_wire_step_and_server_cache_evidence() {
    use fixture::ws;
    let desktop = Arc::new(TestDesktop::default());
    let captures = desktop.clone();
    let (tcp, url) = ws::listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, sid) = ws::begin(tcp).await;
        let count_at_handshake = captures.0.load(Ordering::SeqCst);
        for id in 0..20 {
            let obs = ws::ack(&mut socket, &sid).await;
            assert_eq!(obs["frame_id"], id);
            if obs["request"] == true {
                let mut packet = ws::actions(&obs, "none");
                if id != 16 {
                    packet["old_frame_id"] = json!(if id < 6 { id } else { id - 6 });
                    packet["cache"] = json!({
                        "global_hit":id == 4 || id == 8,
                        "fovea_hit":id == 4 || id == 12,
                        "frame_hits":if id == 0 { 1 } else { 2 },
                        "frame_misses":if id == 0 { 1 } else { 0 },
                    });
                }
                ws::send(&mut socket, packet).await;
            }
        }
        ws::end(&mut socket, &sid).await;
        count_at_handshake
    });
    let mut bundle = offline();
    bundle.motor = motor::build(&profile("vla-msgpack", Some(url)), None).unwrap();
    bundle.capabilities.continuous_motor = true;
    let tmp = tempfile::tempdir().unwrap();
    bench::run_benchmarks(tmp.path(), &*desktop, &bundle, None)
        .await
        .unwrap();
    let samples = read_samples(tmp.path());
    let steps: Vec<_> = samples
        .iter()
        .filter(|s| s["metric"] == "vla_step")
        .collect();
    assert_eq!(steps.len(), 5);
    assert!(
        samples
            .iter()
            .any(|s| s["metric"] == "vla_handshake" && s["latency_ms"].is_number())
    );
    for (step, cache) in steps
        .iter()
        .zip(["cold", "exact", "global_only", "fovea_only"])
    {
        assert_eq!(step["cache"], cache);
        assert_eq!(step["inference_ms"], 12.5);
        assert!(step["latency_ms"].is_number());
    }
    assert_eq!(steps[1]["observation_id"], 5);
    assert_eq!(
        steps[1]["worker_cache"],
        json!({
            "frame_hits":2, "frame_misses":0, "global_hit":true, "fovea_hit":true
        })
    );
    assert_eq!(steps[2]["old_frame_id"], 2);
    assert!(steps[4]["old_frame_id"].is_null());
    assert!(steps[4]["cache"].is_null());
    let summary = summary(tmp.path());
    assert!(
        summary
            .iter()
            .any(|s| s["metric"] == "vla_step" && s["cache"] == "exact" && s["p95_ms"].is_number())
    );
    assert!(
        server.await.unwrap() < 20,
        "VLA should begin while captures are still arriving"
    );
}

#[tokio::test]
async fn named_grounder_comparison_reuses_a_real_frame_and_keeps_results_separate() {
    let (a_url, a_requests) = fixture::http(vec![json!({"point":[0.0,0.5]})]).await;
    let (b_url, b_requests) = fixture::http(vec![json!({"point":[0.01,0.5]})]).await;
    let a = motor::build(&profile("openai-grounding", Some(a_url)), None).unwrap();
    let b = motor::build(&profile("openai-grounding", Some(b_url)), None).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let options = bench::BenchOptions {
        grounders: &[("one", &*a), ("two", &*b)],
        targets: &[bench::GroundingCase {
            query: "Left edge".into(),
            expected: deskdive::desktop::NormPoint { x: 0., y: 0.5 },
            tolerance_px: 1.,
        }],
    };
    bench::run_benchmarks_with(
        tmp.path(),
        &TestDesktop::default(),
        &offline(),
        None,
        options,
    )
    .await
    .unwrap();
    let a_request = &a_requests.await.unwrap()[0].body;
    let b_request = &b_requests.await.unwrap()[0].body;
    assert_eq!(a_request["messages"], b_request["messages"]);
    let rows = summary(tmp.path());
    let first = rows.iter().find(|s| s["profile"] == "one").unwrap();
    assert_eq!(first["accuracy"], 1.);
    let second = rows.iter().find(|s| s["profile"] == "two").unwrap();
    assert_eq!(second["accuracy"], 0.);
    assert_eq!(second["mean_error_px"], 2.);
}

#[tokio::test]
async fn invalid_ground_truth_is_rejected_before_capturing_or_writing_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let desktop = TestDesktop::default();
    let bad = bench::GroundingCase {
        query: "Line".into(),
        expected: deskdive::desktop::NormPoint { x: 1., y: 0.2 },
        tolerance_px: f64::NAN,
    };
    let options = bench::BenchOptions {
        targets: &[bad],
        ..Default::default()
    };
    let result = bench::run_benchmarks_with(tmp.path(), &desktop, &offline(), None, options).await;
    assert!(matches!(
        result,
        Err(bench::BenchError::Model(ModelError::Config(_)))
    ));
    assert_eq!(desktop.0.load(Ordering::SeqCst), 0);
    assert!(!tmp.path().join("summary.csv").exists());
}

#[tokio::test]
async fn protocol_errors_are_counted_but_cannot_supply_a_latency_or_an_accuracy() {
    let (url, server) = fixture::http(vec![json!({"choices":[]}); 3]).await;
    let mut bundle = offline();
    bundle.motor = motor::build(&profile("openai-grounding", Some(url)), None).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    bench::run_benchmarks(tmp.path(), &TestDesktop::default(), &bundle, None)
        .await
        .unwrap();
    server.await.unwrap();
    let rows = summary(tmp.path());
    let result = rows.iter().find(|s| s["metric"] == "grounding").unwrap();
    assert_eq!(result["failed"], 3);
    assert_eq!(result["count"], 0);
    assert!(result["p50_ms"].is_null() && result["accuracy"].is_null());
}

#[tokio::test]
async fn cancelling_systemone_while_waiting_for_a_response_stops_the_request() {
    use tokio::{
        net::TcpListener,
        time::{Duration, timeout},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/systemone", listener.local_addr().unwrap());
    let verifier = verify::build(&profile("systemone", Some(endpoint)), None).unwrap();
    let context = ctx();
    let cancel = context.cancellation_token.clone();
    let task = tokio::spawn(verifier.assess(context, check(None)));
    let (mut socket, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let request = fixture::request(&mut socket).await;
    assert!(request.headers.starts_with("POST /v1/systemone HTTP/1.1"));
    cancel.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap(),
        Err(ModelError::Cancelled)
    ));
}

#[test]
fn frame_gate_compares_against_the_acknowledged_scene() {
    use deskdive::{
        desktop::{MonitorInfo, Rect},
        frame::{FrameGate, FrameReason},
    };
    let mut gate = FrameGate::default();
    let mut first = observation(1);
    first.bounds = Rect {
        x: -400,
        y: 20,
        width: 1024,
        height: 640,
    };
    first.frame = Arc::new(image::RgbaImage::new(512, 320));
    first.active_window = Some(window("1", "old"));
    assert_eq!(gate.observe(&first).reason, FrameReason::Initial);
    gate.mark_sent(1);
    let mut next = first.clone();
    next.observation_id = 2;
    Arc::make_mut(&mut next.frame).put_pixel(21, 11, image::Rgba([255; 4]));
    let changed = gate.observe(&next);
    assert_eq!(changed.reason, FrameReason::ContentChanged);
    assert!(changed.send_frame);
    assert_eq!(
        changed.dirty_rect,
        Some(Rect {
            x: -360,
            y: 40,
            width: 4,
            height: 4
        })
    );
    assert_eq!(gate.observe(&next), changed);
    let same = gate.observe(&first);
    assert_eq!(same.reason, FrameReason::Unchanged);
    assert!(!same.send_frame);
    assert_eq!(same.dirty_rect, None);
    next.frame = first.frame.clone();
    next.active_window = Some(window("2", "new"));
    let focus = gate.observe(&next);
    assert_eq!(focus.reason, FrameReason::FocusChanged);
    assert!(focus.os_delta.focus_changed && focus.os_delta.title_changed);
    assert_eq!(focus.dirty_rect, None);
    gate.mark_sent(2);
    next.monitors.push(MonitorInfo {
        id: "left".into(),
        bounds: next.bounds,
        scale_factor: 1.,
        primary: true,
        work_area: None,
    });
    assert_eq!(gate.observe(&next).reason, FrameReason::MonitorChanged);
    next.monitors.clear();
    next.bounds.x += 1;
    assert_eq!(gate.observe(&next).reason, FrameReason::GeometryChanged);
}

#[tokio::test]
async fn distant_equal_luma_edit_cannot_confirm_the_blinking_target() {
    let mut input = check(None);
    let bounds = input.before.bounds;
    input.target_roi = Some(deskdive::desktop::Rect {
        width: 60,
        ..bounds
    });
    Arc::make_mut(&mut input.before.frame).put_pixel(99, 45, image::Rgba([0, 128, 15, 255]));
    let after = Arc::make_mut(&mut input.after.frame);
    after.put_pixel(99, 45, image::Rgba([255, 0, 0, 255]));
    for y in 10..26 {
        after.put_pixel(10, y, image::Rgba([255; 4]));
    }
    let verifier = verify::build(&profile("os", None), None).unwrap();
    assert!(matches!(
        verifier.assess(ctx(), input).await.unwrap(),
        Verdict::Uncertain { .. }
    ));
}

#[tokio::test]
async fn cloud_roi_resolves_caret_jitter_and_transitions_locally() {
    use deskdive::frame::{FrameGate, RoiComparison};
    let mut input = check(None);
    let roi = input.before.bounds;
    let gate = FrameGate::default();
    let mut config = profile("cloud-verify", Some("http://127.0.0.1:1/v1".into()));
    config.model = Some("vision".into());
    let verifier = verify::build_with_roi(&config, None, roi).unwrap();
    let compare = |c: &Check| gate.compare_roi(&c.before, &c.after, roi);
    for p in Arc::make_mut(&mut input.after.frame).pixels_mut() {
        p[0] += 2;
    }
    assert_eq!(compare(&input), RoiComparison::Unchanged);
    for y in 10..26 {
        Arc::make_mut(&mut input.after.frame).put_pixel(10, y, image::Rgba([255; 4]));
    }
    assert_eq!(compare(&input), RoiComparison::CursorFlickerOnly);
    assert!(matches!(
        verifier.assess(ctx(), input.clone()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    for x in 11..35 {
        Arc::make_mut(&mut input.after.frame).put_pixel(x, 12, image::Rgba([255; 4]));
    }
    assert_eq!(compare(&input), RoiComparison::MeaningfulChange);
    assert!(matches!(
        verifier.assess(ctx(), input.clone()).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    input.predicate = Some(OsPredicate::ClipboardMatches {
        expected_digest: 1,
        actual_digest: 2,
    });
    assert!(matches!(
        verifier.assess(ctx(), input.clone()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert_eq!(
        gate.compare_roi(
            &input.before,
            &input.after,
            deskdive::desktop::Rect {
                x: roi.x - 1,
                ..roi
            }
        ),
        RoiComparison::Inconclusive
    );
    input.after.frame = Arc::new(image::RgbaImage::new(100, 50));
    assert_eq!(compare(&input), RoiComparison::Inconclusive);
}

#[test]
fn dirty_bounds_cover_the_source_bin_on_a_scaled_capture() {
    use deskdive::frame::{FrameGate, FrameSignature};
    let mut obs = observation(1);
    obs.bounds.width = 600;
    obs.bounds.height = 320;
    obs.frame = Arc::new(image::RgbaImage::new(300, 160));
    let mut gate = FrameGate::default();
    gate.observe(&obs);
    gate.mark_sent(1);
    obs.observation_id = 2;
    Arc::make_mut(&mut obs.frame).put_pixel(3, 0, image::Rgba([255; 4]));
    let signature = FrameSignature::new(&obs.frame);
    assert_eq!(signature.luma[3], 255);
    assert_eq!(
        signature.digest,
        xxhash_rust::xxh3::xxh3_64(signature.luma.as_slice())
    );
    let dirty = gate.observe(&obs).dirty_rect.unwrap();
    assert_eq!((dirty.x, dirty.width), (-194, 2));
}

#[tokio::test]
async fn explicit_max_size_preserves_one_observation_native_geometry_and_pointer() {
    use deskdive::{
        control::{ControlConfig, start_control},
        desktop::{FakeDesktop, MonitorInfo, Rect},
        host::{ExternalHost, ExternalReply, ExternalRequest, LocalHost, ObserveResult},
        models::routing::{RoutingConfig, build_models},
        overlay::FakeOverlay,
    };
    let bounds = Rect {
        x: -301,
        y: -10,
        width: 301,
        height: 171,
    };
    let monitor = MonitorInfo {
        id: "retina".into(),
        bounds,
        scale_factor: 2.,
        primary: true,
        work_area: None,
    };
    let desktop = Arc::new(FakeDesktop::with_monitors(vec![monitor.clone()]).unwrap());
    let control = start_control(
        ControlConfig::default(),
        desktop.clone(),
        Arc::new(FakeOverlay::new()),
        None,
        build_models(&RoutingConfig::default()).unwrap(),
    )
    .await
    .unwrap();
    let host = LocalHost::new(control.clone());
    let ExternalReply::Registered(caps) =
        host.request(ExternalRequest::RegisterClient).await.unwrap()
    else {
        panic!("registration")
    };
    let roi = Rect {
        x: -250,
        y: 0,
        width: 120,
        height: 80,
    };
    for (index, (roi, max_size, source, delivered)) in [
        (None, Some((101, 100)), (101, 57), (101, 57)),
        (Some(roi), Some((60, 60)), (301, 171), (60, 40)),
        (None, None, (301, 171), (301, 171)),
    ]
    .into_iter()
    .enumerate()
    {
        let ExternalReply::Image {
            result: ObserveResult::Full(frame),
            viewport,
        } = host
            .request(ExternalRequest::Observe {
                client: caps.client_scope,
                include_image: true,
                monitor_id: Some(monitor.id.clone()),
                max_size,
                roi,
                since_observation_id: None,
                full_desktop: false,
            })
            .await
            .unwrap()
        else {
            panic!("full clean image")
        };
        let history = desktop.observation_metadata();
        assert_eq!(history.len(), index + 1);
        assert_eq!(history[index].monitor_id.as_deref(), Some("retina"));
        assert_eq!(history[index].frame_size, source);
        assert_eq!(history[index].observation_id, frame.observation_id);
        assert_eq!(viewport.source.observation_id.get(), frame.observation_id);
        assert_eq!(viewport.source_raster, source);
        assert_eq!(viewport.delivered_raster, delivered);
        assert_eq!(viewport.source_bounds, bounds);
        assert_eq!(frame.bounds, bounds);
        assert_eq!(frame.monitors.as_slice(), std::slice::from_ref(&monitor));
        let point = frame.pointer.unwrap().point;
        assert_eq!(point.to_pixel(bounds).unwrap(), (bounds.x, bounds.y));
        let decoded = image::load_from_memory(&frame.image).unwrap();
        assert_eq!((decoded.width(), decoded.height()), delivered);
    }
    assert_eq!(host.jpeg_encodes(), 3);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn decider_backends_bound_history_and_validate_indices() {
    use deskdive::models::{AddressabilityVerdict, RerankInput, RerankVerdict, decider};
    for (adapter, path) in [
        ("sglang-omni", "/v1/chat/completions"),
        ("ollama", "/api/chat"),
        ("vlx", "/v1/decider"),
    ] {
        let replies = [
            json!({"verdict":"command"}),
            json!({"verdict":"selected","index":2}),
        ];
        let (url, requests) = fixture::http(
            replies
                .into_iter()
                .map(|reply| match adapter {
                    "ollama" => json!({"message":{"content":reply.to_string()}}),
                    "sglang-omni" => json!({"choices":[{"message":{"content":reply.to_string()}}]}),
                    _ => reply,
                })
                .collect(),
        )
        .await;
        let mut cfg = profile(adapter, Some(url));
        cfg.model = Some("short".into());
        let remote = decider::build(&cfg, None).unwrap();
        let mut lines = vec!["discard".into(); 4];
        lines.extend(vec!["界".repeat(300); 8]);
        assert_eq!(
            remote
                .addressability_with_context(ctx(), "that one?".into(), lines)
                .await
                .unwrap(),
            AddressabilityVerdict::Command
        );
        let input = RerankInput {
            query: "item".into(),
            candidates: vec!["A".into(), "B".into()],
            frame: Some(observation(1).frame),
        };
        assert_eq!(
            remote.rerank_candidates(ctx(), input).await.unwrap(),
            RerankVerdict::Uncertain
        );
        let req = requests.await.unwrap();
        assert!(req[0].headers.starts_with(&format!("POST {path} HTTP")));
        let body = req[0].body.to_string();
        assert!(!body.contains("discard"));
        assert_eq!(body.matches('界').count(), 2000);
        assert!(!body.contains("base64,"));
        let image = &req[1].body;
        match adapter {
            "ollama" => {
                assert_eq!(image["format"], "json");
                assert!(
                    image["messages"][0]["images"][0]
                        .as_str()
                        .unwrap()
                        .starts_with("iVBOR")
                );
            }
            "vlx" => assert_eq!(image["images"].as_array().unwrap().len(), 1),
            _ => assert_eq!(image["messages"][0]["content"][1]["type"], "image_url"),
        }
    }
}

#[tokio::test]
async fn injected_decider_receives_frames_only_after_local_evidence_runs_out() {
    use deskdive::models::LocalDecider;
    let verifier = verify::build_with_decider(Arc::new(LocalDecider::default()), None);
    let input = check(Some(OsPredicate::ClipboardMatches {
        expected_digest: 1,
        actual_digest: 1,
    }));
    assert!(matches!(
        verifier.assess(ctx(), input).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
}

#[tokio::test]
async fn composite_decider_only_sends_ambiguous_evidence() {
    use deskdive::models::{RerankInput, RerankVerdict, VerifyFramesInput, decider};
    let (url, requests) = fixture::http(vec![
        json!({"verdict":"selected","index":1}),
        systemone(0.8, 0.1),
    ])
    .await;
    let cfg = profile("systemone", Some(format!("{url}/v1/systemone")));
    let d = decider::composite::build(&cfg, None, vec![]).unwrap();
    let mut list = RerankInput {
        query: "Open".into(),
        candidates: vec!["Open".into(), "Open file".into()],
        frame: None,
    };
    assert_eq!(
        d.rerank_candidates(ctx(), list.clone()).await.unwrap(),
        RerankVerdict::Selected { index: 0 }
    );
    list.query = "first document".into();
    assert_eq!(
        d.rerank_candidates(ctx(), list).await.unwrap(),
        RerankVerdict::Selected { index: 1 }
    );
    let mut pair = VerifyFramesInput {
        before: observation(1).frame,
        after: observation(2).frame,
        expected_effect: "changed".into(),
        stop_condition: None,
    };
    assert!(matches!(
        d.verify_frames(ctx(), pair.clone()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    Arc::make_mut(&mut pair.after).put_pixel(3, 2, image::Rgba([250; 4]));
    assert!(matches!(
        d.verify_frames(ctx(), pair).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    let requests = requests.await.unwrap();
    assert_eq!(requests[0].body["mode"], "rerank");
    assert!(requests[1].headers.starts_with("POST /v1/systemone "));
}

#[tokio::test]
async fn paid_decider_rejects_exhausted_budget_cancellation_and_oversized_input_before_connecting()
{
    use deskdive::models::{BudgetGuard, decider};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let d = decider::build(
        &profile(
            "openai-compat",
            Some(format!("http://{}", listener.local_addr().unwrap())),
        ),
        Some("token"),
    )
    .unwrap();
    let mut exhausted = ctx();
    exhausted.budget = Some(BudgetGuard::new(|| true));
    assert!(matches!(
        d.addressability(exhausted, "hello".into()).await,
        Err(ModelError::Unavailable(_))
    ));
    let cancelled = ctx();
    cancelled.cancellation_token.cancel();
    assert!(matches!(
        d.addressability(cancelled, "hello".into()).await,
        Err(ModelError::Cancelled)
    ));
    assert!(matches!(
        d.addressability(ctx(), "a".repeat(4001)).await,
        Err(ModelError::Config(_))
    ));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn visual_verification_bounds_the_entire_http_response() {
    use std::time::Duration;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut p = profile(
        "cloud-verify",
        Some(format!("http://{}", listener.local_addr().unwrap())),
    );
    p.timeout_secs = Some(1);
    let verify = verify::build(&p, None).unwrap();
    let mut assessment = verify.assess(ctx(), check(None));
    let (_socket, _) = tokio::select! {
        request = listener.accept() => request.unwrap(),
        verdict = &mut assessment => panic!("{verdict:?}"),
    };
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(matches!(
        tokio::time::timeout(Duration::from_millis(10), assessment).await,
        Ok(Err(ModelError::DeadlineExceeded))
    ));
}

#[test]
fn dependent_evidence_requires_current_clean_delivery_and_fresh_capture() {
    use deskdive::{
        control::RefusalCode::{ObservationExpired, StaleContext, StreamStalled},
        desktop::{
            ObservationIndex, ObservationRef, ObservationStamp, Rect,
            index::{Freshness, ObservationScope, ProposalEvidence, Publication},
        },
        host::ClientId,
        models::{FrameDelivery, FrameRecipient, FrameView},
        surface::{SurfaceBindingRef, frame::FrameSequence},
    };
    use std::time::Duration;
    use tokio::time::Instant;

    let scope = ObservationScope {
        instance_id: uuid::Uuid::nil(),
        session_id: "verification",
        binding: SurfaceBindingRef {
            surface_id: 5,
            binding_generation: 1,
        },
    };
    let start = Instant::now();
    let stamp = ObservationStamp {
        observation: ObservationRef {
            surface_id: 5,
            observation_id: 887.try_into().unwrap(),
        },
        acquired_at: start,
        bounds: Rect {
            x: -200,
            y: 50,
            width: 201,
            height: 101,
        },
        raster: (101, 51),
        topology_revision: 1,
        layout_revision: 1,
        source_revision: 1,
        scene_revision: 1,
    };
    let recipient = FrameRecipient::Client(ClientId(uuid::Uuid::nil()));
    let proposal = |stamp: ObservationStamp| ProposalEvidence {
        observation: stamp.observation,
        retained: Some(stamp.observation),
        scene_revision: stamp.scene_revision,
        recipient,
        stream_generation: 7,
        delivery: Some(FrameDelivery {
            source: stamp.observation,
            recipient,
            frame: FrameSequence {
                stream_generation: 7,
                sequence: 1,
            },
            view: FrameView::Clean,
            acknowledged_baseline: None,
        }),
        region: None,
        target_region: None,
    };
    let fresh = |now_mono_us| Freshness::External {
        instance_start: start,
        now_mono_us,
        frame_period_us: 100_000,
        max_age_us: None,
    };
    let mut index = ObservationIndex::new(scope);
    index.publish(scope, Publication::Capture(stamp)).unwrap();
    let evidence = proposal(stamp);
    assert_eq!(index.eligible(scope, &evidence, fresh(250_000)), Ok(&stamp));
    // Neither lack of a live raster nor expired capture time is a stale-context error.
    assert_eq!(
        index.eligible(
            scope,
            &ProposalEvidence {
                retained: None,
                ..proposal(stamp)
            },
            fresh(1)
        ),
        Err(ObservationExpired)
    );
    assert_eq!(
        index.eligible(scope, &evidence, fresh(250_001)),
        Err(ObservationExpired)
    );
    for publication in [Publication::Heartbeat, Publication::Repeat] {
        index.publish(scope, publication).unwrap();
    }
    assert_eq!(
        index.eligible(scope, &evidence, fresh(500_000)),
        Err(StreamStalled)
    );
    assert_eq!(
        index.lookup(scope, stamp.observation).unwrap().acquired_at,
        start
    );

    let next = ObservationStamp {
        observation: ObservationRef {
            observation_id: 888.try_into().unwrap(),
            ..stamp.observation
        },
        acquired_at: start + Duration::from_micros(500_000),
        scene_revision: 2,
        ..stamp
    };
    index.publish(scope, Publication::Capture(next)).unwrap();
    assert_eq!(
        index.eligible(scope, &evidence, fresh(500_000)),
        Err(StaleContext)
    );
    let delivered = proposal(next).delivery.unwrap();
    for delivery in [
        None,
        Some(FrameDelivery {
            view: FrameView::Decorated,
            ..delivered
        }),
        Some(FrameDelivery {
            source: stamp.observation,
            ..delivered
        }),
        Some(FrameDelivery {
            frame: FrameSequence {
                stream_generation: 6,
                ..delivered.frame
            },
            ..delivered
        }),
        Some(FrameDelivery {
            recipient: FrameRecipient::Client(ClientId(uuid::Uuid::from_u128(1))),
            ..delivered
        }),
    ] {
        assert_eq!(
            index.eligible(
                scope,
                &ProposalEvidence {
                    delivery,
                    ..proposal(next)
                },
                fresh(500_000)
            ),
            Err(StaleContext)
        );
    }
    assert_eq!(
        index.eligible(scope, &proposal(next), fresh(500_000)),
        Ok(&next)
    );
    for (code, wire) in [
        (StaleContext, "stale_context"),
        (ObservationExpired, "observation_expired"),
        (StreamStalled, "stream_stalled"),
    ] {
        assert_eq!(serde_json::to_value(code).unwrap(), wire);
    }
}

#[test]
fn retained_task_verdicts_survive_conversation_eviction_and_memory_reload() {
    use deskdive::{
        config::{MemoryRevision, MemorySnapshot},
        context::{SessionContext, TaskRecord},
        control::{
            DispatchDisposition, Effect, ExecutionEpoch, ProposalOrigin, StepRef,
            VerificationDisposition,
        },
        desktop::ObservationRef,
    };
    let mut context = SessionContext::default();
    let observation = |id: u64| ObservationRef {
        surface_id: 5,
        observation_id: id.try_into().unwrap(),
    };
    let dispositions = [
        VerificationDisposition::Confirmed,
        VerificationDisposition::Contradicted,
        VerificationDisposition::Uncertain,
        VerificationDisposition::Unavailable,
    ];
    for (i, disposition) in dispositions.into_iter().enumerate() {
        let proposal_id = i as u64 + 1;
        let step = StepRef {
            origin: ProposalOrigin {
                session_id: "verification".into(),
                epoch: ExecutionEpoch(1),
                generation_id: 1,
                turn_id: proposal_id,
            },
            proposal_id,
            step_index: 0,
        };
        let mut actuation = TaskRecord::new(step.clone(), Effect::DesktopInput);
        actuation.dispatch = Some(DispatchDisposition::Dispatched);
        actuation.evidence.dispatched_against = Some(observation(887 + 2 * proposal_id));
        context.record_task(actuation);
        let mut verified = TaskRecord::new(step, Effect::DesktopInput);
        verified.verification = Some(disposition);
        if disposition != VerificationDisposition::Unavailable {
            verified.evidence.observed_after = Some(observation(888 + 2 * proposal_id));
        }
        context.record_task(verified);
    }
    let retained = context.tasks.clone();
    for id in 1..=40 {
        context.commit_turn(id, &"x".repeat(150), "next");
    }
    assert!(context.local_evictions > 0);
    context
        .reload_memory(Some(MemorySnapshot {
            profile: Default::default(),
            revision: MemoryRevision(1),
            text: "reference".into(),
        }))
        .unwrap();
    context.begin_flush();
    context.finish_flush("replacement summary");
    assert_eq!(context.tasks, retained);
    let projection = context.interactive_projection();
    assert_eq!(projection.tasks.len(), dispositions.len());
    for (outcome, disposition) in projection.tasks.iter().zip(dispositions) {
        assert_eq!(outcome.dispatch, Some(DispatchDisposition::Dispatched));
        assert_eq!(outcome.verification, Some(disposition));
    }
}

#[cfg(target_os = "linux")]
mod w34_native_settlement {
    use super::*;
    use deskdive::{
        control::{
            DispatchDisposition, HeldInputState, ResultMsg, Update, VerificationDisposition,
            start_control,
        },
        desktop::{MouseButton, NormPoint},
        models::{MotorGoal, Target, Verify},
        session_events::{SessionEventStream, SessionFact},
    };

    struct FixedVerification(Option<Verdict>);

    #[tokio::test]
    async fn stale_post_action_samples_cannot_reach_verification_or_replay_input() {
        for stale_count in [1, 2] {
            let io = Arc::new(support::Harness::default());
            let control = io.start().await;
            let mut old = control.observe(Default::default()).await.unwrap();
            old.captured_at -= std::time::Duration::from_secs(1);
            io.observations
                .lock()
                .unwrap()
                .extend(std::iter::repeat_n(old, stale_count));
            let start = tokio::time::Instant::now();
            let result = control
                .submit(
                    support::envelope(&control.status().await.unwrap()),
                    support::query_click("Save"),
                )
                .await
                .unwrap();
            assert_eq!(io.applied.lock().unwrap().len(), 1);
            if stale_count == 1 {
                assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
                assert!(io.checks.lock().unwrap()[0].after.captured_at >= start);
            } else {
                assert!(
                    matches!(result, ResultMsg::AppliedUnverified { .. }),
                    "{result:?}"
                );
                assert!(io.checks.lock().unwrap().is_empty());
                assert!(control.status().await.unwrap().observation_id.is_none());
            }
            control.stop().await.unwrap();
        }
    }

    impl Verify for FixedVerification {
        fn assess(&self, _: Ctx, check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
            assert_ne!(check.before.observation_id, check.after.observation_id);
            let result = self.0.clone().ok_or(ModelError::DeadlineExceeded);
            Box::pin(async move { result })
        }
    }

    #[tokio::test]
    async fn drag_binds_the_drop_window_at_admission_and_dispatch() {
        use deskdive::{
            control::Action,
            desktop::{CheckResult, TargetBinding, WindowIdentity},
        };

        struct Desktop {
            io: Arc<support::Harness>,
            drop_app: &'static str,
            drift: bool,
            drop_hits: AtomicU64,
        }
        impl DesktopBackend for Desktop {
            fn hit_window(
                &self,
                point: (i32, i32),
                window: &WindowIdentity,
            ) -> Option<WindowIdentity> {
                if point == (140, 250) {
                    return Some(window.clone());
                }
                assert_eq!(point, (459, 250));
                let n = self.drop_hits.fetch_add(1, Ordering::SeqCst);
                let changed = self.drift && n > 0;
                Some(WindowIdentity {
                    id: if changed { "new" } else { "drop" }.into(),
                    app: Some(self.drop_app.into()),
                    ..window.clone()
                })
            }
            fn observe(
                &self,
                request: CaptureRequest,
            ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
                self.io.observe(request)
            }
            fn preflight<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
                self.io.preflight(target)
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

        for (drop_app, drift) in [("Blocked", false), ("Files", false), ("Files", true)] {
            let io = Arc::new(support::Harness::default());
            let desktop = Arc::new(Desktop {
                io: io.clone(),
                drop_app,
                drift,
                drop_hits: AtomicU64::new(0),
            });
            let mut cfg = support::config();
            cfg.boundaries.blocked_apps.push("Blocked".into());
            let mut models = offline();
            models.verify = io.clone();
            let c = start_control(cfg, desktop.clone(), io.clone(), None, models)
                .await
                .unwrap();
            c.observe(Default::default()).await.unwrap();
            let drag = Update::Ready(Action::Drag {
                from: Target::Point(NormPoint { x: 0.25, y: 0.5 }),
                to: Target::Point(NormPoint { x: 0.75, y: 0.5 }),
            });
            let result = c
                .submit(support::envelope(&c.status().await.unwrap()), drag)
                .await
                .unwrap();
            if drop_app == "Blocked" {
                assert_eq!(result, ResultMsg::Failed("policy_denied".into()));
            } else if drift {
                assert!(matches!(result, ResultMsg::Failed(_)), "{result:?}");
                assert!(desktop.drop_hits.load(Ordering::SeqCst) >= 2);
            } else {
                assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
            }
            assert_eq!(
                io.applied.lock().unwrap().len(),
                usize::from(drop_app == "Files" && !drift)
            );
            c.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn denied_actions_cover_resolved_paste_chords_and_literal_text() {
        use deskdive::control::policy::ActionClass;

        for (target, class) in [("", ActionClass::Key), ("contents", ActionClass::Text)] {
            let io = Arc::new(support::Harness::default());
            let mut config = support::config();
            config.boundaries.blocked_actions.push(class);
            let control = io.start_with_config(config).await;
            let update = Update::SemanticAction {
                intent: "clipboard_paste".into(),
                target: target.into(),
                expected_effect: "Text inserted".into(),
            };
            let result = control
                .submit(support::envelope(&control.status().await.unwrap()), update)
                .await
                .unwrap();
            assert_eq!(
                result,
                ResultMsg::Failed("policy_denied".into()),
                "{class:?}"
            );
            assert!(io.applied.lock().unwrap().is_empty());
            control.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn semantic_click_dispatch_and_verification_have_independent_lineage() {
        for (verdict, expected) in [
            (
                Some(Verdict::Confirmed {
                    reason: "matched".into(),
                }),
                VerificationDisposition::Confirmed,
            ),
            (
                Some(Verdict::Contradicted {
                    reason: "unchanged".into(),
                }),
                VerificationDisposition::Contradicted,
            ),
            (
                Some(Verdict::Uncertain {
                    reason: "ambiguous".into(),
                }),
                VerificationDisposition::Uncertain,
            ),
            (None, VerificationDisposition::Unavailable),
        ] {
            let io = Arc::new(support::Harness::default());
            let mut config = support::config();
            config.session_events.enabled = true;
            let mut models = offline();
            models.motor = io.clone();
            models.verify = Arc::new(FixedVerification(verdict.clone()));
            let c = start_control(config, io.clone(), io.clone(), None, models)
                .await
                .unwrap();
            let submit = |intent: &str, target: &str| {
                let update = Update::SemanticAction {
                    intent: intent.into(),
                    target: target.into(),
                    expected_effect: "Selection changes".into(),
                };
                let c = c.clone();
                async move {
                    c.submit(support::envelope(&c.status().await.unwrap()), update)
                        .await
                        .unwrap()
                }
            };
            assert!(matches!(
                submit("focus_window", "Editor").await,
                ResultMsg::Verified(_)
            ));
            assert!(io.applied.lock().unwrap().is_empty());
            assert!(io.goals.lock().unwrap().is_empty());
            let result = submit("click", "Save").await;
            if matches!(verdict, Some(Verdict::Uncertain { .. })) {
                assert_eq!(result.wire_payload()["retryable"], false);
            }
            match (verdict, result) {
                (
                    Some(Verdict::Uncertain { reason }),
                    ResultMsg::AppliedUnverified { reason: actual, .. },
                ) => {
                    assert_eq!(actual, reason);
                }
                (Some(expected), ResultMsg::Verified(evidence)) => {
                    assert_eq!(evidence.verdict, expected)
                }
                (None, ResultMsg::AppliedUnverified { .. }) => {}
                other => panic!("{other:?}"),
            }
            assert!(io.goals.lock().unwrap().iter().any(|goal| matches!(goal, MotorGoal::Locate { query: Target::Query(query) } | MotorGoal::Click { query: Target::Query(query), .. } if query == "Save")));
            let (dispatched_id, primitive) = io.applied.lock().unwrap()[0].clone();
            assert_eq!(io.applied.lock().unwrap().len(), 1);
            let bounds = deskdive::desktop::Rect {
                x: -20,
                y: 10,
                width: 640,
                height: 480,
            };
            assert_eq!(
                primitive,
                Primitive::Click {
                    point: NormPoint::from_pixel(bounds, 140, 369).unwrap(),
                    button: MouseButton::Left,
                    count: 1,
                }
            );
            let facts = c.session_events().await.unwrap().read_after(0);
            let settlements: Vec<_> = facts
                .iter()
                .filter_map(|event| match &event.fact {
                    SessionFact::ActuationSettled {
                        step,
                        dispatch,
                        adapter_received,
                        application,
                        held_inputs,
                        evidence,
                        ..
                    } => {
                        assert_eq!(held_inputs.state, HeldInputState::Known);
                        assert_eq!(
                            (
                                held_inputs.keys,
                                held_inputs.buttons,
                                held_inputs.modifiers,
                                held_inputs.unresolved
                            ),
                            (0, 0, 0, 0)
                        );
                        assert_eq!((*adapter_received, *application), (None, None));
                        assert!(evidence.observed_after.is_none());
                        Some((step, *dispatch, evidence.dispatched_against))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(settlements.len(), 2);
            assert_eq!(
                (settlements[0].1, settlements[0].2),
                (DispatchDisposition::AlreadySatisfied, None)
            );
            let (step, dispatch, against) = settlements[1];
            assert_eq!(dispatch, DispatchDisposition::Dispatched);
            assert_eq!(against.unwrap().observation_id.get(), dispatched_id);
            let verification = facts
                .iter()
                .find_map(|event| match &event.fact {
                    SessionFact::VerificationSettled {
                        step: verified,
                        disposition,
                        evidence,
                    } if verified == step => Some((*disposition, *evidence)),
                    _ => None,
                })
                .unwrap();
            assert_eq!(verification.0, expected);
            assert_eq!(verification.1.dispatched_against, against);
            if expected == VerificationDisposition::Unavailable {
                assert!(verification.1.observed_after.is_none());
            } else {
                assert!(
                    verification.1.observed_after.unwrap().observation_id.get() > dispatched_id
                );
            }
            c.stop().await.unwrap();
        }
    }
}

#[cfg(target_os = "linux")]
mod w34_adapter_settlement {
    use super::*;
    use deskdive::{
        config::{ExternalSurfaceSettings, SurfaceSource},
        control::{
            Action, DispatchDisposition, HeldInputs, RefusalCode, StepRef, Update,
            VerificationDisposition, start_control,
        },
        desktop::{CheckResult, MouseButton, NormPoint, ObservationRef, TargetBinding},
        host::{
            ActRequest, ExternalAction, ExternalHost, ExternalReply, ExternalRequest, RequestId,
            RequestState, SurfaceCapabilities,
        },
        models::Target,
        session_events::{SessionEventStream, SessionFact},
        surface::{
            ApplicationDisposition, GestureSet, SurfaceBinding, SurfaceBindingRef, SurfaceKind,
            external::{
                AdapterMessage, AdapterSettlement, Dispatch, ExternalActuator, ExternalSurface,
            },
            frame::FrameFormat,
        },
    };
    use std::{sync::Mutex, time::Duration};
    use tokio::sync::Notify;

    struct Adapter {
        io: support::Harness,
        surface: ExternalSurface,
        application: ApplicationDisposition,
        sent: Mutex<Option<Dispatch>>,
        dispatched: Notify,
        settle: Notify,
    }

    impl DesktopBackend for Adapter {
        fn binding(&self) -> SurfaceBinding {
            SurfaceBinding {
                reference: self.surface.binding(),
                kind: SurfaceKind::ExternalControl,
            }
        }
        fn external(&self) -> Option<(&ExternalSurface, &dyn ExternalActuator)> {
            Some((&self.surface, self))
        }
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.io.observe(request)
        }
        fn preflight<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
            self.io.preflight(target)
        }
        fn apply(
            &self,
            _: u64,
            _: Primitive,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            panic!("external action reached native backend")
        }
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            DesktopBackend::events(&self.io)
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            Box::pin(async { Ok(()) })
        }
        fn capabilities(&self) -> Capabilities {
            self.io.capabilities()
        }
    }

    impl ExternalActuator for Adapter {
        fn dispatch(
            &self,
            request: Dispatch,
        ) -> BoxFuture<'_, Result<AdapterSettlement, RefusalCode>> {
            Box::pin(async move {
                assert!(self.sent.lock().unwrap().replace(request.clone()).is_none());
                self.dispatched.notify_one();
                self.settle.notified().await;
                Ok(AdapterSettlement {
                    step: request.step,
                    application: self.application,
                    state_revision: 1,
                    held_inputs: HeldInputs::default(),
                    feedback: None,
                })
            })
        }
        fn cancel(&self, _: &StepRef) {}
        fn release_all(
            &self,
            _: SurfaceBindingRef,
        ) -> BoxFuture<'_, Result<HeldInputs, RefusalCode>> {
            Box::pin(async { Ok(HeldInputs::default()) })
        }
    }

    #[tokio::test]
    async fn adapter_receipt_does_not_determine_application_or_verification() {
        for (application, dispatch, verification) in [
            (
                ApplicationDisposition::Applied,
                DispatchDisposition::Dispatched,
                Some(VerificationDisposition::NotRequested),
            ),
            (
                ApplicationDisposition::Rejected,
                DispatchDisposition::NotDispatched,
                None,
            ),
            (
                ApplicationDisposition::Partial,
                DispatchDisposition::Partial,
                Some(VerificationDisposition::Unavailable),
            ),
            (
                ApplicationDisposition::Unknown,
                DispatchDisposition::Uncertain,
                Some(VerificationDisposition::Unavailable),
            ),
        ] {
            let mut config = support::config();
            config.session_events.enabled = true;
            config.surface.source = SurfaceSource::External;
            let settings = ExternalSurfaceSettings {
                program: "loopback".into(),
                args: vec![],
                allow_control: true,
                allow_text: false,
            };
            config.surface.external = Some(settings.clone());
            let binding = SurfaceBindingRef {
                surface_id: 7,
                binding_generation: 8,
            };
            let surface = ExternalSurface::attach(
                tempfile::tempfile().unwrap(),
                binding,
                SurfaceCapabilities {
                    kind: SurfaceKind::ExternalControl,
                    binding_generation: 8,
                    gestures: GestureSet {
                        click: true,
                        ..Default::default()
                    },
                    max_hold_ms: 0,
                    frame_formats: vec![FrameFormat::Rgb3],
                    regions: vec![],
                },
                &settings,
                250,
            )
            .unwrap();
            let desktop = Arc::new(Adapter {
                io: support::Harness::default(),
                surface,
                application,
                sent: Mutex::default(),
                dispatched: Notify::new(),
                settle: Notify::new(),
            });
            let io = Arc::new(support::Harness::default());
            let mut models = offline();
            models.verify = io.clone();
            let c = start_control(config, desktop.clone(), io.clone(), None, models)
                .await
                .unwrap();
            let ExternalReply::Registered(caps) =
                c.request(ExternalRequest::RegisterClient).await.unwrap()
            else {
                panic!()
            };
            let client = caps.client_scope;
            assert!(matches!(
                c.request(ExternalRequest::BeginTurn {
                    client,
                    request_id: RequestId(1)
                })
                .await
                .unwrap(),
                ExternalReply::Result(RequestState::Begun(_))
            ));
            let ExternalReply::Image { viewport, .. } = c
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
                panic!()
            };
            let observation: ObservationRef = viewport.source;
            let req = ExternalRequest::Act {
                client,
                request_id: RequestId(2),
                action: ActRequest {
                    action: ExternalAction::Update(Update::Ready(Action::Click {
                        target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                        button: MouseButton::Left,
                        count: 1,
                    })),
                    observation,
                    coordinates: Default::default(),
                    options: Default::default(),
                },
            };
            let submit = tokio::spawn({
                let c = c.clone();
                async move { c.request(req).await }
            });
            tokio::time::timeout(Duration::from_secs(3), desktop.dispatched.notified())
                .await
                .unwrap();
            let sent = desktop.sent.lock().unwrap().clone().unwrap();
            c.adapter_message(AdapterMessage::Received(sent.step.clone()))
                .await
                .unwrap();
            // Receipt is only transport acceptance. Application is still outstanding.
            let facts = c.session_events().await.unwrap().read_after(0);
            assert!(!facts.iter().any(|f| matches!(&f.fact, SessionFact::ActuationSettled { step, .. } if step == &sent.step)));
            desktop.settle.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(3), submit)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let facts = c.session_events().await.unwrap().read_after(0);
            let actuation = facts.iter().find(|f| matches!(&f.fact, SessionFact::ActuationSettled { step, .. } if step == &sent.step)).unwrap();
            assert!(matches!(&actuation.fact, SessionFact::ActuationSettled {
                dispatch: actual, application: Some(applied), adapter_received: Some(true), held_inputs, evidence, ..
            } if *actual == dispatch && *applied == application && held_inputs.unresolved == 0 && evidence.observed_after.is_none()));
            let observed = facts.iter().find_map(|f| match &f.fact {
                SessionFact::VerificationSettled {
                    step, disposition, ..
                } if step == &sent.step => Some(*disposition),
                _ => None,
            });
            assert_eq!(observed, verification);
            assert!(io.checks.lock().unwrap().is_empty());
            c.stop().await.unwrap();
        }
    }
}
