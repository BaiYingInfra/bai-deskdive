use crossterm::event::KeyCode::{self, Backspace, Char, Down, End, Enter, Esc, Home, Up};
use deskdive::{
    config::{AppConfig, EnvFileStore, PROVIDER_KINDS, QwenRegion, RoleRoute, SecretValue},
    control::{ActionPacing, ControlStatus, PauseCause, SessionState, TaskKind},
    daemon::{
        DaemonIpc, DaemonStatus, InstanceMetadata, IpcRequest, IpcRequest::StatusCurrent,
        IpcResponse, IpcResponse::Status, RuntimeSettings,
    },
    desktop::FakeDesktop,
    i18n::{I18nCatalog, Locale, MsgKey},
    overlay::{FakeOverlay, HudOptions, OverlayShape, PillState},
    recording::{RecordingErrorCode, RecordingState, RecordingStatus},
    telemetry::{HistoryRecord, UsageSummary, history::*},
    tui::*,
};
use ratatui::{Terminal, backend::TestBackend};
use std::{fs, io};
use unicode_width::UnicodeWidthStr;
fn screen(term: &Terminal<TestBackend>) -> String {
    let b = term.backend().buffer();
    (0..b.area.height)
        .map(|y| {
            let mut x = 0;
            let mut text = String::new();
            while x < b.area.width {
                let symbol = b[(x, y)].symbol();
                text.push_str(symbol);
                x += symbol.width().max(1) as u16;
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n")
}
#[tokio::test(start_paused = true)]
async fn probe_draws_then_clears() {
    let desktop = FakeDesktop::new();
    let overlay = FakeOverlay::new();
    let check = deskdive::cli::dispatch_self_check(&desktop, &overlay);
    let inspect = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let s = overlay.scene().unwrap();
        assert_eq!(s.pill, PillState::Ready);
        assert!(matches!(
            s.shapes.as_slice(),
            [OverlayShape::Arrow { .. }, OverlayShape::Label { .. }]
        ));
    };
    let (result, _) = tokio::join!(check, inspect);
    let report = result.unwrap();
    assert!(report.hud_visible && report.captured);
    assert_eq!(desktop.observations().len(), 1);
    assert!(overlay.scene().unwrap().shapes.is_empty());
    assert!(desktop.recorded().is_empty());
}
#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_display_check() {
    if std::env::var_os("DISPLAY").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        let result =
            deskdive::diagnostics::run_local_self_check(&AppConfig::default(), Default::default())
                .await
                .unwrap();
        assert!(result.captured && result.hud_visible);
    }
}
struct Accepted;
impl DaemonIpc for Accepted {
    fn request(&self, _: IpcRequest) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
        Box::pin(async { Ok(IpcResponse::Accepted) })
    }
}

fn draw(app: &Console, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| app.render(f)).unwrap();
    for cell in term.backend().buffer().content() {
        use ratatui::style::Color;
        assert_eq!(cell.bg, Color::Reset);
        if app.display.no_color || app.display.ascii {
            assert_eq!(cell.fg, Color::Reset)
        }
    }
    let rendered = screen(&term);
    assert!(rendered.lines().all(|l| l.width() == w as usize));
    assert!(!rendered.contains(['□', '�', '┐', '└', '`']));
    for banned in [
        "--",
        "os error",
        "workspace_id",
        "text_input_tokens",
        "Some(",
        "MissingEnv",
        "{count}",
        "{ms}",
        "{application}",
    ] {
        assert!(!rendered.contains(banned), "{rendered}")
    }
    if app.display.ascii {
        assert!(
            rendered
                .lines()
                .all(|line| line.bytes().all(|b| (0x20..=0x7e).contains(&b)))
        )
    }
    rendered
}
fn fixture(cfg: &str) -> (tempfile::TempDir, std::path::PathBuf, Console) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("separate");
    fs::create_dir(&path).unwrap();
    let path = path.join("settings.toml");
    fs::write(&path, format!("# keep this\nversion = 1\n[routing]\n{cfg}")).unwrap();
    let mut app = Console::open(
        &path,
        root.path(),
        AppConfig::from_file(&path).unwrap(),
        &HudOptions::default(),
    );
    app.display = Display::default();
    app.receive(&IpcRequest::Status, Err(io::Error::from_raw_os_error(2)));
    (root, path, app)
}
fn keys(a: &mut Console, sequence: &[KeyCode]) {
    for &k in sequence {
        assert_eq!(a.handle(k), Action::None, "{k:?}")
    }
}
fn type_text(a: &mut Console, s: &str) {
    for ch in s.chars() {
        assert_eq!(a.handle(Char(ch)), Action::None)
    }
}
fn erase(a: &mut Console) {
    a.handle(End);
    for _ in 0..128 {
        a.handle(Backspace);
    }
}
fn history_record(id: uuid::Uuid, ms: u64) -> HistoryRecord {
    HistoryRecord {
        timestamp_ms: ms,
        session_id: id,
        generation_id: 0,
        turn_id: 1,
        state: SessionState::Ready,
        elapsed_ms: 12,
        steps: vec![HistoryStep {
            version: HistoryVersion::V1,
            action: HistoryAction::Click,
            descriptor: HistoryDescriptor::Point([0.1, 0.2].try_into().unwrap()),
            display_ref: 0,
            offset_ms: 1,
            disposition: HistoryDisposition::Verified,
            confirmed: true,
            dry_run: false,
        }]
        .try_into()
        .unwrap(),
    }
}
fn connected(app: &mut Console, nonce: uuid::Uuid, revision: u64, locale: Locale) {
    let status = DaemonStatus {
        jpeg_bin_v1: false,
        prompt_report: true,
        still_export: None,
        session: ControlStatus {
            supervision: None,
            state: SessionState::Ready,
            session_id: String::new(),
            generation_id: 0,
            scene_revision: 0,
            observation_id: None,
            next_seq: 0,
            review_id: None,
            execution_epoch: Default::default(),
            grant_owner: None,
            pause_cause: None,
            error_pause: false,
        },
        grant_owner: None,
        settings: RuntimeSettings {
            revision,
            locale,
            ..Default::default()
        },
        active_route: Some("Studio / model".into()),
        watch: Default::default(),
        shell_v1: false,
        controller_v1: false,
        shell: None,
        active_jobs: 0,
        permission_pending: false,
        instance: Some(InstanceMetadata {
            pid: 42,
            nonce,
            protocol_version: 2,
        }),
        recording: Default::default(),
        voice_device: Default::default(),
    };
    app.receive(&StatusCurrent, Ok(Status(status)))
}
#[test]
fn terminal_matrix() {
    let mut counts = [0; 3];
    let mut breakpoints = [0; 3];
    let (_dir, _path, mut app) =
        fixture("brain='studio'\n[providers.studio]\nkind='ollama'\nmodel='测试値'\n");
    app.history = vec![history_record(uuid::Uuid::new_v4(), 12345)];
    for (style, count) in counts.iter_mut().enumerate() {
        app.display = Display {
            ascii: style == 2,
            no_color: style == 1,
            palette: Palette::Dark,
        };
        for locale in Locale::ALL {
            app.settings.locale = locale;
            let c = I18nCatalog::new(locale);
            let t = |k| {
                if style == 2 {
                    c.ascii_text(k)
                } else {
                    c.text(k)
                }
            };
            for (tab, (body, key, hint)) in Tab::ALL.into_iter().zip([
                (MsgKey::LiveStopped, "Tab", MsgKey::TuiNextView),
                (MsgKey::ModelsRoles, "Enter", MsgKey::TuiDetails),
                (MsgKey::ActivityVerified, "Enter", MsgKey::TuiDetails),
                (MsgKey::TabSettings, "Enter", MsgKey::TuiSelect),
            ]) {
                app.tab = tab;
                for (w, h) in [(120, 32), (80, 24), (60, 24), (79, 24), (119, 24)] {
                    let text = draw(&app, w, h);
                    let mut lines = text.lines();
                    let header = lines.next().unwrap();
                    assert!(lines.next().unwrap().trim().is_empty());
                    let titles = if w < 80 {
                        [
                            MsgKey::TabLiveCompact,
                            MsgKey::TabModelsCompact,
                            MsgKey::TabActivityCompact,
                            MsgKey::TabSystemCompact,
                        ]
                    } else {
                        [
                            MsgKey::TabLive,
                            MsgKey::TabModels,
                            MsgKey::TabActivity,
                            MsgKey::TabSystem,
                        ]
                    };
                    for (i, title) in titles.into_iter().enumerate() {
                        if w < 80 {
                            assert!(t(title).width() <= 10);
                            if locale == Locale::Ru && style != 2 {
                                assert_eq!(t(title), ["Сеанс", "Модели", "Журнал", "Система"][i]);
                            }
                            if locale == Locale::De {
                                let expected = if style == 2 {
                                    ["Live", "Modelle", "Aktivitaet", "System"][i]
                                } else {
                                    ["Live", "Modelle", "Aktivität", "System"][i]
                                };
                                assert_eq!(t(title), expected);
                            }
                        }
                        let item = format!("{} {}", i + 1, t(title));
                        assert!(header.contains(&item), "{text}");
                        assert_eq!(
                            header.contains(&format!("[{item}]")),
                            i == tab as usize,
                            "{text}"
                        );
                    }
                    let footer = lines.next_back().unwrap().trim();
                    assert!(footer.starts_with(&format!("{key} {}", t(hint))), "{text}");
                    let rows = lines.collect::<Vec<_>>();
                    assert!(rows.iter().any(|line| line.contains(t(body))), "{text}");
                    match tab {
                        Tab::Live => {
                            assert!(
                                text.contains(&format!("[s] {}", t(MsgKey::LiveStart))),
                                "{text}"
                            );
                            assert!(text.contains(t(MsgKey::RecUnavailable)), "{text}");
                        }
                        Tab::Models => {
                            assert!(rows[1].contains("> studio"), "{text}");
                            assert!(
                                rows[1..=2]
                                    .iter()
                                    .any(|line| line.contains(t(MsgKey::ModelsKeyless))),
                                "{text}"
                            );
                            // Detail starts at column 35 or 45. Below 80 only the list fits.
                            let start = rows[0]
                                .split_once("studio")
                                .map(|(left, _)| left.width() + 1);
                            let detail = match w {
                                60 | 79 => None,
                                80 => Some(35),
                                _ => Some(45),
                            };
                            assert_eq!(start, detail, "{w}x{h}\n{text}");
                        }
                        Tab::Activity => {
                            assert!(text.contains("> 00:00:12"), "{text}");
                            assert!(
                                text.contains(&t(MsgKey::ActivitySteps).replace("{count}", "1")),
                                "{text}"
                            );
                            assert!(text.contains("12 ms"), "{text}");
                        }
                        Tab::System => {
                            let language = if app.display.ascii {
                                locale.ascii_name()
                            } else {
                                locale.native_name()
                            };
                            assert!(
                                rows[2].contains(&format!("> l   {}", t(MsgKey::PanelLanguage))),
                                "{text}"
                            );
                            assert!(rows[2].trim_end().ends_with(language), "{text}");
                        }
                    }
                    if matches!(w, 79 | 119) {
                        breakpoints[style] += 1
                    } else {
                        *count += 1
                    }
                }
            }
        }
    }
    assert_eq!(counts, [108; 3]);
    assert_eq!(breakpoints, [72; 3]);
    assert_eq!(
        counts.iter().sum::<usize>() + breakpoints.iter().sum::<usize>(),
        540
    );
}

