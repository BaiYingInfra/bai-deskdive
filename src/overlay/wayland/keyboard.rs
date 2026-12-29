//! Editor events stay on the HUD queue. Wayland focus carries no attestation
//! for physical takeover.
use super::{UiInput, display::State};
use crate::desktop::wayland::xkb::Keymap;
use crate::overlay::native::ImeEdit;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    backend::ObjectId,
    delegate_noop,
    protocol::{
        wl_keyboard::{self, KeyState, WlKeyboard},
        wl_seat::WlSeat,
    },
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ContentHint, ContentPurpose, ZwpTextInputV3},
};

// HudOptions carries no platform settings. Resolve the same explicit or
// default configuration as the Owner and leave focus disabled on errors.
pub(super) fn configured(
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
) -> bool {
    use clap::Parser;
    crate::cli::Cli::try_parse_from(args)
        .ok()
        .and_then(|cli| crate::cli::owner_settings(cli.config.as_deref()).ok())
        .is_some_and(|settings| settings.ui.wayland_hud_keyboard)
}

#[derive(Default)]
pub(super) struct Keyboard {
    requested: bool,
    device: Option<WlKeyboard>,
    keymap: Option<Keymap>,
    key_focus: Option<ObjectId>,
    editor: Option<ObjectId>,
    editing: bool,
    input: Option<ZwpTextInputV3>,
    focus: Option<ObjectId>,
    active: bool,
    preedit: Option<ImeEdit>,
    commit: Option<String>,
    pub pending: Vec<UiInput>,
}

impl Keyboard {
    pub fn new(input: Option<ZwpTextInputV3>) -> Self {
        Self {
            requested: true,
            input,
            ..Default::default()
        }
    }

    pub fn seat(&mut self, seat: &WlSeat, has_keyboard: bool, qh: &QueueHandle<State>) {
        if self.requested && has_keyboard {
            self.device.get_or_insert_with(|| seat.get_keyboard(qh, ()));
        } else if let Some(device) = self.device.take() {
            self.keymap = None;
            self.key_focus = None;
            self.focus = None;
            self.update();
            self.pending.clear();
            if self.editing {
                self.pending.push(UiInput::FocusLost);
            }
            if device.version() >= 3 {
                device.release();
            }
        }
    }

    fn key(&mut self, code: u32) {
        if !self.editing || self.editor.is_none() || self.editor != self.key_focus {
            return;
        }
        let Some(map) = &self.keymap else { return };
        let input = match map.symbol(code) {
            Some(0xff08) => UiInput::Backspace,
            Some(0xff0d | 0xff8d) => UiInput::Enter,
            Some(0xff1b) => UiInput::Escape,
            _ => match map.text(code) {
                Some(text) => UiInput::Text(text),
                None => return,
            },
        };
        self.pending.push(input);
    }

    pub fn edit(&mut self, editing: bool) {
        self.editing = editing;
        self.pending.clear();
        self.update();
    }

    pub fn target(&mut self, surface: Option<ObjectId>) {
        if self.editor != surface {
            self.editor = surface;
            self.pending.clear();
            self.update();
        }
    }

    fn update(&mut self) {
        let active = self.editing && self.editor.is_some() && self.editor == self.focus;
        if active == self.active {
            return;
        }
        self.preedit = None;
        self.commit = None;
        self.active = active;
        if let Some(input) = &self.input {
            if active {
                input.enable();
                // Avoid sending the command draft as surrounding text.
                input.set_content_type(ContentHint::SensitiveData, ContentPurpose::Normal);
            } else if self.focus.is_some() {
                input.disable();
            } else {
                return;
            }
            input.commit();
        }
    }

    fn done(&mut self) {
        // The protocol batches both changes and applies committed text first.
        if let Some(text) = self.commit.take() {
            self.pending.push(UiInput::CommitText(ImeEdit {
                text,
                selected: None,
                replacement: None,
            }));
        }
        if let Some(edit) = self.preedit.take() {
            self.pending.push(if edit.text.is_empty() {
                UiInput::CancelComposition
            } else {
                UiInput::Preedit(edit)
            });
        }
    }
}

