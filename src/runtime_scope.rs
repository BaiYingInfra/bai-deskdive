//! One desktop selection per process. Only transient state is display-specific.
use std::{io, path::PathBuf, sync::OnceLock};

use crate::private_fs;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RuntimeScope {
    #[default]
    Global,
    X11 {
        display: u16,
        screen: u16,
    },
}

impl RuntimeScope {
    /// Only server numbers with an unambiguous local transport may share the
    /// root claim. In particular, x11rb treats `unix:path` as a socket path.
    pub fn from_display(name: &str) -> Self {
        fn number(s: &str) -> Option<u16> {
            if !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok()
        }

        let Some(local) = name
            .strip_prefix(':')
            .or_else(|| name.strip_prefix("unix/:"))
        else {
            return Self::Global;
        };
        let (display, screen) = local.split_once('.').unwrap_or((local, "0"));
        match (number(display), number(screen)) {
            (Some(display), Some(screen)) => Self::X11 { display, screen },
            _ => Self::Global,
        }
    }

    /// Pin the Unix transport too. An unqualified `:N` can fall back to TCP.
    pub fn x11_display(self) -> Option<String> {
        match self {
            Self::Global => None,
            Self::X11 { display, screen } => Some(format!("unix/:{display}.{screen}")),
        }
    }

    pub fn current() -> Self {
        #[cfg(target_os = "linux")]
        return crate::session::runtime_scope();
        #[cfg(not(target_os = "linux"))]
        Self::Global
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimePaths {
    /// Account-wide run directory. Settings, credentials and memory stay in
    /// the shared configuration directory above it.
    pub root: PathBuf,
    pub scoped: PathBuf,
    pub endpoint: PathBuf,
}

impl RuntimePaths {
    /// Call after selecting the session and before logging or starting workers.
    /// A redirected HOME must not create a second ownership domain.
    pub fn resolve() -> io::Result<&'static Self> {
        static PATHS: OnceLock<io::Result<RuntimePaths>> = OnceLock::new();
        PATHS
            .get_or_init(|| {
                let home = private_fs::account_home()?;
                let root = home.join(".config").join("deskdive").join("run");
                Ok(Self::for_root(root, RuntimeScope::current()))
            })
            .as_ref()
            .map_err(|error| error.kind().into())
    }

    /// Resolve without creating anything. All screens of one server share
    /// its input devices, runtime lock, log directory and listener.
    pub fn for_root(root: PathBuf, scope: RuntimeScope) -> Self {
        let scoped = match scope {
            RuntimeScope::Global => root.clone(),
            RuntimeScope::X11 { display, .. } => root.join(format!("x11-{display}")),
        };
        #[cfg(unix)]
        let endpoint = crate::daemon::ipc::resolve_endpoint(scoped.join("deskdive.sock"));
        #[cfg(windows)]
        let endpoint = crate::daemon::default_ipc_endpoint();
        Self {
            root,
            scoped,
            endpoint,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_once_under_the_account_home() {
        let paths = RuntimePaths::resolve().unwrap();
        assert!(std::ptr::eq(paths, RuntimePaths::resolve().unwrap()));
        assert_eq!(
            paths.root,
            private_fs::account_home()
                .unwrap()
                .join(".config/deskdive/run")
        );
    }

    #[test]
    fn display_components_are_unsigned_decimal_u16() {
        for name in [
            ":", ":.0", ":1.", ":+1", ":1.-0", ":1.+2", ":1.2.3", ":65536", ":1.65536", ":1 ",
            " :1",
        ] {
            assert_eq!(
                RuntimeScope::from_display(name),
                RuntimeScope::Global,
                "{name}"
            );
        }
        assert_eq!(
            RuntimeScope::from_display("unix/:065535.00001")
                .x11_display()
                .as_deref(),
            Some("unix/:65535.1")
        );
    }
}