#[test]
fn hud_monitor_config_and_cli_override_are_independent_of_capture() {
    use clap::Parser;
    use deskdive::{cli::Cli, control::ControlConfig};

    let (_dir, path, _) =
        fixture("[control]\nmonitor_id='capture'\n[ui]\nhud_monitor='operator'\n");
    let app = AppConfig::from_file(&path).unwrap();
    assert_eq!(app.control.monitor_id.as_deref(), Some("capture"));
    assert_eq!(app.ui.hud_monitor.as_deref(), Some("operator"));
    let cli = Cli::try_parse_from(["deskdive", "--hud", "auto", "mcp"]).unwrap();
    assert_eq!(cli.hud.as_deref(), Some("auto"));
    assert_eq!(
        cli.hud_options(&app).monitor_id.as_deref(),
        Some("operator")
    );
    let override_cli = Cli::try_parse_from([
        "deskdive",
        "mcp",
        "--hud-monitor",
        "secondary",
        "--hud=auto",
    ])
    .unwrap();
    assert_eq!(
        override_cli.hud_options(&app).monitor_id.as_deref(),
        Some("secondary")
    );
    assert_eq!(
        ControlConfig::from(&app).capture.monitor_id.as_deref(),
        Some("capture")
    );
    let mut fallback = app.clone();
    fallback.ui.hud_monitor = None;
    assert_eq!(
        cli.hud_options(&fallback).monitor_id.as_deref(),
        Some("capture")
    );
    fallback.control.monitor_id = None;
    assert_eq!(cli.hud_options(&fallback).monitor_id, None);
    assert_eq!(
        override_cli.hud_options(&fallback).monitor_id.as_deref(),
        Some("secondary")
    );
    assert!(ControlConfig::from(&fallback).capture.monitor_id.is_none());
    assert!(Cli::try_parse_from(["deskdive", "--hud-monitor=", "mcp"]).is_err());
    assert!(Cli::try_parse_from(["deskdive", "--hud", "always", "mcp"]).is_err());
    assert!(AppConfig::from_toml_str("version=1\n[ui]\nhud_monitor=' '").is_err());
}

#[test]
fn live_supervision_discloses_hud_availability_and_acknowledged_frame_sharing_in_all_locales() {
    use MsgKey::*;
    use deskdive::{
        control::{
            AppScope, HandoffStatus, HoldState, PolicyReason, PolicyRestriction, SupervisionStatus,
            SurfaceKind,
        },
        overlay::FrameTapState,
    };
    assert_eq!(
        Locale::ALL.map(Locale::tag),
        ["en", "zh-CN", "ja", "ko", "es", "pt-BR", "ru", "de", "tr"]
    );
    let (_dir, _path, mut app) = fixture("");
    for locale in Locale::ALL {
        connected(&mut app, uuid::Uuid::new_v4(), 1, locale);
        let mut status = app.status.clone().unwrap();
        let catalog = I18nCatalog::new(locale);
        for ascii in [false, true] {
            app.display.ascii = ascii;
            let t = |key| {
                assert!(MsgKey::ALL.contains(&key));
                if ascii {
                    catalog.ascii_text(key)
                } else {
                    catalog.text(key)
                }
            };
            for (visible, frame_tap, expected) in [
                (true, FrameTapState::Disabled, vec![]),
                (true, FrameTapState::Available, vec![]),
                (true, FrameTapState::Sharing, vec![FrameTapSharing]),
                (true, FrameTapState::Revoked, vec![FrameTapRevoked]),
                (
                    false,
                    FrameTapState::Revoked,
                    vec![FrameTapRevoked, HudAutoHidden],
                ),
            ] {
                status.session.supervision = Some(SupervisionStatus {
                    surface: SurfaceKind::Native,
                    external_working: false,
                    hold: HoldState::Free,
                    hud_visible: visible,
                    confirmation_available: false,
                    frame_tap,
                    companion: Default::default(),
                    companion_connected: false,
                    speech_gate: None,
                    policy_reason: None,
                    handoff: None,
                });
                app.receive(&StatusCurrent, Ok(Status(status.clone())));
                let text = draw(&app, 120, 32);
                for key in [FrameTapSharing, FrameTapRevoked, HudAutoHidden] {
                    assert_eq!(
                        text.lines().any(|line| line.trim() == t(key)),
                        expected.contains(&key),
                        "{locale:?}, {ascii}, {key:?}\n{text}"
                    );
                }
                assert!(text.contains(t(RecOff)), "{text}");
            }
            for kind in [TaskKind::Run, TaskKind::Guide, TaskKind::Plan] {
                status.settings.mode = kind;
                let details = status.session.supervision.as_mut().unwrap();
                details.handoff = Some(HandoffStatus {
                    app_scope: AppScope::Allowlist,
                    local_resume_required: false,
                    handoff_ready: None,
                });
                details.policy_reason = Some(PolicyRestriction::Deny(PolicyReason::AppNotAllowed));
                app.receive(&StatusCurrent, Ok(Status(status.clone())));
                let text = draw(&app, 120, 32);
                for key in [
                    kind.label(),
                    AppScopeAllowlist,
                    PolicyAppNotAllowed,
                    BtnStop,
                ] {
                    assert!(text.contains(t(key)), "{locale:?} {ascii} {key:?}\n{text}");
                }
            }
        }
    }
}

struct PromptPeer {
    status: DaemonStatus,
    poll: bool,
    calls: std::sync::Mutex<std::collections::VecDeque<(IpcRequest, io::Result<IpcResponse>)>>,
}

impl DaemonIpc for PromptPeer {
    fn attachment_status(&self) -> futures::future::BoxFuture<'_, io::Result<(IpcResponse, bool)>> {
        Box::pin(async { Ok((Status(self.status.clone()), self.poll)) })
    }

    fn request(
        &self,
        request: IpcRequest,
    ) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
        let (expected, result) = self
            .calls
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected RPC");
        assert_eq!(request, expected);
        Box::pin(async move {
            if matches!(request, IpcRequest::ReadPrompt { .. }) {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            result
        })
    }
}

fn local_prompt() -> (Console, PromptPeer, IpcRequest) {
    let mut app = Console::default();
    let nonce = uuid::Uuid::new_v4();
    connected(&mut app, nonce, 1, Locale::En);
    let mut status = app.status.clone().unwrap();
    status.shell_v1 = true;
    status.shell = Some(deskdive::daemon::ShellStatus {
        selected: None,
        phase: "idle".into(),
        attachment: "none".into(),
        error: None,
    });
    app.receive(&StatusCurrent, Ok(Status(status.clone())));
    app.handle(Char('e'));
    app.paste("private question");
    let Action::Request(start @ IpcRequest::StartPrompt { .. }) = app.handle(Enter) else {
        panic!("expected a local prompt");
    };
    assert!(!format!("{start:?}").contains("private"));
    (
        app,
        PromptPeer {
            status,
            poll: true,
            calls: Default::default(),
        },
        start,
    )
}

#[tokio::test(start_paused = true)]
async fn long_live_prompt_starts_once_and_recovers_lost_replies_by_id() {
    for ack in [
        Ok(IpcResponse::Accepted),
        Err(io::ErrorKind::UnexpectedEof.into()),
    ] {
        let (mut app, mut peer, start) = local_prompt();
        let IpcRequest::StartPrompt {
            nonce,
            request_id,
            ref text,
        } = start
        else {
            unreachable!()
        };
        assert_eq!(text, "private question");
        assert_eq!(nonce, peer.status.instance.as_ref().unwrap().nonce);
        assert!(!request_id.is_nil());
        let read = IpcRequest::ReadPrompt { nonce, request_id };
        let calls = peer.calls.get_mut().unwrap();
        calls.push_back((start.clone(), ack));
        for _ in 0..8 {
            calls.push_back((read.clone(), Ok(IpcResponse::Accepted)));
        }
        calls.push_back((read.clone(), Err(io::ErrorKind::TimedOut.into())));
        calls.push_back((
            read,
            Ok(IpcResponse::PromptReport {
                outcome: deskdive::control::CommandOutcome::Completed,
                text: Some("final\u{202e} result".into()),
                failure: None,
            }),
        ));
        app.receive(&StatusCurrent, Err(io::ErrorKind::TimedOut.into()));
        app.receive(&StatusCurrent, Ok(Status(peer.status.clone())));
        assert_eq!(app.handle(Char('e')), Action::None);
        assert_eq!(app.notice, Some(MsgKey::TuiBusy));
        assert_eq!(app.handle(Char('x')), Action::Request(IpcRequest::Stop));
        let began = tokio::time::Instant::now();
        app.send(&peer, start).await.unwrap();
        assert!(began.elapsed().as_secs() > 15);
        assert!(peer.calls.lock().unwrap().is_empty());
        assert!(draw(&app, 120, 32).contains("final result"));
    }
}

#[tokio::test]
async fn local_prompt_refusal_and_peer_replacement_never_trigger_a_read_or_retry() {
    let (mut app, mut peer, start) = local_prompt();
    peer.calls.get_mut().unwrap().push_back((
        start.clone(),
        Ok(IpcResponse::Error {
            code: "session_busy".into(),
            message: String::new(),
        }),
    ));
    app.send(&peer, start).await.unwrap();
    assert_eq!(app.notice, Some(MsgKey::TuiBusy));
    assert!(peer.calls.lock().unwrap().is_empty());

    let (mut app, mut peer, start) = local_prompt();
    peer.status.instance.as_mut().unwrap().nonce = uuid::Uuid::new_v4();
    app.send(&peer, start).await.unwrap();
    assert_eq!(app.notice, Some(MsgKey::TuiUnavailable));
}

