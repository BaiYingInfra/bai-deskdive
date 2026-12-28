//! Input uses its authorizing connection. The capture mutex is never
//! acquired by admission, input delivery, takeover or compensation.
use super::*;
use crate::control::{
    HeldInput, HeldInputState, HeldInputs, RELEASE_IO_LIMIT, RefusalCode, STOP_DEADLINE,
};
use crate::desktop::driver::Held;
use tokio::{
    sync::{mpsc as queue, oneshot, watch},
    time::{Instant as Clock, timeout_at},
};

type Outcome = Result<(), DesktopError>;
const NORMAL_CALL_LIMIT: Duration = Duration::from_millis(40);

// The takeover proof covers the entire intervention, including monitor
// latency. Each transport call gets only part of that budget.
pub(super) fn device_evidence(pointer: bool, keyboard: bool) -> WaylandEvidence {
    WaylandEvidence {
        live_takeover: Some(InterventionCapability {
            source: InterventionSource::Evdev,
            relinquishment_bound: STOP_DEADLINE,
        }),
        pointer_verified: pointer,
        keyboard_verified: keyboard,
        release_verified: pointer || keyboard,
        ..Default::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteHeld {
    Button(MouseButton),
    Keycode(i32),
    Keysym(i32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Notify {
    Down(RemoteHeld),
    Up(RemoteHeld),
    Motion(f64, f64),
    Wheel(i32),
}

impl Notify {
    fn keyboard(self) -> bool {
        matches!(
            self,
            Self::Down(RemoteHeld::Keycode(_) | RemoteHeld::Keysym(_))
                | Self::Up(RemoteHeld::Keycode(_) | RemoteHeld::Keysym(_))
        )
    }
}

pub(super) fn uncertain() -> DesktopError {
    DesktopError::Backend("Wayland input delivery uncertain".into())
}

enum Geometry {
    Stream(MonitorInfo),
    Outputs(Vec<WaylandMonitor>),
}

impl Geometry {
    fn motion(&self, x: i32, y: i32) -> Result<Notify, DesktopError> {
        match self {
            Self::Stream(monitor) => {
                let point = NormPoint::from_pixel(monitor.bounds, x, y)?;
                let logical =
                    CoordinateMapper::new(vec![monitor.clone()])?.to_logical(None, point)?;
                Ok(Notify::Motion(logical.x, logical.y))
            }
            Self::Outputs(outputs) => {
                let desktop = logical_union(outputs)?;
                let output = outputs
                    .iter()
                    .find(|o| o.info.bounds.contains(x, y))
                    .ok_or_else(unavailable)?;
                let src = output.info.bounds;
                let dst = output.logical;
                // Virtual pointers address the entire logical layout. Map pixel
                // centers on the hit output before normalizing against the union.
                let axis = |pixel: i32, origin, size, offset, logical, extent| {
                    (f64::from(offset)
                        + (f64::from(pixel.abs_diff(origin)) + 0.5) * f64::from(logical)
                            / f64::from(size))
                        / f64::from(extent)
                };
                Ok(Notify::Motion(
                    axis(
                        x,
                        src.x,
                        src.width,
                        dst.x.abs_diff(desktop.x),
                        dst.width,
                        desktop.width,
                    ),
                    axis(
                        y,
                        src.y,
                        src.height,
                        dst.y.abs_diff(desktop.y),
                        dst.height,
                        desktop.height,
                    ),
                ))
            }
        }
    }
}

// A reservation carries the deadline of its pending priority batch until
// DesktopCore collects that edge or the compositor confirms its release.
type Reservation = (RemoteHeld, Option<Clock>);

pub(super) struct RemoteState {
    health: watch::Receiver<MonitorHealth>,
    evidence: Mutex<WaylandEvidence>,
    geometry: Mutex<Option<Geometry>>,
    reset: tokio::sync::Notify,
    held: Mutex<Vec<Reservation>>,
    released: std::sync::Condvar,
    stop: CancellationToken,
}

impl RemoteState {
    pub fn update(&self, proof: WaylandEvidence) {
        *self.evidence.lock().unwrap() = proof;
        if !proof.release_verified && !self.held.lock().unwrap().is_empty() {
            self.reset.notify_one();
        }
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }

    fn proof(&self) -> WaylandEvidence {
        let live = *self.health.borrow() == MonitorHealth::Live;
        let mut proof = *self.evidence.lock().unwrap();
        proof.live_takeover = proof
            .live_takeover
            .filter(|p| live && p.relinquishment_bound <= STOP_DEADLINE);
        let ready = !self.stop.is_cancelled() && self.geometry.lock().unwrap().is_some();
        proof.compositor_authorized &= ready;
        proof.virtual_pointer_verified &= ready && live;
        proof.virtual_keyboard_verified &= ready && live;
        proof
    }

    fn caps(&self) -> Capabilities {
        let mut caps = self.proof().capabilities(true);
        caps.physical_input_monitoring = *self.health.borrow() == MonitorHealth::Live;
        caps
    }

    fn is_held(&self, input: RemoteHeld) -> bool {
        self.held
            .lock()
            .unwrap()
            .iter()
            .any(|(key, _)| *key == input)
    }

    fn reserve(&self, event: Notify) -> Outcome {
        if let Notify::Up(_) = event {
            return Ok(());
        }
        if !self.caps().input_injection {
            return Err(unavailable());
        }
        if let Notify::Down(input) = event {
            let mut held = self.held.lock().unwrap();
            if held.iter().any(|(key, _)| *key == input) {
                return Err(DesktopError::InvalidInput("duplicate Wayland down".into()));
            }
            held.push((input, None));
        }
        Ok(())
    }
}

struct Request {
    event: Notify,
    deadline: Clock,
    reply: Box<dyn FnOnce(Outcome) + Send>,
}

type Release = (Clock, oneshot::Sender<Outcome>);

#[derive(Clone)]
pub(super) struct Remote {
    state: Arc<RemoteState>,
    ordinary: queue::Sender<Request>,
    priority: queue::UnboundedSender<Release>,
}

pub(super) struct Worker {
    pub state: Arc<RemoteState>,
    ordinary: queue::Receiver<Request>,
    priority: queue::UnboundedReceiver<Release>,
}

impl Remote {
    pub fn evidence(&self) -> WaylandEvidence {
        self.state.proof()
    }

    pub fn new(
        health: watch::Receiver<MonitorHealth>,
        evidence: WaylandEvidence,
    ) -> (Self, Worker) {
        let state = Arc::new(RemoteState {
            health,
            evidence: Mutex::new(evidence),
            geometry: Mutex::default(),
            reset: tokio::sync::Notify::new(),
            held: Mutex::default(),
            released: std::sync::Condvar::new(),
            stop: CancellationToken::new(),
        });
        let (ordinary, input) = queue::channel(1);
        let (priority, release) = queue::unbounded_channel();
        (
            Self {
                state: state.clone(),
                ordinary,
                priority,
            },
            Worker {
                state,
                ordinary: input,
                priority: release,
            },
        )
    }

    pub fn set_monitor(&self, monitor: Option<MonitorInfo>) {
        *self.state.geometry.lock().unwrap() = monitor.map(Geometry::Stream);
    }

    pub fn set_outputs(&self, outputs: &[WaylandMonitor]) {
        *self.state.geometry.lock().unwrap() =
            (!outputs.is_empty()).then(|| Geometry::Outputs(outputs.to_vec()));
    }

    pub fn stop(&self) {
        self.state.stop();
    }

    pub fn held_inputs(&self) -> HeldInputs {
        let mut inputs = HeldInputs::default();
        for (input, _) in self.state.held.lock().unwrap().iter() {
            inputs.state = HeldInputState::ReleasePending;
            inputs.unresolved.push(match input {
                RemoteHeld::Button(button) => HeldInput::Button(*button),
                // Do not disclose text or raw key identities in receipts.
                _ => HeldInput::Key("Key".into()),
            });
        }
        inputs
    }

    fn submit(
        &self,
        event: Notify,
        reply: impl FnOnce(Outcome) + Send + 'static,
    ) -> Result<Clock, DesktopError> {
        let deadline = Clock::now() + NORMAL_CALL_LIMIT;
        self.ordinary
            .try_send(Request {
                event,
                deadline,
                reply: Box::new(reply),
            })
            .map_err(|_| unavailable())?;
        Ok(deadline)
    }

    // Driver's button/key/motion methods are synchronous. The portal has its
    // own runtime, so waiting for one reply never needs the caller's reactor.
    fn send(&self, event: Notify) -> Outcome {
        if let Notify::Up(input) = event {
            if !self.state.is_held(input) {
                return Ok(());
            }
        } else {
            let proof = self.evidence();
            let allowed = if event.keyboard() {
                proof.supports_keyboard(true)
            } else {
                proof.supports_pointer(true)
            };
            if !allowed {
                return Err(unavailable());
            }
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let deadline = self.submit(event, move |answer| {
            let _ = tx.send(answer);
        })?;
        rx.recv_timeout(deadline.saturating_duration_since(Clock::now()))
            .unwrap_or_else(|_| {
                drop(self.release());
                Err(uncertain())
            })
    }

    fn submit_async(&self, event: Notify) -> Result<impl Future<Output = Outcome>, DesktopError> {
        let (tx, rx) = oneshot::channel();
        let deadline = self.submit(event, move |answer| {
            let _ = tx.send(answer);
        })?;
        Ok(async move {
            timeout_at(deadline, rx)
                .await
                .map_err(|_| uncertain())?
                .map_err(|_| uncertain())?
        })
    }

    async fn dispatch(&self, event: Notify) -> Outcome {
        self.submit_async(event)?.await
    }

    fn enqueue_release(&self, held: &mut [Reservation], tx: oneshot::Sender<Outcome>) -> Clock {
        let deadline = Clock::now() + RELEASE_IO_LIMIT;
        for (_, until) in held {
            *until = Some(deadline);
        }
        let _ = self.priority.send((deadline, tx));
        deadline
    }

    // Enqueue before returning a future, even if the caller cannot await it.
    pub fn release(&self) -> impl Future<Output = Outcome> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let deadline = self.enqueue_release(&mut self.state.held.lock().unwrap(), tx);
        let state = self.state.clone();
        async move {
            match timeout_at(deadline, rx).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) if state.held.lock().unwrap().is_empty() => Ok(()),
                _ => Err(uncertain()),
            }
        }
    }

    // DesktopCore reconciles individual edges alongside the priority batch.
    // Join that batch (or start one for Drop) without posting ordinary UPs.
    fn release_input(&self, input: RemoteHeld) -> Outcome {
        let mut held = self.state.held.lock().unwrap();
        let Some(index) = held.iter().position(|(key, _)| *key == input) else {
            return Ok(());
        };
        if held[index].1.is_none() {
            self.enqueue_release(&mut held, oneshot::channel().0);
        }
        let deadline = held[index].1.take().unwrap();
        let pending = |held: &mut Vec<Reservation>| held.iter().any(|(key, _)| *key == input);
        let (remaining, _) = self
            .state
            .released
            .wait_timeout_while(
                held,
                deadline.saturating_duration_since(Clock::now()),
                pending,
            )
            .unwrap();
        if remaining.iter().any(|(key, _)| *key == input) {
            return Err(uncertain());
        }
        Ok(())
    }

    async fn type_text<D: Driver>(&self, text: &str, edge: &Action<'_, D>) -> Outcome {
        // Cancellation can also arrive between scalars. Keep cleanup armed
        // across the complete sequence, including any held modifiers.
        struct Pending<'a>(Option<&'a Remote>);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                if let Some(remote) = self.0 {
                    drop(remote.release());
                }
            }
        }
        let mut pending = Pending(Some(self));
        for ch in text.chars() {
            edge.preflight().await?;
            let input = keysym(ch)?;
            if !self.state.caps().input_injection {
                return Err(DesktopError::Preflight(RefusalCode::InputUnavailable));
            }
            let down = self.submit_async(Notify::Down(input))?;
            // Cancellation after submission cannot establish non-delivery.
            edge.dispatched();
            down.await?;
            self.dispatch(Notify::Up(input)).await?;
            tokio::task::yield_now().await;
        }
        edge.check()?;
        pending.0 = None;
        Ok(())
    }
}

