pub mod raw;
mod token;

use std::os::fd::OwnedFd;
use std::process::Stdio;
use std::sync::Condvar;

use super::remote::{Notify, Remote, RemoteHeld};
use super::*;
use futures::StreamExt;
use tokio::io::{AsyncRead, AsyncReadExt};
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath};

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const ROOT: &str = "/org/freedesktop/portal/desktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";
const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
const KEYBOARD: u32 = 1;
const POINTER: u32 = 2;
const KEYBOARD_POINTER: u32 = KEYBOARD | POINTER;
const SESSION: &str = "org.freedesktop.portal.Session";
const FRAME_WAIT: Duration = Duration::from_secs(5);
const FRAME_LIMIT: usize = 128 * 1024 * 1024;
type Properties = HashMap<String, OwnedVariant>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PortalPurpose {
    CaptureOnly { restore_token: bool },
    RemoteDesktop,
}

#[derive(Clone)]
pub(super) struct Init {
    pub purpose: PortalPurpose,
    pub stop: CancellationToken,
    pub workers: TaskTracker,
    pub health: tokio::sync::watch::Receiver<MonitorHealth>,
}

impl Init {
    pub fn check(&self) -> Result<(), DesktopError> {
        if self.stop.is_cancelled() {
            return Err(DesktopError::Cancelled);
        }
        Ok(())
    }
}

fn failed(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Backend(format!("Wayland ScreenCast: {error}"))
}

fn unavailable(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Unavailable(format!("Wayland ScreenCast: {error}"))
}

async fn signals(bus: &Connection, interface: &str, member: &str) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(SERVICE)
        .interface(interface)
        .member(member)
        .build()?;
    MessageStream::for_match_rule(rule, bus, None).await
}

// Subscribe before the method call so even a synchronous portal response
// is queued. Match its actual request object and the method reply's sender.
async fn request(
    bus: &Connection,
    responses: &mut MessageStream,
    interface: &str,
    method: &str,
    body: &(impl Serialize + zbus::DynamicType),
) -> Result<Properties, DesktopError> {
    let reply = bus
        .call_method(Some(SERVICE), ROOT, Some(interface), method, body)
        .await
        .map_err(|e| {
            // Only a missing portal may let KDE try Spectacle. In
            // particular, a live portal's NotAllowed is a final denial.
            if method == "CreateSession"
                && matches!(&e, zbus::Error::MethodError(name, _, _) if matches!(name.as_str(),
                    "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
                    | "org.freedesktop.DBus.Error.UnknownObject"
                    | "org.freedesktop.DBus.Error.UnknownInterface"
                    | "org.freedesktop.DBus.Error.UnknownMethod"))
            {
                unavailable("portal service unavailable")
            } else {
                // Do not surface a portal error body that may echo the token.
                failed(format!("{method} failed"))
            }
        })?;
    let path: OwnedObjectPath = reply.body().deserialize().map_err(failed)?;
    while let Some(response) = responses.next().await {
        let response = response.map_err(failed)?;
        let header = response.header();
        if header.path() != Some(&path) || header.sender() != reply.header().sender() {
            continue;
        }
        let (code, properties): (u32, Properties) =
            response.body().deserialize().map_err(failed)?;
        return match code {
            0 => Ok(properties),
            1 => Err(DesktopError::Cancelled),
            _ => Err(failed(format!("{method} was denied (response {code})"))),
        };
    }
    Err(failed("portal disconnected"))
}

struct Source {
    node: u32,
    target: String,
    id: String,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

impl Source {
    fn from_reply(mut reply: Properties) -> Result<Self, DesktopError> {
        let streams = reply
            .remove("streams")
            .ok_or_else(|| failed("missing streams"))?;
        let mut streams: Vec<(u32, Properties)> = streams.try_into().map_err(failed)?;
        if streams.len() != 1 {
            return Err(failed("expected one shared monitor"));
        }
        let (node, mut props) = streams.pop().unwrap();
        if let Some(kind) = props.remove("source_type")
            && u32::try_from(kind).map_err(failed)? != 1
        {
            return Err(failed("expected a monitor source"));
        }
        let serial = props
            .remove("pipewire-serial")
            .map(u64::try_from)
            .transpose()
            .map_err(failed)?;
        let id = props
            .remove("id")
            .map(String::try_from)
            .transpose()
            .map_err(failed)?
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("portal-{node}"));
        let mut pair = |field| {
            props
                .remove(field)
                .map(<(i32, i32)>::try_from)
                .transpose()
                .map_err(failed)
        };
        Ok(Self {
            node,
            target: serial
                .map(|s| format!("target-object={s}"))
                .unwrap_or_else(|| format!("path={node}")),
            id,
            position: pair("position")?,
            size: pair("size")?,
        })
    }

    fn monitor(&self, width: u32, height: u32) -> Result<MonitorInfo, DesktopError> {
        // The portal reports logical coordinates. Without the surrounding
        // topology there is no physical offset to infer from this display's
        // scale alone, so use the shared monitor's own pixel space.
        let bounds = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let scale_factor = if let Some((w, h)) = self.size {
            Rect {
                width: w.max(0) as u32,
                height: h.max(0) as u32,
                ..bounds
            }
            .output_scale((width, height))
            .ok_or_else(|| failed("inconsistent shared monitor geometry"))?
        } else {
            1.0
        };
        Ok(MonitorInfo {
            id: self.id.clone(),
            bounds,
            scale_factor,
            primary: true,
            work_area: None,
        })
    }

    fn track(&self) -> Option<(Box<kwin::OutputWatcher>, String)> {
        let position = self.position?;
        let mut watcher = kwin::OutputWatcher::connect().ok()?;
        let outputs = watcher.snapshot().ok()?;
        let mut matching = outputs.iter().filter(|o| {
            let rect = o.logical;
            (rect.x, rect.y) == position
                && self
                    .size
                    .is_none_or(|size| size == (rect.width as i32, rect.height as i32))
        });
        let name = matching.next()?.name.clone();
        matching.next().is_none().then(|| (Box::new(watcher), name))
    }
}

