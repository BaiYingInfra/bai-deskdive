use super::super::{DesktopError, remote::RemoteHeld, unavailable, xkb::Keymap};
use super::ZwpVirtualKeyboardV1;
use std::fmt::Write as _;
use std::{
    ffi::CString,
    fs::File,
    io::{Seek, Write},
    os::fd::{AsFd, FromRawFd},
};

struct Slot {
    code: u32,
    name: String,
    symbol: Option<u32>,
}

struct Layout {
    map: Keymap,
    base: String,
    slots: Vec<Slot>,
    pressed: Vec<(RemoteHeld, u32)>,
}

impl Layout {
    fn new(map: Keymap) -> Option<Self> {
        let base = map.serialize()?;
        // Keep codes within the X11-compatible range, subtracting the XKB
        // offset once. Only names with no mapping in any group are available.
        let slots = (1..=247)
            .filter(|code| !matches!(code, 29 | 42 | 56 | 125))
            .filter_map(|code| {
                Some(Slot {
                    code,
                    name: map.vacant_name(code)?.to_owned(),
                    symbol: None,
                })
            })
            .collect();
        Some(Self {
            map,
            base,
            slots,
            pressed: Vec::new(),
        })
    }

    fn assign(&mut self, sym: u32) -> Result<(u32, bool), DesktopError> {
        if let Some(code) = (1..=247).find(|&key| self.map.symbol(key) == Some(sym)) {
            return Ok((code, false));
        }
        if let Some(slot) = self.slots.iter().find(|s| s.symbol == Some(sym)) {
            return Ok((slot.code, false));
        }
        let slot = self
            .slots
            .iter_mut()
            .filter(|s| !self.pressed.iter().any(|(_, code)| *code == s.code))
            .min_by_key(|s| s.symbol.is_some())
            .ok_or_else(unavailable)?;
        slot.symbol = Some(sym);
        Ok((slot.code, true))
    }

    fn press(&mut self, key: RemoteHeld) -> Result<(u32, bool), DesktopError> {
        let (code, changed) = match key {
            RemoteHeld::Keycode(code) if self.map.symbol(code as u32).is_some() => {
                (code as u32, false)
            }
            RemoteHeld::Keysym(sym) => self.assign(sym as u32)?,
            _ => return Err(unavailable()),
        };
        if self.pressed.iter().any(|(_, held)| *held == code) {
            return Err(DesktopError::InvalidInput(
                "Wayland key already pressed".into(),
            ));
        }
        self.pressed.push((key, code));
        Ok((code, changed))
    }

    fn release(&mut self, key: RemoteHeld) -> Option<u32> {
        let index = self.pressed.iter().position(|(held, _)| *held == key)?;
        Some(self.pressed.remove(index).1)
    }

    fn modifiers(&self) -> u32 {
        self.pressed.iter().fold(0, |mask, (key, _)| {
            mask | match key {
                RemoteHeld::Keycode(29) => self.map.modifier_mask(c"Control"),
                RemoteHeld::Keycode(42) => self.map.modifier_mask(c"Shift"),
                RemoteHeld::Keycode(56) => self.map.modifier_mask(c"Mod1"),
                RemoteHeld::Keycode(125) => self.map.modifier_mask(c"Mod4"),
                _ => 0,
            }
        })
    }

    fn render(&self) -> Option<String> {
        // The canonical XKB v1 serializer emits the symbols section last.
        // Only validated names and numeric keysyms enter the map.
        let prefix = self
            .base
            .trim_end()
            .strip_suffix("};")?
            .trim_end()
            .strip_suffix("};")?;
        let mut text = prefix.to_owned();
        for slot in &self.slots {
            if let Some(sym) = slot.symbol {
                writeln!(text, "key <{}> {{ [ 0x{sym:08x} ] }};", slot.name).ok()?;
            }
        }
        text.push_str("};\n};\n");
        Some(text)
    }
}

pub(super) struct Keyboard {
    device: ZwpVirtualKeyboardV1,
    layout: Layout,
    installed: Option<String>,
}

