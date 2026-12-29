//! Optional compositor input on the same monitored action path as the portal.
mod keyboard;
mod protocol;

use super::{
    DesktopError, MonitorHealth, MouseButton, WaylandEvidence, capture_runtime,
    remote::{self, Notify, Remote, RemoteHeld, RemoteState, Worker},
    unavailable,
    xkb::Keymap,
};
use keyboard::Keyboard;
use protocol::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use std::{
    cell::{OnceCell, RefCell},
    os::fd::AsFd,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    sync::{oneshot, watch},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    backend::WaylandError,
    delegate_noop,
    protocol::{wl_callback, wl_keyboard, wl_pointer, wl_registry, wl_seat},
};

fn timestamp() -> u32 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u32
}

pub(super) fn launch(health: watch::Receiver<MonitorHealth>) -> Option<Remote> {
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
    let path = if display.is_absolute() {
        display
    } else {
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        if !runtime.is_absolute() {
            return None;
        }
        runtime.join(display)
    };
    launch_at(path, health)
}

fn launch_at(path: PathBuf, health: watch::Receiver<MonitorHealth>) -> Option<Remote> {
    let (remote, worker) = Remote::new(health.clone(), WaylandEvidence::default());
    // A synchronous Driver edge may wait for a reply even on a single-thread
    // caller runtime. The connection and all XKB state stay on this thread.
    std::thread::Builder::new()
        .name("deskdive-wayland-input".into())
        .spawn(move || {
            if let Ok(runtime) = capture_runtime() {
                runtime.block_on(run(path, health, worker));
            }
        })
        .ok()?;
    Some(remote)
}

async fn run(path: PathBuf, mut health: watch::Receiver<MonitorHealth>, worker: Worker) {
    let devices = RefCell::new(Devices::new(worker.state.clone()));
    let link = OnceCell::new();
    let receive = async {
        let status = *health
            .wait_for(|h| *h != MonitorHealth::Starting)
            .await
            .ok()?;
        if status != MonitorHealth::Live {
            return None;
        }
        let socket = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::net::UnixStream::connect(path),
        )
        .await
        .ok()?
        .ok()?;
        let conn = Connection::from_socket(socket.into_std().ok()?).ok()?;
        let mut queue = conn.new_event_queue::<Devices>();
        let (conn, qh) = link.get_or_init(|| (conn, queue.handle()));
        // SAFETY: the connection owns the socket and outlives its registration.
        let fd =
            unsafe { AsyncFd::register_with_interest(conn.as_fd(), Interest::READABLE) }.ok()?;
        let _registry = conn.display().get_registry(qh, ());
        loop {
            queue.dispatch_pending(&mut devices.borrow_mut()).ok()?;
            conn.flush().ok()?;
            let Some(guard) = queue.prepare_read() else {
                continue;
            };
            let mut ready = fd.readable().await.ok()?;
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    ready.clear_ready()
                }
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None::<()>,
            }
        }
    };
    let send = worker.run(|event| deliver(&link, &devices, event));
    tokio::pin!(send);
    tokio::select! {
        biased;
        _ = receive => {
            devices.borrow().state.stop();
            send.await;
        }
        _ = &mut send => {}
    }
    if let Some((conn, _)) = link.get() {
        let mut devices = devices.borrow_mut();
        devices.keyboard = None;
        if let Some(pointer) = devices.pointer.take() {
            pointer.destroy();
        }
        let _ = conn.flush();
    }
}

async fn deliver(
    link: &OnceCell<(Connection, QueueHandle<Devices>)>,
    devices: &RefCell<Devices>,
    event: Notify,
) -> Result<(), DesktopError> {
    let (conn, qh) = link.get().ok_or_else(unavailable)?;
    devices.borrow_mut().send(event)?;
    let (tx, rx) = oneshot::channel();
    conn.display()
        .sync(qh, Barrier::Delivery(Mutex::new(Some(tx))));
    conn.flush().map_err(|_| remote::uncertain())?;
    rx.await.map_err(|_| remote::uncertain())
}

struct Devices {
    state: Arc<RemoteState>,
    revision: u64,
    globals: Vec<u32>,
    seat: Option<wl_seat::WlSeat>,
    pointer_manager: Option<ZwlrVirtualPointerManagerV1>,
    pointer: Option<ZwlrVirtualPointerV1>,
    keyboard_manager: Option<ZwpVirtualKeyboardManagerV1>,
    has_keyboard: bool,
    listener: Option<wl_keyboard::WlKeyboard>,
    keyboard: Option<Keyboard>,
}

