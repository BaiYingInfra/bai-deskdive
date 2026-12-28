use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_deskdive");

#[test]
fn closed_stderr_preserves_the_config_exit_code_and_json_error() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("invalid.toml");
    std::fs::write(&path, "[routing]\nunknown = true\n").unwrap();
    for json in [false, true] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = Command::new(BIN)
            .args(["run", "--headless", "--text-only", "--config"])
            .arg(&path)
            .args(json.then_some("--json"))
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env_remove("DESKDIVE_SESSION")
            .stderr(writer)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        if json {
            let error: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(error["ok"], false);
            assert_eq!(error["error"], "config");
        } else {
            assert!(output.stdout.is_empty());
        }
    }
}

#[test]
fn help_describes_all_four_commands_and_their_options() {
    for (args, options) in [
        (
            vec!["--help"],
            vec![
                "run",
                "doctor",
                "bench",
                "mcp",
                "events",
                "--hud-top-offset",
                "--hud-monitor",
            ],
        ),
        (
            vec!["run", "--help"],
            vec![
                "--config",
                "--prompt",
                "--text-only",
                "--headless",
                "--dev",
                "--transcript",
            ],
        ),
        (
            vec!["doctor", "--help"],
            vec![
                "--config",
                "--json",
                "--list-microphones",
                "--test-microphone",
            ],
        ),
        (
            vec!["record", "--help"],
            vec!["start", "stop", "status", "--json"],
        ),
        (
            vec!["bench", "--help"],
            vec!["--config", "--output", "--json"],
        ),
        (
            vec!["mcp", "--help"],
            vec!["--config", "--print-config", "--headless"],
        ),
    ] {
        let output = Command::new(BIN).args(&args).output().unwrap();
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap();
        let (usage, examples) = help.split_once("EXAMPLES").expect("missing examples");
        assert!(
            (2..=3).contains(
                &examples
                    .lines()
                    .filter(|s| s.trim().starts_with("deskdive "))
                    .count()
            )
        );
        assert!(help.contains("https://deskdive.dev/"));
        assert!(!help.contains("--demo"));
        for option in options {
            assert!(usage.contains(option), "Missing {option} in {args:?}");
        }
    }
}

#[test]
fn explicit_json_usage_errors_are_single_redacted_objects() {
    for args in [
        &["--json"][..],
        &["--json", "--locale", "zh-CN"],
        &["run", "--dev", "--json"],
        &["--json", "run", "--dev"],
        &["run", "--headless", "--transcript", "--json"],
        &["--json", "run", "--transcript"],
        &["--json", "provider", "--secret=private-sentinel"],
        &["--json", "provider", "private-sentinel"],
        &["doctor", "--hud-scale", "private-sentinel", "--json"],
        &["doctor", "--auth", "--test-microphone", "--json"],
        &[
            "doctor",
            "--list-microphones",
            "--test-microphone",
            "--json",
        ],
        &["bench", "--json"],
    ] {
        let output = Command::new(BIN).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(output.stdout.iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
            serde_json::json!({"ok":false,"error":"usage","detail":"Invalid command line arguments"})
        );
    }
    for flag in ["--help", "--version"] {
        let output = Command::new(BIN).args(["--json", flag]).output().unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("deskdive"));
    }
}

#[test]
fn invalid_mcp_arguments_keep_stdout_empty_and_redact_diagnostics() {
    for args in [
        &[
            "--locale",
            "zh-CN",
            "mcp",
            "--secret=private-sentinel",
            "--json",
        ][..],
        &["--json", "mcp", "--review-policy", "private-sentinel"],
        &["--json", "--review-policy=bogus", "mcp", "--headless"],
    ] {
        let output = Command::new(BIN).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-sentinel"));
    }
}

#[test]
fn dev_trace_is_not_a_global_daemon_or_mcp_option() {
    use clap::{Parser, error::ErrorKind};
    for args in [
        &["deskdive", "--dev", "mcp"][..],
        &["deskdive", "mcp", "--dev"],
        &["deskdive", "daemon", "run", "--dev"],
        &["deskdive", "doctor", "--json", "--dev"],
    ] {
        assert!(
            matches!(deskdive::cli::Cli::try_parse_from(args),
            Err(err) if err.kind() == ErrorKind::UnknownArgument),
            "{args:?}"
        );
    }
}