fn tracked_monitor(
    mut outputs: Vec<LogicalOutput>,
    name: &str,
    width: u32,
    height: u32,
) -> Result<MonitorInfo, DesktopError> {
    let selected = outputs
        .iter_mut()
        .find(|o| o.name == name)
        .ok_or_else(|| failed("shared monitor was disconnected"))?;
    selected.native = (width, height);
    selected.scale = selected
        .logical
        .output_scale(selected.native)
        .ok_or_else(|| failed("inconsistent shared monitor geometry"))?;
    let mut info = fallback_monitors_from_outputs(&outputs)?
        .into_iter()
        .find(|o| o.info.id == name)
        .unwrap()
        .info;
    info.primary = true;
    Ok(info)
}

struct Grant {
    closed: MessageStream,
    source: Source,
    remote: OwnedFd,
    devices: u32,
}

async fn authorize(
    bus: &Connection,
    session: &mut Option<OwnedObjectPath>,
    purpose: PortalPurpose,
) -> Result<Grant, DesktopError> {
    let interface = match purpose {
        PortalPurpose::CaptureOnly { .. } => CAST,
        PortalPurpose::RemoteDesktop => REMOTE,
    };
    let dir = if matches!(
        purpose,
        PortalPurpose::CaptureOnly {
            restore_token: true
        }
    ) {
        Some(
            crate::config::default_config_dir()
                .ok_or_else(|| failed("private token directory unavailable"))?
                .join("screencast"),
        )
    } else {
        None
    };
    let store = dir.as_deref().map(|dir| token::TokenStore::new(true, dir));
    let mut responses = signals(bus, "org.freedesktop.portal.Request", "Response")
        .await
        .map_err(unavailable)?;
    let closed = signals(bus, SESSION, "Closed").await.map_err(unavailable)?;
    let token = || Variant::from(format!("deskdive_{}", uuid::Uuid::new_v4().simple()));
    let options = HashMap::from([("handle_token", token()), ("session_handle_token", token())]);
    let mut created = request(bus, &mut responses, interface, "CreateSession", &options).await?;
    // The portal returns a string here, but subsequent calls require 'o'.
    let value = created
        .remove("session_handle")
        .ok_or_else(|| failed("missing session handle"))?;
    let path =
        OwnedObjectPath::try_from(String::try_from(value).map_err(failed)?).map_err(failed)?;
    *session = Some(path.clone());
    if purpose == PortalPurpose::RemoteDesktop {
        let options = HashMap::from([
            ("handle_token", token()),
            ("types", Variant::from(KEYBOARD_POINTER)),
        ]);
        request(
            bus,
            &mut responses,
            REMOTE,
            "SelectDevices",
            &(&path, options),
        )
        .await?;
    }
    let mut options = HashMap::from([
        ("handle_token", token()),
        ("types", Variant::from(1u32)),
        ("multiple", Variant::from(false)),
    ]);
    // Selection tokens are single-use. Consume before sending, including
    // timeout/cancellation, then install only a validated Start replacement.
    if let Some(store) = &store
        && store.select_sources(&mut options).unwrap_or(false)
    {
        store
            .replace(None)
            .map_err(|_| failed("cannot retire ScreenCast selection"))?;
    }
    request(
        bus,
        &mut responses,
        CAST,
        "SelectSources",
        &(&path, options),
    )
    .await?;
    let options = HashMap::from([("handle_token", token())]);
    let mut result = request(
        bus,
        &mut responses,
        interface,
        "Start",
        &(&path, "", options),
    )
    .await?;
    // A shared monitor remains useful when the user grants only some devices.
    let devices = if purpose == PortalPurpose::RemoteDesktop {
        result
            .remove("devices")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0)
            & KEYBOARD_POINTER
    } else {
        0
    };
    let replacement = result
        .remove("restore_token")
        .and_then(|value| String::try_from(value).ok());
    let source = Source::from_reply(result)?;
    if let Some(store) = store
        && store.replace(replacement).is_err()
    {
        tracing::warn!("Could not persist ScreenCast selection");
    }
    let remote = open_remote(bus, &path).await?;
    Ok(Grant {
        closed,
        source,
        remote,
        devices,
    })
}

async fn available_devices(bus: &Connection) -> Option<u32> {
    let reply = bus
        .call_method(
            Some(SERVICE),
            ROOT,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(REMOTE, "AvailableDeviceTypes"),
        )
        .await
        .ok()?;
    u32::try_from(reply.body().deserialize::<OwnedVariant>().ok()?).ok()
}

async fn open_remote(bus: &Connection, path: &OwnedObjectPath) -> Result<OwnedFd, DesktopError> {
    let reply = bus
        .call_method(
            Some(SERVICE),
            ROOT,
            Some(CAST),
            "OpenPipeWireRemote",
            &(path, Properties::new()),
        )
        .await
        .map_err(|_| failed("OpenPipeWireRemote failed"))?;
    let remote: zbus::OwnedFd = reply.body().deserialize().map_err(failed)?;
    Ok(remote.into())
}

struct Frame {
    raw: bool,
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    started_at: Instant,
}

