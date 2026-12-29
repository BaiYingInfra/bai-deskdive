//! Private files shared by local stores. Check the opened handle before any I/O.
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

#[cfg(windows)]
mod windows;

#[cfg(unix)]
fn account_home_dir() -> io::Result<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
    };

    // SAFETY: geteuid and sysconf take no pointers. The size hint may be -1.
    let (uid, hint) = unsafe { (libc::geteuid(), libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX)) };
    const MAX_SIZE: usize = 1024 * 1024;
    let mut buf = vec![0; usize::try_from(hint).unwrap_or(1024).clamp(1024, MAX_SIZE)];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        // SAFETY: entry and buf remain live until the home directory is copied.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && buf.len() < MAX_SIZE {
            buf.resize((buf.len() * 2).min(MAX_SIZE), 0);
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        if result.is_null() {
            return Err(io::ErrorKind::NotFound.into());
        }
        // SAFETY: a non-null result on success points to the initialized entry.
        let dir = unsafe { (*result).pw_dir };
        if dir.is_null() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: pw_dir is NUL-terminated in buf and may contain non-UTF-8 bytes.
        let bytes = unsafe { CStr::from_ptr(dir) }.to_bytes();
        return Ok(PathBuf::from(OsStr::from_bytes(bytes)));
    }
}

pub(crate) fn account_home() -> io::Result<PathBuf> {
    #[cfg(unix)]
    let home = account_home_dir()?;
    #[cfg(windows)]
    let home = windows::account_home_dir()?;
    if !home.is_absolute() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(home)
}

pub(crate) fn reject_link(path: &Path) -> io::Result<Option<fs::Metadata>> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    #[cfg(windows)]
    if meta.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if meta.is_symlink() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(Some(meta))
}

#[cfg(unix)]
fn require_owner(meta: &fs::Metadata) -> io::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Create missing directories and restrict the app-owned leaf directory.
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    reject_link(path)?;
    #[cfg(unix)]
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = dir.metadata()?;
        require_owner(&meta)?;
        if meta.mode() & 0o777 != 0o700 {
            dir.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(windows)]
    windows::create_private_dir(path)
}

/// Exclusively create a new file. Never truncate an existing destination.
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    #[cfg(windows)]
    let file = windows::create_private(path)?;
    verify_private(&file, true)?;
    Ok(file)
}

pub(crate) fn verify_private(file: &File, require_single_link: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        let meta = file.metadata()?;
        require_owner(&meta)?;
        if !meta.is_file()
            || meta.mode() & 0o777 != 0o600
            || (require_single_link && meta.nlink() != 1)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
    #[cfg(windows)]
    windows::verify_private(file, require_single_link)
}

pub(crate) fn open_private(path: &Path) -> io::Result<File> {
    open(path, false)
}

/// Read an ordinary user-owned file without requiring or changing private permissions.
pub(crate) fn open_owned(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        reject_link(parent)?;
    }
    let file = open_no_follow(path, false)?;
    #[cfg(unix)]
    {
        let meta = file.metadata()?;
        require_owner(&meta)?;
        if !meta.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    #[cfg(windows)]
    windows::verify_owned(&file)?;
    Ok(file)
}

pub(crate) fn append_private(path: &Path) -> io::Result<File> {
    open(path, true)
}

pub(crate) fn open_private_upgrading(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    match reject_link(path)? {
        Some(meta) if !meta.is_file() => return Err(io::ErrorKind::InvalidData.into()),
        Some(_) => windows::upgrade_file(path)?,
        None => {}
    }
    open_private(path)
}

pub(crate) fn append_private_upgrading(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    match reject_link(path)? {
        Some(meta) if !meta.is_file() => return Err(io::ErrorKind::InvalidData.into()),
        Some(_) => windows::upgrade_file(path)?,
        None => {}
    }
    append_private(path)
}

fn open(path: &Path, append: bool) -> io::Result<File> {
    let file = open_no_follow(path, append)?;
    verify_private(&file, true)?;
    Ok(file)
}

fn open_no_follow(path: &Path, append: bool) -> io::Result<File> {
    match reject_link(path)? {
        Some(meta) if !meta.is_file() => return Err(io::ErrorKind::InvalidData.into()),
        // Reopen in append mode even if we won a race to create the daily file.
        None if append => match create_private(path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        },
        _ => {}
    }
    let mut options = File::options();
    options.read(true).append(append);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn account_home_is_absolute() -> io::Result<()> {
        assert!(account_home()?.is_absolute());
        Ok(())
    }

    #[test]
    fn owned_file_reads_stay_on_the_verified_handle() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("config");
        create_private(&path)?.write_all(b"original")?;
        let file = open_owned(&path)?;
        fs::rename(&path, root.path().join("previous"))?;
        fs::write(&path, b"replacement")?;
        assert_eq!(io::read_to_string(file)?, "original");
        Ok(())
    }

    #[test]
    fn private_creation_is_exclusive_and_append_never_overwrites() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("store").join("ledger");
        create_private_dir(&dir)?;
        create_private_dir(&dir)?;
        let path = dir.join("daily");
        assert!(reject_link(&path)?.is_none());
        assert_eq!(
            open_private(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        append_private(&path)?.write_all(b"one")?;
        assert_eq!(
            create_private(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let mut file = append_private(&path)?;
        file.rewind()?;
        file.write_all(b"two")?;
        assert_eq!(fs::read(&path)?, b"onetwo");
        verify_private(&open_private(&path)?, true)?;
        #[cfg(unix)]
        {
            assert_eq!(dir.metadata()?.mode() & 0o777, 0o700);
            assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
        }
        Ok(())
    }

    #[test]
    fn single_link_policy_checks_the_open_handle() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("memory");
        let file = create_private(&path)?;
        fs::hard_link(&path, root.path().join("alias"))?;
        verify_private(&file, false)?;
        assert_eq!(
            verify_private(&file, true).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(open_private(&path).is_err());
        assert!(append_private(&path).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_non_files_and_changed_permissions() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        assert!(verify_private(&File::open(root.path())?, false).is_err());
        let path = root.path().join("data");
        let file = create_private(&path)?;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        assert_eq!(
            verify_private(&file, false).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(open_private(&path).is_err());
        assert!(append_private(&path).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_directory_file_and_dangling_symlinks() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let link = root.path().join("link");
        symlink(root.path(), &link)?;
        assert!(create_private_dir(&link).is_err());
        fs::remove_file(&link)?;
        let target = root.path().join("target");
        symlink(&target, &link)?;
        assert!(create_private(&link).is_err());
        assert!(append_private(&link).is_err());
        assert!(!target.exists());
        create_private(&target)?.write_all(b"original")?;
        assert_eq!(
            reject_link(&link).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(open_private(&link).is_err());
        assert!(append_private(&link).is_err());
        assert_eq!(fs::read(target)?, b"original");
        Ok(())
    }

    #[test]
    fn upgrading_refuses_directories_with_invalid_data() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        assert_eq!(
            open_private_upgrading(root.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            append_private_upgrading(root.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        Ok(())
    }
}
