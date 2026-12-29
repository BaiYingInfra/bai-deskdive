//! Exercise early CLI dispatch and the real pipe protocol without a compositor.
use std::{
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Command, Stdio},
};

fn start(registry: &std::path::Path) -> (std::process::Child, UnixStream) {
    let (remote, peer) = UnixStream::pair().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_deskdive"));
    command
        .args(["--deskdive-pipewire-capture", "path=42"])
        .env_clear()
        .env("TMPDIR", std::env::temp_dir())
        // Exercise the actual runtime-unavailable reply on any build host.
        .env("GST_PLUGIN_SYSTEM_PATH_1_0", "")
        .env("GST_PLUGIN_PATH_1_0", "")
        .env("GST_REGISTRY_1_0", registry.join("registry.bin"))
        .env("GST_REGISTRY_UPDATE", "no")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only async-signal-safe fd operations before exec.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(remote.as_raw_fd(), 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    (command.spawn().unwrap(), peer)
}

#[test]
fn helper_binds_fd3_and_only_replies_to_bounded_requests() {
    let registry = tempfile::tempdir().unwrap();
    let (mut child, mut peer) = start(registry.path());
    let pid = child.id();
    let input = child.stdin.as_mut().unwrap();
    let output = child.stdout.as_mut().unwrap();
    input
        .write_all(&[0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0])
        .unwrap();
    let mut hello = [0; 8];
    output.read_exact(&mut hello).unwrap();
    assert_eq!(hello[..4], 4u32.to_be_bytes());
    assert_eq!(hello[4..], pid.to_be_bytes());
    let mut idle = libc::pollfd {
        fd: output.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one live descriptor, no concurrent reads.
    assert_eq!(unsafe { libc::poll(&mut idle, 1, 80) }, 0);
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        peer.read(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    input.write_all(&u32::MAX.to_be_bytes()).unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn missing_plugins_return_a_typed_reply_without_writing_to_the_remote() {
    let registry = tempfile::tempdir().unwrap();
    let (mut child, mut peer) = start(registry.path());
    let pid = child.id();
    let mut input = child.stdin.take().unwrap();
    for serial in [0u64, 1] {
        input.write_all(&8u32.to_be_bytes()).unwrap();
        input.write_all(&serial.to_be_bytes()).unwrap();
    }
    drop(input);
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    assert_eq!(result.stdout[..4], 4u32.to_be_bytes());
    assert_eq!(result.stdout[4..8], pid.to_be_bytes());
    assert_eq!(result.stdout[8..], [0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 1, 1]);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}
