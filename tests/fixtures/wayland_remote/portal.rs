use super::*;
use deskdive::desktop::wayland::WaylandDesktop;
use futures::StreamExt;
use std::{
    collections::HashMap,
    fs,
    os::{fd::AsFd, unix::fs::PermissionsExt},
    process::Command,
    time::Duration,
};
use tokio::io::AsyncWriteExt;
use zbus::{Connection, Fd, MessageStream, OwnedObjectPath, OwnedVariant, Variant};

const CAST: &str = "org.freedesktop.portal.ScreenCast";
const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
const SESSION: &str = "org.freedesktop.portal.Session";
const REQUEST: &str = "org.freedesktop.portal.Request";
const PATH: &str = "/org/freedesktop/portal/desktop/session/test";
const CHILD: &str = "DESKDIVE_PORTAL_CASE";
type Props = HashMap<String, OwnedVariant>;

fn private_portal(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("bus.conf");
    fs::write(
        &config,
        format!(
            r#"<busconfig>
        <type>session</type><listen>unix:abstract=deskdive-{}</listen><auth>EXTERNAL</auth>
        <policy context="default"><allow send_destination="*"/><allow receive_sender="*"/>
        <allow own="org.freedesktop.portal.Desktop"/></policy>
    </busconfig>"#,
            uuid::Uuid::new_v4()
        ),
    )
    .unwrap();
    for (name, script) in [
        // Explicitly model an installed PipeWire source without appsink.
        (
            "gst-inspect-1.0",
            r#"test "$1" = pipewiresrc || exit 255
echo keepalive-time"#,
        ),
        ("gst-launch-1.0", "exec /bin/cat"),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let result = Command::new("dbus-run-session")
        .env_clear()
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .env("XDG_CURRENT_DESKTOP", "GNOME")
        .env(CHILD, test)
        .arg(format!("--config-file={}", config.display()))
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("portal::{test}"),
            "--test-threads=1",
            "-q",
        ])
        .status()
        .unwrap();
    assert!(result.success());
    true
}

struct Service {
    bus: Connection,
    calls: MessageStream,
}

impl Service {
    async fn start() -> Self {
        let bus = Connection::session().await.unwrap();
        let calls = MessageStream::from(&bus);
        bus.request_name("org.freedesktop.portal.Desktop")
            .await
            .unwrap();
        Self { bus, calls }
    }

    async fn call(&mut self, interface: &str, method: &str) -> zbus::Message {
        loop {
            let msg = self.calls.next().await.unwrap().unwrap();
            let h = msg.header();
            if h.message_type() == zbus::message::Type::MethodCall {
                assert_eq!(h.member().unwrap().as_str(), method);
                assert_eq!(h.interface().unwrap().as_str(), interface);
                return msg;
            }
        }
    }

    async fn reply(&mut self, interface: &str, method: &str, result: HashMap<&str, Variant<'_>>) {
        let msg = self.call(interface, method).await;
        if matches!(method, "SelectSources" | "SelectDevices") {
            let (path, options): (OwnedObjectPath, Props) = msg.body().deserialize().unwrap();
            assert_eq!(path.as_str(), PATH);
            assert_eq!(
                u32::try_from(&options["types"]).unwrap(),
                if method == "SelectDevices" { 3 } else { 1 }
            );
            assert!(
                !options.contains_key("restore_token") && !options.contains_key("persist_mode")
            );
        }
        let path = zbus::ObjectPath::try_from(format!("/request/{method}")).unwrap();
        self.bus.reply(&msg.header(), &path).await.unwrap();
        self.bus
            .emit_signal(
                msg.header().sender(),
                &path,
                REQUEST,
                "Response",
                &(0u32, result),
            )
            .await
            .unwrap();
    }

    async fn select(&mut self, interface: &str) {
        self.reply(
            interface,
            "CreateSession",
            HashMap::from([("session_handle", Variant::from(PATH))]),
        )
        .await;
        if interface == REMOTE {
            self.reply(REMOTE, "SelectDevices", HashMap::new()).await;
        }
        self.reply(CAST, "SelectSources", HashMap::new()).await;
    }
}

