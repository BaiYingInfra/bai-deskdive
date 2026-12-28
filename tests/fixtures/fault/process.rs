use super::{PROMPT, bounded, redacted};
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Output, Stdio},
};
use tokio::process::Command;

pub const BIN: &str = env!("CARGO_BIN_EXE_deskdive");
pub const RUN: &[&str] = &["run", "--headless", "--text-only", "--prompt", PROMPT];

pub struct Home {
    root: tempfile::TempDir,
    pub config: PathBuf,
    logs: PathBuf,
}

impl Home {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join(".config/deskdive");
        fs::create_dir_all(&config).unwrap();
        let logs = root.path().join("logs");
        fs::create_dir(&logs).unwrap();
        Self { root, config, logs }
    }

    pub fn configure(&self, toml: &str) {
        fs::write(self.config.join("deskdive.toml"), toml).unwrap();
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env_clear()
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join(".config"))
            .env("XDG_RUNTIME_DIR", self.root.path())
            .env("NO_PROXY", "*")
            .env("no_proxy", "*")
            .env("LANG", "C.UTF-8")
            .env("TERM", "xterm-256color")
            .env("TOKIO_WORKER_THREADS", "2")
            .current_dir(self.root.path())
            .args(["--locale", "en"])
            .args(args)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(not(windows))]
        cmd.env("PATH", "/usr/bin:/bin");
        #[cfg(windows)]
        for key in [
            "SystemRoot",
            "WINDIR",
            "SYSTEMDRIVE",
            "PATH",
            "TEMP",
            "TMP",
            "COMSPEC",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd
    }

    pub fn logged(&self, args: &[&str]) -> Command {
        let mut cmd = self.command(args);
        cmd.args(["--log", "trace", "--log-format", "jsonl", "--log-file"])
            .arg(self.logs.join("events.log"));
        cmd
    }

    pub async fn prompt(&self) -> Report {
        run(self.logged(RUN)).await
    }

    pub async fn bootstrap_error(&self, code: i32) -> Value {
        let mut cmd = self.command(&["daemon", "run"]);
        cmd.env("DESKDIVE_DAEMON_BOOTSTRAP", "1");
        let out = run(cmd).await;
        out.exit(code);
        assert!(out.stdout.is_empty());
        // Parse the entire private pipe, including any stray diagnostics.
        serde_json::from_str(&out.stderr).unwrap()
    }

    pub async fn mcp(&self, invalid_filter: bool) -> Report {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let mut cmd = self.command(&["mcp", "--headless", "--log-format", "jsonl"]);
        if invalid_filter {
            cmd.env("RUST_LOG", "app=C3_PRIVATE_filter");
        } else {
            cmd.args(["--log", "trace"]);
        }
        let mut child = cmd.stdin(Stdio::piped()).spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        input.write_all(
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"monitor_id":"missing"}}}
{"jsonrpc":"2.0","id":3,"method":"tools/list"}
"#,
            )
            .await
            .unwrap();
        // EOF cancels outstanding requests. Keep stdin open through the final reply.
        let mut replies = Vec::new();
        bounded(async {
            for _ in 0..3 {
                assert_ne!(output.read_until(b'\n', &mut replies).await.unwrap(), 0);
            }
            drop(input);
            let mut out = child.wait_with_output().await.unwrap();
            output.read_to_end(&mut replies).await.unwrap();
            out.stdout = replies;
            Report::new(out)
        })
        .await
    }

    // Include every backup even if a future rotation scheme changes the suffix.
    pub fn logs(&self) -> Vec<Value> {
        let mut records = vec![];
        for file in fs::read_dir(&self.logs).unwrap() {
            let raw = fs::read_to_string(file.unwrap().path()).unwrap();
            redacted(&raw);
            records.extend(
                raw.lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap()),
            );
        }
        records
    }

    pub fn failure_records(&self, count: usize, stage: &str, kind: &str, code: Option<u16>) {
        let log = self.logs();
        let failures: Vec<_> = log
            .iter()
            .filter(|r| r["fields"]["message"] == "command_failed")
            .collect();
        assert_eq!(failures.len(), count, "{log:?}");
        for record in failures {
            assert_eq!(record["target"], "deskdive::control");
            let fields = &record["fields"];
            assert_eq!(fields["stage"], stage);
            assert_eq!(fields["kind"], kind);
            assert!(!fields["pause"].is_number(), "{fields:?}");
            assert_eq!(fields["http_status"], serde_json::json!(code));
        }
    }

    #[cfg(target_os = "linux")]
    pub fn assert_rotation(&self) {
        assert!(self.logs.join("resident.log.1").metadata().unwrap().len() > 0);
    }
}