enum Barrier {
    Ready(u64),
    Delivery(Mutex<Option<oneshot::Sender<()>>>),
}

impl Devices {
    fn new(state: Arc<RemoteState>) -> Self {
        Self {
            state,
            revision: 0,
            globals: Vec::new(),
            seat: None,
            pointer_manager: None,
            pointer: None,
            keyboard_manager: None,
            has_keyboard: false,
            listener: None,
            keyboard: None,
        }
    }

    fn bind(&mut self, conn: &Connection, qh: &QueueHandle<Self>) {
        let Some(seat) = &self.seat else { return };
        if self.has_keyboard && self.keyboard_manager.is_some() && self.listener.is_none() {
            self.listener = Some(seat.get_keyboard(qh, ()));
        }
        if let Some(manager) = &self.pointer_manager
            && self.pointer.is_none()
        {
            self.pointer = Some(manager.create_virtual_pointer(Some(seat), qh, ()));
            self.changed(conn, qh);
        }
    }

    fn changed(&mut self, conn: &Connection, qh: &QueueHandle<Self>) {
        self.state.update(WaylandEvidence::default());
        self.revision = self.revision.wrapping_add(1);
        // A registry global can be advertised to a client denied device creation.
        // Publish only after the compositor processes creation and the keymap.
        conn.display().sync(qh, Barrier::Ready(self.revision));
    }

    fn ready(&self, revision: u64) {
        if revision != self.revision {
            return;
        }
        let pointer = self.pointer.is_some();
        let keyboard = self.keyboard.is_some();
        if pointer || keyboard {
            self.state.update(WaylandEvidence {
                virtual_pointer_verified: pointer,
                virtual_keyboard_verified: keyboard,
                ..remote::device_evidence(pointer, keyboard)
            });
        }
    }

