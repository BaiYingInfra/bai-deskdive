//! Client bindings for the optional virtual pointer and keyboard globals.
#![allow(dead_code, unused_imports, clippy::all)]
use wayland_client;
use wayland_client::protocol::*;

macro_rules! bindings {
    ($module:ident, $file:literal) => {
        mod $module {
            use super::*;
            pub mod __interfaces {
                use wayland_client::protocol::__interfaces::*;
                wayland_scanner::generate_interfaces!($file);
            }
            use self::__interfaces::*;
            wayland_scanner::generate_client_code!($file);
        }
        pub use $module::*;
    };
}
bindings!(pointer, "./protocols/wlr-virtual-pointer-unstable-v1.xml");
bindings!(keyboard, "./protocols/virtual-keyboard-unstable-v1.xml");