#[tokio::test]
async fn cancel_pending_authorization_waits_for_retirement() {
    if private_portal("cancel_pending_authorization_waits_for_retirement") {
        return;
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut service = Service::start().await;
        // Input without monitoring cannot authorize a RemoteDesktop prompt.
        let desktop = WaylandDesktop::with_settings(&ControlSettings {
            wayland_input: true,
            ..Default::default()
        })
        .unwrap();
        let mut capture = desktop.observe(CaptureRequest::default());
        let request = tokio::select! {
            _ = &mut capture => panic!("published before consent"),
            msg = async {
                service.select(CAST).await;
                service.call(CAST, "Start").await
            } => msg,
        };
        let path = zbus::ObjectPath::try_from("/request/pending").unwrap();
        service.bus.reply(&request.header(), &path).await.unwrap();
        drop(capture);
        let mut idle = desktop.wait_passive_captures_idle();
        let close = tokio::select! {
            _ = &mut idle => panic!("abandoned initialization escaped the barrier"),
            close = service.call(SESSION, "Close") => close,
        };
        assert_eq!(close.header().path().unwrap().as_str(), PATH);
        service.bus.reply(&close.header(), &()).await.unwrap();
        idle.await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn combined_consent_is_ephemeral_and_shutdown_discards_inflight_frames() {
    if private_portal("combined_consent_is_ephemeral_and_shutdown_discards_inflight_frames") {
        return;
    }
    tokio::time::timeout(Duration::from_secs(6), async {
        let mut service = Service::start().await;
        let store = deskdive::config::default_config_dir()
            .unwrap()
            .join("screencast");
        fs::create_dir_all(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        let token = store.join("screencast-token");
        fs::write(&token, b"\"original\"").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        let desktop = WaylandDesktop::with_settings(&ControlSettings {
            wayland_input: true,
            wayland_monitor: true,
            wayland_restore_token: true,
            ..Default::default()
        })
        .unwrap();
        let (socket, mut pipe) = tokio::net::UnixStream::pair().unwrap();
        let socket = socket.into_std().unwrap();
        socket.set_nonblocking(false).unwrap();
        let prepare = async {
            service.select(REMOTE).await;
            let props = HashMap::from([
                ("size", Variant::from((2i32, 1i32))),
                ("source_type", Variant::from(1u32)),
            ]);
            service
                .reply(
                    REMOTE,
                    "Start",
                    HashMap::from([
                        ("devices", Variant::from(3u32)),
                        ("streams", Variant::from(vec![(42u32, props)])),
                        ("restore_token", Variant::from("must_not_persist")),
                    ]),
                )
                .await;
            let msg = service.call(CAST, "OpenPipeWireRemote").await;
            service
                .bus
                .reply(&msg.header(), &Fd::from(socket.as_fd()))
                .await
                .unwrap();
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::RgbaImage::new(4, 2)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            loop {
                pipe.write_all(bytes.get_ref()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        };
        let frame = tokio::select! {
            _ = prepare => unreachable!(),
            result = desktop.observe(CaptureRequest::default()) => result.unwrap(),
        };
        assert_eq!(fs::read(&token).unwrap(), b"\"original\"");
        assert!(frame.pointer.is_none());
        assert!(!desktop.capabilities().input_injection);
        assert!(!desktop.supports_hold());
        let proof = desktop.wayland_evidence().unwrap();
        assert!(!proof.focus_and_hit_ownership);
        assert!(!proof.supports_pointer(true) && !proof.supports_keyboard(true));
        let mut late = desktop.observe_passive(CaptureRequest::default());
        assert!(futures::poll!(&mut late).is_pending());
        let mut idle = desktop.wait_passive_captures_idle();
        let close = tokio::select! {
            _ = &mut idle => panic!("returned before the producer closed"),
            close = service.call(SESSION, "Close") => close,
        };
        assert!(futures::poll!(&mut idle).is_pending());
        service.bus.reply(&close.header(), &()).await.unwrap();
        // A client may be suspended indefinitely. Drain native work without
        // needing the client to poll its pending observation again.
        idle.await;
        assert!(matches!(late.await, Err(DesktopError::Cancelled)));
        assert_eq!(fs::read(token).unwrap(), b"\"original\"");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn visibility_changes_invalidate_cached_frames_without_starting_a_portal() {
    use deskdive::config::{BoundariesConfig, PrivacyConfig};
    use deskdive::desktop::{AppCoverage, Rect};
    if private_portal("visibility_changes_invalidate_cached_frames_without_starting_a_portal") {
        return;
    }
    let desktop = WaylandDesktop::new().unwrap();
    let source = Rect {
        x: 0,
        y: 0,
        width: 640,
        height: 360,
    };
    let initial = desktop.visibility_revision();
    desktop.configure_boundaries(&BoundariesConfig::default());
    assert_eq!(desktop.visibility_revision(), initial);
    assert_eq!(desktop.app_coverage(source, &[]), AppCoverage::Covered);
    desktop.configure_boundaries(&BoundariesConfig {
        protect_password_managers: false,
        ..Default::default()
    });
    let revision = desktop.visibility_revision();
    assert_ne!(revision, initial);
    assert_eq!(desktop.app_coverage(source, &[]), AppCoverage::Covered);
    let policy = PrivacyConfig {
        allowed_apps: vec!["Editor".into()],
        ..Default::default()
    };
    assert!(desktop.configure_visibility(&policy).is_err());
    assert_ne!(desktop.visibility_revision(), revision);
    assert_eq!(desktop.app_coverage(source, &[]), AppCoverage::Uncertain);
    assert!(!desktop.capabilities().capture);
    for capture in [
        desktop.observe(Default::default()),
        desktop.observe_passive(Default::default()),
    ] {
        assert!(
            matches!(capture.await, Err(DesktopError::Unavailable(detail)) if detail.contains("coverage"))
        );
    }
}

#[tokio::test]
async fn portal_permission_denial_does_not_advertise_a_fallback() {
    if private_portal("portal_permission_denial_does_not_advertise_a_fallback") {
        return;
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut service = Service::start().await;
        let desktop = WaylandDesktop::new().unwrap();
        let refuse = async {
            let request = service.call(CAST, "CreateSession").await;
            service.bus.reply_error(&request.header(), "org.freedesktop.portal.Error.NotAllowed", &"private denial").await.unwrap();
        };
        let (result, ()) = tokio::join!(desktop.observe(CaptureRequest::default()),refuse);
        assert!(matches!(result,Err(DesktopError::Backend(detail)) if !detail.contains("private denial")));
        desktop.wait_passive_captures_idle().await;
    }).await.unwrap();
}
