use std::fs::{File, OpenOptions, TryLockError};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::{
    private_fs,
    runtime_scope::{RuntimePaths, RuntimeScope},
};

/// Errors produced when acquiring a process-level desktop actuation claim.
#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    #[error("Another acting DeskDive process already holds {0}")]
    Busy(PathBuf),
    #[error("Failed to acquire desktop claim at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Fields drop in declaration order. Release the server before the root.
#[derive(Debug)]
pub struct DesktopClaim {
    _server: Option<File>,
    _root: File,
    path: PathBuf,
}

impl DesktopClaim {
    /// Acquire for the current desktop under an unscoped run directory.
    pub fn try_acquire(root: &Path) -> Result<Self, ClaimError> {
        Self::try_acquire_paths(&RuntimePaths::for_root(
            root.to_owned(),
            RuntimeScope::current(),
        ))
    }

    /// Global owners exclude every server. Local X11 owners share only the
    /// account lock, then contend on the server regardless of screen number.
    ///
    /// Never unlink either file. Dropping a failed acquisition also releases
    /// its shared lock without changing the inode seen by other contenders.
    pub fn try_acquire_paths(paths: &RuntimePaths) -> Result<Self, ClaimError> {
        let local = paths.scoped != paths.root;
        let root = lock(&paths.root, local)?;
        let server = local.then(|| lock(&paths.scoped, false)).transpose()?;
        Ok(Self {
            _server: server,
            _root: root,
            path: paths.scoped.join("runtime.lock"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn lock(dir: &Path, shared: bool) -> Result<File, ClaimError> {
    private_fs::create_private_dir(dir).map_err(|source| ClaimError::Io {
        path: dir.to_owned(),
        source,
    })?;
    let path = dir.join("runtime.lock");
    let io_error = |source| ClaimError::Io {
        path: path.clone(),
        source,
    };
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    // Older versions created the root lock with the process umask. Reopen
    // that same file rather than requiring a migration or replacing it.
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    #[cfg(windows)]
    private_fs::reject_link(&path).map_err(io_error)?;
    let file = options.open(&path).map_err(io_error)?;
    let result = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    match result {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(ClaimError::Busy(path)),
        Err(TryLockError::Error(source)) => Err(io_error(source)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_second_lock_releases_the_root_and_preserves_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("run");
        let paths = RuntimePaths::for_root(root.clone(), RuntimeScope::from_display(":7.1"));
        let server = lock(&paths.scoped, false).unwrap();
        assert!(matches!(
            DesktopClaim::try_acquire_paths(&paths),
            Err(ClaimError::Busy(path)) if path == paths.scoped.join("runtime.lock")
        ));
        let global = lock(&root, false).unwrap();
        drop((global, server));
        let claim = DesktopClaim::try_acquire_paths(&paths).unwrap();
        assert_eq!(claim.path(), paths.scoped.join("runtime.lock"));
        drop(claim);
        assert!(root.join("runtime.lock").exists());
        assert!(paths.scoped.join("runtime.lock").exists());
    }
}
