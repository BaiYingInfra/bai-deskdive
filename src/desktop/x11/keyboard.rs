use super::*;
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};
use x11rb::{
    connection::RequestConnection,
    errors::ReplyError,
    protocol::xkb::{self, ConnectionExt as _},
};

static REPEAT_GAP_MS: LazyLock<AtomicU64> = LazyLock::new(|| {
    AtomicU64::new(
        std::env::var("DESKDIVE_X11_REPEAT_KEY_GAP_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(18),
    )
});

impl X11Desktop {
    /// Process-wide XTest text pacing. Zero disables the repeat delay.
    pub fn set_repeat_key_gap_ms(ms: u64) {
        REPEAT_GAP_MS.store(ms, Ordering::Relaxed);
    }
}

fn repeat_gap_ms(previous: Option<u8>, code: u8) -> u64 {
    if previous == Some(code) {
        REPEAT_GAP_MS.load(Ordering::Relaxed)
    } else {
        0
    }
}

const SHIFT: u32 = 0xffe1;
const F8: u32 = 0xffc5;
pub(crate) const ESCAPE: u32 = 0xff1b;
pub(crate) const RETURN: u32 = 0xff0d;
pub(crate) const BACKSPACE: u32 = 0xff08;

fn symbol(key: &str) -> Option<u32> {
    let lower = key.to_ascii_lowercase();
    Some(match lower.as_str() {
        "ctrl" | "control" => 0xffe3,
        "shift" => SHIFT,
        "alt" => 0xffe9,
        "super" | "win" | "meta" | "cmd" => 0xffeb,
        "esc" | "escape" => ESCAPE,
        "enter" | "return" => RETURN,
        "backspace" => BACKSPACE,
        "delete" | "del" => 0xffff,
        "tab" => 0xff09,
        "space" => 0x20,
        "home" => 0xff50,
        "left" | "arrowleft" => 0xff51,
        "up" | "arrowup" => 0xff52,
        "right" | "arrowright" => 0xff53,
        "down" | "arrowdown" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        s if s.chars().count() == 1 => char_symbol(s.chars().next()?),
        s if s.starts_with('f') => {
            0xffbd
                + s[1..]
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=24).contains(n))?
        }
        _ => return None,
    })
}

fn char_symbol(ch: char) -> u32 {
    match ch {
        '\r' | '\n' => RETURN,
        '\t' => 0xff09,
        '\u{8}' => BACKSPACE,
        '\u{20}'..='\u{7e}' | '\u{a0}'..='\u{ff}' => ch as u32,
        _ => 0x01000000 | ch as u32,
    }
}

pub(crate) fn symbol_char(sym: u32) -> Option<char> {
    // X11's legacy Cyrillic block is in KOI order, not Unicode order.
    const CYRILLIC: &str = concat!(
        "ђѓёєѕіїјљњћќґўџ№ЂЃЁЄЅІЇЈЉЊЋЌҐЎЏ",
        "юабцдефгхийклмнопярстужвьызшэщчъ",
        "ЮАБЦДЕФГХИЙКЛМНОПЯРСТУЖВЬЫЗШЭЩЧЪ"
    );
    match sym {
        0x20..=0x7e | 0xa0..=0xff | 0x01000000..=0x0110ffff => char::from_u32(sym & 0x00ffffff),
        0x06a1..=0x06ff => CYRILLIC.chars().nth((sym - 0x06a1) as usize),
        _ => None,
    }
}

pub(crate) fn enable_xkb(conn: &RustConnection) -> bool {
    conn.xkb_use_extension(1, 0)
        .is_ok_and(|cookie| cookie.reply().is_ok_and(|reply| reply.supported))
}

fn keysyms(conn: &RustConnection, first: u8, count: u8) -> XResult<Vec<xkb::KeySymMap>> {
    let reply = conn
        .send_trait_request_with_reply(xkb::GetMapRequest {
            device_spec: xkb::ID::USE_CORE_KBD.into(),
            partial: xkb::MapPart::KEY_SYMS,
            first_key_sym: first,
            n_key_syms: count,
            ..Default::default()
        })?
        .reply()?;
    reply.map.syms_rtrn.ok_or_else(|| "XKB keysyms".into())
}