impl Worker {
    pub async fn run<F, Fut>(mut self, notify: F)
    where
        F: Fn(Notify) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        let mut health = self.state.health.clone();
        health.borrow_and_update();
        loop {
            // Dropping the ordinary future can leave a down in flight. Its
            // reservation survives and is lifted on the same connection.
            let ack = tokio::select! {
                biased;
                _ = self.state.stop.cancelled() => break,
                _ = self.state.reset.notified() => None,
                change = health.changed() => {
                    if change.is_err() { break; }
                    None
                }
                request = self.priority.recv() => match request {
                    Some(ack) => Some(ack),
                    None => break,
                },
                _ = Self::ordinary(&self.state, &mut self.ordinary, &notify) => break,
            };
            while let Ok(request) = self.ordinary.try_recv() {
                (request.reply)(Err(DesktopError::Cancelled));
            }
            let deadline = ack.as_ref().map_or_else(
                || Clock::now() + RELEASE_IO_LIMIT,
                |(deadline, _)| *deadline,
            );
            let result = Self::release_all(&self.state, &notify, deadline).await;
            if let Some((_, ack)) = ack {
                let _ = ack.send(result);
            }
        }
        self.state.stop.cancel();
        let _ = Self::release_all(&self.state, &notify, Clock::now() + RELEASE_IO_LIMIT).await;
    }

    async fn ordinary<F, Fut>(state: &RemoteState, queue: &mut queue::Receiver<Request>, notify: &F)
    where
        F: Fn(Notify) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        while let Some(Request {
            event,
            deadline,
            reply,
        }) = queue.recv().await
        {
            if Clock::now() >= deadline && !matches!(event, Notify::Up(_)) {
                reply(Err(DesktopError::Cancelled));
                continue;
            }
            if let Err(error) = state.reserve(event) {
                reply(Err(error));
                continue;
            }
            let result = match event {
                Notify::Up(input) => Self::lift(state, input, notify, deadline).await,
                _ => Self::deliver(state, event, notify, deadline).await,
            };
            if result.is_err()
                && let Notify::Down(input) = event
            {
                let _ = Self::lift(state, input, notify, Clock::now() + RELEASE_IO_LIMIT).await;
            }
            reply(result);
        }
    }

    async fn deliver<F, Fut>(
        state: &RemoteState,
        event: Notify,
        notify: &F,
        deadline: Clock,
    ) -> Outcome
    where
        F: Fn(Notify) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        let result = timeout_at(deadline, notify(event))
            .await
            .unwrap_or_else(|_| Err(uncertain()));
        // A timeout or transport rejection invalidates that device's proof.
        // Releases still go through, including a retry after a failed up.
        if matches!(result, Err(DesktopError::Backend(_))) {
            let mut proof = state.evidence.lock().unwrap();
            if event.keyboard() {
                proof.keyboard_verified = false;
                proof.virtual_keyboard_verified = false;
            } else {
                proof.pointer_verified = false;
                proof.virtual_pointer_verified = false;
            }
        }
        result
    }

    async fn lift<F, Fut>(
        state: &RemoteState,
        input: RemoteHeld,
        notify: &F,
        deadline: Clock,
    ) -> Outcome
    where
        F: Fn(Notify) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        if !state.is_held(input) {
            return Ok(());
        }
        Self::deliver(state, Notify::Up(input), notify, deadline).await?;
        state.held.lock().unwrap().retain(|(key, _)| *key != input);
        state.released.notify_all();
        Ok(())
    }

    async fn release_all<F, Fut>(state: &RemoteState, notify: &F, deadline: Clock) -> Outcome
    where
        F: Fn(Notify) -> Fut,
        Fut: Future<Output = Outcome>,
    {
        let held = state.held.lock().unwrap().clone();
        // Submit in reverse press order. One missing reply must not delay
        // sending the other ups, or suppress their individual acknowledgements.
        let releases = held
            .into_iter()
            .rev()
            .map(|(input, _)| Self::lift(state, input, notify, deadline));
        futures::future::join_all(releases)
            .await
            .into_iter()
            .collect()
    }
}