delegate_noop!(State: ignore ZwpTextInputManagerV3);

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        device: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_keyboard::Event::*;
        let keyboard = &mut state.keyboard;
        if keyboard.device.as_ref() != Some(device) {
            return;
        }
        match event {
            Keymap { format, fd, size } => {
                keyboard.keymap = crate::desktop::wayland::xkb::Keymap::from_fd(format, fd, size);
            }
            Enter { surface, .. } => keyboard.key_focus = Some(surface.id()),
            Leave { surface, .. } if keyboard.key_focus.as_ref() == Some(&surface.id()) => {
                if keyboard.editing && keyboard.key_focus == keyboard.editor {
                    keyboard.pending.push(UiInput::FocusLost);
                }
                keyboard.key_focus = None;
            }
            Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(map) = &mut keyboard.keymap {
                    map.modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            Key {
                key,
                state: WEnum::Value(KeyState::Pressed | KeyState::Repeated),
                ..
            } => keyboard.key(key),
            _ => {}
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for State {
    fn event(
        state: &mut Self,
        input: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_text_input_v3::Event::*;
        let keyboard = &mut state.keyboard;
        if keyboard.input.as_ref() != Some(input) {
            return;
        }
        match event {
            Enter { surface } => {
                keyboard.focus = Some(surface.id());
                keyboard.update();
            }
            Leave { surface } if keyboard.focus.as_ref() == Some(&surface.id()) => {
                if keyboard.active {
                    keyboard.pending.push(UiInput::CancelComposition);
                }
                keyboard.focus = None;
                keyboard.update();
            }
            _ if !keyboard.active => {}
            PreeditString {
                text,
                cursor_begin,
                cursor_end,
            } => {
                let text = text.unwrap_or_default();
                let selected = usize::try_from(cursor_begin)
                    .ok()
                    .zip(usize::try_from(cursor_end).ok())
                    .map(|(a, b)| a.min(b)..a.max(b))
                    .filter(|range| text.get(range.clone()).is_some());
                keyboard.preedit = Some(ImeEdit {
                    text,
                    selected,
                    replacement: None,
                });
            }
            CommitString { text } => keyboard.commit = text,
            Done { .. } => keyboard.done(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::wayland::xkb::TEST_KEYMAP;
    use std::{io::Write, os::unix::net::UnixStream};
    use wayland_client::{
        WEnum,
        protocol::{
            wl_compositor::WlCompositor,
            wl_keyboard::{Event, KeyState, KeymapFormat},
            wl_seat::WlSeat,
        },
    };

    #[test]
    fn keyboard_uses_the_current_map_only_while_the_editor_has_focus() {
        let (client, _server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let seat: WlSeat = registry.bind(1, 5, &qh, ());
        let compositor: WlCompositor = registry.bind(2, 4, &qh, ());
        let surface = compositor.create_surface(&qh, ());
        let mut state = State::default();
        state.keyboard.seat(&seat, true, &qh);
        assert!(state.keyboard.device.is_none());
        state.keyboard = Keyboard::new(None);
        state.keyboard.seat(&seat, true, &qh);
        let device = state.keyboard.device.clone().unwrap();
        let send = |state: &mut State, e| State::event(state, &device, e, &(), &conn, &qh);
        let map = |raw: &str| {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(raw.as_bytes()).unwrap();
            file.write_all(&[0]).unwrap();
            Event::Keymap {
                format: WEnum::Value(KeymapFormat::XkbV1),
                fd: file.into(),
                size: raw.len() as u32 + 1,
            }
        };
        let key = |key| Event::Key {
            serial: 1,
            time: 0,
            key,
            state: WEnum::Value(KeyState::Pressed),
        };
        state.keyboard.target(Some(surface.id()));
        state.keyboard.edit(true);
        send(&mut state, map(TEST_KEYMAP));
        send(&mut state, key(30));
        assert!(state.keyboard.pending.is_empty());
        send(
            &mut state,
            Event::Enter {
                serial: 1,
                surface: surface.clone(),
                keys: vec![],
            },
        );
        send(&mut state, key(30));
        send(&mut state, map(&TEST_KEYMAP.replace("[ a ]", "[ b ]")));
        send(&mut state, key(30));
        send(&mut state, key(28));
        send(&mut state, map(""));
        send(&mut state, key(30));
        send(&mut state, Event::Leave { serial: 2, surface });
        send(&mut state, key(28));
        assert!(
            matches!(state.keyboard.pending.as_slice(), [UiInput::Text(a), UiInput::Text(b), UiInput::Enter, UiInput::FocusLost] if a == "a" && b == "b")
        );
    }
}