pub struct Report {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Report {
    pub fn new(out: Output) -> Self {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        redacted(&stdout);
        redacted(&stderr);
        Self {
            code: out.status.code().expect("unexpected signal"),
            stdout,
            stderr,
        }
    }

    pub fn exit(&self, expected: i32) {
        assert_eq!(self.code, expected, "{} {}", self.stdout, self.stderr);
    }

    pub fn failure(&self, reason: &str) {
        self.exit(1);
        assert!(
            self.stderr.contains(reason),
            "missing {reason} in {}",
            self.stderr
        );
        assert!(
            !self.stderr.contains("Paused after runtime error"),
            "{}",
            self.stderr
        );
    }
}

pub async fn run(mut cmd: Command) -> Report {
    Report::new(bounded(cmd.output()).await.unwrap())
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use std::{os::unix::net::UnixStream, path::Path, time::Duration};
    use tokio::io::AsyncReadExt;

    // Only use a private, high-numbered server. Never inherit the operator's display.
    pub struct Display {
        server: std::process::Child,
        pub name: String,
        authority: tempfile::NamedTempFile,
        cookie: uuid::Uuid,
    }

    impl Display {
        pub fn connect(&self) -> x11rb::rust_connection::RustConnection {
            use x11rb::rust_connection::{DefaultStream, RustConnection};
            let socket =
                UnixStream::connect(format!("/tmp/.X11-unix/X{}", &self.name[1..])).unwrap();
            let (stream, _) = DefaultStream::from_unix_stream(socket).unwrap();
            RustConnection::connect_to_stream_with_auth_info(
                stream,
                0,
                b"MIT-MAGIC-COOKIE-1".to_vec(),
                self.cookie.as_bytes().to_vec(),
            )
            .unwrap()
        }

        pub fn attach(&self, cmd: &mut Command) {
            cmd.env("DISPLAY", &self.name)
                .env("XAUTHORITY", self.authority.path())
                .env_remove("WAYLAND_DISPLAY")
                .env("DESKDIVE_SESSION", "x11");
        }

        pub async fn start() -> Self {
            static CLAIM: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            let _claim = CLAIM.lock().await;
            for n in (50..=98).rev() {
                let socket = format!("/tmp/.X11-unix/X{n}");
                let lock = format!("/tmp/.X{n}-lock");
                if Path::new(&lock).exists() || Path::new(&socket).exists() {
                    continue;
                }
                let name = format!(":{n}");
                let authority = tempfile::NamedTempFile::new().unwrap();
                let cookie = uuid::Uuid::new_v4();
                // Xauthority FamilyWild, empty address and display, one private cookie.
                let header = b"\xff\xff\0\0\0\0\0\x12MIT-MAGIC-COOKIE-1\0\x10";
                fs::write(
                    authority.path(),
                    [header.as_slice(), cookie.as_bytes()].concat(),
                )
                .unwrap();
                let server = std::process::Command::new("Xvfb")
                    .env_remove("DISPLAY")
                    .env_remove("XAUTHORITY")
                    .arg("-auth")
                    .arg(authority.path())
                    .args([
                        &name,
                        "-nolisten",
                        "tcp",
                        "-noreset",
                        "-screen",
                        "0",
                        "800x480x24",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .spawn()
                    .expect("private Xvfb is required for this test");
                let mut display = Self {
                    server,
                    name,
                    cookie,
                    authority,
                };
                for _ in 0..200 {
                    if display.server.try_wait().unwrap().is_some() {
                        break;
                    }
                    if fs::read_to_string(&lock)
                        .is_ok_and(|s| s.trim() == display.server.id().to_string())
                        && UnixStream::connect(&socket).is_ok()
                    {
                        drop(display.connect());
                        return display;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }
            panic!("no private Xvfb display");
        }
    }

    impl Drop for Display {
        fn drop(&mut self) {
            if matches!(self.server.try_wait(), Ok(None)) {
                // SAFETY: the child has not been reaped and owns its PID.
                unsafe {
                    libc::kill(self.server.id() as i32, libc::SIGTERM);
                }
                for _ in 0..100 {
                    if matches!(self.server.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = self.server.kill();
                let _ = self.server.wait();
            }
        }
    }

    pub struct Resident<'a> {
        home: &'a Home,
        display: &'a Display,
        child: tokio::process::Child,
        identity: Value,
    }

    impl<'a> Resident<'a> {
        pub async fn start(home: &'a Home, display: &'a Display) -> Self {
            let mut cmd = home.command(&[
                "daemon",
                "run",
                "--log",
                "warn",
                "--log-format",
                "jsonl",
                "--log-file",
            ]);
            display.attach(&mut cmd);
            let mut child = cmd
                .arg(home.logs.join("resident.log"))
                .env("DESKDIVE_DAEMON_BOOTSTRAP", "1")
                .spawn()
                .unwrap();
            // The daemon closes its private bootstrap writer only after IPC bind.
            let mut pipe = String::new();
            bounded(child.stderr.take().unwrap().read_to_string(&mut pipe))
                .await
                .unwrap();
            redacted(&pipe);
            assert!(pipe.is_empty(), "daemon bootstrap failed: {pipe}");
            let mut daemon = Self {
                home,
                display,
                child,
                identity: Value::Null,
            };
            let status = daemon.status().await;
            daemon.identity = status["instance"].clone();
            assert_eq!(daemon.identity["pid"], daemon.child.id().unwrap());
            assert!(daemon.identity["nonce"].is_string());
            daemon
        }

        pub fn command(&self, args: &[&str]) -> Command {
            let mut cmd = self.home.command(args);
            self.display.attach(&mut cmd);
            cmd
        }

        async fn status(&self) -> Value {
            let out = run(self.command(&["daemon", "status", "--json"])).await;
            out.exit(0);
            let status: Value = serde_json::from_str(&out.stdout).unwrap();
            status["status"].clone()
        }

        pub async fn check(&mut self, paused: bool) {
            let status = self.status().await;
            assert_eq!(status["instance"], self.identity);
            let session = &status["session"];
            assert_eq!(session["state"], if paused { "paused" } else { "ready" });
            assert_eq!(session["error_pause"].as_bool().unwrap_or(false), paused);
            assert!(session["pause_cause"].is_null());
            assert!(self.child.try_wait().unwrap().is_none());
        }

        pub async fn resume(&mut self) {
            run(self.command(&["session", "resume", "--json"]))
                .await
                .exit(0);
            self.check(false).await;
        }

        pub async fn failure(&mut self, out: &Report, kind: &str) {
            out.failure(&format!("Command failed (Brain, {kind})"));
            self.check(false).await;
        }

        pub async fn stop(self) {
            run(self.command(&["daemon", "stop", "--json"]))
                .await
                .exit(0);
            let output = bounded(self.child.wait_with_output()).await.unwrap();
            Report::new(output).exit(0);
        }
    }
}

// A real terminal on all three descriptors. Send input only after the expected
// output appears, so EOF cannot race the error notification.
#[cfg(target_os = "linux")]
pub async fn terminal(mut cmd: Command, trigger: Option<(&str, &[u8])>) -> Report {
    use std::{
        io::{self, Read, Write},
        os::fd::FromRawFd,
        ptr,
        time::Duration,
    };
    let (mut master, mut slave) = (-1, -1);
    let size = libc::winsize {
        ws_row: 36,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty initializes two fresh descriptors on success. Each
    // descriptor is transferred to exactly one File and kept open for fcntl.
    let (mut reader, tty) = unsafe {
        assert_eq!(
            libc::openpty(&mut master, &mut slave, ptr::null_mut(), ptr::null(), &size),
            0
        );
        let pair = (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave));
        for fd in [master, slave] {
            assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        }
        assert_eq!(libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK), 0);
        pair
    };
    let mut child = cmd
        .stdin(tty.try_clone().unwrap())
        .stdout(tty.try_clone().unwrap())
        .stderr(tty)
        .spawn()
        .unwrap();
    drop(cmd);
    bounded(async {
        let mut transcript = vec![];
        let mut trigger = trigger;
        let mut block = [0; 8192];
        loop {
            match reader.read(&mut block) {
                Ok(0) => break,
                Ok(n) => transcript.extend_from_slice(&block[..n]),
                Err(err) if err.raw_os_error() == Some(libc::EIO) => break,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
                Err(err) => panic!("PTY: {err}"),
            }
            if let Some((needle, keys)) = trigger
                && String::from_utf8_lossy(&transcript).contains(needle)
            {
                reader.write_all(keys).unwrap();
                trigger = None;
            }
        }
        let status = child.wait().await.unwrap();
        let report = Report::new(Output {
            status,
            stdout: vec![],
            stderr: transcript,
        });
        assert!(trigger.is_none(), "{}", report.stderr);
        report
    })
    .await
}

#[cfg(target_os = "macos")]
pub async fn macos_capture_guard() -> tokio::sync::MutexGuard<'static, ()> {
    use deskdive::desktop::{DesktopBackend, MacDesktop};
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static WARM: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    let guard = LOCK.lock().await;
    WARM.get_or_init(|| async {
        // Cold ScreenCaptureKit startup on virtualized macOS runners can
        // exceed the 3 s capture deadline under simultaneous test launches.
        // Warm the capture service once before any loopback timer starts.
        if let Ok(desktop) = MacDesktop::new()
            && desktop.capabilities().capture
        {
            for _ in 0..2 {
                if desktop.observe(Default::default()).await.is_ok() {
                    break;
                }
            }
        }
    })
    .await;
    guard
}