// PNG is self-framing, including across renegotiated PipeWire sizes. Read
// exact chunk lengths instead of scanning compressed pixels for a marker.
async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> Result<Frame, DesktopError> {
    let mut bytes = vec![0; 8];
    input.read_exact(&mut bytes).await.map_err(failed)?;
    let started_at = Instant::now();
    if bytes != b"\x89PNG\r\n\x1a\n" {
        return Err(failed("invalid PNG signature"));
    }
    let (mut width, mut height) = (0, 0);
    loop {
        let mut chunk = [0; 8];
        input.read_exact(&mut chunk).await.map_err(failed)?;
        let length = u32::from_be_bytes(chunk[..4].try_into().unwrap()) as usize;
        let end = bytes
            .len()
            .checked_add(length)
            .and_then(|n| n.checked_add(12))
            .filter(|n| *n <= FRAME_LIMIT)
            .ok_or_else(|| failed("oversized PNG frame"))?;
        let tag = &chunk[4..];
        if (bytes.len() == 8) != (tag == b"IHDR") || (tag == b"IHDR" && length != 13) {
            return Err(failed("invalid PNG header"));
        }
        bytes.extend_from_slice(&chunk);
        let start = bytes.len();
        bytes.resize(end, 0);
        input
            .read_exact(&mut bytes[start..])
            .await
            .map_err(failed)?;
        if tag == b"IHDR" {
            width = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap());
            height = u32::from_be_bytes(bytes[start + 4..start + 8].try_into().unwrap());
            if width == 0
                || height == 0
                || u64::from(width) * u64::from(height) > (FRAME_LIMIT / 4) as u64
            {
                return Err(failed("invalid frame size"));
            }
        }
        if tag == b"IEND" {
            return Ok(Frame {
                raw: false,
                bytes,
                width,
                height,
                started_at,
            });
        }
    }
}

struct Latest {
    frame: Mutex<Result<Frame, String>>,
    changed: Condvar,
    requested: tokio::sync::Notify,
}

impl Latest {
    fn new() -> Self {
        Self {
            frame: Mutex::new(Err("screen sharing has not started".into())),
            changed: Condvar::new(),
            requested: tokio::sync::Notify::new(),
        }
    }

    fn publish(&self, frame: Result<Frame, String>) {
        *self.frame.lock().unwrap() = frame;
        self.changed.notify_all();
    }

    #[cfg(test)]
    fn next(&self, timeout: Duration) -> Result<Frame, DesktopError> {
        self.next_after(Instant::now(), timeout)
    }

    fn next_after(&self, barrier: Instant, timeout: Duration) -> Result<Frame, DesktopError> {
        // CaptureSession serializes requests. Keep geometry for the driver's
        // post-capture recheck, but transfer pixels to the sole waiter.
        let current = self.frame.lock().unwrap();
        let before = current.as_ref().map_err(failed)?.started_at;
        self.requested.notify_one();
        let (mut frame, wait) = self
            .changed
            .wait_timeout_while(current, timeout, |frame| {
                frame.as_ref().is_ok_and(|f| {
                    f.started_at <= before || f.started_at < barrier || f.bytes.is_empty()
                })
            })
            .unwrap();
        if wait.timed_out() {
            return Err(failed("timed out waiting for a fresh frame"));
        }
        let frame = frame.as_mut().map_err(failed)?;
        Ok(Frame {
            bytes: std::mem::take(&mut frame.bytes),
            ..*frame
        })
    }
}

// Probe before asking the user when the inspection tool is installed.
// The raw helper can also run on systems with only the runtime libraries.
async fn probe(
    stop: &CancellationToken,
    plugin: &str,
    property: &str,
) -> Result<bool, DesktopError> {
    let missing = || unavailable(CaptureTool::Portal.install_hint());
    let mut child = match tokio::process::Command::new("gst-inspect-1.0")
        .arg(plugin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(_) => return Err(missing()),
    };
    let output = child.stdout.take().unwrap();
    let mut bytes = Vec::new();
    let result = tokio::select! {
        biased;
        _ = stop.cancelled() => Err(DesktopError::Cancelled),
        _ = tokio::time::sleep(FRAME_WAIT) => Err(missing()),
        result = async {
            output.take(256 * 1024).read_to_end(&mut bytes).await.map_err(|_| missing())?;
            let status = child.wait().await.map_err(|_| missing())?;
            match status.code() {
                Some(0) => Ok(String::from_utf8_lossy(&bytes).contains(property)),
                Some(255) => Ok(false), // gst-inspect: no such element
                _ => Err(missing()),
            }
        } => result,
    };
    if result.is_err() {
        let _ = child.kill().await;
    }
    result
}

async fn notify(
    bus: &Connection,
    path: &OwnedObjectPath,
    node: u32,
    event: Notify,
) -> Result<(), DesktopError> {
    let options = Properties::new();
    let result = match event {
        Notify::Down(held) | Notify::Up(held) => {
            let down = u32::from(matches!(event, Notify::Down(_)));
            let (method, code) = match held {
                RemoteHeld::Button(button) => (
                    "NotifyPointerButton",
                    match button {
                        MouseButton::Left => 0x110,
                        MouseButton::Right => 0x111,
                        MouseButton::Middle => 0x112,
                    },
                ),
                RemoteHeld::Keycode(code) => ("NotifyKeyboardKeycode", code),
                RemoteHeld::Keysym(code) => ("NotifyKeyboardKeysym", code),
            };
            bus.call_method(
                Some(SERVICE),
                ROOT,
                Some(REMOTE),
                method,
                &(path, options, code, down),
            )
            .await
        }
        Notify::Motion(x, y) => {
            bus.call_method(
                Some(SERVICE),
                ROOT,
                Some(REMOTE),
                "NotifyPointerMotionAbsolute",
                &(path, options, node, x, y),
            )
            .await
        }
        Notify::Wheel(delta) => {
            bus.call_method(
                Some(SERVICE),
                ROOT,
                Some(REMOTE),
                "NotifyPointerAxisDiscrete",
                &(path, options, 0u32, delta),
            )
            .await
        }
    };
    result.map(|_| ()).map_err(|_| remote::uncertain())
}

type Ready = mpsc::SyncSender<Result<(Source, Option<Remote>), DesktopError>>;