#[tokio::test]
async fn relay_refusals_end_local_polling_without_reading_or_restarting() {
    use deskdive::daemon::ShellRouteError::*;
    for error in [
        Unsupported,
        Unconfigured,
        RequiresTurnHttp,
        UnsupportedDialect,
        MissingCredential,
    ] {
        let (mut app, mut peer, start) = local_prompt();
        peer.calls.get_mut().unwrap().push_back((
            start.clone(),
            Ok(IpcResponse::Error {
                code: error.code().into(),
                message: "untrusted detail".into(),
            }),
        ));
        app.send(&peer, start).await.unwrap();
        assert_eq!(app.notice, Some(error.message_key()));
        assert!(peer.calls.lock().unwrap().is_empty());
        assert!(!draw(&app, 120, 32).contains("untrusted detail"));
    }
}

#[tokio::test]
async fn report_only_peer_gets_one_legacy_request_without_polling_on_timeout() {
    let (mut app, mut peer, start) = local_prompt();
    peer.poll = false;
    peer.calls.get_mut().unwrap().push_back((
        IpcRequest::PromptWithReport {
            nonce: peer.status.instance.as_ref().unwrap().nonce,
            text: "private question".into(),
        },
        Err(io::ErrorKind::TimedOut.into()),
    ));
    app.send(&peer, start).await.unwrap();
    assert_eq!(app.notice, Some(MsgKey::TuiTimedOut));
    assert!(peer.calls.lock().unwrap().is_empty());
}

#[test]
fn live_selection_waits_for_authority_and_submits_only_one_correlated_shell_prompt() {
    use deskdive::daemon::{ShellRequest, ShellStatus};
    let (_root, _path, mut app) =
        fixture("[shell]\nselected='work'\n[shells.work]\nkind='codex'\ndesktop='required'\n");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::En);
    assert_eq!(app.handle(Char('t')), Action::None);
    assert!(!draw(&app, 120, 32).contains("Agent shell"));
    let mut status = app.status.clone().unwrap();
    status.shell_v1 = true;
    status.shell = Some(ShellStatus {
        selected: None,
        phase: "idle".into(),
        attachment: "none".into(),
        error: None,
    });
    app.receive(&StatusCurrent, Ok(Status(status.clone())));
    keys(&mut app, &[Char('t'), Down]);
    assert!(draw(&app, 120, 32).contains("Agent shell / work"));
    let select = IpcRequest::Shell(ShellRequest::Select {
        profile: "work".into(),
    });
    assert_eq!(app.handle(Enter), Action::Request(select.clone()));
    app.receive(&select, Ok(IpcResponse::Accepted));
    assert!(draw(&app, 120, 32).contains("Local brain"));
    assert_eq!(app.handle(Char('e')), Action::None);
    assert_eq!(app.notice, Some(MsgKey::TuiBusy));
    status.shell.as_mut().unwrap().selected = Some("work".into());
    app.receive(&StatusCurrent, Ok(Status(status.clone())));
    keys(&mut app, &[Char('t'), Up]);
    let local = IpcRequest::Shell(ShellRequest::Select {
        profile: String::new(),
    });
    assert_eq!(app.handle(Enter), Action::Request(local.clone()));
    app.receive(&local, Ok(IpcResponse::Accepted));
    status.shell.as_mut().unwrap().selected = None;
    app.receive(&StatusCurrent, Ok(Status(status.clone())));
    assert!(draw(&app, 120, 32).contains("Local brain"));
    status.shell.as_mut().unwrap().selected = Some("work".into());
    app.receive(&StatusCurrent, Ok(Status(status.clone())));
    keys(&mut app, &[Char('e')]);
    type_text(&mut app, "describe the workspace");
    let Action::Request(start @ IpcRequest::Shell(ShellRequest::Start { request_id, .. })) =
        app.handle(Enter)
    else {
        panic!("missing shell start")
    };
    assert!(!request_id.is_nil());
    assert!(!format!("{start:?}").contains("describe"));
    app.receive(&start, Err(io::ErrorKind::TimedOut.into()));
    assert!(draw(&app, 120, 32).contains(I18nCatalog::default().text(MsgKey::PromptChecking)));
    assert_eq!(app.handle(Char('e')), Action::None);
    assert_eq!(app.notice, Some(MsgKey::TuiBusy));
    app.receive(
        &IpcRequest::Shell(ShellRequest::Read {
            request_id: uuid::Uuid::new_v4(),
        }),
        Ok(IpcResponse::Shell {
            outcome: Some(deskdive::control::CommandOutcome::Completed),
            text: Some("unrelated private reply".into()),
            error: None,
        }),
    );
    assert!(!draw(&app, 120, 32).contains("unrelated"));
    let shell = status.shell.as_mut().unwrap();
    shell.phase = "terminal data".into();
    shell.error = Some("sensitive raw tool arguments".into());
    shell.attachment = "untrusted status".into();
    app.receive(&StatusCurrent, Ok(Status(status)));
    let screen = draw(&app, 120, 32);
    assert!(
        !screen.contains("terminal data")
            && !screen.contains("sensitive")
            && !screen.contains("untrusted")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn live_status_reads_the_additive_handoff_field_on_the_wire() {
    use deskdive::daemon::{CurrentStatus, LocalIpcClient, ipc::IpcWireRequest};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.sock");
    let server = UnixListener::bind(&path).unwrap();
    let ipc = LocalIpcClient::new(path);
    let mut app = Console::default();
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::En);
    let value = CurrentStatus {
        status: app.status.clone().unwrap(),
        handoff_stop_failed: Some(true),
        capabilities: None,
    };
    let send = async {
        let (mut socket, _) = server.accept().await.unwrap();
        let mut bytes = vec![0; socket.read_u32().await.unwrap() as usize];
        socket.read_exact(&mut bytes).await.unwrap();
        assert_eq!(
            rmp_serde::from_slice::<IpcWireRequest>(&bytes)
                .unwrap()
                .request,
            StatusCurrent
        );
        let bytes = rmp_serde::to_vec_named(&std::collections::BTreeMap::from([("status", value)]))
            .unwrap();
        socket.write_u32(bytes.len() as u32).await.unwrap();
        socket.write_all(&bytes).await.unwrap();
    };
    let (result, ()) = tokio::join!(app.send(&ipc, StatusCurrent), send);
    result.unwrap();
    assert_eq!(app.notice, Some(MsgKey::HandoffStopFailedNotice));
}

#[test]
fn handoff_failure_is_authoritative_and_independent_of_recording_errors() {
    let mut app = Console::default();
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::En);
    let mut status = app.status.clone().unwrap();
    for (failed, recording_error) in [
        (Some(true), None),
        (Some(false), Some(RecordingErrorCode::DiskFull)),
        (None, Some(RecordingErrorCode::IoError)),
    ] {
        status.recording.error_code = recording_error;
        app.receive_current(deskdive::daemon::CurrentStatus {
            status: status.clone(),
            handoff_stop_failed: failed,
            capabilities: None,
        });
        assert_eq!(
            app.notice == Some(MsgKey::HandoffStopFailedNotice),
            failed == Some(true)
        );
    }
}

#[test]
fn attached_handoff_discloses_scope_and_keeps_resume_local() {
    use deskdive::control::{AppScope, HandoffStatus, HoldState, SupervisionStatus, SurfaceKind};
    let (_root, path, mut app) = fixture("");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::ZhCn);
    let mut status = app.status.clone().unwrap();
    status.session.state = SessionState::Paused;
    status.session.supervision = Some(SupervisionStatus {
        surface: SurfaceKind::Native,
        external_working: false,
        hold: HoldState::Free,
        hud_visible: true,
        confirmation_available: false,
        frame_tap: deskdive::overlay::FrameTapState::Disabled,
        companion: Default::default(),
        companion_connected: false,
        speech_gate: None,
        policy_reason: None,
        handoff: Some(HandoffStatus {
            app_scope: AppScope::Denylist,
            local_resume_required: true,
            handoff_ready: Some(true),
        }),
    });
    app.receive(&StatusCurrent, Ok(Status(status)));
    let ui = I18nCatalog::new(Locale::ZhCn);
    let live = draw(&app, 120, 32);
    assert!(live.contains(ui.text(MsgKey::HandoffReadyNotice)), "{live}");
    assert_eq!(app.handle(Char('r')), Action::None);
    assert_eq!(app.notice, Some(MsgKey::ReviewLocalResumeRequired));
    app.tab = Tab::System;
    let settings = draw(&app, 120, 32);
    for label in [
        ui.text(MsgKey::TuiClientConfigPath),
        ui.text(MsgKey::AppScopeDenylist),
        ui.text(MsgKey::ReviewLocalResumeRequired),
        ui.text(MsgKey::ModelsNextStart),
        path.to_str().unwrap(),
    ] {
        assert!(settings.contains(label), "{settings}");
    }
    assert!(!settings.contains("app_scope"));
}

#[test]
fn german_models_keeps_the_api_key_status_inline_in_wide_panes() {
    let (_dir, _path, mut app) = fixture(
        "[providers.shared]\nkind='openai-compat'\nendpoint='http://127.0.0.1:18999/v1'\napi_key_env='DESKDIVE_TUI_SUITE_MISSING'\n",
    );
    app.settings.locale = Locale::De;
    app.tab = Tab::Models;
    for (w, h) in [(120, 32), (119, 24)] {
        let text = draw(&app, w, h);
        assert!(text.contains("API-Schlüssel   Fehlt"), "{w}x{h}\n{text}");
    }
    assert!(draw(&app, 80, 24).contains("Endpunkt     http://"));
    keys(&mut app, &[Enter]);
    assert!(draw(&app, 60, 24).contains("Endpunkt     http://"));
}