fn levels(key: &xkb::KeySymMap, group: u8) -> &[u32] {
    // One-group keys (including temporary bindings) are shared by all layouts.
    let width = usize::from(key.width);
    let start = if key.syms.len() <= width {
        0
    } else {
        usize::from(group) * width
    };
    key.syms
        .get(start..start + width.min(2))
        .unwrap_or_default()
}

fn lookup_group(
    keys: &[xkb::KeySymMap],
    first: u8,
    active: u8,
    ch: char,
) -> Option<(u8, bool, i16)> {
    let sym = char_symbol(ch);
    let find = |group| {
        keys.iter().enumerate().find_map(|(i, key)| {
            let level = levels(key, group)
                .iter()
                .position(|&s| s == sym || symbol_char(s) == Some(ch))?;
            Some((
                first + i as u8,
                level == 1,
                i16::from(group) - i16::from(active),
            ))
        })
    };
    find(active).or_else(|| (0..4).filter(|&g| g != active).find_map(find))
}

struct Map {
    first: u8,
    reply: xproto::GetKeyboardMappingReply,
}

impl Map {
    fn read(conn: &RustConnection) -> XResult<Self> {
        let first = conn.setup().min_keycode;
        let count = conn.setup().max_keycode - first + 1;
        Ok(Self {
            first,
            reply: conn.get_keyboard_mapping(first, count)?.reply()?,
        })
    }

    fn entries(&self) -> impl DoubleEndedIterator<Item = (u8, &[u32])> {
        self.reply
            .keysyms
            .chunks_exact(usize::from(self.reply.keysyms_per_keycode))
            .enumerate()
            .map(|(i, row)| (self.first + i as u8, row))
    }

    fn lookup(&self, symbol: u32) -> Option<(u8, bool)> {
        self.entries().find_map(|(code, row)| {
            if row[0] == symbol {
                Some((code, false))
            } else if row.get(1) == Some(&symbol) {
                Some((code, true))
            } else {
                None
            }
        })
    }
}

/// The core mapping alone does not identify the active XKB group.
enum Layout {
    Core(Map),
    Xkb {
        first: u8,
        group: u8,
        keys: Vec<xkb::KeySymMap>,
        shift: bool,
    },
}

impl Layout {
    fn read(conn: &RustConnection, xkb: bool) -> XResult<Self> {
        if !xkb {
            return Ok(Self::Core(Map::read(conn)?));
        }
        let first = conn.setup().min_keycode;
        let state = conn.xkb_get_state(xkb::ID::USE_CORE_KBD.into())?;
        let keys = keysyms(conn, first, conn.setup().max_keycode - first + 1)?;
        let state = state.reply()?;
        Ok(Self::Xkb {
            first,
            group: state.group.into(),
            keys,
            shift: state.mods.contains(xproto::ModMask::SHIFT),
        })
    }

    fn lookup(&self, sym: u32) -> Option<(u8, bool)> {
        match self {
            Self::Core(map) => map.lookup(sym),
            Self::Xkb {
                first, group, keys, ..
            } => keys.iter().enumerate().find_map(|(i, k)| {
                let level = levels(k, *group).iter().position(|&s| s == sym)?;
                Some((first + i as u8, level == 1))
            }),
        }
    }

    fn strokes(&self, key: &str) -> Result<(Option<u8>, u8), DesktopError> {
        let (code, shifted) = symbol(key)
            .and_then(|sym| self.lookup(sym))
            .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {key}")))?;
        let modifier = if shifted && !matches!(self, Self::Xkb { shift: true, .. }) {
            Some(self.lookup(SHIFT).ok_or_else(|| backend("XK_Shift_L"))?.0)
        } else {
            None
        };
        Ok((modifier, code))
    }
}

#[derive(PartialEq, Eq)]
enum Mapping {
    Core {
        first: u8,
        per_code: u8,
        syms: Vec<u32>,
    },
    Xkb {
        first: u8,
        group: u8,
        keys: Vec<(u8, Vec<u32>)>,
    },
}

impl From<&Layout> for Mapping {
    fn from(layout: &Layout) -> Self {
        match layout {
            Layout::Core(map) => Self::Core {
                first: map.first,
                per_code: map.reply.keysyms_per_keycode,
                syms: map.reply.keysyms.clone(),
            },
            Layout::Xkb {
                first, group, keys, ..
            } => Self::Xkb {
                first: *first,
                group: *group,
                keys: keys.iter().map(|k| (k.width, k.syms.clone())).collect(),
            },
        }
    }
}

