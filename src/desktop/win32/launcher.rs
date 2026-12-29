//! Resolve a literal application and let the Windows shell report launch status.
use std::{
    env,
    ffi::{OsStr, c_void},
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    time::Duration,
};

use tokio::sync::{OnceCell, Semaphore};
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{E_ABORT, E_UNEXPECTED, ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED},
        Storage::EnhancedStorage::PKEY_AppUserModel_ID,
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        UI::Shell::{
            BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2,
            KF_FLAG_DEFAULT, SHGetKnownFolderItem, SIGDN_NORMALDISPLAY,
        },
    },
    core::{Interface, PWSTR},
};
use windows_sys::Win32::UI::{
    Shell::{ASSOCF_IS_PROTOCOL, ASSOCF_NOTRUNCATE, ASSOCSTR_EXECUTABLE, AssocQueryStringW},
    WindowsAndMessaging::SW_SHOWNORMAL,
};

use super::{
    DesktopError,
    win32_plan::{
        AppTarget, StartApp, app_target, resolve_executable, resolve_start_app, shell_worker,
        start_path, web_url,
    },
};
use crate::{
    control::{ControlError, DispatchDisposition, Evidence, ResultMsg},
    desktop::Receipt,
};

pub(crate) struct Launcher {
    search: Vec<PathBuf>,
    apps: OnceCell<Vec<StartApp>>,
}

#[derive(Clone)]
enum Destination {
    File(PathBuf),
    Start(String),
    Url(String),
}

pub(crate) struct ResolvedLaunch {
    pub(crate) identity: String,
    destination: Destination,
}

impl ResolvedLaunch {
    fn file(canonical: PathBuf) -> Result<Self, DesktopError> {
        let invalid = || DesktopError::InvalidInput("Invalid application path".into());
        let path = canonical.to_str().ok_or_else(invalid)?;
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        let AppTarget::Executable(path) = app_target(path)? else {
            return Err(invalid());
        };
        let identity = Path::new(path)
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(invalid)?;
        Ok(Self {
            identity: identity.to_owned(),
            destination: Destination::File(path.into()),
        })
    }

    pub(crate) fn registered_id(&self) -> Option<&str> {
        matches!(self.destination, Destination::Start(_)).then_some(&self.identity)
    }
}

pub(super) async fn dispatch_url(
    url: &str,
    cancel: CancellationToken,
) -> Result<DispatchDisposition, DesktopError> {
    let url = web_url(url)?;
    shell_worker(cancel, move |ready| {
        shell_execute(Destination::Url(url), ready)
    })
    .await
}

// Query the scheme association, never the page title, URL or shared window
// class. A shell handoff to a running browser need not return a process.
fn protocol_handler(scheme: &str) -> Option<String> {
    let _apartment = Apartment::enter().ok()?;
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    let status = unsafe {
        AssocQueryStringW(
            ASSOCF_IS_PROTOCOL | ASSOCF_NOTRUNCATE,
            ASSOCSTR_EXECUTABLE,
            wide(scheme).as_ptr(),
            null(),
            path.as_mut_ptr(),
            &mut len,
        )
    };
    if status != 0 {
        return None;
    }
    let path = path.get(..len as usize)?.strip_suffix(&[0])?;
    String::from_utf16(path).ok()
}

impl Launcher {
    /// Called only after the single URL dispatch. The owner's existing
    /// foreground check pins a unique HWND, requests activation at most
    /// once and verifies the same ID on a fresh, clean observation.
    pub(crate) async fn reconcile_open_url<F>(
        url: &str,
        receipt: Receipt,
        cancel: CancellationToken,
        foreground: impl FnOnce(String) -> F,
    ) -> ResultMsg
    where
        F: Future<Output = Result<Evidence, ControlError>>,
    {
        let handler = async {
            let url = url::Url::parse(&web_url(url).ok()?).ok()?;
            let scheme = url.scheme().to_owned();
            tokio::task::spawn_blocking(move || protocol_handler(&scheme))
                .await
                .ok()?
        };
        let handler = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            result = tokio::time::timeout(Duration::from_secs(1), handler) => result.ok().flatten(),
        };
        super::win32_plan::reconcile_url_handler(handler, receipt, foreground).await
    }

    pub(super) fn discover() -> Self {
        let search = env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
        Self {
            search,
            apps: OnceCell::new(),
        }
    }

    pub(crate) async fn resolve(&self, target: &str) -> Result<ResolvedLaunch, DesktopError> {
        let request = app_target(target)?;
        let file = resolve_executable(request, &self.search, app_path).await?;
        // A bare Copilot request can also name a packaged app or Edge
        // shortcut even when a standalone executable is installed.
        let start = if let AppTarget::Name(name) = request
            && (file.is_none() || name.eq_ignore_ascii_case("copilot"))
        {
            let apps = self.apps.get_or_try_init(start_apps).await?;
            resolve_start_app(name, apps)?
        } else {
            None
        };
        match (file, start) {
            (Some(path), None) => ResolvedLaunch::file(path),
            (None, Some(id)) => Ok(ResolvedLaunch {
                identity: id.to_owned(),
                destination: Destination::Start(start_path(id)),
            }),
            (None, None) => Err(DesktopError::Unavailable(format!(
                "Cannot resolve application {target:?}"
            ))),
            (Some(_), Some(_)) => Err(DesktopError::InvalidInput(
                "Ambiguous Copilot application. Specify an executable path or AppID.".into(),
            )),
        }
    }

    pub(crate) async fn dispatch(
        resolved: &ResolvedLaunch,
        cancel: CancellationToken,
    ) -> Result<DispatchDisposition, DesktopError> {
        let destination = resolved.destination.clone();
        shell_worker(cancel, move |ready| shell_execute(destination, ready)).await
    }

    pub(super) async fn launch(&self, target: &str) -> Result<(), DesktopError> {
        let resolved = self.resolve(target).await?;
        match Self::dispatch(&resolved, CancellationToken::new()).await? {
            DispatchDisposition::Dispatched => Ok(()),
            _ => Err(DesktopError::Backend(
                "Windows application launch uncertain".into(),
            )),
        }
    }
}