// XKB keysyms use Latin-1 directly and the Unicode range for other scalars.
// A control character needs editor-specific handling, never an implicit Return.
fn keysym(ch: char) -> Result<RemoteHeld, DesktopError> {
    if ch.is_control() {
        return Err(DesktopError::Preflight(RefusalCode::PreflightUnavailable));
    }
    let code = ch as i32;
    Ok(RemoteHeld::Keysym(if code <= 0xff {
        code
    } else {
        0x0100_0000 | code
    }))
}

fn key(name: &str) -> Result<RemoteHeld, DesktopError> {
    if let Some(ch) = name.chars().next()
        && ch.len_utf8() == name.len()
    {
        return keysym(ch);
    }
    // NotifyKeyboardKeycode uses Linux input-event-codes.h (no X11 offset).
    let code = match name.to_ascii_lowercase().as_str() {
        "esc" | "escape" => 1,
        "backspace" => 14,
        "tab" => 15,
        "enter" | "return" => 28,
        "ctrl" | "control" => 29,
        "shift" => 42,
        "alt" => 56,
        "space" => 57,
        "home" => 102,
        "up" => 103,
        "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" => 111,
        "meta" | "super" | "win" => 125,
        name => match name.strip_prefix('f').and_then(|n| n.parse::<i32>().ok()) {
            Some(n @ 1..=10) => 58 + n,
            Some(n @ 11..=12) => 76 + n,
            _ => return Err(DesktopError::InvalidInput("unsupported Wayland key".into())),
        },
    };
    Ok(RemoteHeld::Keycode(code))
}