fn upload(device: &ZwpVirtualKeyboardV1, text: &str) -> Result<(), DesktopError> {
    // SAFETY: a successful memfd_create returns a new fd owned by this File.
    let fd = unsafe { libc::memfd_create(c"deskdive-keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(unavailable());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(text.as_bytes())
        .and_then(|_| file.write_all(&[0]))
        .and_then(|_| file.rewind())
        .map_err(|_| unavailable())?;
    device.keymap(1, file.as_fd(), (text.len() + 1) as u32);
    Ok(())
}

impl Keyboard {
    pub fn new(device: ZwpVirtualKeyboardV1, map: Keymap) -> Result<Self, DesktopError> {
        let Some(layout) = Layout::new(map) else {
            device.destroy();
            return Err(unavailable());
        };
        if let Err(error) = upload(&device, &layout.base) {
            device.destroy();
            return Err(error);
        }
        Ok(Self {
            device,
            layout,
            installed: None,
        })
    }

    pub fn reload(&mut self, time: u32, map: Keymap) -> Result<bool, DesktopError> {
        let layout = Layout::new(map).ok_or_else(unavailable)?;
        // A seat can echo our virtual layout when its active device changes.
        if layout.base == self.layout.base || self.installed.as_ref() == Some(&layout.base) {
            return Ok(false);
        }
        self.release_all(time);
        upload(&self.device, &layout.base)?;
        self.layout = layout;
        self.installed = None;
        Ok(true)
    }

    fn install_slots(&mut self) -> Result<(), DesktopError> {
        let text = CString::new(self.layout.render().ok_or_else(unavailable)?)
            .map_err(|_| unavailable())?;
        let map = Keymap::compile(&text).ok_or_else(unavailable)?;
        if self
            .layout
            .slots
            .iter()
            .any(|slot| slot.symbol.is_some() && map.symbol(slot.code) != slot.symbol)
        {
            return Err(unavailable());
        }
        let canonical = map.serialize().ok_or_else(unavailable)?;
        upload(&self.device, &canonical)?;
        self.installed = Some(canonical);
        Ok(())
    }

    pub fn key(&mut self, time: u32, key: RemoteHeld, down: bool) -> Result<(), DesktopError> {
        let mask = self.layout.modifiers();
        let code = if down {
            let (code, changed) = self.layout.press(key)?;
            if changed {
                if let Err(error) = self.install_slots() {
                    self.layout.release(key);
                    if let Some(slot) = self.layout.slots.iter_mut().find(|s| s.code == code) {
                        slot.symbol = None;
                    }
                    return Err(error);
                }
                self.device.modifiers(mask, 0, 0, 0);
            }
            code
        } else if let Some(code) = self.layout.release(key) {
            code
        } else {
            // A compositor keymap replacement may already have lifted it.
            return Ok(());
        };
        self.device.key(time, code, u32::from(down));
        let next = self.layout.modifiers();
        if next != mask {
            self.device.modifiers(next, 0, 0, 0);
        }
        Ok(())
    }

    fn release_all(&mut self, time: u32) {
        for (_, code) in self.layout.pressed.drain(..).rev() {
            self.device.key(time, code, 0);
        }
        self.device.modifiers(0, 0, 0, 0);
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        self.release_all(super::timestamp());
        self.device.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::xkb::TEST_KEYMAP;
    use super::*;

    fn compile(text: &str) -> Keymap {
        Keymap::compile(&std::ffi::CString::new(text).unwrap()).unwrap()
    }

    #[test]
    fn replacing_the_keymap_releases_the_old_codes_and_drops_the_old_slots() {
        use super::super::{Devices, ZwpVirtualKeyboardV1};
        use std::{io::Read, os::unix::net::UnixStream};
        use wayland_client::{Connection, Proxy};
        let (client, mut server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let queue = connection.new_event_queue::<Devices>();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let device: ZwpVirtualKeyboardV1 = registry.bind(1, 1, &qh, ());
        let id = device.id().protocol_id();
        let mut keyboard = Keyboard::new(device, compile(TEST_KEYMAP)).unwrap();
        let ctrl = RemoteHeld::Keycode(29);
        let symbol = RemoteHeld::Keysym(0x0100_754c);
        keyboard.key(1, ctrl, true).unwrap();
        keyboard.key(2, symbol, true).unwrap();
        let old_code = keyboard.layout.pressed[1].1;
        let changed = TEST_KEYMAP
            .replace("[ a ]", "[ b ]")
            .replace("key <I181>", "key <I180> { [ F7 ] }; key <I181>");
        keyboard.reload(3, compile(&changed)).unwrap();
        assert!(keyboard.layout.pressed.is_empty());
        assert_eq!(keyboard.layout.modifiers(), 0);
        assert_eq!(keyboard.layout.map.text(30).as_deref(), Some("b"));
        keyboard.key(4, symbol, true).unwrap();
        assert_ne!(keyboard.layout.pressed[0].1, old_code);
        keyboard.key(5, symbol, false).unwrap();
        connection.flush().unwrap();
        drop(connection);
        drop(queue);
        let mut bytes = Vec::new();
        server.read_to_end(&mut bytes).unwrap();
        let (words, trailing) = bytes.as_chunks::<4>();
        assert!(trailing.is_empty());
        let words: Vec<_> = words.iter().copied().map(u32::from_ne_bytes).collect();
        let mut messages = words.as_slice();
        let mut keys = Vec::new();
        let mut masks = Vec::new();
        while !messages.is_empty() {
            let (message, rest) = messages.split_at((messages[1] >> 18) as usize);
            messages = rest;
            if message[0] == id {
                match message[1] & 0xffff {
                    1 => keys.push((message[2], message[3], message[4])),
                    2 => masks.push(message[2]),
                    _ => {}
                }
            }
        }
        assert_eq!(
            &keys[..4],
            &[(1, 29, 1), (2, old_code, 1), (3, old_code, 0), (3, 29, 0)]
        );
        assert!(masks.contains(&4));
        assert_eq!(masks.last(), Some(&0));
    }

    #[test]
    fn a_spare_modifier_code_does_not_turn_text_into_a_shortcut() {
        let text = TEST_KEYMAP.replace("<I180> = 180", "<LFSH> = 50");
        let mut layout = Layout::new(compile(&text)).unwrap();
        let (code, _) = layout.press(RemoteHeld::Keysym(0x0100_754c)).unwrap();
        assert_ne!(code, 42);
        assert_eq!(layout.modifiers(), 0);
    }

    #[test]
    fn unicode_slots_never_replace_a_mapped_or_held_key() {
        let mut layout = Layout::new(compile(TEST_KEYMAP)).unwrap();
        assert_eq!(layout.press(RemoteHeld::Keysym(0x61)).unwrap(), (30, false));
        let first = RemoteHeld::Keysym(0x0100_754c);
        let second = RemoteHeld::Keysym(0x0101_f980);
        let third = RemoteHeld::Keysym(0x0100_6587);
        let (a, changed) = layout.press(first).unwrap();
        assert!(changed);
        let (b, changed) = layout.press(second).unwrap();
        assert!(changed);
        assert_ne!(a, b);
        let map = compile(&layout.render().unwrap());
        assert_eq!(map.text(a).as_deref(), Some("界"));
        assert_eq!(map.text(b).as_deref(), Some("🦀"));
        assert_eq!(map.symbol(181 - 8), Some(0xffc5)); // F8
        assert_eq!(map.text(30).as_deref(), Some("a"));
        assert!(layout.press(third).is_err());
        assert_eq!(layout.release(first), Some(a));
        assert_eq!(layout.press(third).unwrap(), (a, true));
        let map = compile(&layout.render().unwrap());
        assert_eq!(map.text(a).as_deref(), Some("文"));
        assert_eq!(map.text(b).as_deref(), Some("🦀"));
    }
}