#[test]
fn live_pause_reasons_follow_the_current_session_only() {
    use MsgKey::*;

    let (_dir, _path, mut app) = fixture("");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::De);
    let mut data = app.status.clone().unwrap();
    data.session.state = SessionState::Paused;
    data.session.session_id = "private-session".into();
    let reasons = [
        (PauseCause::PhysicalTakeover, PausePhysicalInput),
        (PauseCause::ExternalInput, PauseExternalInput),
        (PauseCause::MonitorLost, PauseMonitorLost),
    ];
    let de = I18nCatalog::new(Locale::De);
    for ascii in [false, true] {
        app.display.ascii = ascii;
        let t = |k| if ascii { de.ascii_text(k) } else { de.text(k) };
        let mut stop_row = None;
        for (cause, key) in reasons {
            data.session.pause_cause = Some(cause);
            app.receive(&StatusCurrent, Ok(Status(data.clone())));
            let text = draw(&app, 79, 24);
            assert!(text.lines().any(|line| line.trim() == t(key)), "{text}");
            assert!(text.contains(t(StatusPaused)));
            assert!(text.contains(&format!("[x] {}", t(BtnStop))));
            assert!(!text.contains("private-session"));
            let compact = draw(&app, 60, 24);
            let row = compact
                .lines()
                .position(|line| line.contains("[x]"))
                .unwrap();
            assert_eq!(row, *stop_row.get_or_insert(row), "{compact}");
            assert!(
                compact.contains(&format!("|| {}", t(StatusPaused))),
                "{compact}"
            );
            assert_eq!(app.handle(Char('x')), Action::Request(IpcRequest::Stop));
        }
        for cause in [Some(PauseCause::Operator), None] {
            data.session.pause_cause = cause;
            app.receive(&StatusCurrent, Ok(Status(data.clone())));
            let text = draw(&app, 60, 24);
            let key = if cause.is_some() {
                StatusPaused
            } else {
                StatusPausedShort
            };
            assert_eq!(text.matches(t(key)).count(), 1);
            assert!(!text.contains(t(PauseMonitorLost)));
            assert_eq!(app.handle(Char('r')), Action::Request(IpcRequest::Resume));
        }
        data.session.error_pause = true;
        app.receive(&StatusCurrent, Ok(Status(data.clone())));
        assert!(draw(&app, 79, 24).contains(t(StatusPausedError)));
        data.session.error_pause = false;
    }
    data.session.state = SessionState::Ready;
    data.session.pause_cause = Some(PauseCause::MonitorLost);
    data.settings.revision += 1;
    app.receive(&StatusCurrent, Ok(Status(data.clone())));
    data.settings.revision -= 1;
    data.session.state = SessionState::Paused;
    app.receive(&StatusCurrent, Ok(Status(data)));
    let ready = draw(&app, 60, 24);
    assert!(ready.contains(de.ascii_text(StatusReady)));
    assert!(!ready.contains(de.ascii_text(PauseMonitorLost)));
    assert_eq!(app.handle(Char('r')), Action::None);
}

#[test]
fn a_stopped_session_offers_resume_instead_of_pause() {
    use MsgKey::*;
    let (_dir, _path, mut app) = fixture("");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::En);
    let en = I18nCatalog::new(Locale::En);
    let resume = format!("[r] {}", en.text(BtnResume));
    let pause = format!("[p] {}", en.text(BtnPause));
    let mut data = app.status.clone().unwrap();

    data.session.state = SessionState::Terminated;
    app.receive(&StatusCurrent, Ok(Status(data.clone())));
    let text = draw(&app, 79, 24);
    assert!(text.contains(en.text(StatusStopped)), "{text}");
    assert!(text.contains(&resume), "{text}");
    assert!(!text.contains(&pause), "{text}");
    assert_eq!(app.handle(Char('r')), Action::Request(IpcRequest::Resume));
    assert_eq!(app.handle(Char('p')), Action::None);

    data.session.state = SessionState::Listening;
    app.receive(&StatusCurrent, Ok(Status(data)));
    let text = draw(&app, 79, 24);
    assert!(text.contains(&pause), "{text}");
    assert!(!text.contains(&resume), "{text}");
    assert_eq!(app.handle(Char('r')), Action::None);
    assert_eq!(app.handle(Char('p')), Action::Request(IpcRequest::Pause));
}

#[test]
fn still_notices_are_passive_localized_and_end_with_the_snapshot() {
    use MsgKey::*;
    use deskdive::control::StillExportNotice as Notice;
    let (_dir, _path, mut app) = fixture("[screenshots]\ndir='private-stills'\n");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::De);
    let mut data = app.status.clone().unwrap();
    data.recording.state = RecordingState::ProtectedPaused;
    data.recording.elapsed_secs = Some(84);
    let de = I18nCatalog::new(Locale::De);
    for (state, notice, key) in [
        (SessionState::Running, Notice::Saving, StillExportSaving),
        (SessionState::Ready, Notice::Saved, StillExportSaved),
        (SessionState::Ready, Notice::Failed, StillExportFailed),
        (
            SessionState::Ready,
            Notice::Unavailable,
            StillExportUnavailable,
        ),
    ] {
        data.session.state = state;
        app.receive(&StatusCurrent, Ok(Status(data.clone())));
        // A session state alone carries no evidence of a still request or its outcome.
        app.display.ascii = false;
        assert!(!draw(&app, 79, 24).contains(de.text(key)));
        data.still_export = Some(notice);
        app.receive(&StatusCurrent, Ok(Status(data.clone())));
        assert_eq!(app.notice, Some(key));
        data.still_export = None;
        for ascii in [false, true] {
            app.display.ascii = ascii;
            let t = |k| if ascii { de.ascii_text(k) } else { de.text(k) };
            let compact = draw(&app, 60, 24);
            let text = compact.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(text.matches(t(key)).count(), 1, "{text}");
            assert_eq!(text.contains(t(StillExportSaved)), key == StillExportSaved);
            assert!(!text.contains("private-stills"));
            assert!(
                text.contains(&t(RecActive).replace("{elapsed}", "01:24")),
                "{text}"
            );
            assert!(text.contains(t(RecProtectedPaused)), "{text}");
            assert!(text.contains(&format!("[x] {}", t(BtnStop))), "{text}");
        }
        app.receive(&StatusCurrent, Ok(Status(data.clone())));
        assert!(!draw(&app, 79, 24).contains(de.ascii_text(key)));
        assert_eq!(app.handle(Enter), Action::None);
        assert_eq!(app.handle(Char('x')), Action::Request(IpcRequest::Stop));
    }
}

#[test]
fn watcher_is_passive_and_localized_in_live() {
    use deskdive::daemon::WatchState;
    let (_dir, _path, mut app) = fixture("");
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::Ru);
    let ru = I18nCatalog::new(Locale::Ru);
    assert!(!draw(&app, 60, 24).contains(ru.text(MsgKey::WatchRow)));
    for (state, key) in [
        (WatchState::Idle, MsgKey::WatchIdle),
        (WatchState::Watching, MsgKey::WatchActive),
        (WatchState::Matched, MsgKey::WatchMatched),
        (WatchState::LocalOnly, MsgKey::WatchLocalOnly),
        (WatchState::Unavailable, MsgKey::WatchUnavailable),
    ] {
        let mut data = app.status.clone().unwrap();
        data.watch.state = state;
        data.watch.condition = Some("private condition".into());
        app.receive(&IpcRequest::Status, Ok(IpcResponse::Status(data)));
        for ascii in [false, true] {
            app.display.ascii = ascii;
            let text = draw(&app, 60, 24);
            let t = |k| if ascii { ru.ascii_text(k) } else { ru.text(k) };
            assert!(
                text.contains(t(MsgKey::WatchRow)) && text.contains(t(key)),
                "{text}"
            );
            assert!(!text.contains("private"));
        }
        assert_eq!(app.tab, Tab::Live);
        assert_eq!(app.notice, None);
        assert_eq!(app.handle(Char('x')), Action::Request(IpcRequest::Stop));
    }
}

