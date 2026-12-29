//! Watch ownership, never read clipboard contents. A second change invalidates a pending paste.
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
