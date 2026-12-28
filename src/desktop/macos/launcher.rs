//! Resolve the user's application name once, before policy evaluation.
use super::{
    DesktopError,
    objc::{Id, Pool, class, msg},
};
use std::{
    ffi::{CStr, CString, c_char},
    path::PathBuf,
};

pub(crate) struct ResolvedLaunch {
    pub(crate) identity: String,
    pub(crate) path: PathBuf,
}

pub(super) async fn resolve_launch_target(
    target: &str,
    exact: bool,
) -> Result<ResolvedLaunch, DesktopError> {
    let name = CString::new(target)
        .map_err(|_| DesktopError::InvalidInput("Invalid application name".into()))?;
    tokio::task::spawn_blocking(move || resolve(&name, exact))
        .await
        .map_err(|e| DesktopError::Backend(e.to_string()))?
        .ok_or_else(|| DesktopError::Unavailable("Cannot resolve application bundle".into()))
}

fn resolve(requested: &CStr, exact: bool) -> Option<ResolvedLaunch> {
    let _pool = Pool::new();
    // Copy both strings before draining the worker's autorelease pool.
    unsafe {
        let string = |value: Id| {
            let ptr = msg!(value, c"UTF8String", *const c_char);
            if ptr.is_null() {
                return None;
            }
            Some(CStr::from_ptr(ptr).to_str().ok()?.to_owned())
        };
        let name = msg!(class(c"NSString"), c"stringWithUTF8String:", Id, *const c_char => requested.as_ptr());
        let workspace = msg!(class(c"NSWorkspace"), c"sharedWorkspace", Id);
        let url = msg!(workspace, c"URLForApplicationWithBundleIdentifier:", Id, Id => name);
        let path = if url.is_null() {
            if exact {
                return None;
            }
            msg!(workspace, c"fullPathForApplication:", Id, Id => name)
        } else {
            msg!(url, c"path", Id)
        };
        if path.is_null() {
            return None;
        }
        let path = msg!(path, c"stringByResolvingSymlinksInPath", Id);
        let bundle = msg!(class(c"NSBundle"), c"bundleWithPath:", Id, Id => path);
        let identity = string(msg!(bundle, c"bundleIdentifier", Id))?;
        if exact && !super::filter::bundle_id_matches(requested.to_str().ok()?, &identity) {
            return None;
        }
        let path = PathBuf::from(string(msg!(bundle, c"bundlePath", Id))?);
        if identity.trim().is_empty()
            || identity.contains(char::is_control)
            || !path.is_absolute()
            || !path.extension()?.eq_ignore_ascii_case("app")
            || !path.is_dir()
        {
            return None;
        }
        Some(ResolvedLaunch { identity, path })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{resolve_alias_app_id, resolve_launch_target};

    #[tokio::test]
    async fn terminal_name_and_bundle_id_pin_the_same_application() {
        let app = resolve_launch_target("Terminal").await.unwrap();
        let bundle = resolve_alias_app_id("com.apple.Terminal").await.unwrap();
        for invalid in ["Terminal", "com.apple.terminal", " com.apple.Terminal"] {
            assert!(resolve_alias_app_id(invalid).await.is_err());
        }
        assert_eq!(app.identity, "com.apple.Terminal");
        assert_eq!(app.identity, bundle.identity);
        assert_eq!(app.path, bundle.path);
        assert!(app.path.ends_with("Terminal.app"));
    }
}