#[test]
fn live_recording_uses_acknowledged_status_and_localized_notices() {
    let (_dir, _path, mut app) = fixture("");
    assert_eq!(app.handle(Char('v')), Action::None);
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::Ru);
    let ru = I18nCatalog::new(Locale::Ru);
    let off = draw(&app, 60, 24);
    assert!(off.contains(ru.text(MsgKey::RecRow)));
    assert!(off.contains(ru.text(MsgKey::RecOff)));
    assert_eq!(
        app.handle(Char('v')),
        Action::Request(IpcRequest::RecordStart)
    );
    let mut rec = RecordingStatus {
        state: RecordingState::Recording,
        elapsed_secs: Some(84),
        output_dir: Some("/tmp/Ёж".into()),
        ..Default::default()
    };
    app.receive(
        &IpcRequest::RecordStart,
        Ok(IpcResponse::Recording(rec.clone())),
    );
    let active = draw(&app, 60, 24);
    assert!(active.contains("REC 01:24 · /tmp/Ёж"), "{active}");
    assert!(active.contains(ru.text(MsgKey::RecNoticeStarted)));
    let mut refresh = app.status.clone().unwrap();
    refresh.recording.state = RecordingState::ProtectedPaused;
    app.receive(&IpcRequest::Status, Ok(IpcResponse::Status(refresh)));
    let paused = draw(&app, 60, 24);
    assert!(paused.contains(ru.text(MsgKey::RecProtectedPaused)));
    assert!(!paused.contains(ru.text(MsgKey::RecNoticeStarted)));
    assert_eq!(
        app.handle(Char('v')),
        Action::Request(IpcRequest::RecordStop)
    );
    rec.state = RecordingState::ProtectedPaused;
    app.receive(
        &IpcRequest::RecordStatus,
        Ok(IpcResponse::Recording(rec.clone())),
    );
    assert!(draw(&app, 60, 24).contains(ru.text(MsgKey::RecProtectedPaused)));
    app.display.ascii = true;
    assert!(draw(&app, 60, 24).contains("REC 01:24"));
    app.display.ascii = false;
    app.receive(
        &IpcRequest::RecordStop,
        Ok(IpcResponse::Recording(Default::default())),
    );
    assert!(draw(&app, 60, 24).contains(ru.text(MsgKey::RecNoticeStopped)));
    rec.state = RecordingState::Unavailable;
    rec.error_code = Some(RecordingErrorCode::NoFfmpeg);
    rec.error_detail = Some("private-error".into());
    app.receive(
        &IpcRequest::RecordStatus,
        Ok(IpcResponse::Recording(rec.clone())),
    );
    assert_eq!(app.handle(Char('v')), Action::None);
    let unavailable = draw(&app, 60, 24);
    assert!(unavailable.contains(ru.text(MsgKey::RecUnavailable)));
    assert!(unavailable.contains(ru.text(MsgKey::RecNoFfmpeg)));
    assert!(!unavailable.contains("private-error"));
    rec.state = RecordingState::Failed;
    rec.error_code = Some(RecordingErrorCode::DiskFull);
    app.receive(&IpcRequest::RecordStart, Ok(IpcResponse::Recording(rec)));
    assert!(draw(&app, 60, 24).contains(ru.text(MsgKey::RecDiskFull)));
    assert_eq!(
        app.handle(Char('v')),
        Action::Request(IpcRequest::RecordStart)
    );
}
#[test]
fn recording_preferences_edit_persist_and_keep_the_draft_across_ipc() {
    let (_dir, path, mut app) = fixture("");
    let nonce = uuid::Uuid::new_v4();
    let ru = I18nCatalog::new(Locale::Ru);
    connected(&mut app, nonce, 1, Locale::Ru);
    keys(&mut app, &[Char('4'), Home, Down, Down, Down, Down, Enter]);
    let settings = draw(&app, 60, 24);
    for key in [
        MsgKey::RecDir,
        MsgKey::RecIncludeHud,
        MsgKey::RecDiskLimit,
        MsgKey::RecDiskLimitOff,
    ] {
        assert!(settings.contains(ru.text(key)), "{settings}");
    }
    keys(&mut app, &[Enter]);
    app.paste("/tmp/Ёж 123");
    connected(&mut app, nonce, 2, Locale::Ru);
    app.receive(
        &IpcRequest::RecordStatus,
        Ok(IpcResponse::Recording(Default::default())),
    );
    assert!(draw(&app, 60, 24).contains("/tmp/Ёж 123_"));
    keys(
        &mut app,
        &[Enter, Down, Enter, Down, Enter, Char('0'), Enter],
    );
    assert_eq!(app.notice, Some(MsgKey::TuiSaveFailed));
    let saved = || AppConfig::from_file(&path).unwrap().recording;
    assert_eq!(saved().max_disk_mb, None);
    keys(
        &mut app,
        &[Backspace, Char('5'), Char('1'), Char('2'), Enter],
    );
    assert_eq!(app.notice, Some(MsgKey::TuiSaved));
    assert_eq!(saved().output_dir.as_deref(), Some("/tmp/Ёж 123"));
    assert!(!saved().include_hud);
    assert_eq!(saved().max_disk_mb, Some(512));
    assert!(fs::read_to_string(&path).unwrap().contains("# keep this"));
    let settings = draw(&app, 60, 24);
    assert!(settings.contains("512") && settings.contains("без автоудаления"));
    app.display.ascii = true;
    assert!(draw(&app, 60, 24).contains("512"));
    keys(&mut app, &[Enter]);
    erase(&mut app);
    type_text(&mut app, "Off");
    keys(&mut app, &[Enter]);
    assert_eq!(saved().max_disk_mb, None);
    keys(&mut app, &[Enter, Char('3'), Char('2'), Char('1'), Enter]);
    keys(
        &mut app,
        &[Enter, Backspace, Backspace, Backspace, Enter, Home, Enter],
    );
    erase(&mut app);
    keys(&mut app, &[Esc, Enter]);
    assert_eq!(saved().output_dir.as_deref(), Some("/tmp/Ёж 123"));
    erase(&mut app);
    keys(&mut app, &[Enter, Esc, Char('1')]);
    assert_eq!(app.tab, Tab::Live);
    assert_eq!(saved().output_dir, None);
    assert_eq!(saved().max_disk_mb, None);
}

#[test]
fn wizard_non_destructive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let store = EnvFileStore::new(dir.path().join("env"));
    assert!(detect_config(&path).unwrap().is_none());
    let mut wizard = Wizard::new(dir.path());
    assert_eq!(wizard.handle(Char('h')), WizardAction::SelfCheck);
    wizard.handle(Enter);
    wizard.handle(End);
    assert_eq!(wizard.handle(Enter), WizardAction::Save);
    assert_eq!(wizard.step, Step::Model);
    wizard.handle(Esc);
    assert_eq!(wizard.step, Step::Language);
    wizard.handle(Enter);
    wizard.handle(End);
    wizard.handle(Enter);
    fs::write(&path, "[invalid").unwrap();
    assert_eq!(
        detect_config(&path).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(wizard.save(&path, &store).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "[invalid");
    assert!(!store.path.exists());
}
#[test]
fn setup_paste_keeps_the_key_masked_until_explicit_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let store = EnvFileStore::new(dir.path().join("env"));
    let mut wizard = Wizard::new(dir.path());
    wizard.presets = vec![Preset::Anthropic];
    wizard.display = Display::default();
    for key in [Enter, Enter, Down, Down, Down] {
        wizard.handle(key);
    }
    wizard.paste("test-model\r");
    for key in [Enter, End, Up] {
        wizard.handle(key);
    }
    let secret = "test-private-key";
    wizard.paste("bad\nkey");
    wizard.paste(&format!("{secret}\r\n"));
    wizard.paste("\x1b[31m");
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    for ascii in [false, true] {
        wizard.display.ascii = ascii;
        term.draw(|f| wizard.render(f, "")).unwrap();
        let text = screen(&term);
        assert!(!text.contains(secret));
        assert!(text.contains(if ascii { "****_" } else { "••••_" }));
    }
    wizard.handle(Enter);
    term.draw(|f| wizard.render(f, "")).unwrap();
    assert!(!screen(&term).contains(secret));
    assert_eq!(wizard.step, Step::Model);
    assert!(!store.path.exists());
    wizard.handle(End);
    wizard.paste("ignored\n");
    assert_eq!(wizard.step, Step::Model);
    assert_eq!(wizard.handle(Enter), WizardAction::Save);
    let cfg = wizard.save(&path, &store).unwrap();
    assert_eq!(
        cfg.providers["anthropic"].model.as_deref(),
        Some("test-model")
    );
    assert!(!fs::read_to_string(path).unwrap().contains(secret));
    assert!(store.lookup("ANTHROPIC_API_KEY").unwrap().unwrap().expose() == secret);
}

#[test]
fn wizard_presets_and_custom_round_trip_without_secrets() {
    for preset in [
        Preset::SglangOmni,
        Preset::Ollama,
        Preset::DashScope(QwenRegion::Beijing),
        Preset::DashScope(QwenRegion::Singapore),
        Preset::DeepSeek,
        Preset::OpenAI,
        Preset::Anthropic,
        Preset::Gemini,
        Preset::GeminiHttp,
        Preset::Custom,
        Preset::Skip,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let env = EnvFileStore::new(dir.path().join("env"));
        let mut w = Wizard::new(dir.path());
        assert_eq!(w.locale, Locale::detect_system());
        w.locale = Locale::En;
        if preset == Preset::Skip {
            w.handle(End);
            assert_eq!(w.locale, Locale::Tr);
        }
        w.presets = vec![preset.clone()];
        w.handle(Enter);
        let action = w.handle(Enter);
        let secret = "test-private-value";
        if preset != Preset::Skip {
            assert_eq!(action, WizardAction::Continue);
            if preset == Preset::Custom {
                w.handle(Enter);
            }
            for k in [Home, Down, Down] {
                w.handle(k);
            }
            if preset == Preset::Custom {
                w.handle(Enter);
                for _ in 0..50 {
                    w.handle(Backspace);
                }
                for c in "http://localhost:1234/v1".chars() {
                    w.handle(Char(c));
                }
                w.handle(Enter);
            }
            w.handle(Down);
            w.handle(Enter);
            for _ in 0..70 {
                w.handle(Backspace);
            }
            for c in "Model42".chars() {
                w.handle(Char(c));
            }
            w.handle(Enter);
            if preset == Preset::DashScope(QwenRegion::Singapore) {
                for k in [End, Up, Up, Enter, Char('w'), Char('s'), Char('1'), Enter] {
                    w.handle(k);
                }
            }
            if !matches!(preset, Preset::Ollama | Preset::SglangOmni | Preset::Custom) {
                w.handle(End);
                w.handle(Up);
                w.handle(Enter);
                for c in secret.chars() {
                    w.handle(Char(c));
                }
                let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
                term.draw(|f| w.render(f, "")).unwrap();
                assert!(screen(&term).contains("****") || screen(&term).contains("••••"));
                assert!(!screen(&term).contains(secret));
                w.handle(Enter);
            }
            w.handle(End);
            assert_eq!(
                w.handle(Enter),
                WizardAction::Save,
                "{preset:?} {:?}",
                w.notice
            );
        } else {
            assert_eq!(action, WizardAction::Save);
        }
        let cfg = w.save(&path, &env).unwrap();
        assert_eq!(cfg, AppConfig::from_file(&path).unwrap());
        assert_eq!(cfg.ui.locale.as_deref(), Some(w.locale.tag()));
        assert!(cfg.ui.onboarding_completed);
        assert_eq!(cfg.control.task_kind, TaskKind::Run);
        assert_eq!(cfg.control.pacing, ActionPacing::Standard);
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(secret) && !raw.contains("qwen3:8b") && !raw.contains("gpt-4o-mini"));
        match preset {
            Preset::Skip => assert!(cfg.providers.is_empty()),
            _ => {
                let p = &cfg.providers[cfg.routing.brain.provider()];
                assert_eq!(p.model.as_deref(), Some("Model42"));
                if let Preset::DashScope(r) = preset {
                    assert_eq!(p.region, Some(r));
                    assert_eq!(cfg.routing.speech.provider(), "passthrough");
                    assert_eq!(
                        p.workspace_id.as_deref(),
                        (r == QwenRegion::Singapore).then_some("ws1")
                    );
                }
                if preset == Preset::Custom {
                    assert_eq!(p.endpoint.as_deref(), Some("http://localhost:1234/v1"))
                }
                if preset == Preset::Anthropic {
                    assert_eq!(p.kind, "anthropic");
                    assert!(env.lookup("ANTHROPIC_API_KEY").unwrap().is_some())
                }
            }
        }
    }
}
#[test]
fn add_edit_delete_every_protocol() {
    for (i, kind) in PROVIDER_KINDS
        .into_iter()
        .chain(["openai-realtime"])
        .enumerate()
    {
        let (_root, path, mut a) = fixture("");
        keys(&mut a, &[Char('2'), Enter]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, Down, Down, Enter]);
        erase(&mut a);
        let ws = matches!(
            kind,
            "gemini-live" | "qwen-omni-realtime" | "vla-msgpack" | "openai-realtime"
        );
        let endpoint = if ws {
            "ws://localhost:1234/api"
        } else {
            "http://localhost:1234/v1"
        };
        type_text(&mut a, endpoint);
        keys(&mut a, &[Enter, Down, Enter]);
        erase(&mut a);
        type_text(&mut a, "model-1");
        keys(&mut a, &[Enter]);
        if kind == "aggregate" {
            // Supplying an endpoint still leaves the Aggregate API key requirement in force (#384).
            keys(&mut a, &[End, Up, Enter]);
            type_text(&mut a, "test-fixture-value");
            keys(&mut a, &[Enter]);
        }
        keys(&mut a, &[End, Enter]);
        assert_eq!(
            a.notice,
            Some(MsgKey::TuiSaved),
            "{kind}\n{}",
            draw(&a, 60, 24)
        );
        let cfg = AppConfig::from_file(&path).unwrap();
        let p = &cfg.providers[kind];
        assert_eq!(p.endpoint.as_deref(), Some(endpoint));
        assert_eq!(p.model.as_deref(), Some("model-1"));
        if kind == "sglang-omni" {
            assert_eq!(p.thinking, Some(false))
        }
        if kind == "systemone" {
            assert_eq!(p.protocol.as_deref(), Some("systemone"))
        }
        keys(&mut a, &[Esc, Char('e'), Enter]);
        erase(&mut a);
        type_text(&mut a, "studio");
        keys(&mut a, &[Enter, End, Enter]);
        assert!(
            AppConfig::from_file(&path)
                .unwrap()
                .providers
                .contains_key("studio")
        );
        keys(&mut a, &[Char('d'), Enter]);
        assert!(
            AppConfig::from_file(&path)
                .unwrap()
                .providers
                .contains_key("studio")
        );
        keys(&mut a, &[Char('d'), Down, Enter]);
        assert!(AppConfig::from_file(&path).unwrap().providers.is_empty());
        assert!(fs::read_to_string(path).unwrap().contains("# keep this"));
    }
}
#[test]
fn model_paste_replaces_a_browsed_value_and_inserts_in_a_draft_only() {
    let (_dir, path, mut app) = fixture("[providers.studio]\nkind='ollama'\nmodel='original'\n");
    keys(&mut app, &[Char('2'), Char('e'), Down, Down, Down]);
    for ending in ["\r", "\n", "\r\n"] {
        app.paste(&format!("model-42{ending}"));
        assert!(draw(&app, 80, 24).contains("model-42_"));
        keys(&mut app, &[Home]);
        app.paste(&format!("new {ending}"));
        assert!(draw(&app, 80, 24).contains("new _model-42"));
        keys(&mut app, &[Esc]);
        assert!(draw(&app, 80, 24).contains("original"));
    }
    app.paste("replacement\r\n");
    keys(&mut app, &[Enter]);
    let saved = || {
        AppConfig::from_file(&path).unwrap().providers["studio"]
            .model
            .clone()
    };
    assert_eq!(saved().as_deref(), Some("original"));
    keys(&mut app, &[End, Enter]);
    assert_eq!(saved().as_deref(), Some("replacement"));
}