pub(super) struct LayoutState {
    pub(super) escape: u8,
    pub(super) f8: Option<u8>,
    mapping: Mapping,
}

impl LayoutState {
    pub(super) fn read(conn: &RustConnection, xkb: bool) -> XResult<Self> {
        let layout = Layout::read(conn, xkb)?;
        Self::from_layout(&layout)
    }

    fn from_layout(layout: &Layout) -> XResult<Self> {
        let escape = layout.lookup(ESCAPE).ok_or("XK_Escape")?.0;
        let f8 = layout
            .lookup(F8)
            .and_then(|(code, shifted)| (!shifted).then_some(code));
        Ok(Self {
            escape,
            f8,
            mapping: Mapping::from(layout),
        })
    }

    pub(super) fn changed(&self, next: &Self) -> bool {
        self.mapping != next.mapping
    }
}

pub(super) fn strokes(desktop: &X11Desktop, key: &str) -> Result<(Option<u8>, u8), DesktopError> {
    Layout::read(&desktop.conn, desktop.xkb)
        .map_err(backend)?
        .strokes(key)
}

fn latch(conn: &RustConnection, delta: i16) -> Result<(), ReplyError> {
    conn.send_trait_request_without_reply(xkb::LatchLockStateRequest {
        device_spec: xkb::ID::USE_CORE_KBD.into(),
        latch_group: true,
        group_latch: delta as u16,
        ..Default::default()
    })?
    .check()
}

// A failed up must remain releasable by keycode without retaining typed text.
const TEXT_KEY: &str = "X11 text";

// The server normalizes keysyms, so read back the installed row while we
// still own the grab. Flush the ungrab even on an early error.
fn edit_mapping<T>(conn: &RustConnection, edit: impl FnOnce() -> XResult<T>) -> XResult<T> {
    let guard = x11rb::wrapper::GrabServer::grab(conn)?;
    let result = edit();
    drop(guard);
    conn.flush()?;
    result
}

// X11 sends a keycode, not the keysym. Clients may decode several queued
// KeyPress events together. Keep each distinct temporary symbol on a separate
// vacant keycode until the batch has been consumed.
struct TemporaryKeys<'a> {
    conn: &'a RustConnection,
    available: Vec<u8>,
    active: Vec<(u8, Vec<u32>)>,
    width: u8,
}

impl TemporaryKeys<'_> {
    async fn bind(&mut self, sym: u32) -> XResult<u8> {
        if let Some((code, _)) = self.active.iter().find(|(_, row)| row[0] == sym) {
            return Ok(*code);
        }
        if self.active.len() == self.available.len() {
            self.finish_batch().await?;
        }
        let code = *self
            .available
            .get(self.active.len())
            .ok_or("X11 NoSymbol")?;
        edit_mapping(self.conn, || {
            let mut row = self.conn.get_keyboard_mapping(code, 1)?.reply()?;
            if row.keysyms_per_keycode != self.width || row.keysyms.iter().any(|&v| v != 0) {
                return Err("X11 keyboard mapping changed".into());
            }
            row.keysyms[0] = sym;
            self.conn
                .change_keyboard_mapping(1, code, self.width, &row.keysyms)?
                .check()?;
            let installed = self.conn.get_keyboard_mapping(code, 1)?.reply()?;
            self.active.push((code, installed.keysyms));
            Ok(())
        })?;
        Ok(code)
    }

    async fn finish_batch(&mut self) -> XResult<()> {
        if !self.active.is_empty() {
            // XTest acknowledges server delivery before the receiving client
            // handles MappingNotify and repaints CJK/emoji text. Allow enough
            // time for busy X11 clients once per batch. No blocking sleep on
            // the Tokio worker.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            self.restore()?;
        }
        Ok(())
    }

    fn restore(&mut self) -> XResult<()> {
        if self.active.is_empty() {
            return Ok(());
        }
        let pending = edit_mapping(self.conn, || {
            let current = Map::read(self.conn)?;
            let blank = vec![0; usize::from(self.width)];
            let mut requests = Vec::new();
            for (code, installed) in self.active.drain(..) {
                if usize::from(current.reply.keysyms_per_keycode) == installed.len()
                    && current
                        .entries()
                        .any(|(c, row)| c == code && row == installed)
                {
                    requests.push(
                        self.conn
                            .change_keyboard_mapping(1, code, self.width, &blank)?,
                    );
                }
            }
            Ok(requests)
        })?;
        // All writes precede the ungrab. Wait for replies outside it.
        for request in pending {
            request.check()?;
        }
        Ok(())
    }
}