pub(crate) struct Apartment;

impl Apartment {
    pub(crate) fn enter() -> windows::core::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

async fn start_apps() -> Result<Vec<StartApp>, DesktopError> {
    // A shell extension can outlive the caller. Keep the permit on the STA
    // until it exits, even if the launch is cancelled or discovery times out.
    static DISCOVERY: Semaphore = Semaphore::const_new(1);
    let permit = DISCOVERY.try_acquire().map_err(|_| {
        DesktopError::Unavailable("Windows app discovery already in progress".into())
    })?;
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        enumerate_apps(&cancel)
    });
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .map_err(|_| DesktopError::Unavailable("Windows app discovery timed out".into()))?
        .map_err(|error| DesktopError::Backend(error.to_string()))?
        .map_err(|error| DesktopError::Unavailable(format!("Windows AppsFolder: {error}")))
}

fn enumerate_apps(cancel: &CancellationToken) -> windows::core::Result<Vec<StartApp>> {
    let _apartment = Apartment::enter()?;
    let folder: IShellItem =
        unsafe { SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)? };
    let items: IEnumShellItems = unsafe { folder.BindToHandler(None, &BHID_EnumItems)? };
    let mut apps = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Err(E_ABORT.into());
        }
        let mut next = [None];
        unsafe { items.Next(&mut next, None)? };
        let [Some(item)] = next else { return Ok(apps) };
        let item: IShellItem2 = item.cast()?;
        if let Some(app) = unsafe {
            app_entry(item.GetString(&PKEY_AppUserModel_ID), || {
                item.GetDisplayName(SIGDN_NORMALDISPLAY)
            })?
        } {
            apps.push(app);
        }
    }
}

// Both shell calls transfer NUL-terminated CoTaskMem strings on success.
pub(super) unsafe fn app_entry(
    id: windows::core::Result<PWSTR>,
    display_name: impl FnOnce() -> windows::core::Result<PWSTR>,
) -> windows::core::Result<Option<StartApp>> {
    // Only a missing AppID makes a virtual item safe to skip. Losing a
    // registered app could turn an ambiguous request into a cached match.
    if let Err(error) = &id
        && (error.code() == ERROR_NOT_FOUND.to_hresult()
            || error.code() == ERROR_NOT_SUPPORTED.to_hresult())
    {
        return Ok(None);
    }
    let Some(id) = (unsafe { take_string(id?)? }) else {
        return Ok(None);
    };
    let name = unsafe { take_string(display_name()?)? }.ok_or(E_UNEXPECTED)?;
    Ok(Some(StartApp { name, id }))
}