#[test]
fn invalid_paste_neither_starts_nor_changes_a_draft() {
    let (_dir, _path, mut app) = fixture("[providers.studio]\nkind='ollama'\nmodel='original'\n");
    keys(&mut app, &[Char('2'), Char('e'), Down, Down, Down]);
    for editing in [false, true] {
        if editing {
            keys(&mut app, &[Enter, Home]);
        }
        let before = draw(&app, 80, 24);
        for invalid in [
            "",
            "\r\n",
            "a\nb",
            "a\rb",
            "a\r\nb\r\n",
            "a\n\n",
            "a\tb",
            "a\0b",
            "\x1b[31m",
            "a\x7fb",
            "\u{9b}31m",
            "a\u{2028}b",
            "a\u{2029}b",
            "\u{061c}a",
            "a\u{200e}",
            "\u{200f}a",
            "a\u{202e}b",
            "a\u{2066}b",
            "a\u{2069}b",
        ] {
            app.paste(invalid);
            assert_eq!(draw(&app, 80, 24), before, "{invalid:?}");
        }
    }
}

#[test]
fn whitespace_paste_preserves_browsed_timeout_and_spaces_in_open_drafts() {
    let (_dir, path, mut app) =
        fixture("[providers.studio]\nkind='ollama'\nmodel='original'\ntimeout_secs=42\n");
    keys(&mut app, &[Char('2'), Char('e'), End, Up, Up]);
    let before = draw(&app, 80, 24);
    for paste in ["   ", "　", " 　\r\n"] {
        app.paste(paste);
        assert_eq!(draw(&app, 80, 24), before);
    }
    keys(&mut app, &[Enter, Enter, End, Enter]);
    assert_eq!(
        AppConfig::from_file(&path).unwrap().providers["studio"].timeout_secs,
        Some(42)
    );

    keys(&mut app, &[Char('e'), Down, Down, Down]);
    app.paste("first ");
    app.paste("  ");
    app.paste("　");
    app.paste("last");
    keys(&mut app, &[Enter, End, Enter]);
    assert_eq!(
        AppConfig::from_file(&path).unwrap().providers["studio"]
            .model
            .as_deref(),
        Some("first   　last")
    );
}

#[test]
fn switching_a_gemini_live_provider_keeps_its_voice_only_while_the_protocol_supports_it() {
    let edit = |fields: &str, change: &dyn Fn(&mut Console)| {
        let (_dir, path, mut app) = fixture(&format!(
            "brain='studio'\n[providers.studio]\nmodel='abc'\nvoice='Kore'\n{fields}\n"
        ));
        keys(&mut app, &[Char('2'), Char('e'), Down]);
        change(&mut app);
        keys(&mut app, &[End, Enter]);
        assert_eq!(app.notice, Some(MsgKey::TuiSaved), "{}", draw(&app, 60, 24));
        AppConfig::from_file(&path).unwrap().providers["studio"].clone()
    };

    let saved = edit("kind='gemini-live'", &|app| {
        keys(app, &[Enter, Down, Enter]);
        let form = draw(app, 120, 32);
        assert!(form.contains("https://generativelanguage"), "{form}");
    });
    assert_eq!((saved.kind.as_str(), saved.voice), ("gemini-http", None));

    let saved = edit("kind='gemini-live'", &|app| {
        keys(app, &[Enter, Down, Enter]);
        let form = draw(app, 120, 32);
        assert!(form.contains("https://generativelanguage"), "{form}");
        keys(app, &[Enter, Up, Enter]);
    });
    assert_eq!(saved.kind, "gemini-live");
    assert_eq!(saved.voice.as_deref(), Some("Kore"));

    let saved = edit("kind='gemini'\nendpoint='wss://example.com'", &|app| {
        keys(app, &[Down, Enter]);
        erase(app);
        type_text(app, "https://example.com");
        keys(app, &[Enter]);
    });
    assert_eq!(saved.endpoint.as_deref(), Some("https://example.com"));
    assert_eq!(saved.voice, None);
}

#[test]
fn provider_timeout_is_positive_or_inherited_and_saves_through_the_model_editor() {
    let (_dir, path, mut app) = fixture(
        "brain='studio'\n[providers.studio]\nkind='ollama'\nmodel='abc' # model\nvision_max_edge=900\ntimeout_secs=42 # timeout\n[control]\nmodel_timeout_secs=87 # global\n",
    );
    app.settings.locale = Locale::En;
    keys(&mut app, &[Char('2'), Enter]);
    let detail = draw(&app, 60, 24);
    assert!(
        detail
            .lines()
            .any(|line| line.contains("Wait (s)") && line.contains("42")),
        "{detail}"
    );
    keys(&mut app, &[Esc, Char('e'), End, Up, Up, Enter]);
    for invalid in ["0", "-1", "1.5", "no", "18446744073709551616"] {
        erase(&mut app);
        app.paste(invalid);
        keys(&mut app, &[Enter]);
        assert_eq!(app.notice, Some(MsgKey::TuiSaveFailed));
        assert_eq!(
            AppConfig::from_file(&path).unwrap().providers["studio"].timeout_secs,
            Some(42)
        );
    }
    erase(&mut app);
    app.paste("105");
    keys(&mut app, &[Enter, End, Enter]);
    assert_eq!(app.notice, Some(MsgKey::TuiSaved));
    let disk = fs::read_to_string(&path).unwrap();
    assert!(disk.contains("105 # timeout"), "{disk}");
    assert_eq!(
        AppConfig::from_file(&path).unwrap().providers["studio"].timeout_secs,
        Some(105)
    );
    keys(&mut app, &[Char('e'), End, Up, Up, Enter]);
    erase(&mut app);
    keys(&mut app, &[Enter, End, Enter]);
    let saved = AppConfig::from_file(&path).unwrap();
    assert_eq!(saved.providers["studio"].timeout_secs, None);
    assert_eq!(saved.providers["studio"].vision_max_edge, Some(900));
    assert_eq!(saved.control.model_timeout_secs, Some(87));
    let disk = fs::read_to_string(path).unwrap();
    assert!(disk.contains("# keep this") && disk.contains("# model") && disk.contains("# global"));
    assert!(
        draw(&app, 120, 32)
            .lines()
            .any(|l| l.contains("Wait (s)") && l.contains("Default"))
    );
}

