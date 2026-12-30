//! Track a fresh copy. Only explicit local transformations request its contents.
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        res::ConnectionExt as _,
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

pub(crate) struct Watch {
    conn: RustConnection,
    atom: u32,
    owner: Option<u32>,
    base: u32,
    mask: u32,
}

impl Watch {
    pub(crate) fn start(source: u32) -> Option<Self> {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        // XIDs allocated by one client share a resource base. Reject unrelated
        // changes (including a clipboard manager taking ownership).
        conn.res_query_version(1, 0).ok()?.reply().ok()?;
        let client = conn
            .res_query_clients()
            .ok()?
            .reply()
            .ok()?
            .clients
            .into_iter()
            .find(|c| source & !c.resource_mask == c.resource_base)?;
        let atom = conn
            .intern_atom(false, b"CLIPBOARD")
            .ok()?
            .reply()
            .ok()?
            .atom;
        conn.xfixes_query_version(1, 0).ok()?.reply().ok()?;
        conn.xfixes_select_selection_input(
            root,
            atom,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )
        .ok()?
        .check()
        .ok()?;
        Some(Self {
            conn,
            atom,
            owner: None,
            base: client.resource_base,
            mask: client.resource_mask,
        })
    }

    // Only for an explicit copy-and-transform command. The caller consumes the
    // bytes locally. Never follow INCR or read any pre-existing selection.
    pub(crate) fn read_fresh(&mut self) -> Option<zeroize::Zeroizing<String>> {
        use std::time::{Duration, Instant};
        use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
        const MAX_BYTES: u32 = 32768;
        if !self.copied()? {
            return None;
        }
        let c = &self.conn;
        let receiver = c.generate_id().ok()?;
        let root = c.setup().roots.first()?.root;
        c.create_window(
            0,
            receiver,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .ok()?
        .check()
        .ok()?;
        let utf8 = c
            .intern_atom(false, b"UTF8_STRING")
            .ok()?
            .reply()
            .ok()?
            .atom;
        c.convert_selection(receiver, self.atom, utf8, utf8, x11rb::CURRENT_TIME)
            .ok()?
            .check()
            .ok()?;
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            match c.poll_for_event().ok()? {
                Some(Event::SelectionNotify(ev))
                    if ev.requestor == receiver
                        && ev.selection == self.atom
                        && ev.target == utf8
                        && ev.property == utf8 =>
                {
                    break;
                }
                Some(_) => return None,
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        let reply = c
            .get_property(true, receiver, utf8, utf8, 0, MAX_BYTES / 4)
            .ok()?
            .reply()
            .ok()?;
        c.destroy_window(receiver).ok()?.check().ok()?;
        if reply.type_ != utf8
            || reply.format != 8
            || reply.bytes_after != 0
            || reply.value.is_empty()
        {
            return None;
        }
        let text = zeroize::Zeroizing::new(String::from_utf8(reply.value).ok()?);
        self.copied()?.then_some(text)
    }

    pub(crate) fn copied(&mut self) -> Option<bool> {
        let current = self
            .conn
            .get_selection_owner(self.atom)
            .ok()?
            .reply()
            .ok()?
            .owner;
        while let Some(event) = self.conn.poll_for_event().ok()? {
            if let Event::XfixesSelectionNotify(change) = event {
                if !fresh_owner(self.owner, change.owner, current, self.base, self.mask) {
                    return None;
                }
                self.owner = Some(change.owner);
            }
        }
        Some(self.owner == Some(current))
    }
}

fn fresh_owner(previous: Option<u32>, owner: u32, current: u32, base: u32, mask: u32) -> bool {
    previous.is_none() && owner != 0 && owner == current && owner & !mask == base
}

#[test]
fn prop_paste_needs_one_fresh_change_from_source_client() {
    for base in [0x800000, 0x200000, 0xc00000] {
        for offset in [1, 64, 0x1fffff] {
            let id = base | offset;
            assert!(fresh_owner(None, id, id, base, 0x1fffff));
            for other in [0, id ^ 0x200000, id ^ 0x400000] {
                assert!(!fresh_owner(None, other, other, base, 0x1fffff));
                assert!(!fresh_owner(None, id, other, base, 0x1fffff));
                assert!(!fresh_owner(Some(other), id, id, base, 0x1fffff));
            }
        }
    }
}

/// Pure-`x11rb` in-process clipboard paste session. Snapshots existing UTF-8
/// `CLIPBOARD` text (refusing to clobber images/URI-lists), serves both
/// `CLIPBOARD` and `PRIMARY` for `Shift+Insert` across GTK/Qt/Chrome/Electron/
/// terminals, and restores the prior text only if our window still owns it.
pub(crate) struct PasteSession {
    served: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

struct SnapshotSkip;

fn intern(conn: &RustConnection, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom)
}

fn request_selection(
    conn: &RustConnection,
    receiver: u32,
    selection: u32,
    target: u32,
    timeout_ms: u64,
) -> Option<x11rb::protocol::xproto::GetPropertyReply> {
    use std::time::{Duration, Instant};
    conn.convert_selection(receiver, selection, target, target, x11rb::CURRENT_TIME)
        .ok()?
        .check()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        match conn.poll_for_event().ok()? {
            Some(Event::SelectionNotify(ev))
                if ev.requestor == receiver
                    && ev.selection == selection
                    && ev.target == target =>
            {
                if ev.property == 0 {
                    return None;
                }
                break;
            }
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    conn.get_property(true, receiver, target, 0u32, 0, 16_384)
        .ok()?
        .reply()
        .ok()
}

fn snapshot_utf8(
    conn: &RustConnection,
    root: u32,
    clipboard: u32,
) -> Result<Option<zeroize::Zeroizing<String>>, SnapshotSkip> {
    use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
    let owner = conn
        .get_selection_owner(clipboard)
        .map_err(|_| SnapshotSkip)?
        .reply()
        .map_err(|_| SnapshotSkip)?
        .owner;
    if owner == 0 {
        return Ok(None);
    }
    let receiver = conn.generate_id().map_err(|_| SnapshotSkip)?;
    conn.create_window(
        0,
        receiver,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )
    .map_err(|_| SnapshotSkip)?
    .check()
    .map_err(|_| SnapshotSkip)?;
    let result = (|| -> Result<Option<zeroize::Zeroizing<String>>, SnapshotSkip> {
        let targets_atom = intern(conn, b"TARGETS").ok_or(SnapshotSkip)?;
        let utf8 = intern(conn, b"UTF8_STRING").ok_or(SnapshotSkip)?;
        let image_png = intern(conn, b"image/png").unwrap_or(0);
        let image_jpeg = intern(conn, b"image/jpeg").unwrap_or(0);
        let uri_list = intern(conn, b"text/uri-list").unwrap_or(0);
        let targets_reply = request_selection(conn, receiver, clipboard, targets_atom, 80)
            .ok_or(SnapshotSkip)?;
        let offered: Vec<u32> = targets_reply
            .value
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_ne_bytes(*b))
            .collect();
        let has_binary = offered
            .iter()
            .any(|&a| a != 0 && (a == image_png || a == image_jpeg || a == uri_list));
        let has_utf8 = offered.contains(&utf8);
        if has_binary && !has_utf8 {
            return Err(SnapshotSkip);
        }
        if !has_utf8 {
            return Err(SnapshotSkip);
        }
        let text_reply =
            request_selection(conn, receiver, clipboard, utf8, 120).ok_or(SnapshotSkip)?;
        if text_reply.format != 8 || text_reply.bytes_after != 0 {
            return Err(SnapshotSkip);
        }
        let text = String::from_utf8(text_reply.value).map_err(|_| SnapshotSkip)?;
        Ok(Some(zeroize::Zeroizing::new(text)))
    })();
    if let Ok(cookie) = conn.destroy_window(receiver) {
        let _ = cookie.check();
    }
    result
}

impl PasteSession {
    pub(crate) fn start(text: String) -> Option<Self> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};
        use x11rb::protocol::xproto::{
            AtomEnum, CreateWindowAux, EventMask, PropMode, SelectionNotifyEvent, WindowClass,
        };

        let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);
        let served = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let served_worker = Arc::clone(&served);
        let stop_worker = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("deskdive-x11-paste".into())
            .spawn(move || {
                let Ok((conn, screen)) = x11rb::connect(None) else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let root = conn.setup().roots[screen].root;
                let Some(clipboard) = intern(&conn, b"CLIPBOARD") else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let Some(primary) = intern(&conn, b"PRIMARY") else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let Ok(saved) = snapshot_utf8(&conn, root, clipboard) else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let Some(targets_atom) = intern(&conn, b"TARGETS") else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let Some(timestamp_atom) = intern(&conn, b"TIMESTAMP") else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let Some(utf8_atom) = intern(&conn, b"UTF8_STRING") else {
                    let _ = ready_tx.send(false);
                    return;
                };
                let text_atom = intern(&conn, b"TEXT").unwrap_or(utf8_atom);
                let string_atom = u32::from(AtomEnum::STRING);
                let atom_type = u32::from(AtomEnum::ATOM);
                let integer_type = u32::from(AtomEnum::INTEGER);
                let Ok(win) = conn.generate_id() else {
                    let _ = ready_tx.send(false);
                    return;
                };
                if conn
                    .create_window(
                        0,
                        win,
                        root,
                        0,
                        0,
                        1,
                        1,
                        0,
                        WindowClass::INPUT_ONLY,
                        0,
                        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                    )
                    .map_err(|_| ())
                    .and_then(|c| c.check().map_err(|_| ()))
                    .is_err()
                {
                    let _ = ready_tx.send(false);
                    return;
                }
                let _ = conn.set_selection_owner(win, clipboard, x11rb::CURRENT_TIME);
                let _ = conn.set_selection_owner(win, primary, x11rb::CURRENT_TIME);
                let _ = conn.flush();
                let owned = conn
                    .get_selection_owner(clipboard)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|r| r.owner == win);
                if !owned {
                    let _ = conn.destroy_window(win);
                    let _ = conn.flush();
                    let _ = ready_tx.send(false);
                    return;
                }
                let _ = ready_tx.send(true);

                let payload = zeroize::Zeroizing::new(text.into_bytes());
                let mut restoring = false;
                let mut restore_deadline = Instant::now();
                let hard_deadline = Instant::now() + Duration::from_secs(3);
                let supported_targets = [targets_atom, timestamp_atom, utf8_atom, text_atom, string_atom];
                let target_bytes: Vec<u8> = supported_targets
                    .iter()
                    .flat_map(|a| a.to_ne_bytes())
                    .collect();

                while restoring || Instant::now() < hard_deadline {
                    if !restoring && stop_worker.load(Ordering::Acquire) {
                        let still_owned = conn
                            .get_selection_owner(clipboard)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .is_some_and(|r| r.owner == win);
                        if still_owned && saved.is_some() {
                            restoring = true;
                            restore_deadline = Instant::now() + Duration::from_secs(30);
                            if let (Some(cm_atom), Some(save_targets)) = (
                                intern(&conn, b"CLIPBOARD_MANAGER"),
                                intern(&conn, b"SAVE_TARGETS"),
                            ) && conn
                                .get_selection_owner(cm_atom)
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .is_some_and(|r| r.owner != 0)
                            {
                                let _ = conn.convert_selection(
                                    win,
                                    cm_atom,
                                    save_targets,
                                    0u32,
                                    x11rb::CURRENT_TIME,
                                );
                                let _ = conn.flush();
                            }
                        } else {
                            if still_owned {
                                let _ = conn.set_selection_owner(0u32, clipboard, x11rb::CURRENT_TIME);
                            }
                            let _ = conn.set_selection_owner(0u32, primary, x11rb::CURRENT_TIME);
                            let _ = conn.flush();
                            break;
                        }
                    }
                    if restoring && Instant::now() >= restore_deadline {
                        break;
                    }
                    match conn.poll_for_event() {
                        Ok(Some(Event::SelectionRequest(req))) => {
                            let property = if req.property == 0 {
                                req.target
                            } else {
                                req.property
                            };
                            let data: &[u8] = if restoring {
                                saved.as_ref().map_or(&[], |s| s.as_bytes())
                            } else {
                                payload.as_slice()
                            };
                            let ok = if req.target == targets_atom {
                                conn.change_property(
                                    PropMode::REPLACE,
                                    req.requestor,
                                    property,
                                    atom_type,
                                    32,
                                    supported_targets.len() as u32,
                                    &target_bytes,
                                )
                                .is_ok()
                            } else if req.target == timestamp_atom {
                                conn.change_property(
                                    PropMode::REPLACE,
                                    req.requestor,
                                    property,
                                    integer_type,
                                    32,
                                    1,
                                    &req.time.to_ne_bytes(),
                                )
                                .is_ok()
                            } else if req.target == utf8_atom
                                || req.target == text_atom
                                || req.target == string_atom
                            {
                                let prop_type = if req.target == string_atom {
                                    string_atom
                                } else {
                                    utf8_atom
                                };
                                let ok = conn
                                    .change_property(
                                        PropMode::REPLACE,
                                        req.requestor,
                                        property,
                                        prop_type,
                                        8,
                                        data.len() as u32,
                                        data,
                                    )
                                    .is_ok();
                                if ok && !restoring {
                                    served_worker.fetch_add(1, Ordering::AcqRel);
                                }
                                ok
                            } else {
                                false
                            };
                            let notify = SelectionNotifyEvent {
                                response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                                sequence: 0,
                                time: req.time,
                                requestor: req.requestor,
                                selection: req.selection,
                                target: req.target,
                                property: if ok { property } else { 0 },
                            };
                            let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
                            let _ = conn.flush();
                        }
                        Ok(Some(Event::SelectionClear(ev)))
                            if ev.selection == clipboard && ev.owner == win =>
                        {
                            // Another client took ownership of CLIPBOARD; never overwrite it.
                            break;
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => std::thread::sleep(Duration::from_millis(3)),
                        Err(_) => break,
                    }
                }
                let _ = conn.destroy_window(win);
                let _ = conn.flush();
            })
            .ok()?;

        match ready_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(true) => Some(Self {
                served,
                stop,
                handle: Some(handle),
            }),
            _ => {
                stop.store(true, Ordering::Release);
                let _ = handle.join();
                None
            }
        }
    }

    pub(crate) fn finish_and_restore(mut self, wait_ms: u64) -> bool {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while self.served.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let delivered = self.served.load(Ordering::Acquire) > 0;
        if delivered {
            // Brief settle so the target app finishes reading our property before restore.
            std::thread::sleep(Duration::from_millis(60));
        }
        self.stop.store(true, Ordering::Release);
        // Detach the restore-serving thread so type_text returns immediately while
        // the prior clipboard UTF-8 text remains readable until another app copies
        // (or CLIPBOARD_MANAGER takes ownership / 30s idle expires).
        if !delivered {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        } else {
            let _ = self.handle.take();
        }
        delivered
    }
}

impl Drop for PasteSession {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.handle.take();
    }
}