#[derive(Clone)]
pub(super) struct InputDriver {
    pub core: Arc<DesktopCore>,
    pub remote: Remote,
}

impl Driver for InputDriver {
    fn core(&self) -> &DesktopCore {
        &self.core
    }
    fn caps(&self) -> Capabilities {
        self.remote.state.caps()
    }
    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        match self.remote.state.geometry.lock().unwrap().as_ref() {
            Some(Geometry::Stream(monitor)) => Ok(vec![monitor.clone()]),
            Some(Geometry::Outputs(outputs)) => {
                Ok(outputs.iter().map(|output| output.info.clone()).collect())
            }
            None => Err(unavailable()),
        }
    }
    fn capture(&self, _: Rect) -> Result<RgbaImage, DesktopError> {
        Err(unavailable())
    }
    fn active_window(
        &self,
        _: &[String],
    ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
        Ok(None)
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        // Absolute motion is a request, not a live pointer sample.
        Ok(None)
    }
    fn move_to(&self, x: i32, y: i32) -> Outcome {
        let motion = self
            .remote
            .state
            .geometry
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(unavailable)?
            .motion(x, y)?;
        self.remote.send(motion)
    }
    fn button(&self, button: MouseButton, pressed: bool) -> Outcome {
        let held = RemoteHeld::Button(button);
        self.remote.send(if pressed {
            Notify::Down(held)
        } else {
            Notify::Up(held)
        })
    }
    fn button_needs_release(&self, button: MouseButton) -> bool {
        self.remote.state.is_held(RemoteHeld::Button(button))
    }
    fn key(&self, name: &str, pressed: bool) -> Outcome {
        let held = key(name)?;
        self.remote.send(if pressed {
            Notify::Down(held)
        } else {
            Notify::Up(held)
        })
    }
    fn key_needs_release(&self, name: &str) -> bool {
        key(name).is_ok_and(|held| self.remote.state.is_held(held))
    }
    fn priority_release(&self, input: &Held) -> Outcome {
        self.remote.release_input(match input {
            Held::Key(name) => key(name)?,
            Held::Button(button) => RemoteHeld::Button(*button),
        })
    }
    fn wheel(&self, delta: i32) -> Outcome {
        self.remote.send(Notify::Wheel(-delta.signum()))
    }
    async fn type_text(&self, text: &str, edge: &Action<'_, Self>) -> Outcome {
        if !self.remote.evidence().supports_keyboard(true) {
            return Err(unavailable());
        }
        edge.text_window()?;
        self.remote.type_text(text, edge).await
    }
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        Box::pin(futures::stream::pending())
    }
}