#[test]
fn printed_mcp_config_preserves_headless_without_starting_a_session() {
    let output = Command::new(BIN)
        .args(["mcp", "--headless", "--print-config"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("DESKDIVE_SESSION", "invalid")
        .env("DESKDIVE_REVIEW_POLICY", "unattended")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        config["mcp"]["servers"]["deskdive"]["command"],
        serde_json::json!([std::fs::canonicalize(BIN).unwrap(), "mcp", "--headless"])
    );
}

#[test]
fn mcp_config_preserves_arguments_and_never_opens_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir
        .path()
        .join(format!("Desk Dive{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(BIN, &exe).unwrap();
    let config = dir.path().join("custom profile.toml");
    let output = Command::new(&exe)
        .args(["mcp", "--print-config", "--config"])
        .arg(&config)
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env("ANTHROPIC_BASE_URL", "https://private.invalid")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result,
        serde_json::json!({"mcp":{"servers":{"deskdive":{
            "type":"local","command":[exe.canonicalize().unwrap(), "mcp", "--config", config]
        }}}})
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn printed_mcp_config_preserves_explicit_hud_overrides() {
    use clap::Parser;
    use deskdive::{
        cli::Cli,
        config::{HudAnchor, HudStyle},
        i18n::Locale,
    };

    let output = Command::new(BIN)
        .args(["--locale", "zh-CN", "--hud-anchor", "bottom-right", "mcp"])
        .args(["--hud-style", "tray-only", "--skin=-my-skin"])
        .args(["--hud", "auto", "--hud-monitor", "hud-override"])
        .args(["--hud-scale", "1.25", "--print-config"])
        .env_remove("DESKDIVE_SESSION")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let command: Vec<String> =
        serde_json::from_value(config["mcp"]["servers"]["deskdive"]["command"].clone()).unwrap();

    // Parse the generated argv just as the host will, including a dash-prefixed skin ID.
    let cli = Cli::try_parse_from(command).unwrap();
    assert_eq!(cli.locale, Some(Locale::ZhCn));
    assert_eq!(cli.hud_anchor, Some(HudAnchor::BottomRight));
    assert_eq!(cli.hud_style, Some(HudStyle::TrayOnly));
    assert_eq!(cli.skin.unwrap().as_str(), "-my-skin");
    assert_eq!(cli.hud_scale, Some(1.25));
    assert_eq!(cli.hud.as_deref(), Some("auto"));
    assert_eq!(cli.hud_monitor.as_deref(), Some("hud-override"));
}

#[test]
fn hud_monitor_selection_is_independent_of_capture_and_cli_overrides_config() {
    use clap::Parser;
    use deskdive::{cli::Cli, config::AppConfig};

    let mut app = AppConfig::from_toml_str(
        "[control]\nmonitor_id = 'capture'\n[ui]\nhud_monitor = 'hud-config'\n",
    )
    .unwrap();
    let cli = Cli::try_parse_from(["deskdive", "--hud", "auto", "mcp"]).unwrap();
    assert_eq!(
        cli.hud_options(&app).monitor_id.as_deref(),
        Some("hud-config")
    );
    let cli =
        Cli::try_parse_from(["deskdive", "mcp", "--hud", "auto", "--hud-monitor=other"]).unwrap();
    assert_eq!(cli.hud_options(&app).monitor_id.as_deref(), Some("other"));
    assert_eq!(app.control.monitor_id.as_deref(), Some("capture"));
    app.ui.hud_monitor = None;
    let cli = Cli::try_parse_from(["deskdive", "mcp"]).unwrap();
    assert_eq!(cli.hud_options(&app).monitor_id.as_deref(), Some("capture"));
    for args in [
        &["deskdive", "--hud", "unknown", "mcp"][..],
        &["deskdive", "mcp", "--hud-monitor="],
    ] {
        assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
    }
}

#[test]
fn printed_mcp_config_keeps_the_hud_top_offset() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(BIN)
        .args(["--hud-top-offset", "72", "mcp", "--print-config"])
        .env("HOME", dir.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let command: Vec<String> =
        serde_json::from_value(config["mcp"]["servers"]["deskdive"]["command"].clone()).unwrap();
    assert_eq!(command[1..], ["mcp", "--hud-top-offset", "72"]);
}

/// The MCP client starts the server later, from its own environment. What was
/// chosen when the config was printed has to be in the command it prints.
#[cfg(target_os = "linux")]
#[test]
fn printed_mcp_config_keeps_the_chosen_session_and_refuses_to_forget() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("models.toml");
    let print = |args: &[&str]| {
        Command::new(BIN)
            .args(["mcp", "--print-config"])
            .args(args)
            .env("HOME", dir.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .output()
            .unwrap()
    };
    let command = |output: &std::process::Output| -> Vec<String> {
        let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        serde_json::from_value(config["mcp"]["servers"]["deskdive"]["command"].clone()).unwrap()
    };
    // Spelled loosely, stored plainly, and before `--config`.
    for (given, stored) in [("WL", "wayland"), ("x11", "x11")] {
        let output = print(&["--session", given]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(command(&output)[1..], ["mcp", "--session", stored]);
    }
    let output = print(&["--session", "wayland", "--config", config.to_str().unwrap()]);
    assert_eq!(
        command(&output)[1..],
        [
            "mcp",
            "--session",
            "wayland",
            "--config",
            config.to_str().unwrap()
        ]
    );
    // Without a choice there is nothing to carry.
    assert_eq!(command(&print(&[]))[1..], ["mcp"]);

    // Forgetting is an action, and printing does not perform it.
    let saved = dir.path().join(".config/deskdive/session");
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    std::fs::write(&saved, "wayland\n").unwrap();
    let output = print(&["--forget-session"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--forget-session"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(saved.exists(), "it must not forget anything either");
}

#[test]
fn usage_and_runtime_errors_have_distinct_exit_codes() {
    let usage = Command::new(BIN).arg("bench").output().unwrap();
    assert_eq!(usage.status.code(), Some(2));
    assert!(usage.stdout.is_empty());
    let failure = Command::new(BIN)
        .args(["bench", "--output", "ignored", "--config", "absent.toml"])
        .output()
        .unwrap();
    assert_eq!(failure.status.code(), Some(1));
    assert!(failure.stdout.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_microphones_are_local_and_honor_config_and_device_override() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let recorder = home.join("arecord");
    fs::write(
        &recorder,
        r#"#!/bin/sh
echo "$*" >> calls
if [ "$1" = "-L" ]; then
    printf 'usb\n  USB headset\nline\n  Line in\nprivate-dup\nprivate-dup\n'
else
    printf '\001\000'
    /usr/bin/head -c 638 /dev/zero
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&recorder, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let file = home.join("mic.toml");
    fs::write(&file, format!(
        "version=1\n[control]\nmicrophone='usb'\n[routing]\nbrain='chat'\n[providers.chat]\nkind='openai-compat'\nmodel='m'\nendpoint='http://{}/v1'\n",
        listener.local_addr().unwrap()
    )).unwrap();
    let command = |args: &[&str]| {
        let mut cmd = management(home, &["doctor", "--locale", "de"]);
        cmd.current_dir(home)
            .env("PATH", home)
            .arg("--config")
            .arg(&file)
            .args(args);
        cmd
    };
    let devices = json_result(command(&["--list-microphones"]), 0);
    assert_eq!(
        devices["microphones"][0],
        serde_json::json!({"id":"usb","name":"USB headset"})
    );
    assert_eq!(fs::read_to_string(home.join("calls")).unwrap(), "-L\n");
    for (args, id) in [
        (&["--test-microphone"][..], "usb"),
        (&["--test-microphone", "line"], "line"),
    ] {
        let test = json_result(command(args), 0);
        assert_eq!(test["device"]["id"], id);
        assert_eq!(test["sample_rate_hz"], 16000);
        assert_eq!(test["packets"], 1);
        assert_eq!(test["peak"], 1);
        assert_eq!(test["status"], "active");
        assert!(
            fs::read_to_string(home.join("calls"))
                .unwrap()
                .ends_with(&format!("-D {id}\n"))
        );
    }
    for (id, reason) in [
        ("private-missing", "not found"),
        ("private-dup", "ambiguous"),
    ] {
        let output = command(&["--test-microphone", id]).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["ok"], false);
        assert!(body["detail"].as_str().unwrap().contains(reason), "{body}");
        for stream in [output.stdout, output.stderr] {
            assert!(!String::from_utf8_lossy(&stream).contains(id));
        }
    }
    assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    assert!(!home.join("recordings").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_probes_endpoint_and_credentials_even_without_a_display() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".config/deskdive");
    std::fs::create_dir_all(&dir).unwrap();
    let env_file = dir.join("env");
    std::fs::write(&env_file, "export CUSTOM_TEST_KEY='file-sentinel'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let probe_addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0_u8; 512];
        let _ = stream.read(&mut buf);
        let _ =
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    });
    let config = dir.join("models.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[routing]
speech = "disabled"
brain = "local"
motor = "direct"
verify = "os"
[profiles.local]
adapter = "openai-compat"
model = "test-model"
api_key_env = "CUSTOM_TEST_KEY"
endpoint = "http://{}/v1/private-path"
"#,
            probe_addr
        ),
    )
    .unwrap();
    let output = Command::new(BIN)
        .args(["doctor", "--locale", "en", "--config"])
        .arg(&config)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("DESKDIVE_DOCTOR_ALL_ROUTES")
        .env_remove("CUSTOM_TEST_KEY")
        .env("DEEPSEEK_API_KEY", "shell-sentinel")
        .env_remove("GEMINI_API_KEY")
        .output()
        .unwrap();
    assert!(output.status.success());
    let report = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!report.contains('\x1b'));
    let lines: Vec<_> = report.lines().collect();
    for pair in lines.windows(2) {
        if pair[0].starts_with("[missing]") || pair[0].starts_with("[failed]") {
            assert!(
                pair[1].trim().starts_with("Fix: "),
                "no fix under {}",
                pair[0]
            );
        }
    }
    for name in ["DISPLAY", "CUSTOM_TEST_KEY present", "connected"] {
        assert!(report.contains(name), "Missing {name}");
    }
    for inactive in [
        "arecord",
        "aplay",
        "engine/dexter/.venv",
        "engine/vlx/.venv",
        "nvidia-smi",
        "GEMINI_API_KEY missing",
    ] {
        assert!(
            !report.contains(inactive),
            "Default active-route doctor should suppress inactive check {inactive}: {report}"
        );
    }
    for value in ["file-sentinel", "shell-sentinel", "private-path"] {
        assert!(!report.contains(value) && !stderr.contains(value));
    }
    server.join().unwrap();

    let all_output = Command::new(BIN)
        .args(["doctor", "--all-routes", "--config"])
        .arg(&config)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("CUSTOM_TEST_KEY")
        .env("DEEPSEEK_API_KEY", "shell-sentinel")
        .env_remove("GEMINI_API_KEY")
        .output()
        .unwrap();
    assert!(all_output.status.success());
    let all_report = String::from_utf8(all_output.stdout).unwrap();
    for name in ["arecord", "aplay"] {
        assert!(
            all_report.contains(name),
            "Missing --all-routes check {name}"
        );
    }
    for name in ["engine/dexter/.venv", "engine/vlx/.venv", "nvidia-smi"] {
        assert!(!all_report.contains(name), "HTTP-only route probed {name}");
    }
    for value in ["file-sentinel", "shell-sentinel", "private-path"] {
        assert!(!all_report.contains(value));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_checks_only_selected_local_workers_and_their_gpu() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("workers.toml");
    for (kind, role, endpoint) in [
        ("dexter", "motor", "ws://127.0.0.1:1/ws"),
        ("vlx", "verify", "http://127.0.0.1:1/v1/systemone"),
        ("systemone", "verify", "http://127.0.0.1:1/v1/systemone"),
    ] {
        for active in [false, true] {
            let route = if active {
                format!("{role}='test'")
            } else {
                String::new()
            };
            std::fs::write(
                &file,
                format!("version=1\n[routing]\n{route}\n[providers.test]\nkind='{kind}'\nendpoint='{endpoint}'\n"),
            )
            .unwrap();
            for all in [false, true] {
                let mut cmd = management(home.path(), &["doctor"]);
                cmd.current_dir(home.path())
                    .arg("--config")
                    .arg(&file)
                    .env_remove("DISPLAY")
                    .env_remove("WAYLAND_DISPLAY")
                    .env_remove("DESKDIVE_SESSION")
                    .env_remove("DESKDIVE_DOCTOR_ALL_ROUTES");
                if all {
                    cmd.arg("--all-routes");
                }
                let report = json_result(cmd, 0);
                let checks = report["checks"].as_array().unwrap();
                let has = |name: &str| checks.iter().any(|c| c["name"] == name);
                let selected = active || all;
                assert_eq!(
                    has("engine/dexter/.venv"),
                    selected && kind == "dexter",
                    "{report}"
                );
                assert_eq!(
                    has("engine/vlx/.venv"),
                    selected && kind == "vlx",
                    "{report}"
                );
                assert_eq!(
                    has("nvidia-smi"),
                    selected && kind != "systemone",
                    "{report}"
                );
            }
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn doctor_reports_a_worker_version_mismatch_before_missing_packages() {
    // Use one interpreter for both workers. At least one version must mismatch.
    // Skip zero-length Windows app execution aliases that can open the Store.
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let exe = if cfg!(windows) {
        "python.exe"
    } else {
        "python3"
    };
    let Some(python) = std::env::split_paths(&paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(exe))
        .find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.len() > 0))
    else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    // Empty environments keep the matching worker independent of site packages.
    let setup = r#"
import sys, venv
print(sys.version_info.minor)
for worker in ('dexter', 'vlx'):
    venv.create(f'engine/{worker}/.venv', with_pip=False)
"#;
    let output = Command::new(python)
        .current_dir(home.path())
        .args(["-I", "-c", setup])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let minor: u8 = std::str::from_utf8(&output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let file = home.path().join("worker.toml");
    std::fs::write(
        &file,
        r#"
version=1
[providers.d]
kind="dexter"
endpoint="ws://127.0.0.1:1/ws"
[providers.v]
kind="vlx"
endpoint="http://127.0.0.1:1/v1/systemone"
[control]
monitor_id="missing-worker-test-monitor"
"#,
    )
    .unwrap();
    let mut cmd = management(home.path(), &["doctor", "--all-routes"]);
    cmd.arg("--config")
        .arg(file)
        .current_dir(home.path())
        .env("PATH", home.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION");
    let report = json_result(cmd, 0);
    let steps = report["next_steps"].as_array().unwrap();
    for (worker, required) in [("dexter", 13), ("vlx", 12)] {
        let directory = format!("engine/{worker}/.venv");
        let result = check(&report, &directory);
        let detail = result["detail"].as_str().unwrap();
        let fix = result["fix"].as_str().unwrap();
        let mismatch = minor != required;
        assert_eq!(result["ok"], false);
        assert_eq!(detail.contains("version mismatch"), mismatch, "{detail}");
        let interpreter = if cfg!(windows) {
            format!(r"engine\{worker}\.venv\Scripts\python.exe")
        } else {
            format!("{directory}/bin/python")
        };
        let install = format!("{interpreter} -m pip install -r engine/{worker}/requirements.txt");
        let expected = match (mismatch, cfg!(windows)) {
            (false, _) => install,
            (true, true) => format!(
                r#"Move {directory} aside, then run cmd.exe /d /c "py -3.{required} -m venv {directory} && {install}""#
            ),
            (true, false) => format!(
                "Move {directory} aside, then run python3.{required} -m venv {directory} && {install}"
            ),
        };
        assert_eq!(fix, expected);
        assert!(steps.contains(&result["fix"]));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn localized_doctor_uses_the_hud_locale_and_preserves_english_json() {
    use deskdive::i18n::{I18nCatalog, Locale, MsgKey::*};
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("offline.toml");
    let run = |args: &[&str]| {
        let output = Command::new(BIN)
            .args(["doctor", "--config"])
            .arg(&file)
            .args(args)
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("PATH", home.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .env_remove("DESKDIVE_DOCTOR_ALL_ROUTES")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    for locale in [Locale::ZhCn, Locale::Ru, Locale::De] {
        std::fs::write(
            &file,
            format!("version=1\n[routing]\n[ui]\nlocale='{}'\n", locale.tag()),
        )
        .unwrap();
        let catalog = I18nCatalog::new(locale);
        let human = run(&[]);
        for key in [
            DoctorTitle,
            DoctorCheckDisplay,
            DoctorCheckRecording,
            DoctorDetailMissing,
            DoctorStatusOk,
            DoctorStatusMissing,
        ] {
            assert!(human.contains(catalog.text(key)), "{human}");
        }
        assert!(run(&["--auth"]).contains(catalog.text(DoctorCheckRealtimeAuth)));

        let json = run(&["--json"]);
        assert_eq!(json, run(&["--locale", "en", "--json"]));
        let report: serde_json::Value = serde_json::from_str(&json).unwrap();
        let display = check(&report, "DISPLAY");
        assert_eq!(display["ok"], false);
        let fix = display["fix"].as_str().unwrap();
        assert!(matches!(
            fix,
            "DISPLAY=:0 deskdive doctor --session x11"
                | "deskdive run --headless --text-only"
                | "xvfb-run -a deskdive doctor"
        ));
        assert!(human.contains(&catalog.text(DoctorFixPrefix).replace("{fix}", fix)));
        let recording = check(&report, "Screen recording");
        assert_eq!(recording["ok"], true);
        assert!(recording["fix"].is_null());
        assert!(!recording["detail"].as_str().unwrap().is_empty());
        assert_eq!(recording.as_object().unwrap().len(), 4);
        let auth = run(&["--auth", "--json"]);
        assert_eq!(auth, run(&["--locale", "en", "--auth", "--json"]));
        let auth: serde_json::Value = serde_json::from_str(&auth).unwrap();
        assert_eq!(auth["status"], "issues");
        assert_eq!(
            auth["checks"],
            serde_json::json!([{
                "name":"realtime_auth", "detail":"No realtime route selected",
                "ok":false, "fix":"Select a realtime provider"
            }])
        );
        assert_eq!(
            auth["next_steps"],
            serde_json::json!(["Select a realtime provider"])
        );
    }

    std::fs::write(
        &file,
        "version=1\n[routing]\nmotor='hand'\n[providers.hand]\nkind='dexter'\nendpoint='ws://127.0.0.1:1/ws'\n[ui]\nlocale='zh-CN'\n",
    )
    .unwrap();
    let human = run(&[]);
    assert!(
        human.contains("engine/dexter/.venv 不可用 (Python 3.13)"),
        "{human}"
    );
    assert!(human.contains("nvidia-smi 不可用 (CUDA)"), "{human}");
    let json = run(&["--json"]);
    assert_eq!(json, run(&["--locale", "en", "--json"]));
    let report = serde_json::from_str(&json).unwrap();
    assert_eq!(
        check(&report, "engine/dexter/.venv")["detail"],
        "(optional Python 3.13 worker)"
    );
    assert_eq!(check(&report, "nvidia-smi")["detail"], "CUDA workers");
}

#[cfg(target_os = "linux")]
#[test]
fn json_doctor_keeps_machine_output_clean_and_suggests_single_line_fixes() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("offline.toml");
    std::fs::write(
        &file,
        "[routing]\nspeech='disabled'\nbrain='disabled'\nmotor='direct'\nverify='os'\n",
    )
    .unwrap();
    let output = Command::new(BIN)
        .args(["doctor", "--json", "--config"])
        .arg(file)
        .env("HOME", home.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env("DEEPSEEK_API_KEY", "private-sentinel")
        .env_remove("GEMINI_API_KEY")
        .env("RUST_LOG", "trace")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("private-sentinel"));
        assert!(!stream.contains(&0x1b));
    }
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "issues");
    let checks = result["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "DISPLAY" && c["ok"] == false)
    );
    assert!(
        !checks.iter().any(|c| c["name"] == "DEEPSEEK_API_KEY"),
        "Default active-route doctor must not report unbound DEEPSEEK_API_KEY: {checks:?}"
    );
    let suggestions = result["next_steps"].as_array().unwrap();
    for check in checks {
        assert!(check["name"].is_string() && check["detail"].is_string());
        if check["ok"].as_bool().unwrap() {
            assert!(check["fix"].is_null());
        } else {
            let fix = check["fix"].as_str().unwrap();
            assert!(!fix.is_empty() && !fix.contains(['\n', '\r']));
            assert!(!fix.contains("-listen tcp"));
            assert!(suggestions.contains(&check["fix"]));
        }
    }
}

#[test]
fn json_self_check_failure_emits_structured_error_json_and_unavailable_status() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("missing-monitor.toml");
    std::fs::write(
        &cfg,
        "version = 1\n[routing]\n[control]\nmonitor_id = \"deskdive-missing-monitor\"\n",
    )
    .unwrap();
    let output = Command::new(BIN)
        .args(["--json", "--config"])
        .arg(&cfg)
        .arg("self-check")
        .env("HOME", home.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "error: unavailable"
    );
    assert!(!output.stdout.contains(&0x1b));
    assert_eq!(output.stdout.iter().filter(|b| **b == b'\n').count(), 1);
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "unavailable");
    let detail = body["detail"].as_str().unwrap();
    assert!(!detail.is_empty());
}

/// A doctor run in a throwaway home with the given display environment.
#[cfg(target_os = "linux")]
fn doctor_with(home: &std::path::Path, env: &[(&str, &str)], extra: &[&str]) -> serde_json::Value {
    let file = home.join("offline.toml");
    std::fs::write(
        &file,
        "[routing]\nspeech='disabled'\nbrain='disabled'\nmotor='direct'\nverify='os'\n",
    )
    .unwrap();
    let mut command = Command::new(BIN);
    command
        .args(["doctor", "--json", "--config"])
        .arg(file)
        .args(extra)
        .env("HOME", home)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("XDG_CURRENT_DESKTOP")
        .env_remove("XDG_DATA_HOME")
        .env("XDG_DATA_DIRS", home.join("data-dirs"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("DESKTOP_SESSION")
        .env_remove("KDE_FULL_SESSION")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("SWAYSOCK")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("GEMINI_API_KEY")
        .env_remove("DEEPSEEK_API_KEY");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!("{e}: {}", String::from_utf8_lossy(&output.stderr));
    })
}

#[cfg(any(target_os = "linux", windows))]
fn check<'a>(report: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no {name} check in {report}"))
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_reports_the_configured_missing_monitor() {
    let Some((_display, mut command)) = isolated_display() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("monitor.toml");
    std::fs::write(
        &path,
        "version=1\n[routing]\n[control]\nmonitor_id='missing-screen'\n",
    )
    .unwrap();
    let output = command
        .args(["doctor", "--json", "--config"])
        .arg(path)
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let desktop = check(&report, "Desktop");
    assert_eq!(desktop["ok"], false);
    assert!(
        desktop["detail"]
            .as_str()
            .unwrap()
            .contains("monitor missing-screen")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_explains_a_display_that_is_set_but_dead() {
    let home = tempfile::tempdir().unwrap();
    let report = doctor_with(
        home.path(),
        &[("WAYLAND_DISPLAY", "/nonexistent/wayland-9")],
        &[],
    );
    let session = check(&report, "Display session");
    assert_eq!(session["ok"], false);
    let detail = session["detail"].as_str().unwrap();
    assert!(
        detail.contains("WAYLAND_DISPLAY=/nonexistent/wayland-9"),
        "{detail}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_mistyped_session_override_is_reported_not_ignored_and_never_hangs() {
    let home = tempfile::tempdir().unwrap();
    let report = doctor_with(home.path(), &[("DESKDIVE_SESSION", "mir")], &[]);
    let session = check(&report, "Display session");
    assert_eq!(session["ok"], false);
    assert!(session["detail"].as_str().unwrap().contains("'mir'"));
    assert!(session["fix"].as_str().unwrap().contains("--session"));

    // Without a terminal the CLI must fail with instructions rather than prompt.
    let output = Command::new(BIN)
        .args(["run", "--text-only"])
        .env("HOME", home.path())
        .env("DESKDIVE_SESSION", "mir")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("'mir'") && stderr.contains("--session wayland"),
        "{stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_session_flag_overrides_detection_and_forgetting_removes_the_saved_choice() {
    let home = tempfile::tempdir().unwrap();
    let saved = home.path().join(".config/deskdive/session");
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    std::fs::write(&saved, "wayland\n").unwrap();

    // Forcing X11 with no X server reports X11 problems, not Wayland ones.
    let report = doctor_with(home.path(), &[], &["--session", "x11", "--forget-session"]);
    assert!(
        !saved.exists(),
        "--forget-session must delete the saved choice"
    );
    let session = check(&report, "Display session");
    assert!(
        session["detail"]
            .as_str()
            .unwrap()
            .starts_with("X11, chosen with --session")
    );
}

/// A Wayland socket that accepts connections, so detection sees a compositor.
#[cfg(target_os = "linux")]
struct FakeWayland {
    dir: tempfile::TempDir,
    _listener: std::os::unix::net::UnixListener,
}

#[cfg(target_os = "linux")]
fn fake_wayland() -> FakeWayland {
    let dir = tempfile::tempdir().unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.path().join("wayland-test")).unwrap();
    FakeWayland {
        dir,
        _listener: listener,
    }
}

/// Hyprland, GNOME and KDE all export `DISPLAY` for XWayland beside their own socket.
#[cfg(target_os = "linux")]
fn doctor_on_wayland_with_xwayland(extra: &[&str]) -> Option<serde_json::Value> {
    let (display, _) = isolated_display()?;
    let home = tempfile::tempdir().unwrap();
    let wayland = fake_wayland();
    let runtime = wayland.dir.path().to_str().unwrap().to_string();
    let xwayland = format!(":{}", display.number);
    // Nothing on PATH, so `grim` is absent and the result does not depend on
    // whether the machine running the tests has it (or a compositor to talk to).
    let no_tools = tempfile::tempdir().unwrap();
    let path = no_tools.path().to_str().unwrap().to_string();
    Some(doctor_with(
        home.path(),
        &[
            ("PATH", &path),
            ("XDG_RUNTIME_DIR", &runtime),
            ("WAYLAND_DISPLAY", "wayland-test"),
            ("XDG_SESSION_TYPE", "wayland"),
            ("DISPLAY", &xwayland),
            ("XAUTHORITY", display.authority.path().to_str().unwrap()),
        ],
        extra,
    ))
}

#[cfg(target_os = "linux")]
#[test]
fn a_wayland_desktop_with_xwayland_is_reported_as_wayland_but_still_driven_through_x11() {
    let Some(report) = doctor_on_wayland_with_xwayland(&[]) else {
        return;
    };
    let session = check(&report, "Display session");
    assert_eq!(session["ok"], true);
    assert!(
        session["detail"]
            .as_str()
            .unwrap()
            .starts_with("Wayland, detected")
    );
    // The behavior before sessions were detected: XWayland is the backend,
    // with or without the wayland feature.
    let control = check(&report, "Display control");
    assert_eq!(control["ok"], true);
    assert!(control["detail"].as_str().unwrap().contains("XWayland"));
    assert_eq!(
        check(&report, "Input injection")["detail"],
        "available for XWayland windows only"
    );
    assert_eq!(check(&report, "DISPLAY")["ok"], true);
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] != "Wayland capture")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn choosing_wayland_selects_the_native_path_even_beside_xwayland() {
    let Some(report) = doctor_on_wayland_with_xwayland(&["--session", "wayland"]) else {
        return;
    };
    let session = check(&report, "Display session");
    assert!(
        session["detail"]
            .as_str()
            .unwrap()
            .starts_with("Wayland, chosen with --session")
    );
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] != "Display control" && c["name"] != "DISPLAY")
    );
    if cfg!(feature = "wayland") {
        // The native path was taken, and it says what is missing.
        let capture = check(&report, "Wayland capture");
        assert_eq!(capture["ok"], false);
        assert!(capture["detail"].as_str().unwrap().contains("grim"));
    } else {
        let support = check(&report, "Wayland support");
        assert_eq!(support["ok"], false);
        assert!(
            support["detail"]
                .as_str()
                .unwrap()
                .contains("--features wayland")
        );
    }
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
#[tokio::test]
async fn wayland_doctor_only_reads_remote_desktop_device_types() {
    use futures::StreamExt;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    let mut daemon = match Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        child => child.unwrap(),
    };
    let mut address = String::new();
    BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut address)
        .await
        .unwrap();
    let bus = zbus::connection::Builder::address(address.trim())
        .name("org.freedesktop.portal.Desktop")
        .build()
        .await
        .unwrap();
    let mut messages = zbus::MessageStream::from(&bus);
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("offline.toml");
    std::fs::write(&file, "version=1\n[routing]\n[ui]\nlocale='zh-CN'\n").unwrap();
    // Make ScreenCast look installed so an accidental session request reaches the bus.
    let inspect = home.path().join("gst-inspect-1.0");
    std::fs::write(&inspect, "#!/bin/sh\necho keepalive-time\n").unwrap();
    std::fs::set_permissions(inspect, std::fs::Permissions::from_mode(0o700)).unwrap();

    for (desktop, json, error) in [
        ("GNOME", true, None),
        ("GNOME", false, None),
        (
            "GNOME",
            true,
            Some("org.freedesktop.DBus.Error.UnknownProperty"),
        ),
        ("KDE", true, Some("org.freedesktop.DBus.Error.AccessDenied")),
    ] {
        let mut cmd = Command::new(BIN);
        cmd.env_clear()
            .env("HOME", home.path())
            .env("PATH", home.path())
            .env("XDG_RUNTIME_DIR", home.path())
            .env("XDG_CURRENT_DESKTOP", desktop)
            .env("DBUS_SESSION_BUS_ADDRESS", address.trim())
            .args(["doctor", "--session", "wayland", "--config"])
            .arg(&file)
            .kill_on_drop(true);
        if json {
            cmd.arg("--json");
        }
        let mut output = std::pin::pin!(cmd.output());
        let mut reads = 0;
        let result = loop {
            tokio::select! {
                result = &mut output => break result.unwrap(),
                msg = messages.next() => {
                    let msg = msg.unwrap().unwrap();
                    let header = msg.header();
                    if header.message_type() != zbus::message::Type::MethodCall {
                        continue;
                    }
                    assert_eq!(header.path().unwrap().as_str(), "/org/freedesktop/portal/desktop");
                    assert_eq!(header.member().unwrap().as_str(), "Get");
                    assert_eq!(header.interface().unwrap().as_str(), "org.freedesktop.DBus.Properties");
                    let body = msg.body();
                    let property: (&str, &str) = body.deserialize().unwrap();
                    assert_eq!(property, ("org.freedesktop.portal.RemoteDesktop", "AvailableDeviceTypes"));
                    reads += 1;
                    if let Some(error) = error {
                        bus.reply_error(&header, error, &"private-bus-error").await.unwrap();
                    } else {
                        bus.reply(&header, &zbus::Variant::U32(3)).await.unwrap();
                    }
                }
            }
        };
        assert!(result.status.success(), "{result:?}");
        assert_eq!(reads, 1);
        if json {
            let report = serde_json::from_slice(&result.stdout).unwrap();
            let devices = check(&report, "Remote desktop devices");
            if error.is_some() {
                assert_eq!(devices["ok"], false);
                assert_eq!(devices["detail"], "unavailable");
                assert!(!report.to_string().contains("private-bus-error"));
            } else {
                assert_eq!(devices["ok"], true);
                assert_eq!(
                    devices["detail"],
                    "advertised devices: KEYBOARD, POINTER (passive query only)"
                );
            }
            assert_eq!(check(&report, "Input injection")["ok"], false);
        } else {
            let human = String::from_utf8(result.stdout).unwrap();
            assert!(
                human.contains("远程桌面设备查询 报告的设备类型 KEYBOARD, POINTER（仅只读查询）"),
                "{human}"
            );
        }
    }
    daemon.kill().await.unwrap();
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
#[test]
fn kde_wayland_doctor_asks_for_spectacle_instead_of_grim() {
    let home = tempfile::tempdir().unwrap();
    let wayland = fake_wayland();
    let runtime = wayland.dir.path().to_str().unwrap().to_string();
    let no_tools = tempfile::tempdir().unwrap();
    let path = no_tools.path().to_str().unwrap().to_string();
    let report = doctor_with(
        home.path(),
        &[
            ("PATH", &path),
            ("XDG_RUNTIME_DIR", &runtime),
            ("WAYLAND_DISPLAY", "wayland-test"),
            ("XDG_SESSION_TYPE", "wayland"),
            ("XDG_CURRENT_DESKTOP", "KDE"),
        ],
        &["--session", "wayland"],
    );
    let capture = check(&report, "Wayland capture");
    assert_eq!(capture["ok"], false);
    let detail = capture["detail"].as_str().unwrap();
    assert!(
        detail.contains("spectacle") && !detail.contains("grim"),
        "{detail}"
    );
    let entry = check(&report, "KWin desktop entry");
    assert_eq!(entry["ok"], false);
    assert_eq!(entry["fix"], "deskdive register");
    // Diagnostics are read-only and never create or update the desktop entry.
    assert!(
        !home
            .path()
            .join(".local/share/applications/deskdive.desktop")
            .exists()
    );
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
#[test]
fn register_command_writes_merges_and_requires_overwrite() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let kbuild = bin.path().join("kbuildsycoca6");
    std::fs::write(&kbuild, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&kbuild, std::fs::Permissions::from_mode(0o755)).unwrap();
    let data = home.path().join("data");
    let run = |args: &[&str]| {
        Command::new(BIN)
            .args(args)
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", &data)
            .env("PATH", bin.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .output()
            .unwrap()
    };
    let entry = data.join("applications/deskdive.desktop");
    let exe = std::fs::canonicalize(BIN).unwrap();
    let quoted = format!("\"{}\"", exe.display());

    let first = run(&["register"]);
    assert!(first.status.success(), "{first:?}");
    let content = std::fs::read_to_string(&entry).unwrap();
    assert!(content.contains("Type=Application\n"), "{content}");
    assert!(content.contains("Name=DeskDive\n"), "{content}");
    assert!(content.contains("NoDisplay=true\n"), "{content}");
    assert!(content.contains(&format!("Exec={quoted}\n")), "{content}");
    assert!(
        content.contains("X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n"),
        "{content}"
    );

    // Existing entries are protected unless the user explicitly overwrites them.
    let refused = run(&["register"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--overwrite"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&entry).unwrap(), content);

    // Updating preserves user keys, a matching Exec and other KDE interfaces.
    let existing = format!(
        "[Desktop Entry]\nType=Application\nName=Custom DeskDive\nIcon=custom\nExec={quoted} --profile work\nX-KDE-DBUS-Restricted-Interfaces=org.kde.kwin.Screenshot\nX-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n"
    );
    std::fs::write(&entry, &existing).unwrap();
    let updated = run(&["register", "--overwrite"]);
    assert!(updated.status.success(), "{updated:?}");
    let content = std::fs::read_to_string(&entry).unwrap();
    assert!(content.contains("Name=Custom DeskDive\n"), "{content}");
    assert!(content.contains("Icon=custom\n"), "{content}");
    assert!(
        content.contains(&format!("Exec={quoted} --profile work\n")),
        "{content}"
    );
    assert!(
        content.contains(
            "X-KDE-DBUS-Restricted-Interfaces=org.kde.kwin.Screenshot,org.kde.KWin.ScreenShot2\n"
        ),
        "{content}"
    );
    assert!(
        content.contains("X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n"),
        "{content}"
    );
}

/// Runs `deskdive <args>` on a real pseudo-terminal, so stdin and stderr are
/// terminals. None when `script` (util-linux) is not installed.
#[cfg(target_os = "linux")]
fn on_a_terminal(args: &str, env: &[(&str, &str)]) -> Option<String> {
    use std::process::Stdio;
    let mut command = Command::new("script");
    command
        .args(["-qefc", &format!("'{BIN}' {args}"), "/dev/null"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("XDG_SESSION_TYPE");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = match command.output() {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => panic!("{e}"),
    };
    Some(format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
}

/// Before sessions were detected, `mcp` and `run --headless` started on any
/// desktop where `DISPLAY` was unset, Wayland-only ones included, and offered
/// their tools without desktop actions. A build that cannot drive the desktop
/// must not turn that into a startup failure.
#[cfg(all(target_os = "linux", not(feature = "wayland")))]
#[test]
fn mcp_still_starts_on_a_wayland_only_desktop_in_a_build_without_wayland() {
    use std::{io::Write, process::Stdio};
    let wayland = fake_wayland();
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(BIN)
        .arg("mcp")
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", wayland.dir.path())
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
"#,
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    // The reason is on stderr, where a person can find it.
    assert!(stderr.contains("--features wayland"), "{stderr}");
    let frames: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert!(!frames[1]["result"]["tools"].as_array().unwrap().is_empty());
}

/// Starts `command` as an MCP server, sends `requests` and returns what came back.
#[cfg(target_os = "linux")]
fn mcp_output(mut command: Command, requests: &str) -> std::process::Output {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        process::Stdio,
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(requests.as_bytes()).unwrap();
    // EOF cancels pending tools. Keep the input open until every request with
    // an ID has a reply, while wait_with_output drains the diagnostics.
    let expected = requests
        .lines()
        .filter(|line| line.contains(r#""id""#))
        .count();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let stdout = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        for _ in 0..expected {
            if reader.read_until(b'\n', &mut bytes).unwrap() == 0 {
                break;
            }
        }
        drop(input);
        reader.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let mut output = child.wait_with_output().unwrap();
    output.stdout = stdout.join().unwrap();
    output
}

#[cfg(target_os = "linux")]
fn serve_mcp(
    command: Command,
    requests: &str,
) -> (std::process::ExitStatus, String, Vec<serde_json::Value>) {
    let output = mcp_output(command, requests);
    let frames = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (
        output.status,
        String::from_utf8(output.stderr).unwrap(),
        frames,
    )
}

#[cfg(target_os = "linux")]
const LIST_TOOLS: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
"#;

#[cfg(target_os = "linux")]
#[test]
fn verbose_logging_cannot_enable_dev_trace_or_change_mcp_stdout() {
    let run = |level| {
        let home = tempfile::tempdir().unwrap();
        let mut command = Command::new(BIN);
        command
            .args(["mcp", "--headless"])
            .env("HOME", home.path())
            .env("RUST_LOG", level)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION");
        let output = mcp_output(command, LIST_TOOLS);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            output.status.success() && !stderr.contains("[dev]"),
            "{stderr}"
        );
        output.stdout
    };
    let normal = run("warn");
    let frames: Vec<_> = serde_json::Deserializer::from_slice(&normal)
        .into_iter::<serde_json::Value>()
        .map(Result::unwrap)
        .collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["result"]["serverInfo"]["name"], "deskdive");
    assert!(frames[1]["result"]["tools"].is_array());
    assert_eq!(normal, run("trace"));
}

/// `DISPLAY` unset and a `WAYLAND_DISPLAY` that nothing answers on, as in a shell
/// outside the graphical session. Before sessions were detected this started.
#[cfg(target_os = "linux")]
#[test]
fn mcp_still_starts_when_the_only_display_is_dead() {
    let runtime = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(BIN);
    command
        .arg("mcp")
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("WAYLAND_DISPLAY", "wayland-gone")
        .env_remove("DISPLAY")
        .env_remove("DESKDIVE_SESSION");
    let (status, stderr, frames) = serve_mcp(command, LIST_TOOLS);
    assert!(status.success(), "{stderr}");
    assert!(stderr.contains("wayland-gone"), "{stderr}");
    assert!(!frames[1]["result"]["tools"].as_array().unwrap().is_empty());
}

/// Without its capture helper a live compositor cannot be captured. That is a
/// reason to start without a desktop (as before there was a Wayland path),
/// unless the user named Wayland, in which case they should hear it failed.
#[cfg(target_os = "linux")]
#[test]
fn a_wayland_backend_that_cannot_start_only_stops_mcp_when_it_was_asked_for() {
    let wayland = fake_wayland();
    let home = tempfile::tempdir().unwrap();
    let empty_path = tempfile::tempdir().unwrap();
    let command = |extra: &[&str]| {
        let mut command = Command::new(BIN);
        command
            .arg("mcp")
            .args(extra)
            .env("HOME", home.path())
            .env("PATH", empty_path.path())
            .env("XDG_RUNTIME_DIR", wayland.dir.path())
            .env("WAYLAND_DISPLAY", "wayland-test")
            .env("XDG_SESSION_TYPE", "wayland")
            .env_remove("DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .env_remove("XDG_CURRENT_DESKTOP")
            .env_remove("XDG_DATA_HOME")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("DESKTOP_SESSION")
            .env_remove("KDE_FULL_SESSION")
            .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
            .env_remove("SWAYSOCK")
            .env_remove("WAYLAND_SOCKET");
        command
    };
    // Detected: carries on with conversation and tool discovery.
    let (status, stderr, frames) = serve_mcp(command(&[]), LIST_TOOLS);
    assert!(status.success(), "{stderr}");
    assert!(
        stderr.contains("Desktop actions are unavailable"),
        "{stderr}"
    );
    assert!(!frames[1]["result"]["tools"].as_array().unwrap().is_empty());
    // Named: fails, and says why. A build without Wayland and one without
    // its capture helper have different reasons.
    let (status, stderr, frames) = serve_mcp(command(&["--session", "wayland"]), LIST_TOOLS);
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(frames.is_empty());
    let reason = if cfg!(feature = "wayland") {
        "grim"
    } else {
        "--features wayland"
    };
    assert!(stderr.contains(reason), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn ambiguous_session_reports_the_selected_x11_backend_and_drives_it() {
    let wayland = fake_wayland();
    let home = tempfile::tempdir().unwrap();
    let Some((display, mut bin)) = isolated_display() else {
        return;
    };
    bin.args(["mcp", "--log", "off"])
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", wayland.dir.path())
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "x11")
        .env("DISPLAY", format!(":{}", display.number))
        .env_remove("DESKDIVE_SESSION");
    let (status, stderr, frames) = serve_mcp(
        bin,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"max_size":[80,48]}}}
"#,
    );
    assert!(status.success(), "{stderr}");
    assert!(stderr.contains("Using X11 display backend."), "{stderr}");
    assert!(stderr.contains("--session"), "{stderr}");
    assert_eq!(frames.len(), 2, "{stderr}");
    assert!(frames[1]["result"].get("structuredContent").is_none());
    let obs: serde_json::Value =
        serde_json::from_str(frames[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(obs["width"], 80);
}

/// Like [`on_a_terminal`], answering whatever is asked with `input`. Also
/// returns the exit code.
#[cfg(target_os = "linux")]
fn on_a_terminal_answering(
    args: &str,
    env: &[(&str, &str)],
    input: &str,
) -> Option<(Option<i32>, String)> {
    use std::{io::Write, process::Stdio};
    let mut command = Command::new("script");
    command
        .args(["-qefc", &format!("'{BIN}' {args}"), "/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("XDG_SESSION_TYPE");
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => panic!("{e}"),
    };
    // Dropping stdin ends the input, so a command that keeps reading stops.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    // Some sandboxes have no pseudo-terminals at all.
    if String::from_utf8_lossy(&output.stderr).contains("failed to create pseudo-terminal") {
        return None;
    }
    Some((
        output.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    ))
}

/// A typo is the user's to fix. Asking which server they meant would hide it,
/// and at a terminal it used to do exactly that.
#[cfg(target_os = "linux")]
#[test]
fn a_mistyped_session_is_an_error_on_a_terminal_too() {
    assert!(!BIN.contains('\''));
    let home = tempfile::tempdir().unwrap();
    let env = [
        ("HOME", home.path().to_str().unwrap()),
        ("DESKDIVE_SESSION", "mir"),
    ];
    let Some((code, output)) = on_a_terminal_answering("run --text-only", &env, "1\n\n") else {
        eprintln!("Skipping the terminal check because `script` is unavailable.");
        return;
    };
    assert_eq!(code, Some(1), "{output}");
    assert!(!output.contains("Which one are you using?"), "{output}");
    assert!(
        output.contains("'mir'") && output.contains("--session"),
        "{output}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn interactive_run_and_mcp_resolve_an_ambiguous_session_without_prompting() {
    assert!(!BIN.contains('\''));
    let home = tempfile::tempdir().unwrap();
    let wayland = fake_wayland();
    let Some((display, _)) = isolated_display() else {
        return;
    };
    let runtime = wayland.dir.path().to_str().unwrap().to_string();
    let xserver = format!(":{}", display.number);
    let env = [
        ("HOME", home.path().to_str().unwrap()),
        ("XDG_RUNTIME_DIR", runtime.as_str()),
        ("WAYLAND_DISPLAY", "wayland-test"),
        ("XDG_SESSION_TYPE", "x11"),
        ("DISPLAY", xserver.as_str()),
        ("XAUTHORITY", display.authority.path().to_str().unwrap()),
    ];
    for command in [
        "run --text-only",
        "run --headless --text-only",
        "mcp --log error",
    ] {
        let Some(output) = on_a_terminal(command, &env) else {
            eprintln!("Skipping the terminal check because `script` is unavailable.");
            return;
        };
        assert!(!output.contains("Which one are you using?"), "{output}");
        assert!(output.contains("Using X11 display backend."), "{output}");
        assert!(output.contains("--session"), "{output}");
        assert!(!home.path().join(".config/deskdive/session").exists());
    }
}

#[cfg(target_os = "linux")]
struct Display {
    server: std::process::Child,
    number: u16,
    authority: tempfile::NamedTempFile,
    home: tempfile::TempDir,
    cookie: uuid::Uuid,
}

/// Xvfb writes its pid into the lock file of the display number it owns.
#[cfg(target_os = "linux")]
fn lock_owner(number: u16) -> Option<u32> {
    std::fs::read_to_string(format!("/tmp/.X{number}-lock"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(target_os = "linux")]
impl Display {
    fn connect(&self) -> x11rb::rust_connection::RustConnection {
        use x11rb::rust_connection::{DefaultStream, RustConnection};
        let socket =
            std::os::unix::net::UnixStream::connect(format!("/tmp/.X11-unix/X{}", self.number))
                .unwrap();
        let (stream, _) = DefaultStream::from_unix_stream(socket).unwrap();
        RustConnection::connect_to_stream_with_auth_info(
            stream,
            0,
            b"MIT-MAGIC-COOKIE-1".to_vec(),
            self.cookie.as_bytes().to_vec(),
        )
        .unwrap()
    }

    /// False while another server holds the number, as when this one lost a race.
    fn owns_number(&self) -> bool {
        lock_owner(self.number) == Some(self.server.id())
    }
}

#[cfg(target_os = "linux")]
impl Drop for Display {
    fn drop(&mut self) {
        use std::{process::Stdio, time::Duration};
        let mut exited = self.server.try_wait().ok().flatten().is_some();
        if !exited {
            // Ask first: on SIGTERM Xvfb removes its own lock file and socket.
            // `Child::kill` is SIGKILL, which leaves both behind. Only signal a
            // child that has not been reaped, so a recycled pid is never hit.
            let asked = Command::new("kill")
                .args(["-TERM", &self.server.id().to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            for _ in 0..100 {
                exited = self.server.try_wait().ok().flatten().is_some();
                if exited || !asked {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if !exited {
            let _ = self.server.kill();
            let _ = self.server.wait();
        }
        // After SIGKILL (or a server that died on its own) clean up what it left
        // behind, but only when the lock names this server: after losing a race
        // the files belong to the winner.
        if self.owns_number() {
            let _ = std::fs::remove_file(format!("/tmp/.X{}-lock", self.number));
            let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{}", self.number));
        }
    }
}

/// Display numbers below this belong to real desktops: the login manager's X
/// server, and the XWayland that Wayland compositors start on :0 or :1. Test
/// servers must never be given a number a person could be using. `xvfb-run -a`
/// counts down from :99, so this range stays clear of it too.
#[cfg(target_os = "linux")]
const PRIVATE_DISPLAYS: std::ops::RangeInclusive<u16> = 50..=98;

#[cfg(target_os = "linux")]
fn isolated_display() -> Option<(Display, Command)> {
    use std::{
        io::Read, os::unix::net::UnixStream, path::Path, process::Stdio, sync::Mutex,
        time::Duration,
    };
    // Tests run in parallel threads. Serialize claiming a number so two of
    // them cannot race for the same one.
    static CLAIM: Mutex<()> = Mutex::new(());
    let _claim = CLAIM.lock().unwrap_or_else(|e| e.into_inner());

    // Never `Xvfb -displayfd`: it picks the first free number, and on a Wayland
    // desktop that can be :1. Xvfb then replaces the compositor's XWayland
    // socket, and every new X11 app fails to start until the next login.
    for number in PRIVATE_DISPLAYS.rev() {
        let socket = format!("/tmp/.X11-unix/X{number}");
        if Path::new(&format!("/tmp/.X{number}-lock")).exists() || Path::new(&socket).exists() {
            continue;
        }
        let home = tempfile::tempdir().unwrap();
        let authority = tempfile::NamedTempFile::new_in(home.path()).unwrap();
        let cookie = uuid::Uuid::new_v4();
        // Xauthority FamilyWild, empty address and display, one private cookie.
        let header = b"\xff\xff\0\0\0\0\0\x12MIT-MAGIC-COOKIE-1\0\x10";
        std::fs::write(
            authority.path(),
            [header.as_slice(), cookie.as_bytes()].concat(),
        )
        .unwrap();
        let server = Command::new("Xvfb")
            .env("HOME", home.path())
            .env_remove("DISPLAY")
            .env_remove("XAUTHORITY")
            .arg("-auth")
            .arg(authority.path())
            .args([
                &format!(":{number}")[..],
                "-nolisten",
                "tcp",
                // Keep the display alive between the readiness probe and the
                // first X client, and retain window atoms after that client exits.
                "-noreset",
                "-screen",
                "0",
                "800x480x24",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn();
        if matches!(&server, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            eprintln!("Skipping the isolated X11 check because Xvfb is unavailable.");
            return None;
        }
        let mut display = Display {
            server: server.unwrap(),
            home,
            number,
            authority,
            cookie,
        };
        for _ in 0..400 {
            if display.owns_number() && UnixStream::connect(&socket).is_ok() {
                let mut command = Command::new(BIN);
                // The outer desktop may be Wayland, and it would win detection over
                // this X server. These tests are about X11, so say so.
                command
                    .env("DESKDIVE_SESSION", "x11")
                    .env("HOME", display.home.path())
                    .env_remove("XDG_CONFIG_HOME")
                    .env("XAUTHORITY", display.authority.path())
                    .env_remove("WAYLAND_DISPLAY")
                    .env("DISPLAY", format!(":{number}"));
                return Some((display, command));
            }
            if let Some(status) = display.server.try_wait().unwrap() {
                let mut why = String::new();
                if let Some(mut stderr) = display.server.stderr.take() {
                    let _ = stderr.read_to_string(&mut why);
                }
                // Another process (or a brief child holding the abstract X11 socket)
                // claimed the number between our check and the spawn. Try the next one.
                if lock_owner(number).is_some_and(|pid| pid != display.server.id())
                    || why.contains("server already running")
                {
                    break;
                }
                panic!("Xvfb :{number} exited with {status} before it was ready: {why}");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if display.server.try_wait().unwrap().is_none() {
            panic!("Xvfb :{number} did not accept connections within 10 seconds");
        }
    }
    panic!("no free private X display number in {PRIVATE_DISPLAYS:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_displays_use_the_private_range_and_never_touch_anothers_files() {
    use std::{os::unix::net::UnixStream, path::Path, process::Stdio};
    let Some((winner, _)) = isolated_display() else {
        return;
    };
    let number = winner.number;
    assert!(PRIVATE_DISPLAYS.contains(&number), "{number}");
    assert!(winner.owns_number());
    let _authorized = winner.connect();
    let socket = UnixStream::connect(format!("/tmp/.X11-unix/X{number}")).unwrap();
    let (stream, _) = x11rb::rust_connection::DefaultStream::from_unix_stream(socket).unwrap();
    assert!(x11rb::rust_connection::RustConnection::connect_to_stream(stream, 0).is_err());

    // A second server for the same number refuses to start, like the loser of
    // a real race. Dropping it must leave the winner's files and server alone.
    let loser = Command::new("Xvfb")
        .env_remove("DISPLAY")
        .env_remove("XAUTHORITY")
        .arg("-auth")
        .arg(winner.authority.path())
        .args([&format!(":{number}")[..], "-nolisten", "tcp"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut loser = Display {
        server: loser,
        home: tempfile::tempdir().unwrap(),
        number,
        authority: tempfile::NamedTempFile::new().unwrap(),
        cookie: uuid::Uuid::new_v4(),
    };
    assert!(!loser.server.wait().unwrap().success());
    assert!(!loser.owns_number());
    drop(loser);
    assert!(Path::new(&format!("/tmp/.X{number}-lock")).exists());
    assert!(UnixStream::connect(format!("/tmp/.X11-unix/X{number}")).is_ok());

    // Dropping the owner releases the number. Tests run in parallel, so a
    // sibling may claim the same number the instant it is free; compare owners
    // instead of asserting that the files are gone.
    let owner = winner.server.id();
    drop(winner);
    assert_ne!(lock_owner(number), Some(owner));
}

#[cfg(target_os = "linux")]
#[test]
fn files_left_by_a_killed_server_are_removed_when_its_display_is_dropped() {
    let Some((mut display, _)) = isolated_display() else {
        return;
    };
    let (number, owner) = (display.number, display.server.id());
    // SIGKILL gives the server no chance to clean up after itself.
    display.server.kill().unwrap();
    display.server.wait().unwrap();
    assert_eq!(lock_owner(number), Some(owner), "SIGKILL leaves the lock");
    drop(display);
    assert_ne!(lock_owner(number), Some(owner));
}

#[cfg(target_os = "linux")]
#[test]
fn headless_mcp_can_observe_without_creating_hud_windows() {
    use x11rb::protocol::xproto::ConnectionExt;

    let Some((display, mut command)) = isolated_display() else {
        return;
    };
    command.args(["mcp", "--headless"]);
    let requests = r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"max_size":[80,48]}}}
"#;
    let (status, stderr, frames) = serve_mcp(command, requests);
    assert!(status.success(), "{stderr}");
    let obs: serde_json::Value =
        serde_json::from_str(frames[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(obs["width"], 80);
    let conn = display.connect();
    let canvas = conn
        .intern_atom(true, b"_DESKDIVE_CANVAS")
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(canvas.atom, x11rb::NONE);
}

#[cfg(target_os = "linux")]
#[test]
fn mcp_binary_reserves_every_stdout_line_for_json_rpc() {
    let Some((_display, mut bin)) = isolated_display() else {
        return;
    };
    bin.arg("mcp").env("RUST_LOG", "trace");
    let (status, stderr, frames) = serve_mcp(
        bin,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"max_size":[80,48]}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"session_status"}}
"#,
    );
    assert!(status.success(), "{stderr}");
    assert!(stderr.contains("MCP"), "Expected tracing on stderr");
    assert_eq!(frames.len(), 4);
    for (index, response) in frames.iter().enumerate() {
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], index + 1);
    }
    assert_eq!(frames[0]["result"]["serverInfo"]["name"], "deskdive");
    assert!(
        frames[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "desktop_act")
    );
    assert!(frames[2]["result"].get("structuredContent").is_none());
    let obs: serde_json::Value =
        serde_json::from_str(frames[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(obs["width"], 80);
    assert_eq!(frames[3]["result"]["structuredContent"]["state"], "ready");
}

#[cfg(target_os = "linux")]
#[test]
fn self_check_refuses_uncovered_desktop_with_an_app_allowlist() {
    let Some((display, mut command)) = isolated_display() else {
        return;
    };
    let config = display.home.path().join("check.toml");
    std::fs::write(&config, "version=2\n[privacy]\nallowed_apps=['Editor']\n").unwrap();
    let output = command
        .arg("--config")
        .arg(config)
        .args(["self-check", "--json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(
        report["detail"].as_str().unwrap().contains("coverage"),
        "{report}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bench_writes_real_capture_reports_and_only_runs_gui_when_requested() {
    use x11rb::{
        connection::Connection,
        protocol::xproto::{
            AtomEnum, ConnectionExt, CreateWindowAux, InputFocus, PropMode, WindowClass,
        },
        wrapper::ConnectionExt as _,
    };

    for gui in [false, true] {
        let Some((display, mut command)) = isolated_display() else {
            return;
        };
        let width = 800;
        // Live target preflight requires a focused native window. Keep a
        // test-owned window covering the benchmark points on the isolated Xvfb
        // for the duration of the acting benchmark.
        let _target = gui.then(|| {
            let conn = display.connect();
            let screen = &conn.setup().roots[0];
            let window = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                screen.root,
                0,
                0,
                screen.width_in_pixels,
                screen.height_in_pixels,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .override_redirect(1)
                    .background_pixel(screen.white_pixel),
            )
            .unwrap()
            .check()
            .unwrap();
            conn.change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"DeskDive benchmark fixture",
            )
            .unwrap()
            .check()
            .unwrap();
            conn.change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"fixture\0Benchmark\0",
            )
            .unwrap()
            .check()
            .unwrap();
            conn.map_window(window).unwrap().check().unwrap();
            conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
            assert_eq!(
                conn.get_input_focus().unwrap().reply().unwrap().focus,
                window
            );
            conn
        });
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("reports");
        let config = dir.path().join("bench.toml");
        std::fs::write(
            &config,
            r#"
version = 1
[routing]
speech = "voice"
[providers.voice]
kind = "openai-transcribe"
model = "whisper-1"
api_key_env = "DESKDIVE_MISSING_BENCH_KEY"
[boundaries]
private_apps = ["Private"]
"#,
        )
        .unwrap();
        let _competing_owner = (!gui).then(|| {
            deskdive::control::DesktopClaim::try_acquire(&dir.path().join(".config/deskdive/run"))
                .unwrap()
        });
        command
            .env("HOME", dir.path())
            .env_remove("DESKDIVE_MISSING_BENCH_KEY")
            .arg("--config")
            .arg(config)
            .args(["bench", "--json", "--output"])
            .arg(&out);
        if gui {
            command.arg("--gui");
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let samples = std::fs::read_to_string(out.join("samples.jsonl")).unwrap();
        let rows: Vec<serde_json::Value> = samples
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows.iter()
                .filter(|r| r["metric"] == "capture"
                    && r["width"] == width
                    && r["latency_ms"].is_number())
                .count(),
            20
        );
        let tasks: Vec<_> = rows.iter().filter(|r| r["metric"] == "os_gui_20").collect();
        if gui {
            assert_eq!(tasks.len(), 20);
            assert!(
                rows.iter().any(|r| r["metric"] == "frame_to_action"
                    && r["step_ref"].is_object()
                    && r["dispatch_ns"].is_number()
                    && r["observation_id"].is_number()),
                "missing Owner timeline"
            );
            let failed: Vec<_> = tasks
                .iter()
                .filter(|t| t["status"] != "passed")
                .map(|t| (&t["case"], &t["task"]))
                .collect();
            assert!(failed.is_empty(), "failed GUI checks {failed:?}");
        } else {
            assert_eq!(tasks[0]["status"], "skipped");
        }
        assert!(
            std::fs::read_to_string(out.join("summary.csv"))
                .unwrap()
                .contains("p95_ms")
        );
        let summary: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out.join("summary.json")).unwrap()).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
            summary
        );
        assert!(
            summary
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["metric"] == "capture" && r["passed"] == 20)
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn standalone_remember_persists_and_exits_at_eof() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    for piped in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        std::fs::write(&path, "version=1\n[routing]\n[memory]\nenabled=true\n").unwrap();
        let mut command = tokio::process::Command::new(BIN);
        command
            .args(["run", "--headless", "--text-only", "--config"])
            .arg(path)
            .env("HOME", home.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped());
        if !piped {
            command.args(["--prompt", "remember use dark mode"]);
        }
        let mut child = command.spawn().unwrap();
        if piped {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"remember use dark mode\n")
                .await
                .unwrap();
        }
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let saved = std::fs::read_to_string(home.path().join(".config/deskdive/memory/default.md"))
            .unwrap();
        assert_eq!(saved.trim(), "use dark mode");
    }
}

#[cfg(target_os = "linux")]
fn full_stderr() -> (std::io::PipeReader, std::io::PipeWriter) {
    use std::{io::Write, os::fd::AsRawFd};
    let (reader, mut writer) = std::io::pipe().unwrap();
    // SAFETY: writer owns the pipe descriptor throughout this size query.
    let capacity = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETPIPE_SZ) };
    assert!(capacity > 0);
    writer.write_all(&vec![0; capacity as usize]).unwrap();
    (reader, writer)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn transcript_exits_with_full_or_closed_stderr() {
    use std::{process::Stdio, time::Duration};

    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("session.toml");
    std::fs::write(&config, "version=1\n[routing]\nbrain='disabled'\n").unwrap();
    for closed in [true, false] {
        for missing in [false, true] {
            let (reader, writer) = full_stderr();
            if closed {
                drop(reader);
            }
            let path = if missing {
                home.path().join("missing.toml")
            } else {
                config.clone()
            };
            let mut child = tokio::process::Command::new(BIN)
                .env_clear()
                .env("HOME", home.path())
                .args([
                    "run",
                    "--headless",
                    "--text-only",
                    "--transcript",
                    "--log=debug",
                    "--config",
                ])
                .arg(path)
                .stdin(Stdio::null())
                .stderr(writer)
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("shutdown blocked on stderr")
                .unwrap();
            assert_eq!(status.code(), Some(i32::from(missing)), "closed={closed}");
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn headless_transcript_shows_only_local_stderr_and_binds_the_selected_microphone() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let home = tempfile::tempdir().unwrap();
    let arecord = home.path().join("arecord");
    fs::write(
        &arecord,
        r#"#!/bin/sh
if [ "$1" = "-L" ]; then echo desk; exit; fi
case "$*" in *"-D desk") ;; *) exit 1 ;; esac
/usr/bin/head -c 6400 /dev/zero | /usr/bin/tr '\000' '\010'
/usr/bin/head -c 22400 /dev/zero
exec /usr/bin/sleep 5
"#,
    )
    .unwrap();
    fs::set_permissions(arecord, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let file = home.path().join("voice.toml");
    fs::write(
        &file,
        format!(
            r#"
version = 1
[control]
microphone = 'desk'
wake_enabled = true
wake_words = ['Dive']
early_asr_ms = 600
[routing]
speech = 'mic'
[providers.mic]
kind = 'openai-transcribe'
model = 'base'
endpoint = 'http://{}/v1'
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let log = home.path().join("session.log");
    let mut child = tokio::process::Command::new(BIN)
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", home.path())
        .args(["run", "--headless", "--transcript", "--config"])
        .arg(file)
        .arg("--log-file")
        .arg(&log)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut stderr = String::new();
    let exchange = async {
        let mut client = BufReader::new(listener.accept().await.unwrap().0);
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert!(client.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(size) = line.to_lowercase().strip_prefix("content-length: ") {
                length = size.trim().parse().unwrap();
            }
        }
        client.read_exact(&mut vec![0; length]).await.unwrap();
        client.write_all(concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"type\":\"transcript.text.delta\",\"delta\":\"Die open\"}\n\n"
        ).as_bytes()).await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            stderr.push_str(&line);
            stderr.push('\n');
            if line.contains("Draft: Die open") {
                client.write_all(b"data: {\"type\":\"transcript.text.done\",\"text\":\"Die open Notepad\"}\n\n").await.unwrap();
            }
            if line.contains("Ignored (not_addressed)") {
                break;
            }
        }
    };
    let done = tokio::time::timeout(Duration::from_secs(6), exchange).await;
    assert!(done.is_ok(), "{stderr}");
    for line in [
        "Draft: Die open",
        "Final: Die open Notepad",
        "Ignored (not_addressed): Die open Notepad",
    ] {
        assert!(stderr.contains(line), "{stderr}");
    }
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"quit\n")
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Die open"));
    assert!(!fs::read_to_string(log).unwrap().contains("Die open"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn run_text_prompt_without_a_display_waits_for_the_reply_at_eof() {
    run_text_prompt(false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn standalone_dev_trace_goes_only_to_stderr() {
    run_text_prompt(true, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn transcript_with_dev_trace_completes_with_blocked_stderr() {
    run_text_prompt(true, true).await;
}

#[cfg(target_os = "linux")]
async fn ready_brain(
    home: &std::path::Path,
    blocked: bool,
) -> (std::path::PathBuf, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let file = home.join("routes.toml");
    std::fs::write(
        &file,
        format!(
            r#"
[routing]
speech = "mic"
brain = "chat"
motor = "direct"
verify = "os"
[profiles.mic]
adapter = "openai-stt"
model = "whisper-1"
api_key_env = "MISSING_MIC_KEY"
[profiles.chat]
tools = {blocked}
adapter = "openai-compat"
model = "test-model"
endpoint = "http://{}/v1"
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let mut client = BufReader::new(listener.accept().await.unwrap().0);
        let mut size = None;
        loop {
            let mut field = String::new();
            assert!(client.read_line(&mut field).await.unwrap() > 0);
            if field == "\r\n" {
                break;
            }
            if let Some(value) = field.to_lowercase().strip_prefix("content-length: ") {
                size = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; size.unwrap()];
        client.read_exact(&mut body).await.unwrap();
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == "hello")
        );
        assert_eq!(request.get("tools").is_some(), blocked);
        if blocked {
            let args = serde_json::json!({"status":"blocked","summary":"Need a selection"});
            let response = serde_json::json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
                {"index":0,"id":"f","function":{"name":"finish","arguments":args.to_string()}}
            ]}}]});
            client.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {response}\n\n").as_bytes()).await.unwrap();
            return;
        }
        let stream = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"I am \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ready.\"},\"finish_reason\":\"stop\"}]}\n\n",
        );
        client.write_all(stream.as_bytes()).await.unwrap();
    });
    (file, server)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn standalone_blocked_finish_prints_summary_and_fails_at_eof() {
    let home = tempfile::tempdir().unwrap();
    let (file, server) = ready_brain(home.path(), true).await;
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        tokio::process::Command::new(BIN)
            .args([
                "run",
                "--text-only",
                "--headless",
                "--prompt",
                "hello",
                "--config",
            ])
            .arg(file)
            .env("HOME", home.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "Need a selection",
        "{output:?}"
    );
    assert!(!output.status.success());
    server.await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn standalone_run_survives_a_closed_stderr() {
    use std::{process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let home = tempfile::tempdir().unwrap();
    let (file, server) = ready_brain(home.path(), false).await;
    let mut child = tokio::process::Command::new(BIN)
        .kill_on_drop(true)
        .args(["run", "--text-only", "--headless", "--locale", "en"])
        .arg("--config")
        .arg(file)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("MISSING_MIC_KEY")
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(8), async {
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        while !stderr
            .next_line()
            .await
            .unwrap()
            .expect("the session must start")
            .starts_with("Type a command")
        {}
        // The initial state line follows the hint.
        stderr.next_line().await.unwrap().unwrap();
        drop(stderr);
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"hello\n").await.unwrap();
        drop(input);
        child.wait_with_output().await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "I am ready."
    );
    server.await.unwrap();
}

#[cfg(target_os = "linux")]
async fn run_text_prompt(dev: bool, blocked_transcript: bool) {
    use std::{process::Stdio, time::Duration};
    let home = tempfile::tempdir().unwrap();
    let (file, server) = ready_brain(home.path(), false).await;
    let mut command = tokio::process::Command::new(BIN);
    command
        .kill_on_drop(true)
        .args([
            "run",
            "--text-only",
            "--headless",
            "--prompt",
            "hello",
            "--config",
        ])
        .arg(file)
        .args(dev.then_some("--dev"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("MISSING_MIC_KEY")
        .env("RUST_LOG", "trace")
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let _reader = blocked_transcript.then(|| {
        let (reader, writer) = full_stderr();
        command.arg("--transcript").stderr(writer);
        reader
    });
    let child = command.spawn().unwrap().wait_with_output();
    let output = tokio::time::timeout(Duration::from_secs(8), child)
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.await.unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expect_trace = dev && !blocked_transcript;
    assert_eq!(stderr.contains("[dev]"), expect_trace, "{stderr}");
    if expect_trace {
        assert!(
            stderr
                .lines()
                .any(|s| s.contains("[dev]") && s.contains("event=text_delta"))
        );
        assert!(
            stderr
                .lines()
                .filter(|s| s.contains("[dev]"))
                .all(|s| !s.contains("hello") && !s.contains("ready."))
        );
    }
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "I am ready."
    );
}

#[test]
fn invalid_config_is_rejected_before_initialization_on_every_command() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("invalid.toml");
    std::fs::write(
        &path,
        "[routing]\nbrain = 'private-sentinel'\nunknown = true\n",
    )
    .unwrap();
    for command in ["run", "bench", "mcp", "doctor"] {
        let mut child = Command::new(BIN);
        child.args([command, "--config"]).arg(&path);
        if command == "bench" {
            child.arg("--output").arg(root.path().join("reports"));
        }
        let result = child.output().unwrap();
        assert!(!result.status.success() && result.stdout.is_empty());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(
            error.contains("Invalid configuration fields") && !error.contains("private-sentinel")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn mcp_without_a_display_allows_discovery_and_refuses_desktop_actions() {
    let mut command = Command::new(BIN);
    command
        .arg("mcp")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION");
    let (status, stderr, frames) = serve_mcp(
        command,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe"}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_act","arguments":{"action":"clear"}}}
"#,
    );
    assert!(status.success(), "{stderr}");
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["result"]["serverInfo"]["name"], "deskdive");
    for frame in &frames[1..] {
        assert_eq!(frame["error"]["code"], -32000);
    }
}

// A disabled Brain rejects free-form commands before the monitor is queried.
#[cfg(target_os = "linux")]
const MISSING_MONITOR: &str = r#"
version=1
[routing]
brain="chat"
[providers.chat]
kind="openai-compat"
model="test-model"
endpoint="http://127.0.0.1:1/v1"
[control]
monitor_id="missing-screen"
"#;

#[cfg(target_os = "linux")]
#[test]
fn interactive_quit_is_clean_after_a_reported_command_failure() {
    let Some((display, _)) = isolated_display() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("monitor.toml");
    std::fs::write(&path, MISSING_MONITOR).unwrap();
    let args = format!("run --headless --text-only --config '{}'", path.display());
    let number = format!(":{}", display.number);
    let env = [
        ("DISPLAY", number.as_str()),
        ("XAUTHORITY", display.authority.path().to_str().unwrap()),
        ("DESKDIVE_SESSION", "x11"),
        ("HOME", home.path().to_str().unwrap()),
    ];
    let Some((status, output)) =
        on_a_terminal_answering(&args, &env, "describe the screen\n/quit\n")
    else {
        return;
    };
    assert!(output.contains("monitor missing-screen"), "{output}");
    assert_eq!(status, Some(0), "{output}");
    assert!(!output.contains("The command did not finish."), "{output}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn configured_monitor_is_used_and_piped_failures_survive_eof_and_quit() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let Some((_display, mut command)) = isolated_display() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("monitor.toml");
    std::fs::write(&path, MISSING_MONITOR).unwrap();
    command
        .args(["run", "--text-only", "--headless", "--config"])
        .arg(path)
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    for tail in ["", "quit\n", "/resume\nquit\n"] {
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("describe the screen\n{tail}").as_bytes())
            .await
            .unwrap();
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.contains("monitor missing-screen"), "{stderr}");
        assert_eq!(result.status.code(), Some(1), "{tail:?}: {stderr}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn quit_exits_while_the_input_pipe_is_still_open() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new(BIN)
        .args(["run", "--headless", "--text-only"])
        .kill_on_drop(true)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"Quit\n").await.unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(4), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
}

#[test]
fn hud_scale_is_finite_bounded_and_explicit_even_at_one() {
    for value in ["0.5", "1", "3.0", "0", "-1", "NaN", "inf", "3.5"] {
        let output = Command::new(BIN)
            .env_remove("DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .args(["mcp", "--print-config", "--hud-scale", value])
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            matches!(value, "0.5" | "1" | "3.0"),
            "{value}"
        );
        if output.status.success() {
            let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let cmd = &config["mcp"]["servers"]["deskdive"]["command"];
            assert_eq!(cmd[2], "--hud-scale");
            assert_eq!(cmd[3], value.parse::<f32>().unwrap().to_string());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn printed_hud_options_preserve_session_and_config_without_a_display() {
    let output = Command::new(BIN)
        .env_remove("DISPLAY")
        .args([
            "mcp",
            "--print-config",
            "--headless",
            "--config",
            "missing.toml",
            "--session",
            "x11",
            "--hud-top-offset",
            "76",
            "--hud-scale",
            "1.25",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        config["mcp"]["servers"]["deskdive"]["command"],
        serde_json::json!([
            std::fs::canonicalize(BIN).unwrap(),
            "mcp",
            "--headless",
            "--session",
            "x11",
            "--config",
            std::path::absolute("missing.toml").unwrap(),
            "--hud-top-offset",
            "76",
            "--hud-scale",
            "1.25"
        ])
    );
}

#[cfg(unix)]
async fn ipc_command(
    noun: &str,
    args: &[&str],
    expected: deskdive::daemon::IpcRequest,
    reply: deskdive::daemon::IpcResponse,
) -> std::process::Output {
    ipc_session(noun, args, [(expected, reply)], b"", 0o600).await
}

#[cfg(unix)]
async fn ipc_session(
    noun: &str,
    args: &[&str],
    exchanges: impl IntoIterator<Item = (deskdive::daemon::IpcRequest, deskdive::daemon::IpcResponse)>,
    stdin: &[u8],
    socket_mode: u32,
) -> std::process::Output {
    ipc_session_with_stderr(
        noun,
        args,
        exchanges,
        stdin,
        socket_mode,
        std::process::Stdio::piped(),
    )
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn attached_terminal_summaries_preserve_failure_and_uncertainty() {
    use deskdive::{
        control::CommandOutcome,
        daemon::{IpcRequest, IpcResponse},
    };
    for outcome in [
        CommandOutcome::AppliedUnverified,
        CommandOutcome::Failed,
        CommandOutcome::Blocked,
    ] {
        let nonce = uuid::Uuid::new_v4();
        let status = IpcResponse::Status(serde_json::from_value(serde_json::json!({
            "session":{"state":"ready","session_id":"active","generation_id":1,"scene_revision":0,"next_seq":1},
            "prompt_report":true, "instance":{"pid":1,"nonce":nonce,"protocol_version":2}
        })).unwrap());
        let output = ipc_session(
            "run",
            &["--headless", "--prompt", "test"],
            [
                (IpcRequest::StatusCurrent, status.clone()),
                (IpcRequest::StatusCurrent, status.clone()),
                (
                    IpcRequest::PromptWithReport {
                        nonce,
                        text: "test".into(),
                    },
                    IpcResponse::PromptReport {
                        outcome,
                        failure: None,
                        text: Some("Check the file".into()),
                    },
                ),
                (IpcRequest::StatusCurrent, status),
            ],
            b"",
            0o600,
        )
        .await;
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "Check the file",
            "{output:?}"
        );
        assert_eq!(
            output.status.success(),
            outcome == CommandOutcome::AppliedUnverified
        );
        if outcome == CommandOutcome::AppliedUnverified {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("Applied without verification")
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn interactive_shell_refusals_never_read_and_lost_ack_never_restarts() {
    use deskdive::{
        control::CommandOutcome,
        daemon::{IpcRequest, IpcResponse, ShellRequest, ShellRouteError::*},
    };
    for refusal in [
        Some(Unsupported),
        Some(Unconfigured),
        Some(RequiresTurnHttp),
        Some(UnsupportedDialect),
        Some(MissingCredential),
        None,
    ] {
        let nonce = uuid::Uuid::new_v4();
        let status = IpcResponse::Status(serde_json::from_value(serde_json::json!({
            "session":{"state":"ready","session_id":"active","generation_id":1,"scene_revision":0,"next_seq":1},
            "shell_v1":true, "shell":{"selected":"work","phase":"idle","attachment":"none"},
            "settings":{"locale":"en"}, "instance":{"pid":1,"nonce":nonce,"protocol_version":2}
        })).unwrap());
        let mut started = None;
        let mut reads = 0;
        let output = ipc_peer(
            "run",
            &[
                "--json",
                "--locale",
                "en",
                "--headless",
                "--prompt",
                "describe this workspace",
            ],
            b"",
            0o600,
            std::process::Stdio::piped(),
            |request| match request {
                IpcRequest::StatusCurrent => Some(status.clone()),
                IpcRequest::Shell(ShellRequest::Start { request_id, .. }) => {
                    assert!(!request_id.is_nil());
                    assert_eq!(started.replace(request_id), None, "duplicate start");
                    refusal.map(|error| IpcResponse::Error {
                        code: error.code().into(),
                        message: "untrusted detail".into(),
                    })
                }
                IpcRequest::Shell(ShellRequest::Read { request_id }) => {
                    assert!(refusal.is_none(), "read after refusal");
                    assert_eq!(Some(request_id), started);
                    reads += 1;
                    Some(IpcResponse::Shell {
                        outcome: (reads == 2).then_some(CommandOutcome::Completed),
                        text: (reads == 2).then(|| "done".into()),
                        error: None,
                    })
                }
                _ => panic!("unexpected request {request:?}"),
            },
        )
        .await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(started.is_some(), "{stderr}");
        assert!(!stderr.contains("untrusted detail"));
        if let Some(error) = refusal {
            assert_eq!(reads, 0);
            assert_eq!(output.status.code(), Some(3), "{stderr}");
            let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(json["error"], error.code());
            assert_eq!(json["detail"], error.to_string());
            assert!(
                stderr.contains(error.code()) && stderr.contains(&error.to_string()),
                "{stderr}"
            );
        } else {
            assert_eq!(reads, 2);
            assert!(output.status.success(), "{stderr}");
            assert_eq!(output.stdout, b"done\n");
            assert!(
                stderr.contains("Start unconfirmed")
                    && stderr.contains(&started.unwrap().to_string())
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn interactive_shell_never_starts_on_a_replacement_peer() {
    use deskdive::daemon::{IpcRequest, IpcResponse};
    let replacement = uuid::Uuid::new_v4();
    let mut calls = 0;
    let output = ipc_peer("run", &["--headless", "--prompt", "describe this workspace"], b"", 0o600,
        std::process::Stdio::piped(), |request| {
            assert_eq!(request, IpcRequest::StatusCurrent);
            calls += 1;
            let nonce = if calls == 1 { uuid::Uuid::new_v4() } else { replacement };
            Some(IpcResponse::Status(serde_json::from_value(serde_json::json!({
                "session":{"state":"ready","session_id":"active","generation_id":1,"scene_revision":0,"next_seq":1},
                "shell_v1":true, "shell":{"selected":"work","phase":"idle","attachment":"none"},
                "instance":{"pid":1,"nonce":nonce,"protocol_version":2}
            })).unwrap()))
        }).await;
    assert!(calls > 1);
    assert_eq!(output.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&output.stderr).contains("daemon instance changed"));
}

#[cfg(unix)]
#[tokio::test]
async fn attached_run_survives_a_closed_stderr() {
    use deskdive::daemon::{IpcRequest, IpcResponse};
    let status: deskdive::daemon::DaemonStatus = serde_json::from_value(serde_json::json!({
        "session": {"state":"ready","session_id":"active","generation_id":1,"scene_revision":0,"next_seq":1},
        "instance": {"pid":1,"nonce":uuid::Uuid::new_v4(),"protocol_version":2}
    })).unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = ipc_session_with_stderr(
        "run",
        &["--headless"],
        [
            (
                IpcRequest::StatusCurrent,
                IpcResponse::Status(status.clone()),
            ),
            (IpcRequest::StatusCurrent, IpcResponse::Status(status)),
        ],
        b"quit\n",
        0o600,
        writer.into(),
    )
    .await;
    assert_eq!(output.status.code(), Some(0));
}

#[cfg(unix)]
async fn ipc_session_with_stderr(
    noun: &str,
    args: &[&str],
    exchanges: impl IntoIterator<Item = (deskdive::daemon::IpcRequest, deskdive::daemon::IpcResponse)>,
    stdin: &[u8],
    socket_mode: u32,
    stderr: std::process::Stdio,
) -> std::process::Output {
    let mut steps = exchanges.into_iter();
    let output = ipc_peer(noun, args, stdin, socket_mode, stderr, |request| {
        let (expected, reply) = steps.next()?;
        assert_eq!(request, expected);
        Some(reply)
    })
    .await;
    assert!(steps.next().is_none());
    output
}

#[cfg(unix)]
async fn ipc_peer(
    noun: &str,
    args: &[&str],
    stdin: &[u8],
    socket_mode: u32,
    stderr: std::process::Stdio,
    mut handle: impl FnMut(deskdive::daemon::IpcRequest) -> Option<deskdive::daemon::IpcResponse>,
) -> std::process::Output {
    use deskdive::daemon::{IPC_PROTOCOL_VERSION, ipc::IpcWireRequest};
    use std::{os::unix::fs::PermissionsExt, process::Stdio};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let home = tempfile::Builder::new()
        .prefix("d")
        .rand_bytes(5)
        .tempdir()
        .unwrap();
    let run = &deskdive::runtime_scope::RuntimePaths::resolve()
        .unwrap()
        .scoped;
    std::fs::create_dir_all(run).unwrap();
    std::fs::set_permissions(run, std::fs::Permissions::from_mode(0o700)).unwrap();
    let endpoint = run.join("deskdive.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(socket_mode)).unwrap();
    let mut command = tokio::process::Command::new(BIN);
    command
        .env("HOME", home.path())
        .arg(noun)
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    let serve = async {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = vec![0; stream.read_u32().await.unwrap() as usize];
            stream.read_exact(&mut bytes).await.unwrap();
            let wire: IpcWireRequest = rmp_serde::from_slice(&bytes).unwrap();
            assert_eq!(wire.protocol_version, IPC_PROTOCOL_VERSION);
            let Some(reply) = handle(wire.request) else {
                continue;
            };
            let bytes = rmp_serde::to_vec_named(&reply).unwrap();
            stream.write_u32(bytes.len() as u32).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
        }
    };
    let invoke = async {
        let mut child = command.spawn().unwrap();
        child.stdin.take().unwrap().write_all(stdin).await.unwrap();
        child.wait_with_output().await.unwrap()
    };
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            output = invoke => output,
            _ = serve => unreachable!(),
        }
    })
    .await
    .unwrap();
    drop(listener);
    std::fs::remove_file(endpoint).unwrap();
    output
}

#[test]
fn events_requires_jsonl_and_accepts_a_full_width_cursor() {
    use clap::Parser;
    use deskdive::cli::{Cli, Command};

    let cli = Cli::try_parse_from([
        "deskdive",
        "events",
        "--jsonl",
        "--after",
        "18446744073709551615",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Some(Command::Events {
            jsonl: true,
            after: u64::MAX
        })
    ));
    assert!(Cli::try_parse_from(["deskdive", "events"]).is_err());
    assert!(Cli::try_parse_from(["deskdive", "events", "--json"]).is_err());
    assert!(Cli::try_parse_from(["deskdive", "events", "--jsonl", "--after=-1"]).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn events_jsonl_reads_ipc_with_cursor_and_emits_one_fact_per_line() {
    use deskdive::{
        daemon::{IpcRequest, IpcResponse},
        session_events::{EventStamp, GapFact, SessionEvent, SessionFact},
    };

    let after = 9_007_199_254_740_992;
    let instance_id = uuid::Uuid::new_v4();
    let events = vec![
        SessionEvent {
            stamp: EventStamp {
                schema: 1,
                instance_id,
                sequence: after + 2,
                mono_us: 17,
            },
            session_id: "session".into(),
            fact: SessionFact::Gap(GapFact {
                first_missing: after + 1,
                last_missing: after + 2,
            }),
        },
        SessionEvent {
            stamp: EventStamp {
                schema: 1,
                instance_id,
                sequence: after + 3,
                mono_us: 18,
            },
            session_id: "session".into(),
            fact: SessionFact::AuthorityRevoked {
                epoch: deskdive::control::ExecutionEpoch(7),
            },
        },
    ];
    let output = ipc_command(
        "events",
        &["--jsonl", "--after", &after.to_string(), "--locale", "de"],
        IpcRequest::ReadSessionEvents { after },
        IpcResponse::SessionEvents(events.clone()),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.ends_with('\n'));
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), events.len());
    for (line, event) in lines.iter().zip(&events) {
        assert_eq!(serde_json::from_str::<SessionEvent>(line).unwrap(), *event);
        let json: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(json["stamp"]["sequence"], event.stamp.sequence.to_string());
        assert_eq!(json["stamp"]["mono_us"], event.stamp.mono_us.to_string());
    }

    let output = ipc_command(
        "events",
        &["--jsonl"],
        IpcRequest::ReadSessionEvents { after: 0 },
        IpcResponse::SessionEvents(vec![]),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{output:?}"
    );
}

#[cfg(unix)]
fn assert_six_mcp_tools(reply: &serde_json::Value) {
    let mut names: Vec<_> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "desktop_act",
            "desktop_observe",
            "overlay_annotate",
            "session_resume",
            "session_status",
            "session_stop"
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn attached_mcp_hud_auto_reports_resident_visibility_without_changing_tools() {
    use deskdive::{
        daemon::{IpcRequest, IpcResponse},
        i18n::{I18nCatalog, Locale, MsgKey},
    };

    for visible in [false, true] {
        let status = serde_json::from_value(serde_json::json!({
            "session": {
                "state":"ready", "session_id":"resident", "generation_id":1, "scene_revision":0, "next_seq":1,
                "supervision": {
                    "surface":"native", "external_working":false, "hold":"free", "hud_visible":visible,
                    "confirmation_available":visible, "frame_tap":"disabled", "companion":{}, "companion_connected":false
                }
            },
            "instance": {"pid":1,"nonce":uuid::Uuid::new_v4(),"protocol_version":2}
        })).unwrap();
        let reply = IpcResponse::Status(status);
        let output = ipc_session(
            "mcp",
            &["--hud", "auto", "--hud-monitor", "other", "--locale", "en"],
            [
                (IpcRequest::StatusCurrent, reply.clone()),
                (IpcRequest::StatusCurrent, reply),
            ],
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
            0o600,
        )
        .await;
        assert!(output.status.success(), "{output:?}");
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["id"], 1);
        assert_six_mcp_tools(&response);
        let stderr = String::from_utf8(output.stderr).unwrap();
        let hidden = I18nCatalog::new(Locale::En).text(MsgKey::HudAutoHidden);
        assert_eq!(stderr.contains(hidden), !visible, "{stderr}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn attached_prompt_permission_denied_preserves_the_ipc_error() {
    use deskdive::daemon::{IpcRequest, IpcResponse};

    let reply = IpcResponse::Status(serde_json::from_value(serde_json::json!({
        "session":{"state":"ready","session_id":"active","generation_id":1,"scene_revision":0,"next_seq":1},
        "instance":{"pid":1,"nonce":uuid::Uuid::new_v4(),"protocol_version":2},
        "prompt_report":true
    })).unwrap());
    // Status can attach, but PromptWithReport requires a private socket.
    let output = ipc_session(
        "run",
        &["--headless", "--prompt", "hello", "--json"],
        [
            (IpcRequest::StatusCurrent, reply.clone()),
            (IpcRequest::StatusCurrent, reply),
        ],
        b"",
        0o644,
    )
    .await;
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["error"], "permission_denied");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("IPC permission denied")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn attached_run_rejects_standalone_diagnostics_after_read_only_status() {
    use deskdive::daemon::{IpcRequest, IpcResponse};
    for flag in ["--dev", "--transcript"] {
        let status = serde_json::from_value(serde_json::json!({
        "session": {"state":"ready","session_id":"active","generation_id":1,"scene_revision":0,"next_seq":1},
        "instance": {"pid":1,"nonce":uuid::Uuid::new_v4(),"protocol_version":2}
    })).unwrap();
        let output = ipc_command(
            "run",
            &[flag, "--headless", "--prompt", "hello"],
            IpcRequest::StatusCurrent,
            IpcResponse::Status(status),
        )
        .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            stderr.contains(flag) && stderr.contains("standalone"),
            "{stderr}"
        );
        assert!(!stderr.contains("[dev]"));
        assert!(output.stdout.is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn record_commands_share_the_ipc_contract_and_localize_only_human_output() {
    use deskdive::{
        daemon::{IpcRequest, IpcResponse},
        i18n::{I18nCatalog, Locale, MsgKey::*},
        recording::{RecordingState, RecordingStatus},
    };
    let status = RecordingStatus {
        state: RecordingState::Recording,
        elapsed_secs: Some(17),
        output_dir: Some("/tmp/movies".into()),
        last_file: Some("last.mp4".into()),
        has_audio: true,
        ..Default::default()
    };
    for (verb, request) in [
        ("start", IpcRequest::RecordStart),
        ("status", IpcRequest::RecordStatus),
        ("stop", IpcRequest::RecordStop),
    ] {
        let reply = IpcResponse::Recording(status.clone());
        let output = ipc_command(
            "record",
            &[verb, "--json", "--locale", "ru"],
            request,
            reply,
        )
        .await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
            serde_json::json!({"recording":status})
        );
    }
    for locale in [Locale::ZhCn, Locale::Ru, Locale::De] {
        let output = ipc_command(
            "record",
            &["status", "--locale", locale.tag()],
            IpcRequest::RecordStatus,
            IpcResponse::Recording(status.clone()),
        )
        .await;
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let catalog = I18nCatalog::new(locale);
        assert_eq!(text.lines().next(), Some(catalog.text(CliLabelRecording)));
        for key in [
            CliLabelRecording,
            CliLabelState,
            CliLabelElapsed,
            CliLabelFile,
            CliLabelDirectory,
            CliLabelYes,
            CliLabelNo,
        ] {
            assert!(text.contains(catalog.text(key)), "{text}");
        }
        assert!(
            text.contains("last.mp4")
                && !text.contains("last_file")
                && !text.contains("elapsed_secs")
        );
    }
    let error = IpcResponse::Error {
        code: "no_ffmpeg".into(),
        message: "ffmpeg".into(),
    };
    let output = ipc_command(
        "record",
        &["start", "--locale", "ru"],
        IpcRequest::RecordStart,
        error.clone(),
    )
    .await;
    assert_eq!(output.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains(I18nCatalog::new(Locale::Ru).text(RecNoFfmpeg))
    );
    let output = ipc_command(
        "record",
        &["start", "--locale", "zh-CN", "--json"],
        IpcRequest::RecordStart,
        error,
    )
    .await;
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!({"ok":false,"error":"no_ffmpeg","detail":"ffmpeg"})
    );
}

mod terminal_contracts {
    use clap::{CommandFactory, Parser};
    use deskdive::{
        cli::*,
        config::{AppConfig, MemoryStore},
        connect::{ConnectOutcome::*, HostKind},
        daemon::{DaemonIpc, IpcRequest, IpcResponse},
        i18n::Locale,
        telemetry::JsonlLedger,
    };
    use std::{fs, io, path::Path, sync::Mutex};
    #[test]
    fn grammar_and_machine_contracts() {
        Cli::command().debug_assert();
        for args in [
            "memory",
            "memory add example",
            "memory forget 0",
            "memory reload",
            "memory edit",
            "session reset",
            "session pause",
            "session resume",
            "session stop",
            "record start",
            "record stop",
            "record status",
            "usage",
            "history",
            "self-check",
            "doctor --auth",
            "daemon run",
            "daemon start",
            "daemon stop",
            "daemon logs",
            "daemon status",
            "connect gemini-cli",
            "connect codex",
            "run --task-kind run",
            "run --task-kind plan",
            "run --task-kind guide",
            "plan --headless --text-only",
            "guide --headless --text-only",
            "stop",
            "connect antigravity",
            "connect github-copilot",
            "connect copilot",
            "disconnect github-copilot",
            "disconnect copilot",
            "disconnect cursor",
            "disconnect agy",
            "bench --output local",
        ] {
            let cli = Cli::try_parse_from(
                ["deskdive"]
                    .into_iter()
                    .chain(args.split_whitespace())
                    .chain(["--json", "--locale", "ja"]),
            )
            .unwrap();
            assert!(cli.json && cli.command.is_some());
            assert_eq!(cli.locale, Some(Locale::Ja));
        }
        for args in [
            "ui",
            "run --headless --prompt hi --text-only",
            "mcp --print-config",
            "doctor --all-routes",
        ] {
            assert!(
                Cli::try_parse_from(["deskdive"].into_iter().chain(args.split_whitespace()))
                    .is_ok()
            );
        }
        let cli = Cli::try_parse_from([
            "deskdive",
            "--hud-anchor",
            "top-left",
            "--hud-style",
            "pill",
            "--skin",
            "diver",
            "--hud-scale",
            "1.5",
            "--hud-top-offset",
            "21",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        let hud = cli.hud_options(&AppConfig::default());
        assert_eq!(hud.scale, Some(1.5));
        assert_eq!(hud.top_offset, 21);
        assert!(Cli::try_parse_from(["deskdive", "--hud-scale", "NaN"]).is_err());
        for (i, o) in [(true, false), (false, true), (false, false)] {
            assert_eq!(decide_bare_launch(i, o), BareLaunchAction::Usage);
        }
        assert_eq!(decide_bare_launch(true, true), BareLaunchAction::Ui);
        use ExitStatusCode::*;
        assert_eq!(
            [
                Ok,
                Runtime,
                Usage,
                Config,
                Unavailable,
                Blocked,
                SigInt,
                SigTerm
            ]
            .map(|c| c as u8),
            [0, 1, 2, 3, 4, 5, 130, 143]
        );
        assert_eq!(machine_error(Unavailable), "error: unavailable");
        let mut bytes = vec![];
        write_json(&mut bytes, &serde_json::json!({"state":"你好"})).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "{\"state\":\"你好\"}\n");
    }
    #[test]
    fn registration_round_trip() {
        for host in [
            HostKind::ClaudeCode,
            HostKind::GeminiCli,
            HostKind::Codex,
            HostKind::Cursor,
            HostKind::OpenCode,
            HostKind::Antigravity,
            HostKind::GithubCopilot,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("config");
            let section = if host == HostKind::OpenCode {
                "mcp"
            } else {
                "mcpServers"
            };
            let raw = if host == HostKind::Codex {
                "# keep\n[env]\nANTHROPIC_BASE_URL = 'private'\n[mcp_servers.other]\ncommand = 'keep'\n".to_owned()
            } else if host == HostKind::OpenCode {
                serde_json::json!({"env":{"ANTHROPIC_BASE_URL":"private","OPENAI_BASE_URL":"user","GEMINI_API_KEY":"untouched"},"mcp":{"servers":{"other":{"type":"local","command":["keep"]}}}}).to_string()
            } else {
                serde_json::json!({"env":{"ANTHROPIC_BASE_URL":"private","OPENAI_BASE_URL":"user","GEMINI_API_KEY":"untouched"},section:{"other":{"command":"keep"}}}).to_string()
            };
            let exe = std::env::current_exe().unwrap();
            let program = exe.to_str().unwrap();
            let change = |add: bool| {
                dispatch_connect(host, add.then_some(exe.as_path()), Some(&path)).unwrap()
            };
            assert_eq!(change(false), AlreadyDisconnected);
            assert!(!path.exists());
            fs::write(&path, &raw).unwrap();
            assert_eq!(change(true), Added);
            let registered = fs::read_to_string(&path).unwrap();
            if host == HostKind::Codex {
                let cfg = toml::from_str::<toml::Value>(&registered).unwrap();
                let d = &cfg["mcp_servers"]["deskdive"];
                assert_eq!(d["args"][0].as_str(), Some("mcp"));
                assert_eq!(d["command"].as_str(), Some(program));
            } else if host == HostKind::OpenCode {
                let cfg: serde_json::Value = serde_json::from_str(&registered).unwrap();
                let mut expected =
                    serde_json::json!({"type":"local","command":[program,"mcp"],"pool":true});
                if let Some(parent) = std::path::Path::new(program)
                    .parent()
                    .filter(|dir| dir.is_absolute() && !dir.as_os_str().is_empty())
                    .and_then(|dir| dir.to_str())
                {
                    expected["cwd"] = serde_json::json!(parent);
                }
                assert_eq!(cfg["mcp"]["servers"]["deskdive"], expected);
                assert_eq!(cfg["env"]["ANTHROPIC_BASE_URL"], "private");
            } else if host == HostKind::GithubCopilot {
                let cfg: serde_json::Value = serde_json::from_str(&registered).unwrap();
                assert!(exe.is_absolute());
                assert_eq!(
                    cfg["mcpServers"]["deskdive"],
                    serde_json::json!({"type":"local","command":program,"args":["mcp"],"tools":["*"]})
                );
                assert_eq!(
                    cfg["mcpServers"]["other"],
                    serde_json::json!({"command":"keep"})
                );
                assert_eq!(cfg["env"]["ANTHROPIC_BASE_URL"], "private");
            } else {
                let cfg: serde_json::Value = serde_json::from_str(&registered).unwrap();
                assert_eq!(
                    cfg[section]["deskdive"],
                    serde_json::json!({"command":program,"args":["mcp"]})
                );
                assert_eq!(cfg["env"]["ANTHROPIC_BASE_URL"], "private");
            }
            assert_eq!(change(true), AlreadyConnected);
            assert_eq!(fs::read_to_string(&path).unwrap(), registered);
            assert_eq!(change(false), Removed);
            assert_eq!(change(false), AlreadyDisconnected);
            let restored = fs::read_to_string(&path).unwrap();
            if host == HostKind::Codex {
                assert_eq!(restored, raw);
            } else {
                let parse = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
                assert_eq!(parse(&restored), parse(&raw));
            }
            fs::write(&path, "[").unwrap();
            assert!(dispatch_connect(host, Some(Path::new("bin")), Some(&path)).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "[");

            let custom = if host == HostKind::Codex {
                "[mcp_servers.deskdive]\ncommand = \"custom\"\nargs = [\"mcp\"]\n".to_owned()
            } else if host == HostKind::OpenCode {
                serde_json::json!({"mcp":{"servers":{"deskdive":{"type":"local","command":["custom","mcp"]}}}}).to_string()
            } else {
                serde_json::json!({section:{"deskdive":{"command":"custom","args":["mcp"]}}})
                    .to_string()
            };
            fs::write(&path, &custom).unwrap();
            assert_eq!(
                dispatch_connect(host, Some(Path::new("Desk Dive")), Some(&path)).unwrap(),
                AlreadyConnected
            );
            assert_eq!(
                dispatch_connect(host, None, Some(&path)).unwrap(),
                AlreadyDisconnected
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), custom);
        }
        assert!(
            HostKind::Antigravity
                .default_path()
                .unwrap()
                .ends_with(Path::new(".gemini").join("config").join("mcp_config.json"))
        );
    }

    #[test]
    fn copilot_host_names_parse_to_the_same_host_for_connect_and_disconnect() {
        for name in ["github-copilot", "copilot"] {
            for verb in ["connect", "disconnect"] {
                let cli = Cli::try_parse_from(["deskdive", verb, name]).unwrap();
                match cli.command {
                    Some(Command::Connect { host, .. } | Command::Disconnect { host, .. }) => {
                        assert_eq!(host, HostKind::GithubCopilot, "{verb} {name}");
                    }
                    _ => panic!("{verb} {name}: not a host command"),
                }
            }
        }
    }

    #[test]
    fn disconnect_removes_only_the_exact_managed_entry() {
        let exe = std::env::current_exe().unwrap();
        let program = exe.to_str().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        let disconnect = |host| dispatch_connect(host, None, Some(&path)).unwrap();
        let managed =
            serde_json::json!({"type":"local","command":program,"args":["mcp"],"tools":["*"]});
        let elsewhere = std::env::temp_dir()
            .join("elsewhere")
            .join(exe.file_name().unwrap());
        let variants = [
            (
                "tools read",
                serde_json::json!({"type":"local","command":program,"args":["mcp"],"tools":["read"]}),
            ),
            (
                "tools extra",
                serde_json::json!({"type":"local","command":program,"args":["mcp"],"tools":["*","x"]}),
            ),
            (
                "env",
                serde_json::json!({"type":"local","command":program,"args":["mcp"],"tools":["*"],"env":{"K":"v"}}),
            ),
            (
                "args",
                serde_json::json!({"type":"local","command":program,"args":["mcp","--headless"],"tools":["*"]}),
            ),
            (
                "command",
                serde_json::json!({"type":"local","command":"/elsewhere/deskdive","args":["mcp"],"tools":["*"]}),
            ),
            (
                "standard shape",
                serde_json::json!({"command":program,"args":["mcp"]}),
            ),
            (
                "same file name, other directory",
                serde_json::json!({"type":"local","command":elsewhere.to_str().unwrap(),"args":["mcp"],"tools":["*"]}),
            ),
        ];
        for (label, entry) in variants {
            let raw = format!(
                "{{ \"mcpServers\" :  {{\"other\":{{\"command\":\"keep\"}},\"deskdive\": {entry} }} }}\n"
            );
            fs::write(&path, &raw).unwrap();
            assert_eq!(
                disconnect(HostKind::GithubCopilot),
                AlreadyDisconnected,
                "{label}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), raw, "{label}");
            assert_eq!(
                dispatch_connect(HostKind::GithubCopilot, Some(&exe), Some(&path)).unwrap(),
                AlreadyConnected,
                "{label}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), raw, "{label}");
        }
        let raw = serde_json::json!({"mcpServers":{
            "a":{"command":"keep"},"deskdive":managed,"b":{"type":"local","command":"x","args":[],"tools":["read"]}}});
        fs::write(&path, raw.to_string()).unwrap();
        assert_eq!(disconnect(HostKind::GithubCopilot), Removed);
        let after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            after,
            serde_json::json!({"mcpServers":{"a":raw["mcpServers"]["a"],"b":raw["mcpServers"]["b"]}})
        );
    }

    #[test]
    fn standard_hosts_keep_a_deskdive_entry_with_extra_fields() {
        let exe = std::env::current_exe().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        let raw = serde_json::json!({"mcpServers":{"deskdive":{
            "command":exe.to_str().unwrap(),"args":["mcp"],"env":{"K":"v"}}}})
        .to_string();
        fs::write(&path, &raw).unwrap();
        assert_eq!(
            dispatch_connect(HostKind::ClaudeCode, None, Some(&path)).unwrap(),
            AlreadyDisconnected
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    }

    #[test]
    fn json_registration_preserves_bom_and_unmanaged_entries() {
        use serde_json::{Value, json};
        #[cfg(unix)]
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        let exe = std::env::current_exe().unwrap();
        let wrapper = temp.path().join(exe.file_name().unwrap());
        for host in [HostKind::Antigravity, HostKind::OpenCode] {
            let (mut original, servers, managed, unmanaged) = if host == HostKind::OpenCode {
                (
                    json!({"mcp":{"servers":{"other":{"type":"local","command":["custom"]}},"enabled":true}}),
                    "/mcp/servers",
                    json!({"type":"local","command":[exe,"mcp"],"pool":true,"cwd":exe.parent().unwrap()}),
                    json!({"type":"local","command":[wrapper,"mcp"]}),
                )
            } else {
                (
                    json!({"mcpServers":{"other":{"command":"custom","args":["--other"]}}}),
                    "/mcpServers",
                    json!({"command":exe,"args":["mcp"]}),
                    json!({"command":wrapper,"args":["mcp"]}),
                )
            };
            original["env"] =
                json!({"OPENAI_BASE_URL":"https://example.test/v1","GEMINI_API_KEY":"fixture"});
            original["label"] = json!("保留\u{feff}文本");
            let mut registered = original.clone();
            registered.pointer_mut(servers).unwrap()["deskdive"] = managed;
            let change =
                |add: bool| dispatch_connect(host, add.then_some(exe.as_path()), Some(&path));

            for prefix in ["", "\u{feff}"] {
                fs::write(&path, format!("{prefix}{original}")).unwrap();
                #[cfg(unix)]
                fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
                for (add, expected, config) in [
                    (true, Added, &registered),
                    (true, AlreadyConnected, &registered),
                    (false, Removed, &original),
                    (false, AlreadyDisconnected, &original),
                ] {
                    let before = fs::read_to_string(&path).unwrap();
                    #[cfg(unix)]
                    let inode = fs::metadata(&path).unwrap().ino();
                    assert_eq!(change(add).unwrap(), expected);
                    let saved = fs::read_to_string(&path).unwrap();
                    assert_eq!(saved.starts_with('\u{feff}'), !prefix.is_empty());
                    assert_eq!(
                        serde_json::from_str::<Value>(saved.strip_prefix(prefix).unwrap()).unwrap(),
                        *config
                    );
                    let changed = matches!(expected, Added | Removed);
                    if !changed {
                        assert_eq!(saved, before);
                    }
                    #[cfg(unix)]
                    {
                        let meta = fs::metadata(&path).unwrap();
                        assert_eq!(meta.mode() & 0o777, 0o640);
                        assert_eq!(meta.ino() != inode, changed);
                    }
                }

                let mut custom = original.clone();
                custom.pointer_mut(servers).unwrap()["deskdive"] = unmanaged.clone();
                let raw = format!("{prefix}{custom}");
                fs::write(&path, &raw).unwrap();
                assert_eq!(change(true).unwrap(), AlreadyConnected);
                assert_eq!(change(false).unwrap(), AlreadyDisconnected);
                assert_eq!(fs::read_to_string(&path).unwrap(), raw);
            }

            let malformed = "\u{feff}{\n  \"env\": }";
            fs::write(&path, malformed).unwrap();
            for add in [true, false] {
                let error = change(add).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert!(error.to_string().contains("line 2"), "{error}");
                assert_eq!(fs::read_to_string(&path).unwrap(), malformed);
            }
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<IpcRequest>>);
    impl DaemonIpc for Recorder {
        fn request(
            &self,
            r: IpcRequest,
        ) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
            self.0.lock().unwrap().push(r);
            Box::pin(async { Ok(IpcResponse::Accepted) })
        }
    }
    #[tokio::test]
    async fn reset_never_replays_a_timed_out_mutation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Slow(AtomicUsize);
        impl DaemonIpc for Slow {
            fn request(
                &self,
                req: IpcRequest,
            ) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
                assert!(matches!(req, IpcRequest::ResetSession));
                self.0.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Err(io::ErrorKind::TimedOut.into()) })
            }
        }
        let ipc = Slow(AtomicUsize::new(0));
        let result = dispatch_session(&ipc, SessionCommand::Reset).await;
        assert_eq!(ipc_output(result), Err(ExitStatusCode::Unavailable));
        assert_eq!(ipc.0.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn recording_dispatch_and_exit_codes() {
        use ExitStatusCode::{Blocked, Runtime, Unavailable};
        use deskdive::recording::{RecordingError, RecordingErrorCode::*};
        let ipc = Recorder::default();
        for action in [
            RecordCommand::Start,
            RecordCommand::Status,
            RecordCommand::Stop,
        ] {
            dispatch_record(&ipc, action).await.unwrap();
        }
        assert_eq!(
            *ipc.0.lock().unwrap(),
            [
                IpcRequest::RecordStart,
                IpcRequest::RecordStatus,
                IpcRequest::RecordStop
            ]
        );
        for (kind, code, exit) in [
            (NoFfmpeg, "no_ffmpeg", Unavailable),
            (CleanUnsupported, "clean_unsupported", Unavailable),
            (
                deskdive::recording::RecordingErrorCode::Unavailable,
                "unavailable",
                Unavailable,
            ),
            (DiskFull, "disk_full", Blocked),
            (AlreadyActive, "already_active", Blocked),
            (NotActive, "not_active", Blocked),
            (PermissionDenied, "permission_denied", Blocked),
            (EncoderFailed, "encoder_failed", Runtime),
            (IoError, "io_error", Runtime),
        ] {
            let response = IpcResponse::from(RecordingError::new(kind, "test"));
            assert_eq!(
                response,
                IpcResponse::Error {
                    code: code.into(),
                    message: "test".into()
                }
            );
            assert_eq!(ipc_output(Ok(response)), Err(exit));
        }
    }

    #[tokio::test]
    async fn injected_dispatch() {
        let ipc = Recorder::default();
        let temp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(temp.path(), &Default::default()).unwrap();
        let ledger = JsonlLedger::new(temp.path().to_owned()).unwrap();
        for action in [
            MemoryCommand::List,
            MemoryCommand::Add {
                entry: "readme".into(),
            },
            MemoryCommand::Forget { index: 0 },
            MemoryCommand::Reload,
        ] {
            dispatch_memory(&ipc, &store, action).await.unwrap();
        }
        dispatch_session(&ipc, SessionCommand::Reset).await.unwrap();
        use IpcRequest::*;
        assert!(matches!(
            ipc.0.lock().unwrap().as_slice(),
            [
                MemoryRead { .. },
                MemoryAppend { .. },
                MemoryForget { .. },
                MemoryReload,
                ResetSession,
            ]
        ));
        assert_eq!(dispatch_usage(&ledger, 1).unwrap().records, 0);
        assert!(dispatch_history(&ledger, 1).unwrap().is_empty());
    }
    impl DaemonProcess for Recorder {
        fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn start(&self) -> io::Result<u32> {
            Ok(42)
        }
        fn logs(&self) -> io::Result<Vec<String>> {
            Ok(vec!["ready".to_owned()])
        }
    }
    #[tokio::test]
    async fn management_json_end_to_end() {
        let ipc = Recorder::default();
        let temp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(temp.path(), &Default::default()).unwrap();
        let ledger = JsonlLedger::new(temp.path().to_owned()).unwrap();
        for args in [
            "memory",
            "session reset",
            "usage",
            "history",
            "daemon status",
            "daemon stop",
            "daemon run",
            "daemon start",
            "daemon logs",
        ] {
            let mut cli = Cli::try_parse_from(
                ["deskdive", "--locale", "zh-CN"]
                    .into_iter()
                    .chain(args.split_whitespace())
                    .chain(["--json"]),
            )
            .unwrap();
            let response =
                dispatch_management(&mut cli, &AppConfig::default(), &ipc, &ipc, &ledger, &store)
                    .await
                    .unwrap()
                    .unwrap();
            let mut out = Vec::new();
            write_json(&mut out, &response).unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&out).unwrap(),
                response
            );
            assert!(!out.contains(&27));
            assert_eq!(out.iter().filter(|v| **v == b'\n').count(), 1);
            match args {
                "usage" => assert_eq!(response["records"], 0),
                "history" => assert_eq!(response, serde_json::json!([])),
                "daemon start" => assert_eq!(response["pid"], 42),
                "daemon logs" => assert_eq!(response["logs"][0], "ready"),
                "daemon run" => assert_eq!(response["state"], "stopped"),
                _ => assert_eq!(response, "accepted"),
            }
        }
        assert!(
            ipc.0
                .lock()
                .unwrap()
                .ends_with(&[IpcRequest::StatusCurrent, IpcRequest::Shutdown])
        );
    }

    #[tokio::test]
    async fn ipc_permission_denied_is_distinguished_from_stopped_daemon() {
        struct DeniedIpc {
            os_error: Option<i32>,
        }
        impl DaemonIpc for DeniedIpc {
            fn request(
                &self,
                _: IpcRequest,
            ) -> futures::future::BoxFuture<'_, io::Result<IpcResponse>> {
                let err = match self.os_error {
                    Some(code) => io::Error::from_raw_os_error(code),
                    None => io::Error::from(io::ErrorKind::PermissionDenied),
                };
                Box::pin(async move { Err(err) })
            }
        }
        impl DaemonProcess for DeniedIpc {
            fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>> {
                Box::pin(async { Ok(()) })
            }
            fn start(&self) -> io::Result<u32> {
                Ok(1)
            }
            fn logs(&self) -> io::Result<Vec<String>> {
                Ok(vec![])
            }
        }

        // Absent daemon remains Unavailable (exit code 4).
        for absent in [io::ErrorKind::NotFound, io::ErrorKind::ConnectionRefused] {
            assert_eq!(
                ipc_output(Err(io::Error::from(absent))),
                Err(ExitStatusCode::Unavailable)
            );
            let err = ipc_management_output(Err(io::Error::from(absent))).unwrap_err();
            assert_eq!(err.code, ExitStatusCode::Unavailable);
            assert!(err.json.is_none());
        }

        // Transport PermissionDenied maps to Blocked (exit code 5) with structured permission_denied.
        #[cfg(windows)]
        let denied_os_error = Some(5); // ERROR_ACCESS_DENIED
        #[cfg(unix)]
        let denied_os_error = Some(libc::EACCES);
        #[cfg(not(any(windows, unix)))]
        let denied_os_error: Option<i32> = None;

        let synthetic_denied =
            ipc_management_output(Err(io::Error::from(io::ErrorKind::PermissionDenied)))
                .unwrap_err();
        assert_eq!(synthetic_denied.code, ExitStatusCode::Blocked);
        let synthetic_detail = synthetic_denied.detail.as_deref().unwrap();
        assert!(
            synthetic_detail.starts_with("IPC permission denied. "),
            "{synthetic_detail}"
        );
        assert_eq!(synthetic_denied.json.unwrap()["error"], "permission_denied");

        let raw_denied = || match denied_os_error {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::from(io::ErrorKind::PermissionDenied),
        };
        assert_eq!(raw_denied().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(ipc_output(Err(raw_denied())), Err(ExitStatusCode::Blocked));

        let mgmt = ipc_management_output(Err(raw_denied())).unwrap_err();
        assert_eq!(mgmt.code, ExitStatusCode::Blocked);
        let detail = mgmt.detail.as_deref().unwrap();
        assert!(detail.contains("IPC permission denied"), "{detail}");
        if let Some(code) = denied_os_error {
            assert!(detail.contains(&format!("OS error {code}")), "{detail}");
        }
        let body = mgmt.json.unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"], "permission_denied");
        assert_eq!(body["detail"], detail);

        // Management commands (daemon status/stop, session, record, memory) all preserve Blocked.
        let ipc = DeniedIpc {
            os_error: denied_os_error,
        };
        let temp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(temp.path(), &Default::default()).unwrap();
        let ledger = JsonlLedger::new(temp.path().to_owned()).unwrap();
        for args in [
            "daemon status",
            "daemon stop",
            "session status",
            "record status",
            "memory",
        ] {
            let mut cli =
                Cli::try_parse_from(["deskdive"].into_iter().chain(args.split_whitespace()))
                    .unwrap();
            let err =
                dispatch_management(&mut cli, &AppConfig::default(), &ipc, &ipc, &ledger, &store)
                    .await
                    .unwrap_err();
            assert_eq!(err.code, ExitStatusCode::Blocked, "{args}");
            assert_eq!(err.json.unwrap()["error"], "permission_denied", "{args}");
        }

        // IpcHost::attach must propagate PermissionDenied instead of treating it as daemon-not-running.
        let attached = deskdive::host::IpcHost::attach(std::sync::Arc::new(DeniedIpc {
            os_error: denied_os_error,
        }))
        .await;
        assert!(matches!(
            attached,
            Err(deskdive::host::HostError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied
        ));
    }
}

fn management(home: &std::path::Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .args(args)
        .arg("--json");
    cmd
}

#[cfg(unix)]
#[test]
fn memory_file_and_editor_permission_denied_are_local_failures() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let editor = home.path().join("not-executable");
    std::fs::write(&editor, "").unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut command = management(home.path(), &["memory", "edit"]);
    command.arg("--editor").arg(editor);
    let editor_error = json_result(command, 1);

    let file = home.path().join(".config/deskdive/memory/default.md");
    std::fs::write(&file, "").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let file_error = json_result(management(home.path(), &["memory"]), 1);
    for body in [editor_error, file_error] {
        assert_eq!(body["error"], "runtime");
        assert!(!body["detail"].as_str().unwrap().contains("IPC"));
    }
}

fn json_result(mut cmd: Command, code: i32) -> serde_json::Value {
    let output = cmd.output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{cmd:?} {output:?}");
    assert_eq!(
        output.stdout.iter().filter(|b| **b == b'\n').count(),
        1,
        "{output:?}"
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn invalid_review_policy_exits_with_usage_even_if_stderr_is_broken() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = Command::new(BIN)
        .args(["mcp", "--review-policy", "unattended", "--print-config"])
        .stderr(writer)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

#[test]
fn legacy_approval_settings_load_with_a_warning_before_explicit_migration() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("settings.toml");
    for field in [
        "[control]\nexecution_mode='step_confirm'",
        "[control]\nexecution_mode='step-confirm'",
        "[policy.external]\nprogram='policy-helper'",
        "[policy]\nreview_actions=['click']",
        "[policy]\nrequire_verified_non_protected_entry=true",
        "[control]\nunknown_text_focus='confirm'",
        "[control.background_actions]\nenabled=true\nallowed_apps=['editor']\nconfirm='always'",
    ] {
        let source = format!("version=1\n{field}\n");
        std::fs::write(&path, &source).unwrap();
        let request = |args: &[&str]| {
            let mut cmd = management(home.path(), args);
            cmd.arg("--config").arg(&path);
            cmd
        };
        let output = request(&["config", "show", "--effective"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{field} {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.matches("warning: legacy approval").count(),
            1,
            "{stderr}"
        );
        assert!(!stderr.contains("policy-helper"));
        let loaded: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        if field.contains("execution_mode") {
            assert!(stderr.contains("step_confirm maps to Plan"), "{stderr}");
            assert_eq!(loaded["control"]["task_kind"], "plan");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        let diff = json_result(request(&["config", "migrate", "--preview"]), 0);
        assert_eq!(diff["changed"], true);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        let result = json_result(request(&["config", "migrate", "--apply"]), 0);
        assert_eq!(
            std::fs::read_to_string(result["backup"].as_str().unwrap()).unwrap(),
            source
        );
        let effective = json_result(request(&["config", "show", "--effective"]), 0);
        assert_eq!(effective["version"], 2);
        assert_eq!(effective, loaded);
    }
}

#[test]
fn boundary_edits_preserve_auto_routes_and_unrelated_settings() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let run = |args: &[&str], code| {
        let mut cmd = management(home.path(), &["config"]);
        cmd.args(args)
            .arg("--config")
            .arg(&path)
            .env("DEEPSEEK_API_KEY", "fixture")
            .env_remove("GEMINI_API_KEY");
        json_result(cmd, code)
    };
    for edit in [
        &["block-app", "editor"][..],
        &["private-app", "private"],
        &["block-region", "primary", "1", "2", "3", "4"],
    ] {
        assert_eq!(run(edit, 0)["changed"], true);
        assert_eq!(run(edit, 0)["changed"], false);
    }
    let old = std::fs::read_to_string(&path).unwrap();
    assert!(
        old.contains("version = 2") && !old.contains("[routing]"),
        "{old}"
    );
    let config = run(&["show", "--effective"], 0);
    assert_eq!(config["routing"]["brain"], "fast");
    #[cfg(target_os = "linux")]
    if let Some((_display, mut command)) = isolated_display() {
        // The private app rule needs a backend that enforces capture exclusions.
        let out = command
            .args([
                "run",
                "--headless",
                "--text-only",
                "--task-kind",
                "plan",
                "--config",
            ])
            .arg(&path)
            .env("HOME", home.path())
            .env("DEEPSEEK_API_KEY", "fixture")
            .env_remove("GEMINI_API_KEY")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && !stderr.contains("No brain selected"),
            "{out:?}"
        );
        assert!(
            stderr.contains("task_kind=plan") && stderr.contains("blocked_regions=1"),
            "{stderr}"
        );
        assert!(!stderr.contains("fixture") && !stderr.contains("org.local."));
    }
    assert_eq!(config["control"]["task_kind"], "run");
    assert_eq!(config["boundaries"]["blocked_apps"][0], "editor");
    assert_eq!(config["boundaries"]["private_apps"][0], "private");
    assert_eq!(config["boundaries"]["blocked_regions"][0]["width"], 3);
    assert_eq!(config["boundaries"]["protect_password_managers"], true);
    assert_eq!(config["privacy"]["allow_desktop"], false);
    assert_eq!(config["privacy"]["excluded_apps"], serde_json::json!([]));
    assert!(!config.to_string().contains("fixture"));
    run(&["block-region", "primary", "4294967295", "0", "1", "1"], 3);
    run(&["block-region", "primary", "1", "0", "0", "1"], 3);
    run(&["private-app", "*"], 3);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
    std::fs::write(
        &path,
        format!("{old}\n[routing]\nbrain='disabled' # explicit\n"),
    )
    .unwrap();
    for edit in [
        &["unblock-app", "editor"][..],
        &["unblock-region", "primary", "1", "2", "3", "4"],
    ] {
        assert_eq!(run(edit, 0)["changed"], true);
        assert_eq!(run(edit, 0)["changed"], false);
    }
    let config = run(&["show", "--effective"], 0);
    assert_eq!(config["routing"]["brain"], "disabled");
    assert_eq!(config["boundaries"]["blocked_apps"], serde_json::json!([]));
    assert_eq!(
        config["boundaries"]["blocked_regions"],
        serde_json::json!([])
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("brain='disabled' # explicit")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn top_level_stop_sends_only_owner_stop() {
    use deskdive::daemon::{IpcRequest, IpcResponse};
    let out = ipc_command("stop", &["--json"], IpcRequest::Stop, IpcResponse::Accepted).await;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        r#""accepted""#
    );
}

#[cfg(unix)]
#[tokio::test]
async fn session_status_projects_legacy_step_confirm_to_plan() {
    use deskdive::{
        daemon::{IpcRequest, IpcResponse},
        i18n::{I18nCatalog, Locale, MsgKey},
    };
    let review = serde_json::json!({
        "review_policy": "standard", "app_scope": "denylist",
        "require_verified_non_protected_entry": true, "local_resume_required": false
    });
    let status = serde_json::from_value(serde_json::json!({
        "session": {
            "state": "ready", "session_id": "active", "generation_id": 1,
            "scene_revision": 0, "next_seq": 1,
            "supervision": {
                "surface": "native", "external_working": false, "hold": "free",
                "hud_visible": true, "confirmation_available": true, "frame_tap": "unavailable",
                "companion": {}, "companion_connected": false, "review": review
            }
        },
        "settings": {"mode": "step_confirm"}
    }))
    .unwrap();
    let output = ipc_command(
        "session",
        &["status", "--locale", "zh-CN"],
        IpcRequest::StatusCurrent,
        IpcResponse::Status(status),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let ui = I18nCatalog::new(Locale::ZhCn);
    assert!(
        text.contains(ui.text(MsgKey::PanelMode)) && text.contains("plan"),
        "{text}"
    );
    assert!(!text.contains("步步确认"));
    for field in review.as_object().unwrap().keys() {
        assert!(!text.contains(field), "{text}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn attached_console_discloses_task_kind_stop_and_local_handoff() {
    use deskdive::{
        daemon::{IpcRequest, IpcResponse},
        i18n::{I18nCatalog, Locale, MsgKey},
    };
    let status = serde_json::from_value(serde_json::json!({
        "session": {
            "state": "paused", "session_id": "active", "generation_id": 1,
            "scene_revision": 0, "next_seq": 1,
            "supervision": {
                "surface": "native", "external_working": false, "hold": "free",
                "hud_visible": true, "confirmation_available": true, "frame_tap": "unavailable",
                "companion": {}, "companion_connected": false,
                "review": {
                    "review_policy":"unattended", "app_scope":"allowlist",
                    "require_verified_non_protected_entry":true, "local_resume_required":true,
                    "handoff_ready":false
                }
            }
        },
        "settings": {"locale": "de"},
        "instance": {"pid":1,"nonce":uuid::Uuid::new_v4(),"protocol_version":2}
    }))
    .unwrap();
    let reply = IpcResponse::Status(status);
    let output = ipc_session(
        "run",
        &["--headless"],
        [
            (IpcRequest::StatusCurrent, reply.clone()),
            (IpcRequest::StatusCurrent, reply),
        ],
        b"/quit\n",
        0o600,
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stderr).unwrap();
    let ui = I18nCatalog::new(Locale::De);
    assert!(
        text.contains(ui.text(MsgKey::HandoffPendingNotice)),
        "{text}"
    );
    assert!(text.contains("task_kind=run") && text.contains("deskdive stop"));
}

#[cfg(unix)]
#[tokio::test]
async fn attaching_cannot_silently_turn_a_plan_into_a_run() {
    use deskdive::daemon::{IpcRequest, IpcResponse};
    let status = serde_json::from_value(serde_json::json!({
        "session":{"state":"ready","session_id":"active","generation_id":1,"scene_revision":0,"next_seq":1},
        "settings":{"mode":"standard"},
        "instance":{"pid":1,"nonce":uuid::Uuid::new_v4(),"protocol_version":2}
    })).unwrap();
    let reply = IpcResponse::Status(status);
    let out = ipc_session(
        "plan",
        &["--headless", "--prompt", "test"],
        [
            (IpcRequest::StatusCurrent, reply.clone()),
            (IpcRequest::StatusCurrent, reply),
        ],
        b"",
        0o600,
    )
    .await;
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("different task kind"));
}

#[cfg(target_os = "linux")]
#[test]
fn standalone_mcp_loads_legacy_settings_once_and_preserves_json_rpc() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".config/deskdive");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("deskdive.toml");
    for (setting, kind) in [
        ("review_policy='standard'", "run"),
        ("review_policy='reduced'", "run"),
        ("review_policy='unattended'", "run"),
        ("execution_mode='step-confirm'", "plan"),
    ] {
        let source = format!("version=1\n[control]\n{setting}\nunknown_text_focus='confirm'\n");
        std::fs::write(&path, &source).unwrap();
        let mut cmd = Command::new(BIN);
        cmd.env("HOME", home.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .args(["mcp", "--headless"]);
        let (status, stderr, frames) = serve_mcp(
            cmd,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_status","arguments":{}}}
"#,
        );
        assert!(status.success(), "{stderr}");
        assert_eq!(frames.len(), 2);
        assert_eq!(
            stderr.matches("migrated_in_memory=true").count(),
            1,
            "{stderr}"
        );
        assert!(stderr.contains(&format!("task_kind={kind}")) && stderr.contains("SIGUSR1"));
        assert!(!stderr.contains("double-Esc") && !stderr.contains("HUD Stop"));
        assert_eq!(
            frames[1]["result"]["structuredContent"]["host_capabilities"]["confirmation"],
            false
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stop_and_sigusr1_stop_the_headless_owner_while_stdin_is_open() {
    use std::{process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, BufReader};
    for signal in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(BIN)
            .args(["guide", "--headless", "--text-only"])
            .env("HOME", home.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("DEEPSEEK_API_KEY")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.contains("SIGUSR1") {
                    assert!(
                        line.contains("task_kind=guide")
                            && line.contains("deskdive stop")
                            && !line.contains("double-Esc")
                    );
                    if signal {
                        assert!(
                            Command::new("kill")
                                .args(["-USR1", &child.id().unwrap().to_string()])
                                .status()
                                .unwrap()
                                .success()
                        );
                    } else {
                        let invalid = home.path().join("invalid.toml");
                        std::fs::write(&invalid, "[control]\nexecution_mode=false").unwrap();
                        let stopped = tokio::process::Command::new(BIN)
                            .args(["stop", "--json", "--config"])
                            .arg(invalid)
                            .env("HOME", home.path())
                            .env_remove("DISPLAY")
                            .env_remove("WAYLAND_DISPLAY")
                            .output()
                            .await
                            .unwrap();
                        assert!(stopped.status.success(), "{stopped:?}");
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&stopped.stdout).unwrap(),
                            "accepted"
                        );
                    }
                    assert!(child.wait().await.unwrap().success());
                    return;
                }
            }
            panic!("No signal channel advertised");
        })
        .await
        .unwrap();
        drop(stdin);
    }
}

#[cfg(unix)]
#[test]
fn owner_rejects_linked_config_before_opening_a_provider() {
    let dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let path = dir.path().join("app.toml");
    std::fs::write(&path, format!("version=1\n[routing]\nbrain='worker'\n[providers.worker]\nkind='ollama'\nendpoint='http://{}'\nmodel='local'\n", listener.local_addr().unwrap())).unwrap();
    let link = dir.path().join("link.toml");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let out = Command::new(BIN)
        .env("HOME", dir.path())
        .args([
            "run",
            "--headless",
            "--text-only",
            "--prompt",
            "hello",
            "--config",
        ])
        .arg(link)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Cannot read configuration"));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[cfg(target_os = "linux")]
#[test]
fn headless_mcp_starts_with_redirected_home_and_no_project_config_discovery() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("deskdive.toml"), "version = 99\n").unwrap();
    let start = || {
        let mut command = Command::new(BIN);
        command
            .args(["mcp", "--headless"])
            .current_dir(project.path())
            .env("HOME", home.path())
            .env("DESKDIVE_REVIEW_POLICY", "unattended")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION");
        let (status, stderr, frames) = serve_mcp(command, LIST_TOOLS);
        assert!(status.success(), "{stderr}");
        assert_six_mcp_tools(&frames[1]);
    };
    start();
    let dir = home.path().join(".config/deskdive");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("deskdive.toml"),
        "version = 1\n[control]\nreview_policy = 'standard'\n",
    )
    .unwrap();
    start();

    let mut explicit = management(
        home.path(),
        &["mcp", "--headless", "--config", "./deskdive.toml"],
    );
    explicit.current_dir(project.path());
    let result = explicit.output().unwrap();
    assert_eq!(result.status.code(), Some(3));
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Unsupported configuration version"));
}

#[cfg(unix)]
#[test]
fn explicit_config_edits_reject_a_symlink_and_preserve_its_target() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("original.toml");
    let link = home.path().join("linked.toml");
    let source = "version = 1\n";
    std::fs::write(&target, source).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut command = management(
        home.path(),
        &[
            "provider", "add", "lab", "--kind", "ollama", "--model", "alpha",
        ],
    );
    command.arg("--config").arg(&link);
    let result = json_result(command, 3);
    assert_eq!(result["error"], "config");
    assert!(
        result["detail"]
            .as_str()
            .unwrap()
            .contains("permission denied")
    );
    assert!(link.is_symlink());
    assert_eq!(std::fs::read_to_string(target).unwrap(), source);
}

#[cfg(target_os = "linux")]
#[test]
fn explicit_config_rejects_linked_or_non_private_credentials_before_network() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let home = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = home.path().join("explicit.toml");
    std::fs::write(
        &config,
        format!(
            "version=1\n[routing]\nbrain='lab'\n[providers.lab]\nkind='openai'\nmodel='test'\n\
             endpoint='http://{}/v1'\napi_key_env='DESKDIVE_CLI_TEST_KEY'\ntimeout_secs=1\n",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let env = home.path().join(".config/deskdive/env");
    std::fs::create_dir_all(env.parent().unwrap()).unwrap();
    let target = home.path().join("credentials");
    std::fs::write(&target, "DESKDIVE_CLI_TEST_KEY='private-sentinel'\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&target, &env).unwrap();
    let run = || {
        let mut command = management(
            home.path(),
            &["run", "--headless", "--text-only", "--prompt", "hello"],
        );
        command
            .arg("--config")
            .arg(&config)
            .env_remove("DESKDIVE_CLI_TEST_KEY")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION");
        let result = json_result(command, 4);
        assert_eq!(result["error"], "unavailable");
        assert!(
            result["detail"]
                .as_str()
                .unwrap()
                .contains("permission denied")
        );
        assert!(!result.to_string().contains("private-sentinel"));
        assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    };
    run();
    std::fs::rename(&target, &env).unwrap();
    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o644)).unwrap();
    run();
}

#[test]
fn provider_edit_drops_a_gemini_voice_the_new_protocol_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("custom.toml");
    std::fs::write(
        &file,
        r#"version = 1
[routing]
speech = "passthrough"
brain = "live"
[providers.live]
kind = "gemini-live"
voice = "Kore" # chosen
[providers.spare]
kind = "gemini-live"
voice = "Kore"
[providers.stale]
kind = "gemini-http"
model = "old"
voice = "Kore"
[providers.pinned]
kind = "gemini-live"
protocol = "gemini-live"
voice = "Kore"
"#,
    )
    .unwrap();
    let run = |args: &[&str]| {
        let mut cmd = management(dir.path(), args);
        cmd.arg("--config")
            .arg(&file)
            .env_remove("DESKDIVE_SESSION");
        json_result(cmd, 0)
    };
    let edit = |args: &[&str]| {
        run(&[&["provider", "edit"], args].concat());
        run(&["provider", "list"])["providers"].clone()
    };

    let kept = edit(&["live", "--model", "fixture"]);
    assert_eq!(kept["live"]["voice"], "Kore");
    assert!(std::fs::read_to_string(&file).unwrap().contains("# chosen"));

    let moved = edit(&["live", "--rename", "http", "--kind", "gemini-http"]);
    assert_eq!(moved["http"]["kind"], "gemini-http");
    assert!(moved["http"].get("voice").is_none());

    let decisions = edit(&["spare", "--kind", "gemini-decisions", "--model", "fixture"]);
    assert!(decisions["spare"].get("voice").is_none());

    let cleaned = edit(&["stale", "--model", "new"]);
    assert!(cleaned["stale"].get("voice").is_none());
    run(&["provider", "route", "brain", "stale"]);

    let pinned = edit(&["pinned", "--kind", "gemini-http"]);
    assert_eq!(pinned["pinned"]["voice"], "Kore");
    let ignored = edit(&["pinned", "--protocol", "openai-chat", "--model", "fixture"]);
    assert!(ignored["pinned"].get("voice").is_none());
}

#[test]
fn preview_is_read_only_and_provider_edits_round_trip_through_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("custom.toml");
    let legacy =
        "# keep\n[routing]\nspeech='disabled'\nbrain='disabled'\nmotor='direct'\nverify='os'\n";
    std::fs::write(&file, legacy).unwrap();
    let run = |args: &[&str], code| {
        let mut cmd = management(dir.path(), args);
        cmd.arg("--config").arg(&file);
        json_result(cmd, code)
    };
    let diff = run(&["config", "migrate", "--preview"], 0);
    assert!(diff["diff"].as_str().unwrap().contains("+version = 2"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), legacy);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let result = run(&["config", "migrate", "--apply"], 0);
    assert_eq!(
        std::fs::read_to_string(result["backup"].as_str().unwrap()).unwrap(),
        legacy
    );
    run(
        &[
            "provider", "add", "lab", "--kind", "ollama", "--model", "alpha",
        ],
        0,
    );
    run(&["provider", "route", "brain", "lab", "--model", "beta"], 0);
    run(
        &[
            "provider",
            "edit",
            "lab",
            "--rename",
            "desktop",
            "--endpoint",
            "http://127.0.0.1:11434",
        ],
        0,
    );
    let current = run(&["config", "show"], 0);
    assert_eq!(
        current["routing"]["brain"],
        serde_json::json!({"provider":"desktop","model":"beta"})
    );
    assert_eq!(current["providers"]["desktop"]["model"], "alpha");
    assert_eq!(
        run(&["provider", "list"], 0)["providers"],
        current["providers"]
    );
    let before = std::fs::read_to_string(&file).unwrap();
    assert!(before.contains("# keep"));
    assert_eq!(
        run(&["provider", "remove", "desktop"], 3)["error"],
        "config"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    run(&["provider", "route", "brain", "disabled"], 0);
    run(&["provider", "remove", "desktop"], 0);
    assert_eq!(
        run(&["provider", "list"], 0)["providers"],
        serde_json::json!({})
    );
}

#[test]
fn credentials_are_read_from_stdin_and_never_echoed_in_management_output() {
    use std::{io::Write, process::Stdio};
    let dir = tempfile::tempdir().unwrap();
    let mut set = management(dir.path(), &["credential", "set", "work", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    set.stdin
        .take()
        .unwrap()
        .write_all(b"private-value\n")
        .unwrap();
    let output = set.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["stored"],
        true
    );
    for stream in [output.stdout, output.stderr] {
        assert!(!String::from_utf8_lossy(&stream).contains("private-value"));
    }
    let run = |args: &[&str]| json_result(management(dir.path(), args), 0);
    assert_eq!(
        run(&["credential", "list"]),
        serde_json::json!({"credentials":["work"]})
    );
    run(&["credential", "remove", "work"]);
    assert_eq!(
        run(&["credential", "list"])["credentials"],
        serde_json::json!([])
    );
    assert!(!dir.path().join(".config/deskdive/deskdive.toml").exists());
}

#[cfg(unix)]
#[test]
fn standalone_memory_editor_keeps_json_clean_and_rejects_token_assignments() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let editor = dir.path().join("test editor");
    std::fs::write(
        &editor,
        "#!/bin/sh\necho editor-output\necho hello > \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o700)).unwrap();
    let run = |args: &[&str], code| json_result(management(dir.path(), args), code);
    let result = run(&["memory", "edit", "--editor", editor.to_str().unwrap()], 0);
    assert_eq!(result["memory"]["entries"], serde_json::json!(["hello"]));
    run(&["memory", "add", "Token: sample"], 3);
    run(&["memory", "add", "theme"], 0);
    let next = run(&["memory", "forget", "0"], 0);
    assert_eq!(next["memory"]["entries"], serde_json::json!(["theme"]));
    assert_eq!(run(&["memory", "list"], 0), next);
}

#[test]
fn malformed_configuration_has_one_machine_result_and_exit_three() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.toml");
    std::fs::write(&path, "version = 1\n[routing]\nbrain = [private-sentinel").unwrap();
    for args in [
        &["config", "show"][..],
        &["provider", "list"],
        &["doctor", "--auth"],
        &["run", "--headless"],
        &["mcp"],
        &["daemon", "run"],
        &["memory", "list"],
    ] {
        let mut cmd = management(dir.path(), args);
        cmd.arg("--config").arg(&path);
        if args[0] == "mcp" {
            let output = cmd.output().unwrap();
            assert_eq!(output.status.code(), Some(3));
            assert!(output.stdout.is_empty());
            assert!(!String::from_utf8_lossy(&output.stderr).contains("private-sentinel"));
        } else {
            let json = json_result(cmd, 3);
            assert!(!json.to_string().contains("private-sentinel"));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn standalone_mcp_discovers_tools_without_model_keys_and_sigint_exits_130() {
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("remote.toml");
    std::fs::write(&path,"version=1\n[routing]\nbrain='cloud'\nspeech='voice'\ndecide='cloud'\n[providers.cloud]\nkind='openai'\nmodel='test-model'\napi_key_env='TEST_ABSENT'\n[providers.voice]\nkind='openai-transcribe'\nmodel='whisper-1'\napi_key_env='TEST_ABSENT'\n").unwrap();
    let mut child = Command::new(BIN)
        .args(["mcp", "--headless", "--config"])
        .arg(&path)
        .env("HOME", dir.path())
        .env_remove("TEST_ABSENT")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(b"{\"id\":1,\"jsonrpc\":\"2.0\",\"method\":\"tools/list\"}\n")
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_six_mcp_tools(&reply);
    assert!(
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(child.wait().unwrap().code(), Some(130));
    drop(stdin);
}

#[cfg(target_os = "linux")]
#[test]
fn detached_logging_uses_only_the_child_writer_and_sigterm_drains_it() {
    use std::{
        fs,
        process::Stdio,
        time::{Duration, Instant},
    };
    let Some((_display, mut cmd)) = isolated_display() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let display = format!(":{}", _display.number);
    let paths = deskdive::runtime_scope::RuntimePaths::for_root(
        deskdive::runtime_scope::RuntimePaths::resolve()
            .unwrap()
            .root
            .clone(),
        deskdive::runtime_scope::RuntimeScope::from_display(&display),
    );
    let run = &paths.scoped;
    let _ = fs::remove_file(run.join("daemon.log"));
    cmd.env_remove("WAYLAND_DISPLAY")
        .env("XDG_SESSION_TYPE", "x11");
    let file = run.join("resident.jsonl");
    let foreground = home.path().join("foreground.jsonl");
    let start = cmd
        .env("HOME", home.path())
        .env_remove("RUST_LOG")
        .args([
            "--hud",
            "auto",
            "--log",
            "daemon=debug",
            "--log-format",
            "jsonl",
            "--log-file",
            "resident.jsonl",
            "daemon",
            "start",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(start.status.success(), "{start:?}");
    let pid = serde_json::from_slice::<serde_json::Value>(&start.stdout).unwrap()["pid"]
        .as_u64()
        .unwrap();
    let command = || {
        let mut cmd = Command::new(BIN);
        cmd.env("HOME", home.path())
            .env_remove("RUST_LOG")
            .env("DISPLAY", &display)
            .env("XAUTHORITY", _display.authority.path())
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_SESSION_TYPE", "x11");
        cmd
    };
    let stderr = fs::read_link(format!("/proc/{pid}/fd/2"));
    let logs = command()
        .args(["daemon", "logs", "--json", "--log-file", "resident.jsonl"])
        .output()
        .unwrap();
    let conflict = cmd.output().unwrap();
    let stop = command()
        .args(["daemon", "stop", "--json"])
        .output()
        .unwrap();
    assert!(stop.status.success(), "{stop:?}");
    assert_eq!(stderr.unwrap(), std::path::Path::new("/dev/null"));
    assert!(!conflict.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&conflict.stdout).unwrap()["detail"]["stage"],
        "logging"
    );
    assert!(!run.join("daemon.log").exists());
    assert!(logs.status.success() && file.exists());
    let response: serde_json::Value = serde_json::from_slice(&logs.stdout).unwrap();
    assert!(response["logs"].as_array().unwrap().iter().any(|line|
        serde_json::from_str::<serde_json::Value>(line.as_str().unwrap()).unwrap()["fields"]["message"]=="daemon_ready"));
    let until = Instant::now() + Duration::from_secs(5);
    // Unbinding the socket precedes dropping the resident's desktop claim.
    while paths.endpoint.exists()
        || matches!(
            deskdive::control::DesktopClaim::try_acquire_paths(&paths),
            Err(deskdive::control::ClaimError::Busy(_))
        )
    {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut child = command()
        .envs(cmd.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
        .args([
            "daemon",
            "run",
            "--hud",
            "auto",
            "--log",
            "info",
            "--log-format",
            "jsonl",
            "--log-file",
        ])
        .arg(&foreground)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !fs::read_to_string(&foreground).is_ok_and(|s| s.contains("daemon_ready")) {
        if child.try_wait().unwrap().is_some() || Instant::now() > until {
            let _ = child.kill();
            panic!("{:?}", child.wait_with_output().unwrap());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        command()
            .args(["daemon", "status", "--json"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let result = child.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(143), "{result:?}");
    assert!(result.stdout.is_empty());
    assert!(!run.join("deskdive.sock").exists());
    let lock = fs::File::open(foreground.with_extension("jsonl.lock")).unwrap();
    lock.try_lock().unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tui_interrupt_restores_both_the_wizard_and_live_console() {
    use std::{process::Stdio, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for configured in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/deskdive/deskdive.toml");
        if configured {
            std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
            std::fs::write(cfg, "version=1\n").unwrap();
        }
        let mut child = match tokio::process::Command::new("script")
            .args([
                "-qefc",
                &format!("stty rows 32 cols 100; exec '{BIN}' --log debug --log-file tui.log ui"),
                "/dev/null",
            ])
            .env("TERM", "xterm-256color")
            .env("HOME", home.path())
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => panic!("{e}"),
        };
        tokio::time::timeout(Duration::from_secs(8), async {
            let mut output = Vec::new();
            let mut terminal = child.stdout.take().unwrap();
            let mut buffer = [0; 4096];
            while !output.windows(8).any(|w| w == b"\x1b[?1049h") {
                let n = terminal.read(&mut buffer).await.unwrap();
                assert_ne!(n, 0, "{}", String::from_utf8_lossy(&output));
                output.extend_from_slice(&buffer[..n]);
            }
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"\x03")
                .await
                .unwrap();
            terminal.read_to_end(&mut output).await.unwrap();
            assert_eq!(child.wait().await.unwrap().code(), Some(130));
            assert!(output.windows(8).any(|w| w == b"\x1b[?1049l"));
            assert!(
                std::fs::read_to_string(
                    deskdive::runtime_scope::RuntimePaths::resolve()
                        .unwrap()
                        .scoped
                        .join("tui.log")
                )
                .unwrap()
                .contains("logging_started")
            );
        })
        .await
        .unwrap();
    }
}

fn copilot(
    home: &std::path::Path,
    cwd: &std::path::Path,
    copilot_home: Option<&str>,
    args: &[&str],
) -> std::process::Output {
    let mut cmd = management(home, args);
    cmd.current_dir(cwd).env_remove("COPILOT_HOME");
    if let Some(value) = copilot_home {
        cmd.env("COPILOT_HOME", value);
    }
    cmd.output().unwrap()
}

fn copilot_entry_of(path: &std::path::Path) -> serde_json::Value {
    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    config["mcpServers"]["deskdive"].clone()
}

fn is_empty_dir(path: &std::path::Path) -> bool {
    std::fs::read_dir(path).unwrap().next().is_none()
}

#[test]
fn copilot_home_selects_the_config_for_connect_repeat_and_disconnect() {
    let (home, cwd, ch) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let chs = ch.path().to_str().unwrap();
    let file = ch.path().join("mcp-config.json");
    let run = |args: &[&str]| copilot(home.path(), cwd.path(), Some(chs), args);

    let out = run(&["connect", "github-copilot"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let entry = copilot_entry_of(&file);
    assert_eq!(entry["type"], "local");
    assert_eq!(entry["args"], serde_json::json!(["mcp"]));
    assert_eq!(entry["tools"], serde_json::json!(["*"]));
    assert_eq!(entry.as_object().unwrap().len(), 4);
    assert!(std::path::Path::new(entry["command"].as_str().unwrap()).is_absolute());
    let written = std::fs::read_to_string(&file).unwrap();

    let out = run(&["connect", "copilot"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), written);

    let out = run(&["disconnect", "copilot"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(copilot_entry_of(&file).is_null());
    let out = run(&["disconnect", "github-copilot"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");

    assert!(!home.path().join(".copilot").exists() && is_empty_dir(cwd.path()));
}

#[test]
fn host_config_beats_copilot_home_even_when_it_is_relative() {
    for copilot_home in [Some("relative/dir"), None, Some("")] {
        let (home, cwd, other) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let file = other.path().join("explicit.json");
        let fs = file.to_str().unwrap();
        let run = |args: &[&str]| copilot(home.path(), cwd.path(), copilot_home, args);
        let out = run(&["connect", "copilot", "--host-config", fs]);
        assert_eq!(out.status.code(), Some(0), "{copilot_home:?} {out:?}");
        assert_eq!(copilot_entry_of(&file)["type"], "local");
        let out = run(&["disconnect", "copilot", "--host-config", fs]);
        assert_eq!(out.status.code(), Some(0), "{copilot_home:?} {out:?}");
        assert!(copilot_entry_of(&file).is_null());
        assert!(!home.path().join(".copilot").exists() && is_empty_dir(cwd.path()));
    }
    let (home, cwd, ch, other) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let file = other.path().join("explicit.json");
    let out = copilot(
        home.path(),
        cwd.path(),
        ch.path().to_str(),
        &[
            "connect",
            "copilot",
            "--host-config",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(file.exists() && is_empty_dir(ch.path()) && !home.path().join(".copilot").exists());
}

#[test]
fn blank_copilot_home_falls_back_to_the_default_under_home() {
    for blank in ["", " ", " \t  "] {
        let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = home.path().join(".copilot").join("mcp-config.json");
        let run = |args: &[&str]| copilot(home.path(), cwd.path(), Some(blank), args);
        let out = run(&["connect", "github-copilot"]);
        assert_eq!(out.status.code(), Some(0), "{blank:?} {out:?}");
        assert_eq!(copilot_entry_of(&file)["type"], "local", "{blank:?}");
        let out = run(&["disconnect", "github-copilot"]);
        assert_eq!(out.status.code(), Some(0), "{blank:?} {out:?}");
        assert!(copilot_entry_of(&file).is_null(), "{blank:?}");
        assert!(is_empty_dir(cwd.path()), "{blank:?}");
    }
}

#[test]
fn relative_copilot_home_is_rejected_and_nothing_is_written() {
    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let default = home.path().join(".copilot").join("mcp-config.json");
    let out = copilot(home.path(), cwd.path(), None, &["connect", "copilot"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let connected = std::fs::read_to_string(&default).unwrap();

    for value in ["relative/dir", ".", "./.copilot", "  relative  "] {
        for verb in ["connect", "disconnect"] {
            let out = copilot(home.path(), cwd.path(), Some(value), &[verb, "copilot"]);
            assert!(!out.status.success(), "{verb} {value:?} {out:?}");
            assert!(out.status.code().is_some(), "{verb} {value:?} {out:?}");
            assert_eq!(std::fs::read_to_string(&default).unwrap(), connected);
            assert!(is_empty_dir(cwd.path()), "{verb} {value:?}");
        }
    }
    let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for verb in ["connect", "disconnect"] {
        let out = copilot(
            home.path(),
            cwd.path(),
            Some("relative/dir"),
            &[verb, "copilot"],
        );
        assert!(!out.status.success(), "{verb} {out:?}");
        assert!(
            !home.path().join(".copilot").exists() && is_empty_dir(cwd.path()),
            "{verb}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn standalone_mcp_exits_cleanly_and_releases_runtime_lock_on_session_stop() {
    use deskdive::control::{ClaimError, DesktopClaim};
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
        time::{Duration, Instant},
    };
    let dir = tempfile::tempdir().unwrap();
    let run_dir = deskdive::runtime_scope::RuntimePaths::resolve()
        .unwrap()
        .root
        .clone();
    let mut child = Command::new(BIN)
        .args(["mcp", "--headless"])
        .env("HOME", dir.path())
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    stdin
        .write_all(b"{\"id\":1,\"jsonrpc\":\"2.0\",\"method\":\"tools/list\"}\n")
        .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let list: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(list["result"]["tools"].as_array().unwrap().len() >= 6);
    assert!(matches!(
        DesktopClaim::try_acquire(&run_dir),
        Err(ClaimError::Busy(_))
    ));

    // Send session_stop while keeping stdin open (no EOF).
    stdin
        .write_all(
            b"{\"id\":2,\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":{\"name\":\"session_stop\",\"arguments\":{}}}\n",
        )
        .unwrap();
    stdin.flush().unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"]["structuredContent"]["state"], "terminated");

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "standalone `deskdive mcp` hung after session_stop without stdin EOF"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));
    DesktopClaim::try_acquire(&run_dir)
        .expect("runtime.lock must be released after standalone `deskdive mcp` exits");
    drop(stdin);
}

#[test]
fn retired_uplink_command_is_absent_from_the_cli() {
    use clap::CommandFactory;
    let mut cli = deskdive::cli::Cli::command();
    assert!(cli.find_subcommand("uplink").is_none());
    assert!(!cli.render_long_help().to_string().contains("uplink"));
}

#[test]
fn installer_mirrors_and_line_sensitive_fixtures_keep_lf() {
    let installer = include_bytes!("../scripts/install.ps1");
    assert_eq!(installer, include_bytes!("../site/install.ps1"));
    for bytes in [
        installer.as_slice(),
        include_bytes!("../scripts/install.sh").as_slice(),
        include_bytes!("../site/install.sh").as_slice(),
        include_bytes!("../src/audio/test_tool.sh").as_slice(),
        include_bytes!("fixtures/tls/ca.pem.fixture").as_slice(),
    ] {
        assert!(!bytes.contains(&b'\r'));
    }
}

#[cfg(windows)]
#[test]
fn relative_install_directory_uses_the_powershell_location() {
    let root = tempfile::tempdir().unwrap();
    let driver = r#"
$ErrorActionPreference = 'Stop'
$original = [Environment]::CurrentDirectory
Set-Location (New-Item -ItemType Directory -Path 'caller')
$env:DESKDIVE_INSTALL_DIR = 'relative bin'
$asset = 'deskdive-x86_64-pc-windows-msvc.zip'
$source = New-Item -ItemType Directory -Path 'payload'
Set-Content -LiteralPath (Join-Path $source.FullName 'deskdive.exe') -Value 'fixture'
Compress-Archive -Path (Join-Path $source.FullName '*') -DestinationPath $asset
$hash = (Get-FileHash $asset -Algorithm SHA256).Hash
Set-Content -Path SHA256SUMS -Value "$hash  $asset"
function Invoke-WebRequest([switch]$UseBasicParsing, $Uri, $OutFile) {
    Copy-Item -LiteralPath (Split-Path -Leaf $Uri) -Destination $OutFile
}
& $env:INSTALLER
if (!(Test-Path -LiteralPath 'relative bin\deskdive.exe')) { throw 'missing install' }
if (Test-Path -LiteralPath (Join-Path $original 'relative bin')) { throw 'used process directory' }
"#;
    for mirror in ["scripts", "site"] {
        let dir = root.path().join(mirror);
        std::fs::create_dir(&dir).unwrap();
        let installer = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(mirror)
            .join("install.ps1");
        let output = Command::new("powershell.exe")
            .current_dir(&dir)
            .env("INSTALLER", installer)
            .args(["-NoProfile", "-NonInteractive", "-Command", driver])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn connect_uses_host_homes_and_gemini_settings_with_explicit_path_precedence() {
    for (name, variable, relative) in [
        ("codex", Some("CODEX_HOME"), "config.toml"),
        ("claude-code", Some("CLAUDE_CONFIG_DIR"), ".claude.json"),
        ("gemini-cli", None, ".gemini/settings.json"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let custom = home.path().join("custom");
        let expected = if variable.is_some() {
            custom.join(relative)
        } else {
            home.path().join(relative)
        };
        let run = |verb: &str, path: Option<&std::path::Path>| {
            let mut cmd = management(home.path(), &[verb, name]);
            if let Some(key) = variable {
                cmd.env(key, &custom);
            }
            if let Some(p) = path {
                cmd.arg("--host-config").arg(p);
            }
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "{name}: {output:?}");
        };
        let explicit = home.path().join("override");
        run("connect", Some(&explicit));
        assert!(explicit.is_file() && !expected.exists());
        run("disconnect", Some(&explicit));
        run("connect", None);
        let registered = std::fs::read_to_string(&expected).unwrap();
        if name == "codex" {
            let doc: toml::Value = toml::from_str(&registered).unwrap();
            assert_eq!(
                doc["mcp_servers"]["deskdive"]["args"][0].as_str(),
                Some("mcp")
            );
        } else {
            let doc: serde_json::Value = serde_json::from_str(&registered).unwrap();
            assert_eq!(doc["mcpServers"]["deskdive"]["args"][0], "mcp");
        }
        run("connect", None);
        assert_eq!(std::fs::read_to_string(&expected).unwrap(), registered);
        run("disconnect", None);
        assert!(
            !std::fs::read_to_string(&expected)
                .unwrap()
                .contains("deskdive")
        );
    }
}
