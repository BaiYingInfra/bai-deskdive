//! Unix helper process group containment.
use std::{
    io::{self, PipeReader, PipeWriter},
    os::{
        fd::AsRawFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use super::{HelperError, TEARDOWN_GRACE};

pub(super) struct Process {
    child: Child,
    pub(super) eof_deadline: Option<Instant>,
}

pub(super) fn spawn(
    command: Command,
    stdin: PipeReader,
    stdout: PipeWriter,
) -> Result<Process, HelperError> {
    spawn_with_stderr(command, stdin, stdout, None)
}

pub(super) fn spawn_with_stderr(
    command: Command,
    stdin: PipeReader,
    stdout: PipeWriter,
    stderr: Option<PipeWriter>,
) -> Result<Process, HelperError> {
    spawn_contained(command, stdin, stdout, stderr, 3)
}

#[cfg(target_os = "linux")]
pub(super) fn spawn_with_fd3(
    mut command: Command,
    stdin: PipeReader,
    stdout: PipeWriter,
    remote: std::os::fd::OwnedFd,
) -> Result<Process, HelperError> {
    // Command installs stdio before pre_exec. Keep the source out of its way.
    let remote = if remote.as_raw_fd() < 3 {
        remote.try_clone().map_err(|_| HelperError::Io)?
    } else {
        remote
    };
    // SAFETY: only async-signal-safe operations on the child's descriptor table.
    unsafe {
        command.pre_exec(move || {
            let fd = remote.as_raw_fd();
            // dup2 clears CLOEXEC except when both descriptors are identical.
            let result = if fd == 3 {
                libc::fcntl(3, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, 3)
            };
            if result == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    spawn_contained(command, stdin, stdout, None, 4)
}

fn spawn_contained(
    mut command: Command,
    stdin: PipeReader,
    stdout: PipeWriter,
    stderr: Option<PipeWriter>,
    first: u32,
) -> Result<Process, HelperError> {
    command
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr.map_or_else(Stdio::null, Stdio::from));
    // Do not close Command's private exec-error pipe before exec. CLOEXEC also
    // handles descriptors opened by other threads between setup and fork.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    // SAFETY: only async-signal-safe operations on the forked child's fd table.
    unsafe {
        command.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            if libc::syscall(
                libc::SYS_close_range,
                first,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) == 0
            {
                return Ok(());
            }
            if limit < 0 {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            for fd in first as libc::c_long..limit {
                if libc::fcntl(fd as i32, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EBADF) {
                        return Err(err);
                    }
                }
            }
            Ok(())
        });
    }
    command
        .spawn()
        .map(|child| Process {
            child,
            eof_deadline: None,
        })
        .map_err(|_| HelperError::SpawnFailed)
}

pub(super) fn available(pipe: &PipeReader, exited: bool) -> io::Result<usize> {
    if exited {
        // A live writer after leader exit can only be a descendant. Do not
        // accept a reply from it, even if it has already started writing.
        let mut fd = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if fd.revents & libc::POLLHUP == 0 {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
    }
    let mut bytes: libc::c_int = 0;
    // SAFETY: the reader stays open and FIONREAD writes one int.
    if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut bytes) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes as usize)
}

impl Process {
    pub(super) fn exit_status(&self) -> io::Result<Option<ExitStatus>> {
        // Keep the group leader waitable until after the last killpg. Its PID
        // cannot be recycled for an unrelated group during the grace period.
        unsafe {
            let mut info = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                self.child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if info.si_pid() == 0 {
                return Ok(None);
            }
            // waitid reports the exit code or signal separately. Restore the
            // wait status layout without reaping the process group leader.
            let status = info.si_status();
            Ok(Some(ExitStatus::from_raw(
                if info.si_code == libc::CLD_EXITED {
                    status << 8
                } else {
                    status
                },
            )))
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let group = self.child.id() as libc::pid_t;
        // This runs on the supervisor thread, including after leader exit.
        if let Some(deadline) = self.eof_deadline {
            // Let the agent consume its final protocol reply and stdin EOF.
            while Instant::now() < deadline && matches!(self.exit_status(), Ok(None)) {
                thread::sleep(Duration::from_millis(2));
            }
        } else {
            unsafe { libc::killpg(group, libc::SIGTERM) };
            thread::sleep(TEARDOWN_GRACE);
        }
        unsafe { libc::killpg(group, libc::SIGKILL) };
        let _ = self.child.wait();
    }
}
