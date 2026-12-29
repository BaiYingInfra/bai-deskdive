//! Optional libxkbcommon support shared by the Wayland keyboard clients.
use std::{
    ffi::{CStr, c_char, c_void},
    fs::File,
    os::{fd::OwnedFd, unix::fs::FileExt},
    sync::OnceLock,
};
use wayland_client::{WEnum, protocol::wl_keyboard::KeymapFormat};

type Ptr = *mut c_void;
const MAX_KEYMAP: usize = 1024 * 1024;
const XKB_OFFSET: u32 = 8;

// Load once and keep the library mapped while any keyboard state exists.
macro_rules! api {
    ($($symbol:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Api {
            $($symbol: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }
        impl Api {
            fn load() -> Option<Self> {
                // SAFETY: the names and signatures are from the libxkbcommon.so.0 ABI.
                unsafe {
                    let lib = libc::dlopen(c"libxkbcommon.so.0".as_ptr(), libc::RTLD_LOCAL | libc::RTLD_NOW);
                    if lib.is_null() { return None; }
                    Some(Self {
                        $($symbol: {
                            let p = libc::dlsym(lib, concat!(stringify!($symbol), "\0").as_ptr().cast());
                            if p.is_null() {
                                libc::dlclose(lib);
                                return None;
                            }
                            std::mem::transmute::<Ptr, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p)
                        },)*
                    })
                }
            }
        }
    }
}

api! {
    xkb_context_new: fn(u32) -> Ptr;
    xkb_context_set_log_level: fn(Ptr, u32);
    xkb_context_unref: fn(Ptr);
    xkb_keymap_new_from_string: fn(Ptr, *const c_char, u32, u32) -> Ptr;
    xkb_keymap_unref: fn(Ptr);
    xkb_keymap_get_as_string: fn(Ptr, u32) -> *mut c_char;
    xkb_keymap_num_layouts_for_key: fn(Ptr, u32) -> u32;
    xkb_keymap_key_get_name: fn(Ptr, u32) -> *const c_char;
    xkb_keymap_mod_get_index: fn(Ptr, *const c_char) -> u32;
    xkb_state_new: fn(Ptr) -> Ptr;
    xkb_state_get_keymap: fn(Ptr) -> Ptr;
    xkb_state_unref: fn(Ptr);
    xkb_state_update_mask: fn(Ptr, u32, u32, u32, u32, u32, u32) -> u32;
    xkb_state_key_get_one_sym: fn(Ptr, u32) -> u32;
    xkb_state_key_get_utf8: fn(Ptr, u32, *mut c_char, usize) -> i32;
}

pub(crate) struct Keymap {
    api: &'static Api,
    state: Ptr,
}

impl Keymap {
    pub fn from_fd(format: WEnum<KeymapFormat>, fd: OwnedFd, size: u32) -> Option<Self> {
        let size = size as usize;
        if format != WEnum::Value(KeymapFormat::XkbV1) || !(2..=MAX_KEYMAP).contains(&size) {
            return None;
        }
        // Read a private copy at offset zero. A short file cannot fault the
        // process during a later layout change.
        let file = File::from(fd);
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = vec![0; size];
        file.read_exact_at(&mut bytes, 0).ok()?;
        Self::compile(CStr::from_bytes_with_nul(&bytes).ok()?)
    }

    pub fn compile(text: &CStr) -> Option<Self> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        let api = API.get_or_init(Api::load).as_ref()?;
        // SAFETY: the map is NUL-terminated. Each successful allocation
        // retains its parent and each local reference is released once.
        unsafe {
            // The compositor supplies a complete map. Skip includes and env names.
            let context = (api.xkb_context_new)(1 | 2);
            if context.is_null() {
                return None;
            }
            (api.xkb_context_set_log_level)(context, 10);
            let map = (api.xkb_keymap_new_from_string)(context, text.as_ptr(), 1, 0);
            (api.xkb_context_unref)(context);
            if map.is_null() {
                return None;
            }
            let state = (api.xkb_state_new)(map);
            (api.xkb_keymap_unref)(map);
            if state.is_null() {
                return None;
            }
            Some(Self { api, state })
        }
    }

    pub fn modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        // SAFETY: the keyboard owns this state until drop.
        unsafe {
            (self.api.xkb_state_update_mask)(self.state, depressed, latched, locked, 0, 0, group);
        }
    }

    fn map(&self) -> Ptr {
        // SAFETY: the state keeps the returned map alive.
        unsafe { (self.api.xkb_state_get_keymap)(self.state) }
    }

    pub(super) fn serialize(&self) -> Option<String> {
        // SAFETY: libxkbcommon returns an owned C string allocated with malloc.
        unsafe {
            let ptr = (self.api.xkb_keymap_get_as_string)(self.map(), 1);
            if ptr.is_null() {
                return None;
            }
            let text = CStr::from_ptr(ptr).to_str().ok().map(str::to_owned);
            libc::free(ptr.cast());
            text
        }
    }

    pub(super) fn modifier_mask(&self, name: &CStr) -> u32 {
        // SAFETY: both arguments live for the call. Unknown modifiers have index UINT_MAX.
        let index = unsafe { (self.api.xkb_keymap_mod_get_index)(self.map(), name.as_ptr()) };
        1u32.checked_shl(index).unwrap_or(0)
    }

    pub(super) fn vacant_name(&self, key: u32) -> Option<&str> {
        let code = key.checked_add(XKB_OFFSET)?;
        // SAFETY: names borrow the live map. Check all groups, including ones
        // with no symbol at the unshifted level.
        unsafe {
            if (self.api.xkb_keymap_num_layouts_for_key)(self.map(), code) != 0 {
                return None;
            }
            let name = (self.api.xkb_keymap_key_get_name)(self.map(), code);
            if name.is_null() {
                return None;
            }
            let name = CStr::from_ptr(name).to_str().ok()?;
            (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(name)
        }
    }

    pub fn symbol(&self, key: u32) -> Option<u32> {
        let code = key.checked_add(XKB_OFFSET)?;
        // SAFETY: xkbcommon returns NoSymbol for unmapped codes.
        let sym = unsafe { (self.api.xkb_state_key_get_one_sym)(self.state, code) };
        (sym != 0).then_some(sym)
    }

    pub fn text(&self, key: u32) -> Option<String> {
        let code = key.checked_add(XKB_OFFSET)?;
        let mut buffer = [0u8; 64];
        // SAFETY: the output buffer includes space for the terminating NUL.
        let n = unsafe {
            (self.api.xkb_state_key_get_utf8)(
                self.state,
                code,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if n <= 0 || n as usize >= buffer.len() {
            return None;
        }
        let text = std::str::from_utf8(&buffer[..n as usize]).ok()?;
        (!text.chars().any(char::is_control)).then(|| text.to_owned())
    }
}

impl Drop for Keymap {
    fn drop(&mut self) {
        // SAFETY: this is the only owner of the state reference.
        unsafe { (self.api.xkb_state_unref)(self.state) }
    }
}

#[cfg(test)]
pub(crate) const TEST_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "test" {
        minimum = 8; maximum = 255;
        <AC01> = 38; <RTRN> = 36; <LCTL> = 37;
        <I180> = 180; <I181> = 181; <I182> = 182;
    };
    xkb_types "test" { type "ONE_LEVEL" { modifiers = none; }; };
    xkb_compatibility "test" {};
    xkb_symbols "test" {
        key <AC01> { [ a ] };
        key <RTRN> { [ Return ] };
        key <LCTL> { [ Control_L ] };
        modifier_map Control { <LCTL> };
        key <I181> { [ F8 ] };
    };
};"#;
