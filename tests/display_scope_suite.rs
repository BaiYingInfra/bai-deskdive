#![cfg(target_os = "linux")]

use std::{fs, os::unix::fs::MetadataExt, path::Path, process::Command};

use deskdive::{
    control::{ClaimError, DesktopClaim},
    runtime_scope::{RuntimePaths, RuntimeScope},
    session,
};

fn paths(root: &Path, display: &str) -> RuntimePaths {
    RuntimePaths::for_root(root.to_owned(), RuntimeScope::from_display(display))
}

#[test]
fn screen_is_pinned_but_only_the_server_scopes_runtime_state() {
    let root = Path::new("/account/.config/deskdive/run");
    for (name, display, screen) in [
        (":91", 91, 0),
        (":91.0", 91, 0),
        (":91.1", 91, 1),
        ("unix/:91", 91, 0),
        ("unix/:091.01", 91, 1),
        (":092", 92, 0),
    ] {
        let scope = RuntimeScope::from_display(name);
        assert_eq!(scope, RuntimeScope::X11 { display, screen });
        assert_eq!(
            scope.x11_display().unwrap(),
            format!("unix/:{display}.{screen}")
        );
        let paths = paths(root, name);
        assert_eq!(paths.root, root);
        assert_eq!(paths.scoped, root.join(format!("x11-{display}")));
        assert_eq!(paths.endpoint, paths.scoped.join("deskdive.sock"));
    }
}

#[test]
fn remote_or_ambiguous_addresses_never_create_a_server_namespace() {
    let root = Path::new("/account/.config/deskdive/run");
    for name in [
        "",
        "localhost:91",
        "host:91.0",
        "tcp/:91",
        "unix/host:91",
        "unix:91",
        "unix:/socket",
        "::91",
        ":91.0.0",
        ":91.",
        ":-91",
        ":91+1,2",
        ":65536",
    ] {
        assert_eq!(
            RuntimeScope::from_display(name),
            RuntimeScope::Global,
            "{name}"
        );
        let paths = paths(root, name);
        assert_eq!(paths.scoped, root);
        assert_eq!(paths.endpoint, root.join("deskdive.sock"));
    }
}

#[test]
fn separate_servers_coexist_but_same_server_and_global_owners_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("run");
    let global = paths(&root, "host:91");
    let first = paths(&root, ":91.1");
    let second = paths(&root, ":092");
    let claim = DesktopClaim::try_acquire_paths;
    let a = claim(&first).unwrap();
    let b = claim(&second).unwrap();
    let root_lock = root.join("runtime.lock");
    let inode = |path: &Path| fs::metadata(path).unwrap().ino();
    let files = [root_lock.as_path(), a.path(), b.path()].map(|p| (p.to_owned(), inode(p)));
    for alias in [":91", ":91.0", ":91.1", "unix/:91", ":091.2"] {
        assert!(matches!(claim(&paths(&root, alias)), Err(ClaimError::Busy(p)) if p == a.path()));
    }
    assert!(matches!(claim(&global), Err(ClaimError::Busy(p)) if p == root_lock));
    drop(a);
    assert!(matches!(claim(&global), Err(ClaimError::Busy(p)) if p == root_lock));
    drop(b);
    let exclusive = claim(&global).unwrap();
    for contender in [&first, &second, &global] {
        assert!(matches!(claim(contender), Err(ClaimError::Busy(p)) if p == root_lock));
    }
    drop(exclusive);
    drop(claim(&first).unwrap());
    for (path, original) in files {
        assert_eq!(inode(&path), original);
    }
}

#[test]
fn process_selection_ignores_redirected_home_and_keeps_wayland_global() {
    const CASE: &str = "DESKDIVE_TEST_SCOPE";
    if let Ok(case) = std::env::var(CASE) {
        if case == "requested" {
            session::set_requested(session::Session::Wayland);
        }
        let scope = RuntimeScope::current();
        let paths = RuntimePaths::resolve().unwrap();
        let home = std::env::home_dir().unwrap();
        assert!(!paths.root.starts_with(&home));
        assert_eq!(session::x11_display(), Some("unix/:91.1"));
        assert_eq!(std::env::var("DISPLAY").unwrap(), ":091.01");
        // The parent owns :92 under this isolated root.
        let claim = DesktopClaim::try_acquire(&home.join("run"));
        if case == "local" {
            assert_eq!(
                scope,
                RuntimeScope::X11 {
                    display: 91,
                    screen: 1
                }
            );
            assert_eq!(paths.scoped, paths.root.join("x11-91"));
            assert_eq!(claim.unwrap().path(), home.join("run/x11-91/runtime.lock"));
        } else {
            assert_eq!(scope, RuntimeScope::Global);
            assert_eq!(paths.scoped, paths.root);
            assert!(
                matches!(claim, Err(ClaimError::Busy(p)) if p == home.join("run/runtime.lock"))
            );
        }
        return;
    }

    let home = tempfile::tempdir().unwrap();
    let _peer = DesktopClaim::try_acquire_paths(&paths(&home.path().join("run"), ":92")).unwrap();
    for (case, key, value) in [
        ("local", "XDG_SESSION_TYPE", "x11"),
        ("requested", "XDG_SESSION_TYPE", "x11"),
        ("wayland", "XDG_SESSION_TYPE", "wayland"),
        ("ambiguous", "WAYLAND_DISPLAY", "wayland-0"),
        ("override", "DESKDIVE_SESSION", "wl"),
        ("invalid", "DESKDIVE_SESSION", "typo"),
    ] {
        let status = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .env("TMPDIR", std::env::temp_dir())
            .env("HOME", home.path())
            .env("DISPLAY", ":091.01")
            .env("XDG_SESSION_TYPE", "x11")
            .env(CASE, case)
            .env(key, value)
            .args([
                "--exact",
                "process_selection_ignores_redirected_home_and_keeps_wayland_global",
                "--test-threads=1",
                "-q",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "{case}");
    }
    assert!(!home.path().join(".config").exists());
}