async fn run(latest: &Latest, init: &Init, ready: &Ready) -> Result<(), DesktopError> {
    init.check()?;
    if !probe(&init.stop, "pipewiresrc", "keepalive-time").await? {
        return Err(unavailable(CaptureTool::Portal.install_hint()));
    }
    let raw = probe(&init.stop, "appsink", "wait-on-eos").await?;
    let deadline = tokio::time::Instant::now() + CaptureTool::Portal.timeout();
    let timeout = || failed("timed out waiting for screen sharing permission");
    let bus = tokio::select! {
        biased;
        _ = init.stop.cancelled() => return Err(DesktopError::Cancelled),
        result = tokio::time::timeout_at(deadline, Connection::session()) => result.map_err(|_| timeout())?.map_err(unavailable)?,
    };
    let mut session = None;
    let grant = tokio::select! {
        biased;
        _ = init.stop.cancelled() => Err(DesktopError::Cancelled),
        result = tokio::time::timeout_at(deadline, authorize(&bus, &mut session, init.purpose)) => result.map_err(|_| timeout()).and_then(|r| r),
    };
    let result = match grant {
        Ok(grant) => {
            produce(
                latest,
                init,
                ready,
                &bus,
                session.as_ref().unwrap(),
                grant,
                raw,
            )
            .await
        }
        Err(error) => Err(error),
    };
    if let Some(path) = session {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            bus.call_method(Some(SERVICE), &path, Some(SESSION), "Close", &()),
        )
        .await;
    }
    result
}

enum Consumer {
    Raw(raw::Client),
    Png(tokio::process::Child),
}

impl Consumer {
    fn png(target: &str, remote: OwnedFd) -> Result<Self, DesktopError> {
        // Command duplicates the CLOEXEC remote onto the child's stdin. This
        // avoids changing descriptor flags in the multithreaded parent.
        let child = tokio::process::Command::new("gst-launch-1.0")
            .args([
                "-q",
                "pipewiresrc",
                "fd=0",
                target,
                "keepalive-time=250",
                "!",
                "videorate",
                "drop-only=true",
                "max-rate=8",
                "!",
                "videoconvert",
                "!",
                // PipeWire can send variable-rate buffers without durations.
                // A concrete output rate lets videorate compute their duration
                // instead of aborting on GNOME's 0/1 framerate.
                "video/x-raw,format=RGB,framerate=8/1",
                "!",
                "pngenc",
                "compression-level=1",
                "!",
                "fdsink",
                "fd=1",
                "sync=false",
            ])
            .stdin(Stdio::from(remote))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        Ok(Self::Png(child))
    }

    async fn retire(&mut self) {
        match self {
            Self::Raw(client) => client.retire().await,
            Self::Png(child) => {
                let _ = child.kill().await;
            }
        }
    }

    async fn frame(
        &mut self,
        bus: &Connection,
        path: &OwnedObjectPath,
        target: &str,
    ) -> Result<Frame, DesktopError> {
        loop {
            match self {
                Self::Png(child) => return read_frame(child.stdout.as_mut().unwrap()).await,
                Self::Raw(client) => {
                    if let Some(frame) = client.request().await? {
                        return Ok(frame);
                    }
                    // The socket may have exchanged PipeWire messages.
                    // Reopen on the same grant, never dup or re-prompt.
                    client.retire().await;
                    *self = Self::png(target, open_remote(bus, path).await?)?;
                }
            }
        }
    }
}

async fn produce(
    latest: &Latest,
    init: &Init,
    ready: &Ready,
    bus: &Connection,
    path: &OwnedObjectPath,
    grant: Grant,
    raw: bool,
) -> Result<(), DesktopError> {
    init.check()?;
    let Grant {
        mut closed,
        source,
        remote,
        devices,
    } = grant;
    let devices = if devices != 0 && *init.health.borrow() == MonitorHealth::Live {
        tokio::select! {
            biased;
            _ = init.stop.cancelled() => return Err(DesktopError::Cancelled),
            result = tokio::time::timeout(Duration::from_millis(250), available_devices(bus)) =>
                devices & result.ok().flatten().unwrap_or(0),
        }
    } else {
        0
    };
    let target = source.target.clone();
    let mut consumer = if raw {
        Consumer::Raw(raw::Client::start(&target, remote).await?)
    } else {
        Consumer::png(&target, remote)?
    };
    // Absolute motion requires the selected stream's logical extent.
    let pointer = devices & POINTER != 0 && source.size.is_some_and(|(w, h)| w > 0 && h > 0);
    let keyboard = devices & KEYBOARD != 0;
    let control = (pointer || keyboard).then(|| {
        let (input, worker) = Remote::new(
            init.health.clone(),
            WaylandEvidence {
                compositor_authorized: true,
                ..remote::device_evidence(pointer, keyboard)
            },
        );
        let (bus, path, node) = (bus.clone(), path.clone(), source.node);
        let task = tokio::spawn(async move {
            worker.run(|event| notify(&bus, &path, node, event)).await;
        });
        (input, task)
    });
    let result = tokio::select! {
        biased;
        _ = init.stop.cancelled() => Err(DesktopError::Cancelled),
        _ = async {
            while let Some(Ok(message)) = closed.next().await {
                if message.header().path() == Some(path) { break; }
            }
        } => Err(failed("screen sharing ended")),
        result = async {
            let mut first = Some(source);
            loop {
                if first.is_none() && matches!(consumer, Consumer::Raw(_)) {
                    latest.requested.notified().await;
                }
                init.check()?;
                let frame = tokio::time::timeout(FRAME_WAIT, consumer.frame(bus, path, &target)).await
                    .map_err(|_| failed("PipeWire stream timed out"))??;
                init.check()?;
                latest.publish(Ok(frame));
                if let Some(source) = first.take() {
                    let input = control.as_ref().map(|(input, _)| input.clone());
                    ready.send(Ok((source, input))).map_err(|_| DesktopError::Cancelled)?;
                }
            }
        } => result,
    };
    latest.publish(Err(match &result {
        Err(error) => error.to_string(),
        Ok(()) => "screen sharing ended".into(),
    }));
    if let Some((input, task)) = control {
        input.stop();
        let _ = task.await;
    }
    consumer.retire().await;
    result
}