impl Drop for TemporaryKeys<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveIme {
    Fcitx5,
    Fcitx4,
    Ibus(String),
}

fn should_use_clipboard_paste(text: &str) -> bool {
    std::env::var("DESKDIVE_DISABLE_CLIPBOARD_PASTE").as_deref() != Ok("1")
        && !text.is_empty()
        && !text.contains(['\r', '\n'])
        && (!text.is_ascii() || text.len() > 24)
}

fn ime_settle_delay() -> std::time::Duration {
    let ms = std::env::var("DESKDIVE_IME_SETTLE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(180);
    std::time::Duration::from_millis(ms)
}

fn parse_fcitx5_active(stdout: &str) -> bool {
    stdout.trim() == "2"
}

fn parse_ibus_non_latin(stdout: &str) -> Option<String> {
    let engine = stdout.trim();
    if engine.is_empty() || engine.starts_with("xkb:") {
        None
    } else {
        Some(engine.to_owned())
    }
}

/// Temporarily switches active Chinese/CJK IME (Fcitx5 or IBus) to plain direct
/// mode while XTest injects keystrokes, preventing Pinyin pre-edit corruption on
/// URLs, code, and mixed-language dictation, and always restores on completion/Drop.
struct PlainImeGuard {
    active: Option<ActiveIme>,
}

impl PlainImeGuard {
    async fn enter() -> Self {
        if std::env::var("DESKDIVE_DISABLE_IME_GUARD").as_deref() == Ok("1") {
            return Self { active: None };
        }
        let timeout = std::time::Duration::from_millis(80);
        if let Ok(Ok(out)) = tokio::time::timeout(
            timeout,
            tokio::process::Command::new("fcitx5-remote").output(),
        )
        .await
            && out.status.success()
            && parse_fcitx5_active(&String::from_utf8_lossy(&out.stdout))
        {
            let _ = tokio::time::timeout(
                timeout,
                tokio::process::Command::new("fcitx5-remote")
                    .arg("-c")
                    .status(),
            )
            .await;
            return Self {
                active: Some(ActiveIme::Fcitx5),
            };
        }
        if let Ok(Ok(out)) = tokio::time::timeout(
            timeout,
            tokio::process::Command::new("fcitx-remote").output(),
        )
        .await
            && out.status.success()
            && parse_fcitx5_active(&String::from_utf8_lossy(&out.stdout))
        {
            let _ = tokio::time::timeout(
                timeout,
                tokio::process::Command::new("fcitx-remote")
                    .arg("-c")
                    .status(),
            )
            .await;
            return Self {
                active: Some(ActiveIme::Fcitx4),
            };
        }
        let ibus_hint = std::env::var("XMODIFIERS")
            .ok()
            .is_some_and(|v| v.to_ascii_lowercase().contains("ibus"))
            || std::env::var_os("IBUS_ADDRESS").is_some();
        if ibus_hint
            && let Ok(Ok(out)) = tokio::time::timeout(
                timeout,
                tokio::process::Command::new("ibus").arg("engine").output(),
            )
            .await
            && out.status.success()
            && let Some(engine) = parse_ibus_non_latin(&String::from_utf8_lossy(&out.stdout))
        {
            let _ = tokio::time::timeout(
                timeout,
                tokio::process::Command::new("ibus")
                    .args(["engine", "xkb:us::eng"])
                    .status(),
            )
            .await;
            return Self {
                active: Some(ActiveIme::Ibus(engine)),
            };
        }
        Self { active: None }
    }

    async fn restore(mut self) {
        let Some(ime) = self.active.take() else {
            return;
        };
        let settle = ime_settle_delay();
        if !settle.is_zero() {
            tokio::time::sleep(settle).await;
        }
        let timeout = std::time::Duration::from_millis(80);
        match ime {
            ActiveIme::Fcitx5 => {
                let _ = tokio::time::timeout(
                    timeout,
                    tokio::process::Command::new("fcitx5-remote")
                        .arg("-o")
                        .status(),
                )
                .await;
            }
            ActiveIme::Fcitx4 => {
                let _ = tokio::time::timeout(
                    timeout,
                    tokio::process::Command::new("fcitx-remote")
                        .arg("-o")
                        .status(),
                )
                .await;
            }
            ActiveIme::Ibus(engine) => {
                let _ = tokio::time::timeout(
                    timeout,
                    tokio::process::Command::new("ibus")
                        .args(["engine", &engine])
                        .status(),
                )
                .await;
            }
        }
    }
}

impl Drop for PlainImeGuard {
    fn drop(&mut self) {
        let Some(ime) = self.active.take() else {
            return;
        };
        match ime {
            ActiveIme::Fcitx5 => {
                let _ = std::process::Command::new("fcitx5-remote")
                    .arg("-o")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            ActiveIme::Fcitx4 => {
                let _ = std::process::Command::new("fcitx-remote")
                    .arg("-o")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            ActiveIme::Ibus(engine) => {
                let _ = std::process::Command::new("ibus")
                    .args(["engine", &engine])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
        }
    }
}

pub(super) async fn type_text(
    desktop: &X11Desktop,
    text: &str,
    edge: &Action<'_, X11Desktop>,
) -> Result<(), DesktopError> {
    use crate::control::RefusalCode::{PreflightUnavailable, StaleTarget};
    let ime_guard = PlainImeGuard::enter().await;
    let conn = &*desktop.conn;
    let client = edge
        .text_window()?
        .id
        .parse()
        .map_err(|_| DesktopError::Preflight(PreflightUnavailable))?;
    let pinned = edge.target().is_some();
    if should_use_clipboard_paste(text) {
        let focus_ok = if pinned {
            edge.preflight().await
        } else {
            match desktop.windows().focus_within(client) {
                Ok(true) => Ok(()),
                Ok(false) => Err(DesktopError::Preflight(StaleTarget)),
                Err(_) => Err(DesktopError::Preflight(PreflightUnavailable)),
            }
        };
        if focus_ok.is_ok()
            && edge.check().is_ok()
            && let Ok(layout) = Layout::read(conn, desktop.xkb)
            && let Some((shift_code, _)) = layout.lookup(SHIFT)
            && let Some((insert_code, _)) = layout.lookup(0xff63)
        {
            let text_owned = text.to_owned();
            let started = tokio::task::spawn_blocking(move || {
                super::clipboard::PasteSession::start(text_owned)
            })
            .await
            .ok()
            .flatten();
            if let Some(session) = started {
                if edge.check().is_ok()
                    && desktop.windows().focus_within(client).unwrap_or(false)
                {
                    let tap_result = desktop.input().and_then(|worker| {
                        worker.tap(TEXT_KEY, Some(shift_code), insert_code)
                    });
                    if tap_result.is_ok() {
                        let delivered = tokio::task::spawn_blocking(move || {
                            session.finish_and_restore(160)
                        })
                        .await
                        .unwrap_or(false);
                        if delivered {
                            edge.dispatched();
                            ime_guard.restore().await;
                            return Ok(());
                        }
                    } else {
                        drop(session);
                    }
                } else {
                    drop(session);
                }
            }
        }
    }
    let map = Map::read(conn).map_err(backend)?;
    let mut temporary = TemporaryKeys {
        conn,
        available: map
            .entries()
            .rev()
            .filter(|(_, row)| row.iter().all(|&v| v == 0))
            .map(|(code, _)| code)
            .collect(),
        active: Vec::new(),
        width: map.reply.keysyms_per_keycode,
    };
    let (keys, active, caps) = if desktop.xkb {
        let state = conn
            .xkb_get_state(xkb::ID::USE_CORE_KBD.into())
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        let keys =
            keysyms(conn, map.first, conn.setup().max_keycode - map.first + 1).map_err(backend)?;
        (
            Some(keys),
            u8::from(state.group),
            state.mods.contains(xproto::ModMask::LOCK),
        )
    } else {
        let caps = conn
            .query_pointer(desktop.root)
            .map_err(backend)?
            .reply()
            .map_err(backend)?
            .mask
            .contains(KeyButMask::LOCK);
        (None, 0, caps)
    };
    let mut previous = None;
    for ch in text.chars() {
        let stroke = match &keys {
            Some(keys) => lookup_group(keys, map.first, active, ch),
            None => map
                .lookup(char_symbol(ch))
                .map(|(code, shift)| (code, shift, 0)),
        };
        let (code, shift, delta) = match stroke {
            Some((code, shift, delta)) => (code, shift ^ (ch.is_alphabetic() && caps), delta),
            None => (
                temporary.bind(char_symbol(ch)).await.map_err(backend)?,
                false,
                0,
            ),
        };
        // X clients can coalesce adjacent release/press pairs as autorepeat.
        // Wait before pressing Shift so cancellation cannot strand a modifier.
        let gap = repeat_gap_ms(previous, code);
        if gap != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(gap)).await;
        }
        previous = Some(code);
        let modifier = if shift {
            Some(map.lookup(SHIFT).ok_or_else(|| backend("XK_Shift_L"))?.0)
        } else {
            None
        };
        edge.check()?;
        let check = if pinned {
            // A preceding character can change the window or its display.
            edge.preflight().await
        } else {
            match desktop.windows().focus_within(client) {
                Ok(true) => Ok(()),
                Ok(false) => Err(DesktopError::Preflight(StaleTarget)),
                Err(_) => Err(DesktopError::Preflight(PreflightUnavailable)),
            }
        };
        edge.check()?;
        if let Err(error) = check {
            let _ = temporary.finish_batch().await;
            return Err(error);
        }
        let worker = desktop.input()?;
        if delta != 0 {
            latch(conn, delta).map_err(backend)?;
        }
        let result = edge.check().and_then(|()| {
            edge.dispatched();
            worker.tap(TEXT_KEY, modifier, code)
        });
        if result.is_err() && delta != 0 {
            let _ = latch(conn, -delta);
        }
        if result.is_err() && desktop.key_needs_release(TEXT_KEY) {
            desktop.core.retain_key(TEXT_KEY);
        }
        result?;
        tokio::task::yield_now().await;
    }
    let finish = edge.check().and_then(|()| Ok(()));
    let batch = if finish.is_ok() {
        temporary.finish_batch().await.map_err(backend)
    } else {
        let _ = temporary.finish_batch().await;
        finish
    };
    ime_guard.restore().await;
    batch
}

/// Resolve the key right when the editor receives it, including remapped
/// Unicode keysyms. Only used while the Pill owns keyboard focus.
pub(crate) fn editor_symbol(
    conn: &RustConnection,
    code: u8,
    state: KeyButMask,
    xkb: bool,
) -> XResult<u32> {
    if !xkb {
        let mapping = conn.get_keyboard_mapping(code, 1)?.reply()?;
        return Ok(editor_level(&mapping.keysyms, state));
    }
    // XkbGroupForCoreState: use the group at key-down, even after a latch expires.
    let group = ((u16::from(state) >> 13) & 3) as u8;
    let keys = keysyms(conn, code, 1)?;
    let key = keys.first().ok_or("XKB keysyms")?;
    Ok(editor_level(levels(key, group), state))
}

fn editor_level(row: &[u32], state: KeyButMask) -> u32 {
    let base = row.first().copied().unwrap_or_default();
    let shifted = state.contains(KeyButMask::SHIFT)
        ^ (state.contains(KeyButMask::LOCK) && symbol_char(base).is_some_and(char::is_alphabetic));
    if shifted {
        row.get(1).copied().filter(|&v| v != 0).unwrap_or(base)
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(first: u8) -> Result<Layout, DesktopError> {
        Ok(Layout::Core(Map {
            first,
            reply: xproto::GetKeyboardMappingReply {
                keysyms_per_keycode: 2,
                keysyms: vec![SHIFT, 0, '1' as u32, '!' as u32],
                ..Default::default()
            },
        }))
    }

    #[test]
    fn shifted_strokes_follow_the_active_mapping() {
        assert_eq!(layout(50).unwrap().strokes("!").unwrap(), (Some(50), 51));
        assert_eq!(layout(70).unwrap().strokes("!").unwrap(), (Some(70), 71));
    }

    #[test]
    fn pacing_only_applies_to_adjacent_equal_keycodes() {
        assert_eq!(repeat_gap_ms(None, 38), 0);
        assert_eq!(repeat_gap_ms(Some(37), 38), 0);
        assert_eq!(
            repeat_gap_ms(Some(38), 38),
            REPEAT_GAP_MS.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn prop_clipboard_paste_targets_cjk_and_long_single_line_text() {
        assert!(!should_use_clipboard_paste(""));
        assert!(!should_use_clipboard_paste("hello"));
        assert!(!should_use_clipboard_paste("line1\nline2"));
        assert!(!should_use_clipboard_paste("第一行\n第二行"));
        assert!(should_use_clipboard_paste("你好"));
        assert!(should_use_clipboard_paste("今天下午三点在会议室讨论 DeskDive 优化方案"));
        assert!(should_use_clipboard_paste("https://example.com/very/long/path/query?a=1"));
        assert!(parse_fcitx5_active("2\n"));
        assert!(!parse_fcitx5_active("1\n"));
        assert_eq!(parse_ibus_non_latin("libpinyin\n").as_deref(), Some("libpinyin"));
        assert_eq!(parse_ibus_non_latin("xkb:us::eng\n"), None);
    }

    #[test]
    fn unicode_uses_x11_keysym_encoding() {
        assert_eq!(symbol("CTRL"), Some(0xffe3));
        assert_eq!(symbol("F12"), Some(0xffc9));
        assert_eq!(symbol("F25"), None);
        assert_eq!(char_symbol('é'), 0xe9);
        assert_eq!(char_symbol('界'), 0x0100754c);
    }

    #[test]
    fn xkb_group_stride_skips_altgr_levels_and_prefers_the_active_layout() {
        let keys = [xkb::KeySymMap {
            width: 4,
            group_info: 3,
            syms: vec![
                0x60, 0x7e, 0x06a3, 0x06b3, 0x06a3, 0x06b3, 0, 0, 0x60, 0x7e, 0, 0,
            ],
            ..Default::default()
        }];
        assert_eq!(lookup_group(&keys, 49, 0, 'ё'), Some((49, false, 1)));
        assert_eq!(lookup_group(&keys, 49, 2, 'Ё'), Some((49, true, -1)));
        assert_eq!(lookup_group(&keys, 49, 2, '~'), Some((49, true, 0)));
        assert_eq!(lookup_group(&keys, 49, 2, '界'), None);
        let ru = levels(&keys[0], 1);
        for (state, expected) in [
            (KeyButMask::default(), 'ё'),
            (KeyButMask::SHIFT, 'Ё'),
            (KeyButMask::LOCK, 'Ё'),
            (KeyButMask::LOCK | KeyButMask::SHIFT, 'ё'),
        ] {
            assert_eq!(symbol_char(editor_level(ru, state)), Some(expected));
        }
    }

    #[test]
    fn layout_state_ignores_shift_press_and_detects_group_or_remap_changes() {
        let state = |group, syms: Vec<u32>, shift| {
            LayoutState::from_layout(&Layout::Xkb {
                first: 9,
                group,
                keys: vec![
                    xkb::KeySymMap {
                        width: 1,
                        syms: vec![ESCAPE],
                        ..Default::default()
                    },
                    xkb::KeySymMap {
                        width: 1,
                        syms,
                        ..Default::default()
                    },
                ],
                shift,
            })
            .unwrap()
        };
        let base = state(0, vec![b'a' as u32], false);
        assert!(!base.changed(&state(0, vec![b'a' as u32], true)));
        assert!(base.changed(&state(1, vec![b'a' as u32], false)));
        assert!(base.changed(&state(0, vec![b'b' as u32], false)));
    }

    #[test]
    fn ime_guard_parses_fcitx5_and_ibus_states() {
        assert!(parse_fcitx5_active("2\n"));
        assert!(!parse_fcitx5_active("1\n"));
        assert!(!parse_fcitx5_active("0\n"));
        assert!(!parse_fcitx5_active(""));
        assert_eq!(parse_ibus_non_latin("rime\n"), Some("rime".into()));
        assert_eq!(parse_ibus_non_latin("libpinyin"), Some("libpinyin".into()));
        assert_eq!(parse_ibus_non_latin("xkb:us::eng\n"), None);
        assert_eq!(parse_ibus_non_latin("  "), None);
    }
}