#[test]
fn role_overrides_survive_rename_and_block_referenced_delete() {
    let (_root, path, mut a) = fixture("[providers.studio]\nkind='sglang-omni'\nmodel='a'\n");
    a.handle(Char('2'));
    for (i, role) in ["brain", "decide", "motor", "verify", "speech"]
        .iter()
        .enumerate()
    {
        keys(&mut a, &[Home, Char('b')]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, End, Enter, Enter]);
        type_text(&mut a, role);
        keys(&mut a, &[Enter, Enter]);
        assert_eq!(
            a.notice,
            Some(MsgKey::TuiSaved),
            "{role}\n{}",
            draw(&a, 80, 24)
        );
        assert_eq!(
            a.handle(Char('t')),
            Action::Probe {
                name: "studio".into(),
                role: Some(role.to_string())
            }
        );
    }
    keys(
        &mut a,
        &[Home, Char('e'), Enter, Char('2'), Enter, End, Enter],
    );
    let cfg = AppConfig::from_file(&path).unwrap();
    for (role, route) in cfg.routing.iter() {
        assert_eq!(
            route,
            &RoleRoute::WithModel {
                provider: "studio2".into(),
                model: role.into()
            }
        )
    }
    keys(&mut a, &[Char('d'), Down, Enter, Home, Enter, Enter]);
    let cfg = AppConfig::from_file(path).unwrap();
    assert!(cfg.providers.contains_key("studio2"));
    assert_eq!(cfg.routing.brain.provider(), "disabled")
}
#[test]
fn model_key_paste_never_echoes_or_writes_the_draft() {
    let (root, path, mut app) = fixture("[providers.studio]\nkind='ollama'\nmodel='abc'\n");
    let secret = "test-private-key";
    let original = fs::read_to_string(&path).unwrap();
    keys(&mut app, &[Char('2')]);
    for open in [&[Char('e'), End, Up][..], &[Char('k')]] {
        keys(&mut app, open);
        app.paste(&format!("{secret}\n"));
        app.paste("tail\r");
        let text = draw(&app, 80, 24);
        assert!(!text.contains(secret));
        assert!(text.contains("••••_"));
        assert!(app.notice.is_none());
        keys(&mut app, &[Esc, Esc]);
        assert!(!draw(&app, 80, 24).contains(secret));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!root.path().join("env").exists());
    }
}

fn pressed(key: KeyCode) -> crossterm::event::Event {
    use crossterm::event::{Event, KeyEvent, KeyModifiers};
    Event::Key(KeyEvent::new(key, KeyModifiers::NONE))
}

fn delayed_paste(editing: bool) -> (tokio::sync::oneshot::Sender<SecretValue>, PendingPaste) {
    let (send, read) = tokio::sync::oneshot::channel();
    (send, PendingPaste::new(async { read.await.ok() }, editing))
}

fn poll_paste(
    pending: &mut PendingPaste,
    app: &mut Console,
    event: Option<crossterm::event::Event>,
) -> Option<KeyCode> {
    use futures::FutureExt;
    let (tx, mut events) = tokio::sync::mpsc::channel(1);
    if let Some(event) = event {
        tx.try_send(Ok(event)).unwrap();
    }
    pending
        .console(app, &mut events)
        .now_or_never()
        .expect("a buffered event or clipboard reply must be processed immediately")
        .unwrap()
        .unwrap()
}

#[test]
fn pending_paste_precedes_immediate_enter_in_a_key_draft() {
    let (root, path, mut app) =
        fixture("[providers.studio]\nkind='openai-compat'\nendpoint='http://localhost:30000/v1'\n");
    keys(&mut app, &[Char('2'), Char('k'), Enter]);
    let (send, mut pending) = delayed_paste(true);
    assert_eq!(
        poll_paste(&mut pending, &mut app, Some(pressed(Enter))),
        None
    );
    assert!(!root.path().join("env").exists());
    send.send(SecretValue::new("test-pasted-value\r\n"))
        .unwrap();
    let key = poll_paste(&mut pending, &mut app, None).unwrap();
    assert_eq!(key, Enter);
    assert_eq!(app.handle(key), Action::None);
    assert_eq!(app.notice, Some(MsgKey::TuiSaved));
    let saved = AppConfig::from_file(&path).unwrap();
    let reference = saved.providers["studio"].credential_name.as_ref().unwrap();
    let store = EnvFileStore::new(root.path().join("env"));
    assert_eq!(
        store.lookup(reference).unwrap().unwrap().expose(),
        "test-pasted-value"
    );
    assert!(
        !fs::read_to_string(path)
            .unwrap()
            .contains("test-pasted-value")
    );
}

#[test]
fn pending_paste_cancels_queued_enter_on_focus_or_draft_changes() {
    use crossterm::event::Event;

    let (_root, _path, mut app) = fixture("[providers.studio]\nkind='ollama'\nmodel='original'\n");
    keys(&mut app, &[Char('2'), Char('k'), Enter]);
    for (event, expected) in [
        (pressed(Esc), Some(Esc)),
        (pressed(KeyCode::Tab), Some(KeyCode::Tab)),
        (pressed(Down), Some(Down)),
        (Event::FocusLost, None),
        (Event::Paste("new".into()), None),
    ] {
        let (send, mut pending) = delayed_paste(true);
        assert_eq!(
            poll_paste(&mut pending, &mut app, Some(pressed(Enter))),
            None
        );
        assert_eq!(poll_paste(&mut pending, &mut app, Some(event)), expected);
        assert!(send.is_closed());
    }
    let (send, mut pending) = delayed_paste(true);
    assert_eq!(
        poll_paste(&mut pending, &mut app, Some(pressed(Enter))),
        None
    );
    send.send(SecretValue::new("already-ready")).unwrap();
    assert_eq!(
        poll_paste(&mut pending, &mut app, Some(pressed(Esc))),
        Some(Esc)
    );
    for switch_tab in [true, false] {
        let (send, mut pending) = delayed_paste(true);
        if switch_tab {
            app.tab = Tab::Live;
        } else {
            app.tab = Tab::Models;
            app.handle(Esc);
        }
        assert_eq!(
            poll_paste(&mut pending, &mut app, Some(Event::Resize(80, 24))),
            None
        );
        assert!(send.is_closed());
    }
}

#[test]
fn pending_paste_replays_only_the_first_16_draft_keys_in_order() {
    let (_root, _path, mut app) = fixture("[providers.studio]\nkind='ollama'\nmodel='original'\n");
    keys(&mut app, &[Char('2'), Char('e'), Down, Down, Down]);
    let (send, mut pending) = delayed_paste(false);
    for key in "abcdefghijklmnopq".chars().map(Char).chain([Enter]) {
        assert_eq!(poll_paste(&mut pending, &mut app, Some(pressed(key))), None);
    }
    send.send(SecretValue::new("model-")).unwrap();
    for expected in "abcdefghijklmnop".chars().map(Char) {
        let key = poll_paste(&mut pending, &mut app, None).unwrap();
        assert_eq!(key, expected);
        app.handle(key);
    }
    assert!(draw(&app, 120, 32).contains("model-abcdefghijklmnop_"));
    assert_eq!(
        poll_paste(&mut pending, &mut app, Some(pressed(Esc))),
        Some(Esc)
    );
}

#[test]
fn pending_paste_replays_past_a_failed_enter_only_while_the_draft_stays_open() {
    let (_root, _path, mut app) = fixture("[providers.studio]\nkind='ollama'\nmodel='original'\n");
    keys(&mut app, &[Char('2'), Char('e'), End, Up, Up]);
    let (send, mut pending) = delayed_paste(false);
    for key in [Enter, Char('1'), Enter, Char('q')] {
        assert_eq!(poll_paste(&mut pending, &mut app, Some(pressed(key))), None);
    }
    send.send(SecretValue::new("0")).unwrap();
    for (expected, notice) in [
        (Enter, Some(MsgKey::TuiSaveFailed)),
        (Char('1'), None),
        (Enter, None),
    ] {
        let key = poll_paste(&mut pending, &mut app, None).unwrap();
        assert_eq!(key, expected);
        app.handle(key);
        assert_eq!(app.notice, notice);
    }
    assert_eq!(
        poll_paste(&mut pending, &mut app, Some(pressed(Esc))),
        Some(Esc)
    );
}

