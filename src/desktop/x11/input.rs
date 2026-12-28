//! One XTEST writer. Only the writer issues edges. Neither the ledger nor
//! the writer is held while waiting for layout discovery or checked replies.

use std::{
    io,
    sync::mpsc,
    thread,
    time::{Duration, Instant as Clock},
};

use x11rb::{
    cookie::VoidCookie,
    errors::{ConnectionError, ReplyError},
    protocol::xtest::ConnectionExt as _,
};

use super::*;

type Ack = Result<(), ReplyError>;
type Pending = mpsc::Receiver<Ack>;

struct Write {
    kind: u8,
    detail: u8,
    point: (i16, i16),
    priority: bool,
    done: mpsc::Sender<Ack>,
}

type Check<'a> = (VoidCookie<'a, RustConnection>, mpsc::Sender<Ack>);

fn check(replies: mpsc::Receiver<Check<'_>>) {
    for (cookie, done) in replies {
        let _ = done.send(cookie.check());
    }
}

fn write(
    conn: RustConnection,
    root: Window,
    requests: mpsc::Receiver<Write>,
    ordinary: impl FnOnce(mpsc::Receiver<Check<'_>>) + Send,
) {
    thread::scope(|scope| {
        let (normal, replies) = mpsc::channel();
        let (priority, releases) = mpsc::channel();
        scope.spawn(move || ordinary(replies));
        scope.spawn(move || check(releases));
        for Write {
            kind,
            detail,
            point: (x, y),
            priority: release,
            done,
        } in requests
        {
            let sent = conn
                .xtest_fake_input(kind, detail, 0, root, x, y, 0)
                .and_then(|cookie| conn.flush().map(|()| cookie));
            match sent {
                Ok(cookie) => {
                    let queue = if release { &priority } else { &normal };
                    if queue.send((cookie, done)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = done.send(Err(error.into()));
                    break;
                }
            }
        }
    });
}

#[derive(Default)]
struct Ledger {
    // A release also invalidates a down still resolving its XKB layout.
    generation: u64,
    strokes: Vec<(Held, u8)>,
}

pub(super) struct Worker {
    writer: mpsc::Sender<Write>,
    ledger: Mutex<Ledger>,
}

// The core releases chord members serially. Leave room for the other
// members and reconciliation within the 100 ms intervention bound.
const RELEASE_LIMIT: Duration = Duration::from_millis(20);
const INPUT_LIMIT: Duration = Duration::from_millis(60);

fn wait(pending: Pending, deadline: Clock) -> Ack {
    pending
        .recv_timeout(deadline.saturating_duration_since(Clock::now()))
        .map_err(|error| {
            ConnectionError::IoError(match error {
                mpsc::RecvTimeoutError::Timeout => {
                    io::Error::new(io::ErrorKind::TimedOut, "XTEST acknowledgement timed out")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    io::Error::new(io::ErrorKind::BrokenPipe, "XTEST writer disconnected")
                }
            })
        })?
}

impl Worker {
    pub(super) fn open(root: Window) -> XResult<Self> {
        // Reuse the process-pinned address, including the screen. Never let
        // an unqualified DISPLAY select a different server or fall back to TCP.
        let display = session::local_x11_display().ok_or("XTEST needs a local X11 display")?;
        let (conn, screen) = x11rb::connect(Some(display))?;
        if conn.setup().roots[screen].root != root {
            return Err("XTEST root changed".into());
        }
        let version = conn.xtest_get_version(2, 2)?.reply()?;
        if version.major_version < 2 {
            return Err("XTEST 2 unavailable".into());
        }
        Self::start(conn, root, check)
    }

    pub(super) fn start(
        conn: RustConnection,
        root: Window,
        ordinary: impl FnOnce(mpsc::Receiver<Check<'_>>) + Send + 'static,
    ) -> XResult<Self> {
        let (writer, requests) = mpsc::channel();
        thread::Builder::new()
            .name("x11-xtest".into())
            .spawn(move || write(conn, root, requests, ordinary))?;
        Ok(Self {
            writer,
            ledger: Mutex::default(),
        })
    }

    fn enqueue(&self, kind: u8, detail: u8, point: (i16, i16), priority: bool) -> Pending {
        let (done, pending) = mpsc::channel();
        // A disconnected channel is transport loss. In particular, never
        // turn a missing reply into a successful release.
        let _ = self.writer.send(Write {
            kind,
            detail,
            point,
            priority,
            done,
        });
        pending
    }

    pub(super) fn motion(&self, x: i16, y: i16) -> Result<(), DesktopError> {
        wait(
            self.enqueue(xproto::MOTION_NOTIFY_EVENT, 0, (x, y), false),
            Clock::now() + INPUT_LIMIT,
        )
        .map_err(backend)
    }

    pub(super) fn wheel(&self, detail: u8) -> Result<(), DesktopError> {
        let deadline = Clock::now() + INPUT_LIMIT;
        let down = self.enqueue(xproto::BUTTON_PRESS_EVENT, detail, (0, 0), false);
        let up = self.enqueue(xproto::BUTTON_RELEASE_EVENT, detail, (0, 0), false);
        wait(down, deadline)
            .and(wait(up, deadline))
            .map_err(backend)
    }

    pub(super) fn held(&self, input: &Held) -> bool {
        self.ledger
            .lock()
            .unwrap()
            .strokes
            .iter()
            .any(|(held, _)| held == input)
    }

    fn forget(&self, input: &Held, code: u8) {
        self.ledger
            .lock()
            .unwrap()
            .strokes
            .retain(|(held, c)| held != input || *c != code);
    }

    #[cfg(test)]
    pub(super) fn keycode(&self, key: &str) -> Option<u8> {
        self.ledger
            .lock()
            .unwrap()
            .strokes
            .iter()
            .rev()
            .find_map(|(held, code)| matches!(held, Held::Key(k) if k == key).then_some(*code))
    }

    /// Text is a single synchronous tap. Queue both ups before waiting for
    /// any ordinary reply, including for a shifted character.
    pub(super) fn tap(&self, name: &str, shift: Option<u8>, code: u8) -> Result<(), DesktopError> {
        let deadline = Clock::now() + INPUT_LIMIT;
        let input = Held::Key(name.into());
        let pending = {
            let mut ledger = self.ledger.lock().unwrap();
            let occupied = |code| {
                ledger
                    .strokes
                    .iter()
                    .any(|(held, c)| *c == code && matches!(held, Held::Key(_)))
            };
            if occupied(code) || ledger.strokes.iter().any(|(held, _)| held == &input) {
                return Err(DesktopError::InvalidInput(format!(
                    "duplicate XTEST code {code}"
                )));
            }
            let shift = shift.filter(|&s| !occupied(s));
            let mut pending = Vec::new();
            for stroke in shift.into_iter().chain([code]) {
                ledger.strokes.push((input.clone(), stroke));
                pending.push(self.enqueue(xproto::KEY_PRESS_EVENT, stroke, (0, 0), false));
            }
            pending
        };
        let mut result = self.release(&input);
        for down in pending {
            if let Err(error) = wait(down, deadline) {
                result = Err(backend(error));
            }
        }
        result
    }

    pub(super) fn press(
        &self,
        input: &Held,
        resolve: impl FnOnce() -> Result<(Option<u8>, u8), DesktopError>,
    ) -> Result<(), DesktopError> {
        let generation = self.ledger.lock().unwrap().generation;
        let (shift, code) = resolve()?;
        let deadline = Clock::now() + INPUT_LIMIT;
        let key = matches!(input, Held::Key(_));
        let kind = if key {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::BUTTON_PRESS_EVENT
        };
        for stroke in shift.into_iter().chain([code]) {
            let pending = {
                let mut ledger = self.ledger.lock().unwrap();
                if generation != ledger.generation {
                    return Err(DesktopError::Cancelled);
                }
                let occupied = |code| {
                    ledger
                        .strokes
                        .iter()
                        .any(|(held, c)| *c == code && matches!(held, Held::Key(_)) == key)
                };
                if occupied(code) {
                    return Err(DesktopError::InvalidInput(format!(
                        "duplicate XTEST code {code}"
                    )));
                }
                if occupied(stroke) {
                    continue; // Shift is already held by another chord member.
                }
                // Reserve the exact native code before making DOWN visible to
                // the writer. An intervening UP must be ordered after it.
                ledger.strokes.push((input.clone(), stroke));
                self.enqueue(kind, stroke, (0, 0), false)
            };
            if let Err(error) = wait(pending, deadline) {
                if matches!(error, ReplyError::X11Error(_)) {
                    self.forget(input, stroke);
                }
                // Roll back earlier strokes, retaining unacknowledged ups.
                let _ = self.release(input);
                return Err(backend(error));
            }
        }
        // An UP can be acknowledged before the DOWN check returns. Never
        // resurrect the reservation or dispatch another modifier in that case.
        if generation != self.ledger.lock().unwrap().generation {
            return Err(DesktopError::Cancelled);
        }
        Ok(())
    }

    pub(super) fn release(&self, input: &Held) -> Result<(), DesktopError> {
        let deadline = Clock::now() + RELEASE_LIMIT;
        let kind = match input {
            Held::Key(_) => xproto::KEY_RELEASE_EVENT,
            Held::Button(_) => xproto::BUTTON_RELEASE_EVENT,
        };
        let pending = {
            let mut ledger = self.ledger.lock().unwrap();
            ledger.generation = ledger.generation.wrapping_add(1);
            ledger
                .strokes
                .iter()
                .rev()
                .filter(|(held, _)| held == input)
                .map(|(_, code)| (*code, self.enqueue(kind, *code, (0, 0), true)))
                .collect::<Vec<_>>()
        };
        let mut result = Ok(());
        for (code, reply) in pending {
            match wait(reply, deadline) {
                Ok(()) => self.forget(input, code),
                Err(error) => result = Err(backend(error)),
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> (Worker, mpsc::Receiver<Write>) {
        let (writer, requests) = mpsc::channel();
        (
            Worker {
                writer,
                ledger: Mutex::default(),
            },
            requests,
        )
    }

    #[test]
    fn release_during_layout_discovery_cancels_the_pending_down() {
        let (worker, requests) = worker();
        let input = Held::Key("a".into());
        let result = worker.press(&input, || {
            worker.release(&input)?;
            Ok((None, 38))
        });
        assert!(matches!(result, Err(DesktopError::Cancelled)));
        assert!(!worker.held(&input));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn stalled_shifted_release_shares_one_deadline_and_retains_unanswered_strokes() {
        let (worker, requests) = worker();
        let input = Held::Key("!".into());
        worker.ledger.lock().unwrap().strokes = vec![(input.clone(), 50), (input.clone(), 51)];
        // Keep both reply channels open without answering the first request.
        thread::scope(|scope| {
            let start = Clock::now();
            let up = scope.spawn(|| worker.release(&input));
            let stalled = requests.recv_timeout(INPUT_LIMIT).unwrap();
            let shift = requests.recv_timeout(INPUT_LIMIT).unwrap();
            assert_eq!((stalled.detail, shift.detail), (51, 50));
            shift.done.send(Ok(())).unwrap();
            let error = up.join().unwrap().unwrap_err();
            assert!(error.to_string().contains("timed out"));
            assert!(start.elapsed() < Duration::from_millis(100));
            assert!(stalled.done.send(Ok(())).is_err());
            assert_eq!(worker.keycode("!"), Some(51));
            let retry = scope.spawn(|| worker.release(&input));
            let request = requests.recv_timeout(INPUT_LIMIT).unwrap();
            assert!(request.priority && request.detail == 51);
            request.done.send(Ok(())).unwrap();
            retry.join().unwrap().unwrap();
            assert!(!worker.held(&input));
        });
    }

    #[test]
    fn late_down_after_a_failed_priority_up_stays_pending_until_retry() {
        let (worker, requests) = worker();
        let input = Held::Button(MouseButton::Left);
        thread::scope(|scope| {
            let down = scope.spawn(|| worker.press(&input, || Ok((None, 1))));
            let pending = requests.recv_timeout(Duration::from_secs(1)).unwrap();
            let up = scope.spawn(|| worker.release(&input));
            let first = requests.recv_timeout(Duration::from_secs(1)).unwrap();
            assert!(first.priority);
            assert_eq!(
                (first.kind, first.detail),
                (xproto::BUTTON_RELEASE_EVENT, 1)
            );
            drop(first);
            assert!(up.join().unwrap().is_err());
            pending.done.send(Ok(())).unwrap();
            assert!(matches!(down.join().unwrap(), Err(DesktopError::Cancelled)));
            assert!(worker.held(&input));
            let retry = scope.spawn(|| worker.release(&input));
            requests
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .done
                .send(Ok(()))
                .unwrap();
            retry.join().unwrap().unwrap();
            assert!(!worker.held(&input));
        });
    }

    #[test]
    fn lost_transport_retains_unresolved_key_and_button_codes() {
        for (input, code) in [
            (Held::Key("1".into()), 51),
            (Held::Button(MouseButton::Left), 1),
        ] {
            let (worker, requests) = worker();
            thread::scope(|scope| {
                let down = scope.spawn(|| worker.press(&input, || Ok((None, code))));
                let pending = requests.recv_timeout(Duration::from_secs(1)).unwrap();
                assert!(worker.held(&input));
                assert!(!pending.priority);
                assert_eq!(pending.detail, code);
                drop(requests);
                drop(pending);
                assert!(down.join().unwrap().is_err());
            });
            assert!(worker.held(&input));
            assert!(worker.release(&input).is_err());
            assert!(worker.held(&input));
        }
    }

    #[test]
    fn failed_shift_rollback_and_text_ups_remain_releasable_in_reverse_order() {
        for tap in [false, true] {
            let (worker, requests) = worker();
            let input = Held::Key("!".into());
            thread::scope(|scope| {
                let action = scope.spawn(|| {
                    if tap {
                        worker.tap("!", Some(50), 51)
                    } else {
                        worker.press(&input, || Ok((Some(50), 51)))
                    }
                });
                let accept = |kind, code, ok| {
                    let write = requests.recv_timeout(Duration::from_secs(1)).unwrap();
                    assert_eq!((write.kind, write.detail), (kind, code));
                    if ok {
                        write.done.send(Ok(())).unwrap();
                    }
                };
                accept(xproto::KEY_PRESS_EVENT, 50, true);
                accept(xproto::KEY_PRESS_EVENT, 51, tap);
                accept(xproto::KEY_RELEASE_EVENT, 51, true);
                accept(xproto::KEY_RELEASE_EVENT, 50, false);
                assert!(action.join().unwrap().is_err());
                assert_eq!(worker.keycode("!"), Some(50));
                let retry = scope.spawn(|| worker.release(&input));
                accept(xproto::KEY_RELEASE_EVENT, 50, true);
                retry.join().unwrap().unwrap();
                assert!(!worker.held(&input));
            });
        }
    }

    #[test]
    fn xtest_display_scope_resolves_local_unix_socket() {
        assert_eq!(
            crate::runtime_scope::RuntimeScope::from_display(":97")
                .x11_display()
                .as_deref(),
            Some("unix/:97.0")
        );
    }
}