pub(super) struct Session {
    pub input: Option<Remote>,
    source: Source,
    tracked: Option<(Box<kwin::OutputWatcher>, String)>,
    latest: Arc<Latest>,
    stop: CancellationToken,
}

impl Session {
    pub(super) fn open(init: Init) -> Result<Self, DesktopError> {
        init.check()?;
        let latest = Arc::new(Latest::new());
        let shared = latest.clone();
        let stop = init.stop.clone();
        let (ready, started) = mpsc::sync_channel(1);
        // This acknowledgement includes the child reap, portal Close and
        // runtime teardown even when the caller dropped its JoinHandle.
        let producer = init.workers.token();
        std::thread::Builder::new()
            .name("deskdive-screencast".into())
            .spawn(move || {
                let _producer = producer;
                let result =
                    capture_runtime().and_then(|rt| rt.block_on(run(&shared, &init, &ready)));
                if let Err(error) = result {
                    let _ = ready.try_send(Err(error));
                }
            })
            .map_err(failed)?;
        let (source, input) = started.recv().map_err(failed)??;
        if stop.is_cancelled() {
            return Err(DesktopError::Cancelled);
        }
        Ok(Self {
            input,
            tracked: source.track(),
            source,
            latest,
            stop,
        })
    }

    pub(super) fn monitor(&mut self) -> Result<MonitorInfo, DesktopError> {
        let result = self.current_monitor();
        if let Some(input) = &self.input {
            input.set_monitor(result.as_ref().ok().cloned());
        }
        result
    }

    fn current_monitor(&mut self) -> Result<MonitorInfo, DesktopError> {
        let (width, height) = {
            let latest = self.latest.frame.lock().unwrap();
            let frame = latest.as_ref().map_err(failed)?;
            (frame.width, frame.height)
        };
        if let Some((watcher, name)) = &mut self.tracked {
            tracked_monitor(watcher.snapshot()?, name, width, height)
        } else {
            self.source.monitor(width, height)
        }
    }

    pub(super) fn frame(&self) -> Result<RgbaImage, DesktopError> {
        let barrier = Instant::now();
        let frame = self.latest.next_after(barrier, FRAME_WAIT)?;
        let image = if frame.raw {
            RgbaImage::from_raw(frame.width, frame.height, frame.bytes)
                .ok_or_else(|| failed("invalid raw frame"))?
        } else {
            decode_png(&frame.bytes)?
        };
        if self.stop.is_cancelled() || self.latest.frame.lock().unwrap().is_err() {
            return Err(DesktopError::Cancelled);
        }
        Ok(image)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(value: u8) -> Vec<u8> {
        let image = RgbaImage::from_pixel(4, 2, image::Rgba([value, 0, 0, 255]));
        let mut buffer = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut buffer, image::ImageFormat::Png)
            .unwrap();
        buffer.into_inner()
    }

    #[tokio::test]
    async fn frame_boundaries_and_malformed_headers() {
        let first = image(3);
        let second = image(4);
        let bytes = [first.as_slice(), second.as_slice()].concat();
        let mut input = bytes.as_slice();
        assert_eq!(read_frame(&mut input).await.unwrap().bytes, first);
        assert_eq!(read_frame(&mut input).await.unwrap().bytes, second);
        assert!(read_frame(&mut input).await.is_err());
        for bad in [
            [&first[..33], b"\0\0\0\0IHDR\0\0\0\0"].concat(),
            [&first[..33], b"\xff\xff\xff\xffIDAT"].concat(),
            first[..first.len() - 1].to_vec(),
        ] {
            assert!(read_frame(&mut bad.as_slice()).await.is_err());
        }
    }

    #[tokio::test]
    async fn timeout_and_revocation_do_not_return_cached_pixels() {
        let latest = Latest::new();
        latest.publish(Ok(read_frame(&mut image(5).as_slice()).await.unwrap()));
        assert!(latest.next(Duration::from_millis(5)).is_err());
        latest.publish(Err("revoked".into()));
        assert!(
            latest
                .next(Duration::ZERO)
                .err()
                .unwrap()
                .to_string()
                .contains("revoked")
        );
    }