#[test]
fn binding_paste_edits_only_the_model_override() {
    let (_root, path, mut app) = fixture("[providers.studio]\nkind='ollama'\nmodel='abc'\n");
    keys(&mut app, &[Char('2'), Char('b'), Enter]);
    app.paste("ignored\n");
    keys(&mut app, &[End, Enter]);
    app.paste("override\r\n");
    assert!(draw(&app, 80, 24).contains("override_"));
    keys(&mut app, &[Enter]);
    app.paste("ignored\n");
    assert_eq!(
        AppConfig::from_file(&path)
            .unwrap()
            .routing
            .brain
            .provider(),
        "disabled"
    );
    keys(&mut app, &[Enter]);
    assert_eq!(
        AppConfig::from_file(path).unwrap().routing.brain,
        RoleRoute::WithModel {
            provider: "studio".into(),
            model: "override".into()
        }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn clipboard_reader_discards_failed_incomplete_and_timed_out_output() {
    use tokio::{
        process::Command,
        time::{Duration, timeout},
    };
    let read = |script: &str| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        read_clipboard(cmd)
    };
    let text = read("printf 'model\\r\\n'").await.unwrap();
    assert_eq!(text.expose(), "model\r\n");
    assert!(
        read("printf partial; printf private >&2; exit 1")
            .await
            .is_none()
    );
    assert!(read("printf '\\377'").await.is_none());
    assert!(read("printf '%070000d' 1").await.is_none());
    tokio::time::pause();
    let result = timeout(
        Duration::from_secs(2),
        read("printf partial; exec sleep 10"),
    )
    .await;
    assert!(result.unwrap().is_none());
}

#[test]
fn credentials_never_leave_the_private_store() {
    let (root, path, mut a) =
        fixture("[providers.studio]\nkind='openai-compat'\nendpoint='http://localhost:30000/v1'\n");
    keys(&mut a, &[Char('2')]);
    let store = EnvFileStore::new(root.path().join("env"));
    for secret in ["secret-one", "secret-two"] {
        keys(&mut a, &[Char('k'), Enter]);
        type_text(&mut a, secret);
        let text = draw(&a, 60, 24);
        assert!(!text.contains(secret));
        a.handle(Enter);
        assert_eq!(a.notice, Some(MsgKey::TuiSaved));
        let p = AppConfig::from_file(&path).unwrap().providers["studio"].clone();
        let reference = p.credential_name.unwrap();
        assert_ne!(reference, "OPENAI_API_KEY");
        assert_eq!(store.lookup(&reference).unwrap().unwrap().expose(), secret);
        assert!(!fs::read_to_string(&path).unwrap().contains(secret));
        assert!(!path.parent().unwrap().join("env").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                store.path.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    keys(&mut a, &[Char('k'), Down, Enter, Down, Enter]);
    assert_eq!(a.notice, Some(MsgKey::ModelsKeyRemoved));
    assert!(!fs::read_to_string(store.path).unwrap().contains("secret-"));
}
#[test]
fn status_refresh_keeps_the_draft_and_rebases_after_restart() {
    let (_root, path, mut a) = fixture("[providers.local1]\nkind='ollama'\nmodel='abc'\n");
    assert_eq!(a.connection, Connection::Stopped);
    assert_eq!(a.handle(Char('s')), Action::StartDaemon);
    assert_eq!(a.handle(Char('s')), Action::None);
    let nonce = uuid::Uuid::new_v4();
    connected(&mut a, nonce, 8, Locale::En);
    keys(&mut a, &[Char('2'), Char('e'), Down, Down, Down, Enter]);
    erase(&mut a);
    a.paste("invalid\ninput");
    a.paste("台e\u{301}");
    keys(&mut a, &[Backspace, Char('q'), Char('2')]);
    connected(&mut a, nonce, 10, Locale::Ja);
    connected(&mut a, nonce, 9, Locale::Es);
    assert_eq!(a.settings.locale, Locale::Ja);
    connected(&mut a, nonce, 11, Locale::De);
    assert_eq!(a.settings.locale, Locale::De);
    for w in [60, 120, 79, 119, 80, 60] {
        a.display.ascii = true;
        assert!(draw(&a, w, 24).contains(r"\u{53F0}q2_"));
        a.display.ascii = false;
        assert!(draw(&a, w, 24).contains("台q2_"));
    }
    connected(&mut a, uuid::Uuid::new_v4(), 1, Locale::Ko);
    assert_eq!(a.settings.locale, Locale::Ko);
    keys(&mut a, &[Enter, End, Enter]);
    assert_eq!(a.notice, Some(MsgKey::ModelsNextStart));
    assert_eq!(
        AppConfig::from_file(&path).unwrap().providers["local1"]
            .model
            .as_deref(),
        Some("台q2")
    );
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::TimedOut,
        io::ErrorKind::WouldBlock,
    ] {
        a.receive(&IpcRequest::Status, Err(kind.into()));
        a.handle(Char('1'));
        assert_eq!(a.handle(Char('s')), Action::None);
        assert_eq!(
            a.handle(Char('r')),
            Action::Request(IpcRequest::StatusCurrent)
        );
    }
}
#[test]
fn connected_mode_picker_sends_changes_and_waits_for_the_owner() {
    let mut app = Console::default();
    connected(&mut app, uuid::Uuid::new_v4(), 1, Locale::En);
    let mut status = app.status.clone().unwrap();
    status.settings.mode = TaskKind::Guide;
    app.receive(&StatusCurrent, Ok(Status(status)));
    keys(&mut app, &[Char('4'), Char('m'), Home]);
    let Action::Request(request @ IpcRequest::UpdateSettings(_)) = app.handle(Enter) else {
        panic!("expected a mode change");
    };
    assert!(matches!(&request, IpcRequest::UpdateSettings(p) if p.mode == Some(TaskKind::Run)));
    app.receive(
        &request,
        Ok(IpcResponse::Error {
            code: "busy".into(),
            message: String::new(),
        }),
    );
    assert_eq!(app.notice, Some(MsgKey::TuiBusy));
    assert_eq!(app.settings.mode, TaskKind::Guide);
}

#[tokio::test]
async fn controls_and_replay() {
    let mut a = Console::default();
    connected(&mut a, uuid::Uuid::new_v4(), 2, Locale::En);
    assert_eq!(a.handle(Char('U')), Action::None);
    assert!(
        matches!(a.handle(Char('u')), Action::Request(IpcRequest::UpdateSettings(p)) if p.muted == Some(true) && p.mode.is_none())
    );
    assert_eq!(a.handle(Char('p')), Action::Request(IpcRequest::Pause));
    assert_eq!(a.handle(Char('x')), Action::Request(IpcRequest::Stop));
    keys(&mut a, &[Char('4'), Char('l'), Down]);
    assert!(
        matches!(a.handle(Enter),Action::Request(IpcRequest::UpdateSettings(p)) if p.locale==Some(Locale::ZhCn)&&p.mode.is_none())
    );
    assert_eq!(
        a.handle(Char('x')),
        Action::Request(IpcRequest::ResetSession)
    );
    assert!(matches!(
        a.handle(Char('g')),
        Action::Request(IpcRequest::MemoryRead { .. })
    ));
    keys(&mut a, &[Char('+'), Char('q'), Char('4')]);
    assert!(
        matches!(a.handle(Enter),Action::Request(IpcRequest::MemoryAppend{entry,..}) if entry=="q4")
    );
    keys(&mut a, &[Esc, Esc, Char('3')]);
    let id = uuid::Uuid::new_v4();
    a.history = vec![history_record(id, 123), history_record(id, 99)];
    keys(&mut a, &[End, Enter]);
    assert!(draw(&a, 60, 24).contains("00:00:00.099"));
    let Action::Request(req) = a.handle(Char('r')) else {
        panic!()
    };
    assert_eq!(
        req,
        IpcRequest::ReplayHistory {
            session_id: id,
            timestamp_ms: Some(99)
        }
    );
    assert_ne!(a.notice, Some(MsgKey::ReplayHint));
    for state in [SessionState::Listening, SessionState::Paused] {
        a.status.as_mut().unwrap().session.state = state;
        assert_eq!(a.handle(Char('r')), Action::Request(req.clone()));
    }
    a.status.as_mut().unwrap().session.state = SessionState::Running;
    assert_eq!(a.handle(Char('r')), Action::None);
    assert_eq!(a.notice, Some(MsgKey::PanelReplayBusy));
    a.status.as_mut().unwrap().session.state = SessionState::Paused;
    a.send(&Accepted, req).await.unwrap();
    assert_eq!(a.notice, Some(MsgKey::ReplayHint));
    keys(
        &mut a,
        &[Esc, Esc, KeyCode::Tab, KeyCode::Tab, KeyCode::BackTab],
    );
    assert_eq!(a.tab, Tab::System)
}
#[test]
fn cost_never_masks_unknown() {
    let mut app = Console::default();
    keys(&mut app, &[Char('3'), Char('u')]);
    assert!(draw(&app, 60, 24).contains("No token usage"));
    app.usage = UsageSummary {
        records: 1,
        has_unknown_pricing: true,
        ..Default::default()
    };
    assert!(draw(&app, 60, 24).contains("Unknown"));
    app.usage.known_micro_usd = 1_123_400;
    assert_eq!(cost(&app.usage), "1.1234 USD plus unknown");
    assert_eq!(cost(&UsageSummary::default()), "0 USD");
}
#[test]
fn wizard_title_fits_60x24_across_all_locales() {
    for locale in Locale::ALL {
        for ascii in [false, true] {
            let c = I18nCatalog::new(locale);
            let title = if ascii {
                c.ascii_text(MsgKey::SetupTitle)
            } else {
                c.text(MsgKey::SetupTitle)
            };
            for step in [Step::Language, Step::Model] {
                let mut w = Wizard::default();
                w.step = step;
                w.locale = locale;
                w.display.ascii = ascii;
                let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
                term.draw(|f| w.render(f, "")).unwrap();
                let text = screen(&term);
                assert!(text.contains(&format!("{}/2", step as usize + 1)), "{text}");
                assert!(text.contains(title), "{locale:?} {step:?} truncated title");
                if ascii {
                    assert!(
                        text.lines()
                            .all(|line| line.bytes().all(|b| (0x20..=0x7e).contains(&b)))
                    )
                }
                if step == Step::Language {
                    let name = match (locale, ascii) {
                        (Locale::Ru, true) => "Russian",
                        (Locale::Ru, false) => "Русский",
                        (Locale::De, true) => "German",
                        (Locale::De, false) => "Deutsch",
                        (_, true) => locale.ascii_name(),
                        (_, false) => locale.native_name(),
                    };
                    assert!(text.contains(&format!("> {name}")), "{text}");
                }
            }
        }
    }
}

#[test]
fn endpoint_defaults_focus_the_first_missing_field_in_setup_and_models() {
    let ui = I18nCatalog::new(Locale::En);
    for (kind, focus) in [
        ("ollama", MsgKey::ModelsModelId),
        ("aggregate", MsgKey::ModelsEndpoint),
    ] {
        let (root, _, mut app) = fixture("");
        let index = PROVIDER_KINDS.iter().position(|k| *k == kind).unwrap();
        app.settings.locale = Locale::En;
        let mut wizard = Wizard::new(root.path());
        wizard.locale = Locale::En;
        wizard.presets = vec![Preset::Custom];
        wizard.handle(Enter);
        wizard.handle(Enter);
        keys(&mut app, &[Char('2'), Enter]);
        for _ in 0..index {
            app.handle(Down);
            wizard.handle(Down);
        }
        for key in [Enter, End, Enter] {
            assert_eq!(app.handle(key), Action::None);
            assert_eq!(wizard.handle(key), WizardAction::Continue);
        }
        assert_eq!(app.notice, Some(MsgKey::ModelsRequired));
        assert_eq!(wizard.notice, Some(MsgKey::ModelsRequired));
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| wizard.render(f, "")).unwrap();
        for text in [draw(&app, 100, 30), screen(&term)] {
            assert!(text.contains(&format!("> {}", ui.text(focus))), "{text}");
            assert_eq!(
                text.contains("http://127.0.0.1:11434"),
                kind == "ollama",
                "{text}"
            );
        }
    }
}

#[test]
fn new_provider_form_requires_explicit_model_for_generic_protocols() {
    for kind in [
        "openai-compat",
        "openai-responses",
        "anthropic",
        "gemini-http",
        "ollama",
        "openai-transcribe",
        "openai-decisions",
    ] {
        let i = PROVIDER_KINDS.iter().position(|k| *k == kind).unwrap();
        let (_root, _path, mut a) = fixture("");
        keys(&mut a, &[Char('2'), Enter]);
        for _ in 0..i {
            a.handle(Down);
        }
        keys(&mut a, &[Enter, End, Enter]);
        assert_eq!(a.notice, Some(MsgKey::ModelsRequired), "{kind}");
    }
}

#[test]
fn shared_provider_details_show_override_without_fabricating_default_model() {
    let (_root, _path, mut a) = fixture(
        r#"
brain = { provider = "shared", model = "role-brain-model" }
verify = { provider = "shared", model = "role-verify-model" }
[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
"#,
    );
    a.handle(Char('2'));
    let rendered = draw(&a, 100, 28);
    let model_row = rendered
        .lines()
        .find(|line| line.contains("Model ID"))
        .unwrap_or_else(|| panic!("missing Model ID row:\n{rendered}"));
    assert!(model_row.contains("Model override"), "{model_row}");
    assert!(!model_row.contains("deepseek-chat"), "{model_row}");
    assert!(!model_row.contains("gpt-4o-mini"), "{model_row}");
}