unsafe fn take_string(value: PWSTR) -> windows::core::Result<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    let result = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.as_ptr().cast())) };
    let result = result?;
    Ok((!result.is_empty()).then_some(result))
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn app_path(exe: &str) -> Option<PathBuf> {
    const HKCU: isize = -2147483647;
    const HKLM: isize = -2147483646;
    // RegGetValue expands REG_EXPAND_SZ unless RRF_NOEXPAND is set.
    const STRINGS: u32 = 0x02 | 0x04;
    let key = wide(format!(
        r"Software\Microsoft\Windows\CurrentVersion\App Paths\{exe}"
    ));
    let mut value = vec![0u16; 32768];
    for hive in [HKCU, HKLM] {
        let mut bytes = (value.len() * size_of::<u16>()) as u32;
        let result = unsafe {
            RegGetValueW(
                hive as *mut _,
                key.as_ptr(),
                null(),
                STRINGS,
                null_mut(),
                value.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if result == 0
            && let Ok(raw) = String::from_utf16(&value[..bytes as usize / 2])
            && let Ok(AppTarget::Executable(path)) = app_target(raw.trim_end_matches('\0'))
            && Path::new(path).is_file()
        {
            return Some(path.into());
        }
    }
    None
}

fn shell_execute(destination: Destination, ready: &dyn Fn() -> bool) -> io::Result<()> {
    const SEE_MASK_NOASYNC: u32 = 0x100;
    const SEE_MASK_FLAG_NO_UI: u32 = 0x400;
    const SEE_MASK_INVOKEIDLIST: u32 = 0x0c;
    let _apartment = Apartment::enter().map_err(|error| io::Error::other(error.to_string()))?;
    let mut info = ShellExecuteInfo {
        size: size_of::<ShellExecuteInfo>() as u32,
        mask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        show: SW_SHOWNORMAL,
        ..Default::default()
    };
    let name = match destination {
        Destination::File(path) => wide(path),
        Destination::Url(url) => wide(url),
        Destination::Start(id) => {
            let name = wide(id);
            info.mask |= SEE_MASK_INVOKEIDLIST;
            let mut item = null_mut();
            let result =
                unsafe { SHParseDisplayName(name.as_ptr(), null_mut(), &mut item, 0, null_mut()) };
            if result < 0 || item.is_null() {
                return Err(io::Error::other(format!("SHParseDisplayName: {result:#x}")));
            }
            info.item = item;
            name
        }
    };
    if info.item.is_null() {
        info.file = name.as_ptr();
    }
    // The shell can reuse a running process. Success confirms dispatch only.
    let result = if !ready() {
        Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
    } else if unsafe { ShellExecuteExW(&mut info) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    unsafe { CoTaskMemFree(Some(info.item)) };
    result
}

// shellapi.h SHELLEXECUTEINFOW. The shell and registry bindings are not
// part of this crate's windows-sys feature set.
#[repr(C)]
#[cfg_attr(target_arch = "x86", repr(packed(1)))]
#[derive(Default)]
struct ShellExecuteInfo {
    size: u32,
    mask: u32,
    owner: *mut c_void,
    verb: *const u16,
    file: *const u16,
    parameters: *const u16,
    directory: *const u16,
    show: i32,
    instance: *mut c_void,
    item: *mut c_void,
    class: *const u16,
    class_key: *mut c_void,
    hot_key: u32,
    icon: *mut c_void,
    process: *mut c_void,
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
    fn SHParseDisplayName(
        name: *const u16,
        context: *mut c_void,
        item: *mut *mut c_void,
        mask: u32,
        attrs: *mut u32,
    ) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        hive: *mut c_void,
        key: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut c_void,
        bytes: *mut u32,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_url_reconciliation_preserves_the_dispatch_receipt() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let now = tokio::time::Instant::now();
        let receipt = Receipt {
            observation_id: 1,
            started_at: now,
            completed_at: now,
        };
        let result =
            Launcher::reconcile_open_url("https://example.org/", receipt, cancel, |_| async {
                panic!("cancelled foreground check")
            })
            .await;
        assert!(
            matches!(result, ResultMsg::AppliedUnverified { receipt: original, .. } if original == receipt)
        );
    }

    #[tokio::test]
    async fn resolution_pins_executable_or_registered_id_before_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("msedge.exe");
        std::fs::write(&file, []).unwrap();
        let launcher = Launcher {
            search: vec![dir.path().to_owned()],
            apps: OnceCell::new_with(Some(vec![StartApp {
                name: "My Console".into(),
                id: "Contoso.Terminal!App".into(),
            }])),
        };
        let browser = launcher.resolve("Microsoft Edge").await.unwrap();
        assert_eq!(browser.identity, "msedge.exe");
        assert_eq!(browser.registered_id(), None);
        assert!(
            matches!(browser.destination, Destination::File(path) if path.canonicalize().unwrap() == file.canonicalize().unwrap())
        );
        let console = launcher.resolve("My Console").await.unwrap();
        assert_eq!(console.identity, "Contoso.Terminal!App");
        assert_eq!(console.registered_id(), Some("Contoso.Terminal!App"));
        assert!(
            matches!(console.destination, Destination::Start(id) if id == start_path(&console.identity))
        );
    }

    #[tokio::test]
    async fn bare_copilot_requires_start_app_discovery_even_with_a_path_match() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Copilot.exe"), []).unwrap();
        let launcher = Launcher {
            search: vec![dir.path().to_owned()],
            apps: OnceCell::new_with(Some(vec![StartApp {
                name: "Microsoft Copilot".into(),
                id: "Copilot!App".into(),
            }])),
        };
        assert!(matches!(
            launcher.launch("Copilot").await,
            Err(DesktopError::InvalidInput(reason)) if reason.contains("Ambiguous Copilot")
        ));
    }

    #[test]
    fn shell_reports_failed_activation_for_a_missing_executable() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("Missing Application.exe");
        let error = shell_execute(Destination::File(missing), &|| true).unwrap_err();
        assert!(error.raw_os_error().is_some(), "{error}");
    }
}