    #[tokio::test]
    async fn pre_barrier_frame_is_skipped_until_post_barrier_frame_arrives() {
        let latest = Arc::new(Latest::new());
        let mut old = read_frame(&mut image(7).as_slice()).await.unwrap();
        let now = Instant::now();
        old.started_at = now - Duration::from_millis(50);
        latest.publish(Ok(old));
        let barrier = now;
        let pre_hide_in_flight = Frame {
            started_at: now - Duration::from_millis(10),
            ..read_frame(&mut image(8).as_slice()).await.unwrap()
        };
        let shared = latest.clone();
        let waiter =
            tokio::task::spawn_blocking(move || shared.next_after(barrier, Duration::from_secs(2)));
        tokio::time::sleep(Duration::from_millis(20)).await;
        latest.publish(Ok(pre_hide_in_flight));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let clean = Frame {
            started_at: barrier + Duration::from_millis(5),
            ..read_frame(&mut image(9).as_slice()).await.unwrap()
        };
        latest.publish(Ok(clean));
        let picked = waiter.await.unwrap().unwrap();
        let img = decode_png(&picked.bytes).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [9, 0, 0, 255]);
    }

    #[test]
    fn untracked_portal_source_uses_both_axes_for_fractional_scale() {
        let source = Source {
            node: 42,
            id: "share".into(),
            target: "path=42".into(),
            position: None,
            size: Some((2133, 1200)),
        };
        let monitor = source.monitor(2560, 1440).unwrap();
        assert_eq!(monitor.scale_factor, 1.2);
        assert_eq!(monitor.virtual_origin(), (0, 0));
    }

    #[test]
    fn selected_portal_source_tracks_scale_without_scaling_its_own_offset() {
        let mut outputs = vec![
            LogicalOutput {
                name: "left".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                native: (3840, 2160),
                scale: 2.0,
            },
            LogicalOutput {
                name: "right".into(),
                logical: Rect {
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                native: (1920, 1080),
                scale: 1.0,
            },
        ];
        let right = tracked_monitor(outputs.clone(), "right", 1920, 1080).unwrap();
        assert_eq!(right.bounds.x, 3840);
        assert_eq!(right.scale_factor, 1.0);
        outputs[1].logical.width = 1280;
        outputs[1].logical.height = 720;
        let right = tracked_monitor(outputs.clone(), "right", 1920, 1080).unwrap();
        assert_eq!(right.bounds.x, 3840);
        assert_eq!(right.scale_factor, 1.5);
        outputs.pop();
        assert!(tracked_monitor(outputs, "right", 1920, 1080).is_err());
    }

    // Exercise the actual D-Bus signatures and UNIX_FD handoff on a private
    // bus. A passthrough process substitutes for the PipeWire decoder.
    #[tokio::test]
    async fn portal_roundtrip() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;
        const CHILD: &str = "DESKDIVE_TEST_PRIVATE_PORTAL";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            for (name, script) in [
                (
                    "gst-inspect-1.0",
                    r#"case "$1:$DESKDIVE_TEST_PRIVATE_PORTAL" in
    pipewiresrc:*) echo keepalive-time ;;
    appsink:raw|appsink:caps|appsink:error) echo wait-on-eos ;;
    *) exit 255 ;;
esac"#,
                ),
                (
                    "gst-launch-1.0",
                    r#"test "$3" = fd=0 && test "$4" = target-object=777 || exit 1
case "$*" in
    *video/x-raw,format=RGB,framerate=8/1*) exec /bin/cat ;;
    *) exit 1 ;;