    fn send(&mut self, event: Notify) -> Result<(), DesktopError> {
        let time = timestamp();
        let down = matches!(event, Notify::Down(_));
        let pointer = || self.pointer.as_ref().ok_or_else(unavailable);
        match event {
            Notify::Motion(x, y) => {
                const EXTENT: u32 = 1 << 24;
                let scale = |v: f64| (v * f64::from(EXTENT)).round() as u32;
                pointer()?.motion_absolute(time, scale(x), scale(y), EXTENT, EXTENT);
            }
            Notify::Wheel(delta) => {
                pointer()?.axis_source(wl_pointer::AxisSource::Wheel);
                pointer()?.axis_discrete(
                    time,
                    wl_pointer::Axis::VerticalScroll,
                    f64::from(delta) * 15.,
                    delta,
                );
            }
            Notify::Down(RemoteHeld::Button(button)) | Notify::Up(RemoteHeld::Button(button)) => {
                let code = match button {
                    MouseButton::Left => 0x110,
                    MouseButton::Right => 0x111,
                    MouseButton::Middle => 0x112,
                };
                let state = if down {
                    wl_pointer::ButtonState::Pressed
                } else {
                    wl_pointer::ButtonState::Released
                };
                pointer()?.button(time, code, state);
            }
            Notify::Down(key) | Notify::Up(key) => {
                return match self.keyboard.as_mut() {
                    Some(keyboard) => keyboard.key(time, key, down),
                    None if !down => Ok(()), // Removed keyboards release before destruction.
                    None => Err(unavailable()),
                };
            }
        }
        pointer()?.frame();
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Devices {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if version > 0 => {
                match interface.as_str() {
                    "wl_seat" if state.seat.is_none() => {
                        state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                    }
                    "zwlr_virtual_pointer_manager_v1" if state.pointer_manager.is_none() => {
                        state.pointer_manager = Some(registry.bind(name, 1, qh, ()));
                    }
                    "zwp_virtual_keyboard_manager_v1" if state.keyboard_manager.is_none() => {
                        state.keyboard_manager = Some(registry.bind(name, 1, qh, ()));
                    }
                    _ => return,
                }
                state.globals.push(name);
                state.bind(conn, qh);
            }
            wl_registry::Event::GlobalRemove { name } if state.globals.contains(&name) => {
                state.state.stop();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Devices {
    fn event(
        state: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            state.has_keyboard = caps.contains(wl_seat::Capability::Keyboard);
            if !state.has_keyboard
                && let Some(keyboard) = state.listener.take()
            {
                if keyboard.version() >= 3 {
                    keyboard.release();
                }
                state.keyboard = None;
                state.changed(conn, qh);
            }
            state.bind(conn, qh);
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Devices {
    fn event(
        state: &mut Self,
        device: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_keyboard::Event::Keymap { format, fd, size } = event else {
            return;
        };
        if state.listener.as_ref() != Some(device) {
            return;
        }
        let map = Keymap::from_fd(format, fd, size);
        match (map, state.keyboard.as_mut()) {
            (Some(map), Some(keyboard)) => match keyboard.reload(timestamp(), map) {
                Ok(false) => return,
                Ok(true) => {}
                Err(_) => state.keyboard = None,
            },
            (Some(map), None) => {
                let (Some(manager), Some(seat)) = (&state.keyboard_manager, &state.seat) else {
                    return;
                };
                let device = manager.create_virtual_keyboard(seat, qh, ());
                state.keyboard = Keyboard::new(device, map).ok();
            }
            (None, _) => state.keyboard = None,
        }
        state.changed(conn, qh);
    }
}

impl Dispatch<wl_callback::WlCallback, Barrier> for Devices {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        barrier: &Barrier,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match barrier {
            Barrier::Ready(revision) => state.ready(*revision),
            Barrier::Delivery(tx) => {
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
        }
    }
}

delegate_noop!(Devices: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(Devices: ignore ZwlrVirtualPointerV1);
delegate_noop!(Devices: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(Devices: ignore ZwpVirtualKeyboardV1);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::wayland::{MonitorHealth, WaylandEvidence, remote::Remote};
    use crate::desktop::{Driver, MonitorInfo, Rect, wayland::WaylandMonitor};
    use std::os::unix::net::UnixStream;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::watch;
    use wayland_client::Proxy;

    async fn request(peer: &mut tokio::net::UnixStream) -> (u32, u32, Vec<u32>) {
        let mut header = [0; 8];
        peer.read_exact(&mut header).await.unwrap();
        let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
        let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
        let mut body = vec![0; (word >> 16) as usize - 8];
        peer.read_exact(&mut body).await.unwrap();
        let (words, rest) = body.as_chunks::<4>();
        assert!(rest.is_empty());
        (
            object,
            word & 0xffff,
            words.iter().copied().map(u32::from_ne_bytes).collect(),
        )
    }

    async fn global(peer: &mut tokio::net::UnixStream, registry: u32, id: u32, interface: &str) {
        let length = (interface.len() + 1) as u32;
        let size = 20 + length.next_multiple_of(4);
        let mut bytes: Vec<_> = [registry, size << 16, id, length]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect();
        bytes.extend(interface.as_bytes());
        bytes.resize(size as usize - 4, 0);
        bytes.extend(1u32.to_ne_bytes());
        peer.write_all(&bytes).await.unwrap();
    }

    async fn sync(peer: &mut tokio::net::UnixStream) {
        let (object, opcode, args) = request(peer).await;
        assert_eq!((object, opcode), (1, 0));
        let bytes: Vec<_> = [args[0], 12 << 16, 0]
            .into_iter()
            .flat_map(u32::to_ne_bytes)
            .collect();
        peer.write_all(&bytes).await.unwrap();
    }

    #[tokio::test]
    async fn pointer_delivery_uses_logical_output_extents_and_releases_on_monitor_loss() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("wayland");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let (health, rx) = watch::channel(MonitorHealth::Starting);
            let remote = launch_at(path, rx).unwrap();
            let screen = |name: &str, x, width, scale_factor| WaylandMonitor {
                info: MonitorInfo {
                    id: name.into(),
                    bounds: Rect {
                        x,
                        y: 0,
                        width,
                        height: 100,
                    },
                    scale_factor,
                    primary: x == 0,
                    work_area: None,
                },
                logical: Rect {
                    x: x / 2,
                    y: 0,
                    width: 100,
                    height: (100. / scale_factor) as u32,
                },
            };
            remote.set_outputs(&[screen("left", -200, 200, 2.), screen("right", 0, 100, 1.)]);
            assert!(
                tokio::time::timeout(Duration::from_millis(15), listener.accept())
                    .await
                    .is_err()
            );
            health.send_replace(MonitorHealth::Live);
            let (mut peer, _) = listener.accept().await.unwrap();
            let (_, _, args) = request(&mut peer).await;
            let registry = args[0];
            global(&mut peer, registry, 5, "wl_seat").await;
            global(&mut peer, registry, 6, "zwlr_virtual_pointer_manager_v1").await;
            let (_, _, seat) = request(&mut peer).await;
            let (_, _, manager) = request(&mut peer).await;
            let (object, opcode, created) = request(&mut peer).await;
            assert_eq!(
                (object, opcode, created[0]),
                (*manager.last().unwrap(), 0, *seat.last().unwrap())
            );
            let pointer = created[1];
            assert!(!remote.evidence().supports_pointer(true));
            sync(&mut peer).await;
            while !remote.evidence().supports_pointer(true) {
                tokio::task::yield_now().await;
            }
            let driver = remote::InputDriver {
                core: Arc::default(),
                remote: remote.clone(),
            };
            let moving = tokio::task::spawn_blocking(move || {
                driver.move_to(-100, 50)?;
                driver.button(MouseButton::Left, true)
            });
            let (object, opcode, args) = request(&mut peer).await;
            assert_eq!((object, opcode), (pointer, 1));
            let x = f64::from(args[1]) / f64::from(args[3]);
            let y = f64::from(args[2]) / f64::from(args[4]);
            assert!((x - 0.25125).abs() < 1e-6 && (y - 0.2525).abs() < 1e-6);
            assert_eq!(request(&mut peer).await, (pointer, 4, vec![]));
            sync(&mut peer).await;
            for down in [1, 0] {
                let (object, opcode, args) = request(&mut peer).await;
                assert_eq!((object, opcode), (pointer, 2));
                assert_eq!(&args[1..], &[0x110, down]);
                assert_eq!(request(&mut peer).await, (pointer, 4, vec![]));
                sync(&mut peer).await;
                if down == 1 {
                    while !moving.is_finished() {
                        tokio::task::yield_now().await;
                    }
                    health.send_replace(MonitorHealth::Lost);
                }
            }
            moving.await.unwrap().unwrap();
            remote.release().await.unwrap();
            assert!(!remote.evidence().supports_pointer(true));
            assert!(remote.held_inputs().clear());
            remote.stop();
            assert_eq!(request(&mut peer).await, (pointer, 8, vec![]));
        })
        .await
        .unwrap();
    }

    #[test]
    fn registry_advertisement_alone_cannot_authorize_the_pointer() {
        let (client, _peer) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<Devices>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let (health, rx) = watch::channel(MonitorHealth::Starting);
        let (remote, worker) = Remote::new(rx, WaylandEvidence::default());
        remote.set_monitor(Some(MonitorInfo {
            id: "screen".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 32,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }));
        let mut devices = Devices::new(worker.state.clone());
        let advertise = |devices: &mut Devices, name, interface: &str| {
            Devices::event(
                devices,
                &registry,
                wl_registry::Event::Global {
                    name,
                    interface: interface.into(),
                    version: 1,
                },
                &(),
                &conn,
                &qh,
            );
        };
        advertise(
            &mut devices,
            1,
            ZwlrVirtualPointerManagerV1::interface().name,
        );
        assert!(devices.pointer.is_none());
        advertise(&mut devices, 2, "wl_seat");
        assert!(devices.pointer.is_some());
        assert!(!remote.evidence().virtual_pointer_verified);
        devices.ready(devices.revision);
        assert!(!remote.evidence().virtual_pointer_verified);
        health.send_replace(MonitorHealth::Live);
        let proof = remote.evidence();
        assert!(proof.virtual_pointer_verified && proof.supports_pointer(true));
        assert!(!proof.virtual_keyboard_verified && !proof.supports_keyboard(true));
        assert!(!proof.supports_hold(true) && !proof.supports_capture_exclusion());
        health.send_replace(MonitorHealth::Lost);
        assert!(!remote.evidence().supports_pointer(true));
        let old = devices.revision;
        Devices::event(
            &mut devices,
            &registry,
            wl_registry::Event::GlobalRemove { name: 1 },
            &(),
            &conn,
            &qh,
        );
        devices.ready(old);
        health.send_replace(MonitorHealth::Live);
        assert!(!remote.evidence().supports_pointer(true));
    }
}