#[cfg(test)]
mod tests {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/wayland_remote/remote.rs"
    ));

    #[tokio::test(start_paused = true)]
    async fn stalled_calls_and_priority_releases_have_distinct_deadlines() {
        let (_health, rx) = watch::channel(MonitorHealth::Live);
        let (remote, worker) = Remote::new(rx, proof());
        remote.set_monitor(Some(monitor()));
        let task = tokio::spawn(worker.run(|event| async move {
            match event {
                Notify::Down(_) => Ok(()),
                _ => std::future::pending().await,
            }
        }));
        for code in [29, 42, 56] {
            remote
                .dispatch(Notify::Down(RemoteHeld::Keycode(code)))
                .await
                .unwrap();
        }
        let started = Clock::now();
        assert!(remote.dispatch(Notify::Motion(1., 1.)).await.is_err());
        assert_eq!(started.elapsed(), Duration::from_millis(40));
        let started = Clock::now();
        assert!(remote.release().await.is_err());
        for code in [56, 42, 29] {
            assert!(remote.release_input(RemoteHeld::Keycode(code)).is_err());
        }
        assert_eq!(started.elapsed(), Duration::from_millis(20));
        assert_eq!(remote.held_inputs().unresolved.len(), 3);
        remote.stop();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn core_cleanup_alone_dispatches_one_reverse_priority_batch() {
        let (_health, rx) = watch::channel(MonitorHealth::Live);
        let (remote, worker) = Remote::new(rx, proof());
        remote.set_monitor(Some(monitor()));
        let (sent, mut ups) = queue::unbounded_channel();
        let task = tokio::spawn(worker.run(move |event| {
            if let Notify::Up(input) = event {
                sent.send(input).unwrap();
            }
            std::future::ready(Ok(()))
        }));
        let inputs = [RemoteHeld::Keycode(29), RemoteHeld::Keycode(42)];
        for input in inputs {
            remote.dispatch(Notify::Down(input)).await.unwrap();
        }
        let cleanup = remote.clone();
        tokio::task::spawn_blocking(move || {
            cleanup.release_input(inputs[1]).unwrap();
            cleanup.release_input(inputs[0]).unwrap();
        })
        .await
        .unwrap();
        assert_eq!(ups.try_recv(), Ok(inputs[1]));
        assert_eq!(ups.try_recv(), Ok(inputs[0]));
        assert!(ups.try_recv().is_err());
        assert!(remote.held_inputs().clear());
        remote.stop();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn rejected_keyboard_delivery_withdraws_only_keyboard_evidence() {
        let (_health, rx) = watch::channel(MonitorHealth::Live);
        let (remote, worker) = Remote::new(
            rx,
            WaylandEvidence {
                compositor_authorized: true,
                ..device_evidence(true, true)
            },
        );
        remote.set_monitor(Some(monitor()));
        let task = tokio::spawn(worker.run(|event| {
            std::future::ready(if matches!(event, Notify::Down(RemoteHeld::Keycode(_))) {
                Err(uncertain())
            } else {
                Ok(())
            })
        }));
        assert!(remote.evidence().supports_keyboard(true));
        assert!(
            remote
                .dispatch(Notify::Down(RemoteHeld::Keycode(29)))
                .await
                .is_err()
        );
        assert!(!remote.evidence().supports_keyboard(true));
        assert!(remote.evidence().supports_pointer(true));
        assert!(remote.held_inputs().clear());
        remote.stop();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn virtual_text_cancellation_lifts_the_current_key_and_modifier_before_the_next_scalar() {
        let (_health, rx) = watch::channel(MonitorHealth::Live);
        let (remote, worker) = Remote::new(
            rx,
            WaylandEvidence {
                virtual_keyboard_verified: true,
                ..device_evidence(false, true)
            },
        );
        remote.set_monitor(Some(monitor()));
        let driver = Surface {
            desktop: FakeDesktop::new(),
            remote,
            checks: Arc::default(),
            drift_at: 0,
        };
        let frame = driver
            .desktop
            .observe(CaptureRequest::default())
            .await
            .unwrap();
        let ctrl = RemoteHeld::Keycode(29);
        let first = RemoteHeld::Keysym(0x61);
        let second = RemoteHeld::Keysym(0x0100_754c);
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let (wire, mut events) = queue::unbounded_channel();
        let task = tokio::spawn(worker.run(move |event| {
            wire.send(event).unwrap();
            if event == Notify::Down(second) {
                token.cancel();
            }
            std::future::ready(Ok(()))
        }));
        driver.remote.dispatch(Notify::Down(ctrl)).await.unwrap();
        let result = driver
            .apply(
                frame.observation_id,
                Primitive::Text("a界🦀".into()),
                cancel,
            )
            .await;
        assert!(matches!(result, Err(DesktopError::Cancelled)));
        for expected in [
            Notify::Down(ctrl),
            Notify::Down(first),
            Notify::Up(first),
            Notify::Down(second),
            Notify::Up(second),
            Notify::Up(ctrl),
        ] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), events.recv())
                    .await
                    .unwrap(),
                Some(expected)
            );
        }
        assert!(events.try_recv().is_err());
        assert!(driver.remote.held_inputs().clear());
        driver.remote.stop();
        task.await.unwrap();
    }
}
