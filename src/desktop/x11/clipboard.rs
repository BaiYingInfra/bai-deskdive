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