esac"#,
                ),
            ] {
                let file = dir.path().join(name);
                std::fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            // Isolate the mock from host service activation and local bus policies.
            let config = dir.path().join("session.conf");
            std::fs::write(
                &config,
                format!(r#"<busconfig>
                    <type>session</type><listen>unix:abstract=deskdive-{}</listen><auth>EXTERNAL</auth>
                    <policy context="default">
                        <allow send_destination="*"/><allow receive_sender="*"/>
                        <allow own="org.freedesktop.portal.Desktop"/>
                    </policy>
                </busconfig>"#, uuid::Uuid::new_v4()),
            )
            .unwrap();
            let helper = dir.path().join("pipewire");
            std::fs::write(
                &helper,
                include_str!("../../../tests/fixtures/wayland_remote/pipewire.py"),
            )
            .unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
            for scenario in [
                "ephemeral",
                "restore",
                "reject",
                "notify",
                "raw",
                "caps",
                "error",
                "kde-pointer",
                "kde-keyboard",
                "kde-no-devices",
                "kde-unverified",
                "kde-denied",
            ] {
                let status = std::process::Command::new("dbus-run-session")
                    .arg(format!("--config-file={}", config.display()))
                    .arg("--")
                    .arg(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "desktop::wayland::portal::tests::portal_roundtrip",
                        "--test-threads=1",
                        "-q",
                    ])
                    .env(CHILD, scenario)
                    .env("DESKDIVE_TEST_DECODER", &helper)
                    .env("HOME", dir.path().join(scenario))
                    .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                    .env(
                        "XDG_CURRENT_DESKTOP",
                        if scenario.starts_with("kde-") {
                            "KDE"
                        } else {
                            "GNOME"
                        },
                    )
                    .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
                    .env_remove("SWAYSOCK")
                    .status();
                if status
                    .as_ref()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return;
                }
                assert!(status.unwrap().success(), "{scenario}");
            }
            return;
        }

        let scenario = std::env::var(CHILD).unwrap();
        if scenario == "notify" {
            tokio::time::timeout(Duration::from_secs(5), check_notify_wire())
                .await
                .unwrap();
            return;
        }
        let raw = matches!(scenario.as_str(), "raw" | "caps" | "error");
        if raw {
            raw::HELPER_EXE
                .set(std::env::var_os("DESKDIVE_TEST_DECODER").unwrap().into())
                .unwrap();
        }
        let kde = scenario.starts_with("kde-");
        let enabled = !kde && scenario != "ephemeral";
        let reject = matches!(scenario.as_str(), "reject" | "kde-denied");
        let dir = crate::config::default_config_dir()
            .unwrap()
            .join("screencast");
        let store = token::TokenStore::new(enabled, &dir);
        if enabled {
            store.replace(Some("original".into())).unwrap();
        }
        let bus = Connection::session().await.unwrap();
        let mut messages = MessageStream::from(&bus);
        bus.request_name(SERVICE).await.unwrap();
        let (remote, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let remote = remote.into_std().unwrap();
        remote.set_nonblocking(false).unwrap();
        peer.write_all(&scenario.as_bytes()[..1]).await.unwrap();
        let (socket, pipe) = UnixStream::pair().unwrap();
        pipe.set_nonblocking(true).unwrap();
        let mut pipe = tokio::net::UnixStream::from_std(pipe).unwrap();
        let requested = AtomicBool::new(false);
        let client = tokio::task::spawn_blocking(move || {
            WaylandDesktop::with_settings(&crate::config::ControlSettings {
                wayland_restore_token: enabled,
                wayland_input: kde,
                wayland_monitor: kde,
                ..Default::default()
            })
        });
        let session = "/org/freedesktop/portal/desktop/session/test";
        let server = async {
            for method in [
                "CreateSession",
                "SelectDevices",
                "SelectSources",
                "Start",
                "OpenPipeWireRemote",
                "Get",
                "Close",
            ] {
                if (method == "SelectDevices" && !kde)
                    || (method == "Get" && (!kde || scenario == "kde-no-devices"))
                {
                    continue;
                }
                let request = next_call(&mut messages).await;
                let header = request.header();
                assert_eq!(header.member().unwrap().as_str(), method);
                if kde && matches!(method, "CreateSession" | "SelectDevices" | "Start") {
                    assert_eq!(header.interface().unwrap().as_str(), REMOTE);
                }
                let mut response = HashMap::new();
                match method {
                    "CreateSession" => {
                        assert!(requested.load(Ordering::SeqCst), "premature screen chooser");
                        let options: Properties = request.body().deserialize().unwrap();
                        assert!(options.contains_key("session_handle_token"));
                        response.insert("session_handle", Variant::from(session));
                    }
                    "SelectDevices" => {
                        let (_, options): (OwnedObjectPath, Properties) =
                            request.body().deserialize().unwrap();
                        assert_eq!(u32::try_from(&options["types"]).unwrap(), 3);
                    }
                    "SelectSources" => {
                        let (path, options): (OwnedObjectPath, Properties) =
                            request.body().deserialize().unwrap();
                        assert_eq!(path.as_str(), session);
                        assert_eq!(u32::try_from(&options["types"]).unwrap(), 1);
                        assert!(!bool::try_from(&options["multiple"]).unwrap());
                        assert_eq!(options.contains_key("persist_mode"), enabled);
                        assert_eq!(options.contains_key("restore_token"), enabled);
                        if enabled {
                            assert_eq!(
                                <&str>::try_from(&options["restore_token"]).unwrap(),
                                "original"
                            );
                            assert_eq!(u32::try_from(&options["persist_mode"]).unwrap(), 2);
                        }
                    }
                    "Start" => {
                        let (_, _, _): (OwnedObjectPath, String, Properties) =
                            request.body().deserialize().unwrap();
                        let properties = HashMap::from([
                            ("pipewire-serial", Variant::from(777u64)),
                            ("size", Variant::from((2i32, 1i32))),
                            ("source_type", Variant::from(1u32)),
                        ]);
                        response.insert("streams", Variant::from(vec![(42u32, properties)]));
                        response.insert("restore_token", Variant::from("replacement"));
                        if kde && scenario != "kde-no-devices" {
                            let devices = if scenario == "kde-keyboard" {
                                1u32
                            } else {
                                3u32
                            };
                            response.insert("devices", Variant::from(devices));
                        }
                    }
                    "Get" => {
                        let (interface, key): (String, String) =
                            request.body().deserialize().unwrap();
                        assert_eq!(interface, REMOTE);
                        assert_eq!(key, "AvailableDeviceTypes");
                        if scenario == "kde-unverified" {
                            bus.reply_error(
                                &header,
                                "org.freedesktop.DBus.Error.UnknownProperty",
                                &(),
                            )
                            .await
                            .unwrap();
                        } else {
                            let available = if scenario == "kde-pointer" {
                                2u32
                            } else {
                                3u32
                            };
                            bus.reply(&header, &Variant::from(available)).await.unwrap();
                        }
                        continue;
                    }
                    "OpenPipeWireRemote" => {
                        let (_, _): (OwnedObjectPath, Properties) =
                            request.body().deserialize().unwrap();
                        if raw {
                            bus.reply(&header, &Fd::from(remote.as_fd())).await.unwrap();
                            if scenario == "caps" {
                                // A format rejection gets a new socket on the same grant.
                                let reopen = next_call(&mut messages).await;
                                let header = reopen.header();
                                assert_eq!(header.member().unwrap().as_str(), "OpenPipeWireRemote");
                                let (path, _): (OwnedObjectPath, Properties) =
                                    reopen.body().deserialize().unwrap();
                                assert_eq!(path.as_str(), session);
                                bus.reply(&header, &Fd::from(socket.as_fd())).await.unwrap();
                            }
                        } else {
                            bus.reply(&header, &Fd::from(socket.as_fd())).await.unwrap();
                        }
                        continue;
                    }
                    "Close" => {
                        assert_eq!(header.path().unwrap().as_str(), session);
                        bus.reply(&header, &()).await.unwrap();
                        break;
                    }
                    _ => unreachable!(),
                }
                // Send the response before the method return, on purpose.
                let path = zbus::ObjectPath::try_from(format!("{ROOT}/request/{method}")).unwrap();
                bus.emit_signal(
                    header.sender(),
                    &path,
                    "org.freedesktop.portal.Request",
                    "Response",
                    &(
                        if reject && method == "Start" {
                            2u32
                        } else {
                            0u32
                        },
                        response,
                    ),
                )
                .await
                .unwrap();
                bus.reply(&header, &path).await.unwrap();
                if reject && method == "Start" {
                    let close = next_call(&mut messages).await;
                    assert_eq!(close.header().member().unwrap().as_str(), "Close");
                    bus.reply(&close.header(), &()).await.unwrap();
                    break;
                }
            }
        };
        let feed = async {
            for value in (1..=255).cycle() {
                if pipe.write_all(&image(value)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let observe = async {
            let desktop = client.await.unwrap().unwrap();
            assert_eq!(desktop.capture_backend(), Some(CaptureTool::Portal.name()));
            assert_eq!(
                desktop.capabilities(),
                WaylandEvidence::default().capabilities(false)
            );
            if kde {
                desktop.monitor.send_replace(MonitorHealth::Live);
            }
            requested.store(true, Ordering::SeqCst);
            let first = desktop.observe(CaptureRequest::default()).await;
            if reject {
                assert!(matches!(first, Err(DesktopError::Backend(_))));
                assert!(store.load().unwrap().is_none());
                return;
            }
            if scenario == "error" {
                assert!(matches!(first, Err(DesktopError::Backend(_))));
                return;
            }
            let first = first.unwrap();
            if kde {
                if matches!(scenario.as_str(), "kde-no-devices" | "kde-unverified") {
                    assert!(desktop.input_driver().is_none());
                } else {
                    let proof = desktop.input_driver().unwrap().remote.evidence();
                    assert_eq!(proof.supports_pointer(true), scenario == "kde-pointer");
                    assert_eq!(proof.supports_keyboard(true), scenario == "kde-keyboard");
                    assert!(!proof.supports_capture_exclusion());
                }
                let gestures = desktop.wayland_evidence().unwrap();
                assert!(!gestures.supports_pointer(true) && !gestures.supports_keyboard(true));
                assert!(!desktop.supports_hold() && !desktop.capabilities().input_injection);
                desktop.monitor.send_replace(MonitorHealth::Lost);
                assert!(!desktop.capabilities().input_injection);
            }
            if enabled {
                let mut options = HashMap::new();
                assert!(store.select_sources(&mut options).unwrap());
                assert!(options["restore_token"] == Variant::from("replacement"));
            } else {
                assert!(!dir.exists());
            }
            let second = desktop
                .clone()
                .observe_passive(CaptureRequest::default())
                .await
                .unwrap();
            assert_eq!(first.monitors[0].scale_factor, 2.0);
            assert_eq!(second.observation_id, 0);
            assert_eq!(first.monitors, second.monitors);
            assert_ne!(first.frame, second.frame);
            if scenario == "raw" {
                assert_eq!(first.frame.get_pixel(0, 0).0, [2, 0, 0, 255]);
                assert_eq!(second.frame.get_pixel(0, 0).0, [3, 0, 0, 255]);
                // A change during capture invalidates the old geometry.
                // The next observation must use the newly negotiated scale.
                assert!(matches!(
                    desktop.observe_passive(CaptureRequest::default()).await,
                    Err(DesktopError::Backend(_))
                ));
                let resized = desktop
                    .observe_passive(CaptureRequest::default())
                    .await
                    .unwrap();
                assert_eq!(resized.monitors[0].scale_factor, 3.0);
                assert_eq!(resized.frame.dimensions(), (6, 3));
                assert_eq!(resized.frame.get_pixel(5, 2).0, [5, 0, 0, 255]);
                let mut late = desktop.observe_passive(CaptureRequest::default());
                let pid = tokio::select! {
                    _ = &mut late => panic!("stalled request completed"),
                    pid = peer.read_u32() => pid.unwrap(),
                };
                desktop.wait_passive_captures_idle().await;
                assert!(matches!(late.await, Err(DesktopError::Cancelled)));
                // SAFETY: inspect without consuming the supervisor's wait status.
                let rc = unsafe {
                    let mut info = std::mem::zeroed();
                    libc::waitid(
                        libc::P_PID,
                        pid,
                        &mut info,
                        libc::WNOHANG | libc::WNOWAIT | libc::WEXITED,
                    )
                };
                assert_eq!(rc, -1);
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ECHILD)
                );
            }
            tokio::task::spawn_blocking(move || drop(desktop))
                .await
                .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(8), async {
            tokio::select! {
                _ = async {tokio::join!(server, observe);} => (),
                _ = feed => panic!("consumer stopped"),
            }
        })
        .await
        .unwrap();
    }

    async fn next_call(messages: &mut MessageStream) -> zbus::Message {
        loop {
            let message = messages.next().await.unwrap().unwrap();
            if message.header().message_type() == zbus::message::Type::MethodCall {
                return message;
            }
        }
    }

    async fn check_notify_wire() {
        let bus = Connection::session().await.unwrap();
        let mut calls = MessageStream::from(&bus);
        bus.request_name(SERVICE).await.unwrap();
        let client = Connection::session().await.unwrap();
        let session =
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/test").unwrap();
        for (event, name, expected) in [
            (
                Notify::Down(RemoteHeld::Button(MouseButton::Left)),
                "NotifyPointerButton",
                (0x110, 1),
            ),
            (
                Notify::Up(RemoteHeld::Button(MouseButton::Left)),
                "NotifyPointerButton",
                (0x110, 0),
            ),
            (
                Notify::Down(RemoteHeld::Keycode(29)),
                "NotifyKeyboardKeycode",
                (29, 1),
            ),
            (
                Notify::Up(RemoteHeld::Keysym(0x0100_754c)),
                "NotifyKeyboardKeysym",
                (0x0100_754c, 0),
            ),
            (
                Notify::Motion(1.5, 2.75),
                "NotifyPointerMotionAbsolute",
                (0, 0),
            ),
            (Notify::Wheel(-1), "NotifyPointerAxisDiscrete", (0, 0)),
        ] {
            let server = async {
                let message = next_call(&mut calls).await;
                let header = message.header();
                assert_eq!(header.interface().unwrap().as_str(), REMOTE);
                assert_eq!(header.member().unwrap().as_str(), name);
                let (path, options) = match event {
                    Notify::Motion(..) => {
                        let (path, options, node, x, y): (
                            OwnedObjectPath,
                            Properties,
                            u32,
                            f64,
                            f64,
                        ) = message.body().deserialize().unwrap();
                        assert_eq!((node, x, y), (42, 1.5, 2.75));
                        (path, options)
                    }
                    Notify::Wheel(_) => {
                        let (path, options, axis, steps): (OwnedObjectPath, Properties, u32, i32) =
                            message.body().deserialize().unwrap();
                        assert_eq!((axis, steps), (0, -1));
                        (path, options)
                    }
                    _ => {
                        let (path, options, code, down): (OwnedObjectPath, Properties, i32, u32) =
                            message.body().deserialize().unwrap();
                        assert_eq!((code, down), expected);
                        (path, options)
                    }
                };
                assert_eq!(path, session);
                assert!(options.is_empty());
                bus.reply(&header, &()).await.unwrap();
            };
            let (sent, ()) = tokio::join!(notify(&client, &session, 42, event), server);
            sent.unwrap();
        }
    }
}
