//! Win32 visible-window enumeration and exact-HWND activation.

use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{FILETIME, HANDLE, HWND, LPARAM, POINT, RECT},
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow},
    },
    Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
        SECURITY_MAX_SID_SIZE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
    },
    System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    },
    UI::WindowsAndMessaging::{
        EnumWindows, GA_ROOT, GetAncestor, GetForegroundWindow, GetPropW, GetWindowRect,
        GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        SW_RESTORE, SetForegroundWindow, ShowWindowAsync, WindowFromPoint,
    },
};

use super::{DesktopError, PILL_PROPERTY, PhysicalPixels, rect, win32_plan, window_class};
use crate::control::{
    RefusalCode,
    policy::{ObservationAllowlist, WindowSurface},
};
use crate::desktop::{
    CheckResult, Rect, SurfaceEvidence, TargetBinding, VisibilityOutcome, VisibleWindow,
    WindowGeometry, WindowIdentity,
    focus::{FocusCandidate, executable_basename},
    preflight::check_integrity,
    viewport::ResolvedPoint,
};
use crate::desktop::{EntryReason, TextEntryEvidence, semantic::SemanticCoordinator};
use win32_plan::text::{Editor, Element, Host, TextTarget};

const FOREGROUND_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);
const FOREGROUND_SETTLE_POLL: Duration = Duration::from_millis(10);

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    hr == 0 && cloaked != 0
}

pub(crate) fn visible(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 && !is_window_cloaked(hwnd) }
}

/// Include untitled and tool windows. A failed enumeration cannot prove
/// that the display is clear.
pub(super) fn all_visible<F: FnMut(HWND) -> bool>(mut visit: F) -> bool {
    unsafe extern "system" fn collect<F: FnMut(HWND) -> bool>(hwnd: HWND, data: LPARAM) -> i32 {
        // EnumWindows calls synchronously on the enumerating thread.
        let visit = unsafe { &mut *(data as *mut F) };
        i32::from(!visible(hwnd) || visit(hwnd))
    }
    unsafe { EnumWindows(Some(collect::<F>), (&raw mut visit) as LPARAM) != 0 }
}

pub(super) fn password_manager_visible(source: Rect) -> bool {
    let Ok(_pixels) = PhysicalPixels::enter() else {
        return true;
    };
    !all_visible(|hwnd| {
        let bounds = outer_bounds(hwnd);
        if bounds.is_some_and(|b| b.width > 0 && b.height > 0 && b.overlap_area(source) == 0) {
            return true;
        }
        let Some(app) = process_id(hwnd)
            .and_then(open_process)
            .as_ref()
            .and_then(process_name)
        else {
            return true;
        };
        !VisibleWindow {
            app: &app,
            bounds,
            visible: true,
            minimized: false,
            cloaked: false,
        }
        .protects(source)
    })
}

pub(super) fn process_id(hwnd: HWND) -> Option<u32> {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    (thread != 0 && pid != 0).then_some(pid)
}

fn open_process(pid: u32) -> Option<OwnedHandle> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn process_name(process: &OwnedHandle) -> Option<String> {
    let mut buffer = vec![0u16; 1024];
    let mut len = buffer.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, buffer.as_mut_ptr(), &mut len)
    };
    if ok == 0 || len == 0 {
        return None;
    }
    let full_path = String::from_utf16(&buffer[..len as usize]).ok()?;
    executable_basename(&full_path)
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetApplicationUserModelId(process: HANDLE, length: *mut u32, id: *mut u16) -> i32;
}

/// Query the process that owns this HWND. An unpackaged process or a
/// shared host may have no usable AUMID, even with a matching title.
fn registered_app_id(id: &str) -> Option<String> {
    let hwnd = parse_hwnd_id(id)? as HWND;
    let pid = process_id(hwnd)?;
    let process = open_process(pid)?;
    const APPLICATION_USER_MODEL_ID_MAX_LENGTH: usize = 130;
    let mut buffer = [0u16; APPLICATION_USER_MODEL_ID_MAX_LENGTH + 1];
    let mut len = buffer.len() as u32;
    let status = unsafe {
        GetApplicationUserModelId(process.as_raw_handle(), &mut len, buffer.as_mut_ptr())
    };
    if status != 0 || process_id(hwnd) != Some(pid) {
        return None;
    }
    let value = buffer.get(..len as usize)?.strip_suffix(&[0])?;
    String::from_utf16(value).ok().filter(|id| !id.is_empty())
}

pub(crate) async fn registered_window(
    windows: Vec<FocusCandidate>,
    app_id: &str,
) -> Result<Option<String>, DesktopError> {
    let app_id = app_id.to_owned();
    tokio::task::spawn_blocking(move || {
        win32_plan::registered_launch_window(&windows, &app_id, registered_app_id)
    })
    .await
    .map_err(|error| DesktopError::Backend(error.to_string()))?
}

fn process_start(process: &OwnedHandle) -> Option<u64> {
    let mut start = FILETIME::default();
    let ok = unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut start,
            &mut FILETIME::default(),
            &mut FILETIME::default(),
            &mut FILETIME::default(),
        )
    };
    (ok != 0).then_some((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

fn integrity_level(process: HANDLE) -> Option<u32> {
    // The variable-length SID follows the aligned TOKEN_MANDATORY_LABEL.
    #[repr(C)]
    struct Label {
        header: TOKEN_MANDATORY_LABEL,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut label = Label {
        header: TOKEN_MANDATORY_LABEL::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut token = null_mut();
    unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let token = OwnedHandle::from_raw_handle(token);
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            (&raw mut label).cast(),
            size_of::<Label>() as u32,
            &mut 0,
        ) == 0
        {
            return None;
        }
        let sid = label.header.Label.Sid;
        if sid.is_null() || IsValidSid(sid) == 0 {
            return None;
        }
        let last = (*GetSidSubAuthorityCount(sid)).checked_sub(1)?;
        Some(*GetSidSubAuthority(sid, u32::from(last)))
    }
}

fn current_integrity() -> Option<u32> {
    integrity_level(unsafe { GetCurrentProcess() })
}

fn hit_windows((x, y): (i32, i32)) -> Option<(HWND, HWND, u32)> {
    let child = unsafe { WindowFromPoint(POINT { x, y }) };
    let root = unsafe { GetAncestor(child, GA_ROOT) };
    (!root.is_null()).then_some((child, root, process_id(child)?))
}

pub(super) fn hit(point: (i32, i32)) -> Option<WindowIdentity> {
    Some(WindowProcess::query(hit_windows(point)?.1)?.identity())
}

pub(crate) fn excluded_class(hwnd: HWND, apps: &[String]) -> bool {
    !apps.is_empty()
        && window_class(hwnd)
            .is_some_and(|class| crate::desktop::semantic::app_excluded(apps, || Some(class)))
}

// Retain one process handle for the creation time, image name and token.
// Observation may report incomplete metadata. Input requires all identity fields.
struct WindowProcess {
    hwnd: HWND,
    pid: u32,
    handle: Option<OwnedHandle>,
    start: Option<u64>,
}

impl WindowProcess {
    fn query(hwnd: HWND) -> Option<Self> {
        let pid = process_id(hwnd)?;
        let handle = open_process(pid);
        let start = handle.as_ref().and_then(process_start);
        Some(Self {
            hwnd,
            pid,
            handle,
            start,
        })
    }

    fn identity(&self) -> WindowIdentity {
        WindowIdentity {
            id: format!("{:p}", self.hwnd),
            app: self.handle.as_ref().and_then(process_name),
            process_id: Some(self.pid),
            lifetime: self.start.map(|start| start.to_string()),
        }
    }

    fn integrity(&self, current: Option<u32>) -> CheckResult {
        let (Some(process), Some(_)) = (&self.handle, self.start) else {
            return CheckResult::Unavailable;
        };
        let level = integrity_level(process.as_raw_handle());
        match process_id(self.hwnd) {
            None => CheckResult::Unavailable,
            Some(pid) if pid != self.pid => CheckResult::Changed,
            Some(_) => check_integrity(current, level),
        }
    }
}

pub(crate) fn foreground_identity() -> Option<(HWND, WindowIdentity)> {
    let hwnd = unsafe { GetForegroundWindow() };
    if !visible(hwnd) {
        return None;
    }
    Some((hwnd, WindowProcess::query(hwnd)?.identity()))
}

pub(super) fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    let mut buf = vec![0; len as usize + 1];
    let written = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..written as usize])
}

pub(super) fn outer_bounds(hwnd: HWND) -> Option<Rect> {
    let mut raw = RECT::default();
    (unsafe { GetWindowRect(hwnd, &mut raw) } != 0
        && raw.left <= raw.right
        && raw.top <= raw.bottom)
        .then(|| rect(raw))
}

fn visible_frame(hwnd: HWND) -> Option<Rect> {
    let mut raw = RECT::default();
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&raw mut raw).cast(),
            size_of::<RECT>() as u32,
        )
    };
    (hr == 0 && raw.left < raw.right && raw.top < raw.bottom).then(|| rect(raw))
}

pub(super) fn visible_frame_bounds(id: &str) -> Option<Rect> {
    visible_frame(parse_hwnd_id(id)? as HWND)
}

pub(in crate::desktop) fn visibility(
    id: &str,
    app: Option<&str>,
    policy: ObservationAllowlist<'_>,
) -> VisibilityOutcome {
    let Some(hwnd) = parse_hwnd_id(id).map(|id| id as HWND) else {
        return VisibilityOutcome::UnverifiedIdentity;
    };
    let Some(class) = window_class(hwnd) else {
        return VisibilityOutcome::UnverifiedIdentity;
    };
    policy.check(
        app,
        Some(&class),
        WindowSurface::from_window_class(app, Some(&class)),
    )
}

fn window_coverage(
    hwnd: HWND,
    source: Rect,
    policy: ObservationAllowlist<'_>,
) -> VisibilityOutcome {
    let Some(outer) = outer_bounds(hwnd) else {
        return VisibilityOutcome::UnverifiedIdentity;
    };
    // A disjoint outer rectangle needs neither a process handle nor a DWM probe.
    if source.overlap_area(outer) == 0 {
        return VisibilityOutcome::Allowed;
    }
    let Some(window) = WindowProcess::query(hwnd) else {
        return VisibilityOutcome::UnverifiedIdentity;
    };
    let geometry = WindowGeometry {
        outer_bounds: outer,
        visible_frame_bounds: visible_frame(hwnd),
    };
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let display = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
    let bounds = (!display.is_null() && unsafe { GetMonitorInfoW(display, &mut monitor) } != 0)
        .then(|| rect(monitor.rcMonitor));
    let Some(live_outer) = outer_bounds(hwnd) else {
        return VisibilityOutcome::UnverifiedIdentity;
    };
    let same_window = window.start.is_some() && process_id(hwnd) == Some(window.pid);
    let area = geometry.coverage_bounds(source, bounds, same_window, live_outer);
    let Some(area) = area else {
        return VisibilityOutcome::UnverifiedIdentity;
    };
    if source.overlap_area(area) == 0 {
        return VisibilityOutcome::Allowed;
    }
    let identity = window.identity();
    let excluded = &policy.0.excluded_apps;
    let outcome = if !excluded.is_empty() && !policy.0.has_allowlist() {
        match win32_plan::window_coverage(source, Some(area), excluded, || {
            if excluded_class(hwnd, excluded) {
                window_class(hwnd)
            } else {
                identity.app
            }
        }) {
            crate::desktop::AppCoverage::Covered => VisibilityOutcome::Allowed,
            crate::desktop::AppCoverage::Excluded => VisibilityOutcome::Excluded,
            crate::desktop::AppCoverage::Uncertain => VisibilityOutcome::UnverifiedIdentity,
        }
    } else {
        visibility(&identity.id, identity.app.as_deref(), policy)
    };
    if !same_window || process_id(hwnd) != Some(window.pid) {
        return VisibilityOutcome::UnverifiedIdentity;
    }
    outcome
}

pub(super) fn app_coverage(source: Rect, policy: ObservationAllowlist<'_>) -> VisibilityOutcome {
    let Ok(_pixels) = PhysicalPixels::enter() else {
        return VisibilityOutcome::UnverifiedIdentity;
    };
    let mut result = VisibilityOutcome::Allowed;
    let complete = all_visible(|hwnd| {
        let coverage = window_coverage(hwnd, source, policy);
        if coverage != VisibilityOutcome::Allowed {
            result = coverage;
        }
        coverage != VisibilityOutcome::Excluded
    });
    if !complete && result != VisibilityOutcome::Excluded {
        return VisibilityOutcome::IncompleteCoverage {
            platform: "Windows",
        };
    }
    result
}

// Text and activation need only HWND, PID, creation time and integrity.
fn check_window(hwnd: HWND, pin: &WindowIdentity) -> CheckResult {
    use CheckResult::{Changed, Unavailable};
    if hwnd.is_null() {
        return Unavailable;
    }
    let Some(expected) = parse_hwnd_id(&pin.id) else {
        return Unavailable;
    };
    if expected != hwnd as usize {
        return Changed;
    }
    let (Some(window), Some(pid), Some(start)) = (
        WindowProcess::query(hwnd),
        pin.process_id,
        pin.lifetime.as_deref().and_then(|s| s.parse::<u64>().ok()),
    ) else {
        return Unavailable;
    };
    if window.pid != pid || window.start.is_some_and(|t| t != start) {
        return Changed;
    }
    window.integrity(current_integrity())
}

pub(super) async fn admit_editor(
    semantics: Option<&SemanticCoordinator>,
    multiline: bool,
) -> (TextEntryEvidence, Result<Editor, RefusalCode>) {
    use RefusalCode::{PreflightUnavailable, ProtectedEntry, StaleTarget};
    use TextEntryEvidence::{Clear, Protected, Unavailable};
    let sample = tokio::task::spawn_blocking(|| {
        let (hwnd, window) = foreground_identity()?;
        let host = Host::identify(&window_class(hwnd)?, window.app.as_deref());
        let (child, native) = super::focused_editable(hwnd, true)?;
        Some((window, child, native, host))
    })
    .await;
    let Ok(Some((window, child, native, host))) = sample else {
        return (Unavailable, Err(PreflightUnavailable));
    };
    if native == TextTarget::Protected {
        return (Protected.sampled_in(Some(window)), Err(ProtectedEntry));
    }
    let uia = match semantics {
        Some(provider) => provider.focused_editor(None).await,
        None => Err(EntryReason::Unsupported),
    };
    let (entry, element) = match uia {
        Ok((sampled, true, _)) => {
            return (Protected.sampled_in(Some(sampled)), Err(ProtectedEntry));
        }
        Ok((sampled, false, element)) if sampled == window => {
            (Clear.sampled_in(Some(sampled)), element)
        }
        Ok(_) | Err(EntryReason::FocusChanged) => return (Unavailable, Err(StaleTarget)),
        Err(_) => (Unavailable, None),
    };
    let editor = Editor::admit(window, child, native, host, element, multiline);
    (entry, editor)
}

/// Finish the fresh protection and editor query before the short native preflight.
pub(super) async fn live_element(
    semantics: Option<&SemanticCoordinator>,
    editor: &Editor,
    session: &mut crate::desktop::semantic::uia::EditorSession,
) -> Result<Option<Element>, DesktopError> {
    let Some(provider) = semantics else {
        return Ok(None);
    };
    match provider.focused_editor(Some(session)).await {
        Ok((window, true, _)) => {
            TextEntryEvidence::Protected.sampled_in(Some(window));
            Err(DesktopError::Preflight(RefusalCode::ProtectedEntry))
        }
        Ok((window, false, element)) if window == editor.window => Ok(element),
        Ok(_) | Err(EntryReason::FocusChanged) => {
            Err(DesktopError::Preflight(RefusalCode::StaleTarget))
        }
        Err(_) if session.interrupted() => {
            Err(DesktopError::Preflight(RefusalCode::PreflightUnavailable))
        }
        // Native focus and integrity are still checked. Editor::check also
        // requires a fresh match for every previously observed runtime ID.
        Err(_) => Ok(None),
    }
}

pub(super) fn check_editor(
    editor: &mut Editor,
    window: &WindowIdentity,
    element: Option<&Element>,
) -> Result<(), DesktopError> {
    let hwnd = unsafe { GetForegroundWindow() };
    let Some((child, native)) = super::focused_editable(hwnd, false) else {
        return Err(DesktopError::Preflight(RefusalCode::PreflightUnavailable));
    };
    if native == TextTarget::Protected {
        return Err(DesktopError::Preflight(RefusalCode::ProtectedEntry));
    }
    if native == TextTarget::ReadOnly {
        return Err(DesktopError::Preflight(RefusalCode::InputUnavailable));
    }
    if parse_hwnd_id(&window.id) != Some(hwnd as usize)
        || (native != TextTarget::Unknown && native != editor.target)
    {
        return Err(DesktopError::Preflight(RefusalCode::StaleTarget));
    }
    editor
        .check(window, child, element)
        .map_err(DesktopError::Preflight)
}

pub(super) fn preflight_text_unit(target: &TargetBinding) -> CheckResult {
    let Some(pin) = &target.evidence.foreground else {
        return CheckResult::Unavailable;
    };
    let hwnd = unsafe { GetForegroundWindow() };
    let result = check_window(hwnd, pin);
    if unsafe { GetForegroundWindow() } != hwnd {
        return CheckResult::Changed;
    }
    result
}

/// Only sample the pinned foreground, its geometry and the intended hit.
/// No title, editable-control, UIA or current-cursor queries at the edge.
pub(super) fn preflight(target: &TargetBinding) -> CheckResult {
    use CheckResult::{Changed, Matched, Unavailable};
    if target
        .evidence
        .foreground
        .iter()
        .chain(&target.evidence.hit)
        .any(|pin| pin.process_id.is_none() || pin.lifetime.is_none())
    {
        return Unavailable;
    }
    let Ok(_pixels) = PhysicalPixels::enter() else {
        return Unavailable;
    };
    let hwnd = unsafe { GetForegroundWindow() };
    let Some(foreground) = WindowProcess::query(hwnd) else {
        return Unavailable;
    };
    let geometry = outer_bounds(hwnd).map(|outer_bounds| WindowGeometry {
        outer_bounds,
        visible_frame_bounds: visible_frame(hwnd),
    });
    let sampled = target.anchor.map(|anchor| ResolvedPoint {
        anchor,
        region: None,
    });
    let windows = target.anchor.and_then(hit_windows);
    let other_root = windows
        .filter(|&(_, root, _)| root != hwnd)
        .and_then(|(_, root, _)| WindowProcess::query(root));
    let identity = foreground.identity();
    let hit = windows.and_then(|(_, root, _)| {
        if root == hwnd {
            Some(identity.clone())
        } else {
            other_root.as_ref().map(WindowProcess::identity)
        }
    });
    let live = SurfaceEvidence {
        foreground: Some(identity),
        geometry,
        hit,
        ..target.evidence
    };
    let result = target.check(
        crate::surface::SurfaceKind::Native,
        None,
        &live,
        sampled.as_ref(),
    );
    if result != Matched {
        return result;
    }
    // Embedded content can have a different token from the pinned root.
    let child = if let Some((child, root, pid)) = windows
        && child != root
        && pid != other_root.as_ref().unwrap_or(&foreground).pid
    {
        let Some(owner) = WindowProcess::query(child) else {
            return Unavailable;
        };
        Some(owner)
    } else {
        None
    };
    let current = current_integrity();
    for window in std::iter::once(&foreground)
        .chain(&other_root)
        .chain(&child)
    {
        let result = window.integrity(current);
        if result != Matched {
            return result;
        }
    }
    if target.anchor.and_then(hit_windows) != windows || unsafe { GetForegroundWindow() } != hwnd {
        return Changed;
    }
    Matched
}

fn enumerate_visible_windows() -> Result<Vec<FocusCandidate>, DesktopError> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> i32 {
        unsafe {
            if IsWindowVisible(hwnd) == 0 || is_window_cloaked(hwnd) {
                return 1;
            }
            if !GetPropW(hwnd, PILL_PROPERTY).is_null() {
                return 1;
            }
            let title = window_title(hwnd);
            if title.is_empty() {
                return 1;
            }
            let app = process_id(hwnd)
                .and_then(open_process)
                .as_ref()
                .and_then(process_name);
            let class = window_class(hwnd);
            let out = &mut *(data as *mut Vec<FocusCandidate>);
            out.push(FocusCandidate {
                id: format!("{hwnd:p}"),
                title,
                app,
                class,
            });
        }
        1
    }

    win32_plan::enumerate_windows(|out| unsafe {
        EnumWindows(Some(collect), std::ptr::from_mut(out) as LPARAM)
    })
}

fn parse_hwnd_id(id: &str) -> Option<usize> {
    let trimmed = id.trim();
    let value = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        usize::from_str_radix(hex, 16).ok()?
    } else {
        trimmed.parse::<usize>().ok()?
    };
    (value != 0).then_some(value)
}

fn activate_hwnd(
    raw: usize,
    pin: &WindowIdentity,
    cancelled: &AtomicBool,
) -> Result<bool, DesktopError> {
    use crate::control::RefusalCode::{InputUnavailable, PreflightUnavailable, StaleTarget};
    let id = &pin.id;
    let hwnd = raw as HWND;
    let check = || {
        let result = check_window(hwnd, pin);
        if cancelled.load(Ordering::Acquire) {
            return Err(DesktopError::Cancelled);
        }
        match result {
            CheckResult::Matched => Ok(()),
            CheckResult::Changed => Err(DesktopError::Preflight(StaleTarget)),
            CheckResult::Elevated => Err(DesktopError::Preflight(InputUnavailable)),
            CheckResult::Unavailable => Err(DesktopError::Preflight(PreflightUnavailable)),
        }
    };
    if unsafe { IsIconic(hwnd) } != 0 {
        check()?;
        if unsafe { ShowWindowAsync(hwnd, SW_RESTORE) } == 0 {
            return Err(DesktopError::Backend(format!(
                "ShowWindowAsync failed to restore window {id}"
            )));
        }
    }
    check()?;
    // The shell or the restore may have activated the target in the meantime.
    if unsafe { GetForegroundWindow() } == hwnd {
        return Ok(true);
    }
    // Restore or an independent shell activation can still settle after a
    // rejected request. Never retry activation or accept a title match.
    let accepted = unsafe { SetForegroundWindow(hwnd) } != 0;
    let deadline = Instant::now() + FOREGROUND_SETTLE_TIMEOUT;
    let mut foreground = unsafe { GetForegroundWindow() };
    while foreground != hwnd && Instant::now() < deadline {
        if cancelled.load(Ordering::Acquire) {
            return Err(DesktopError::Cancelled);
        }
        std::thread::sleep(FOREGROUND_SETTLE_POLL);
        foreground = unsafe { GetForegroundWindow() };
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(DesktopError::Cancelled);
    }
    win32_plan::activation_result(raw, accepted, foreground as usize)
}

pub(super) async fn list_windows() -> Result<Option<Vec<FocusCandidate>>, DesktopError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        if !tx.is_closed() && !cancelled.load(Ordering::Acquire) {
            let _ = tx.send(enumerate_visible_windows());
        }
    });
    let windows = rx
        .await
        .map_err(|error| DesktopError::Backend(error.to_string()))??;
    Ok(Some(windows))
}

pub(super) async fn focus_window_by_id(id: &str) -> Result<bool, DesktopError> {
    let raw = parse_hwnd_id(id)
        .ok_or_else(|| DesktopError::InvalidInput(format!("Invalid Windows window ID: {id}")))?;
    let pin = WindowProcess::query(raw as HWND)
        .ok_or(DesktopError::Preflight(
            crate::control::RefusalCode::PreflightUnavailable,
        ))?
        .identity();
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        if !tx.is_closed() && !cancelled.load(Ordering::Acquire) {
            let _ = tx.send(activate_hwnd(raw, &pin, &cancelled));
        }
    });
    rx.await
        .map_err(|error| DesktopError::Backend(error.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hwnd_id_accepts_pointer_hex_and_rejects_zero_or_garbage() {
        assert_eq!(parse_hwnd_id("0x1a2b"), Some(0x1a2b));
        assert_eq!(parse_hwnd_id("0x0000000000010204"), Some(0x10204));
        assert_eq!(parse_hwnd_id("42"), Some(42));
        assert_eq!(parse_hwnd_id("0x0"), None);
        assert_eq!(parse_hwnd_id("not-a-handle"), None);
    }

    #[test]
    fn windows_enumeration_produces_process_and_class_names_for_own_window() {
        use std::ptr::{null, null_mut};
        use windows_sys::{
            Win32::Foundation::HANDLE,
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, SetPropW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_POPUP, WS_VISIBLE,
            },
            core::w,
        };

        struct TempWindow(HWND);
        impl Drop for TempWindow {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        DestroyWindow(self.0);
                    }
                }
            }
        }

        let create_window = |title: &str| -> TempWindow {
            let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    wide.as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    if title.is_empty() { -31_000 } else { -32_000 },
                    -32_000,
                    1,
                    1,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            assert!(
                !hwnd.is_null(),
                "CreateWindowExW failed: {}",
                std::io::Error::last_os_error()
            );
            TempWindow(hwnd)
        };

        let pid = std::process::id();
        let own_title = format!("* DeskDiveFocusEnumTest-{pid}");
        let pill_title = format!("DeskDiveFocusPillTest-{pid}");
        let own = create_window(&own_title);
        let untitled = create_window("");
        let second = create_window(&own_title);
        let pill = create_window(&pill_title);
        unsafe {
            assert_ne!(
                SetPropW(pill.0, PILL_PROPERTY, 1usize as HANDLE),
                0,
                "SetPropW failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let candidates = enumerate_visible_windows().expect("EnumWindows should succeed");
        let own_id = format!("{:p}", own.0);
        let second_id = format!("{:p}", second.0);
        assert_ne!(own_id, second_id);
        let owner = WindowProcess::query(own.0).unwrap();
        let mut pin = owner.identity();
        assert_eq!(check_window(own.0, &pin), CheckResult::Matched);
        assert_eq!(check_window(second.0, &pin), CheckResult::Changed);
        assert_eq!(owner.integrity(None), CheckResult::Unavailable);
        pin.process_id = Some(pid.wrapping_add(1));
        assert_eq!(check_window(own.0, &pin), CheckResult::Changed);
        pin.process_id = Some(pid);
        pin.lifetime = Some("0".into());
        assert_eq!(check_window(own.0, &pin), CheckResult::Changed);
        pin.lifetime = None;
        assert_eq!(check_window(own.0, &pin), CheckResult::Unavailable);
        assert!(
            candidates
                .iter()
                .any(|c| c.id == second_id && c.title == own_title)
        );
        let found = candidates
            .iter()
            .find(|c| c.id == own_id)
            .unwrap_or_else(|| {
                panic!("expected own test window {own_id} ({own_title}) in {candidates:?}")
            });
        let expected_exe = std::env::current_exe()
            .ok()
            .and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .expect("current test executable should have a filename");
        assert_eq!(found.title, own_title);
        assert!(
            found
                .app
                .as_deref()
                .is_some_and(|app| app.eq_ignore_ascii_case(&expected_exe)),
            "expected executable basename {expected_exe:?}, got {:?}",
            found.app
        );
        assert_eq!(found.class.as_deref(), Some("Static"));
        assert!(window_title(untitled.0).is_empty());
        assert_eq!(
            app_coverage(
                outer_bounds(untitled.0).unwrap(),
                ObservationAllowlist(&crate::config::PrivacyConfig {
                    excluded_apps: vec![expected_exe],
                    ..Default::default()
                })
            ),
            VisibilityOutcome::Excluded
        );

        let pill_id = format!("{:p}", pill.0);
        assert!(
            !candidates.iter().any(|c| c.id == pill_id),
            "PILL_PROPERTY window {pill_id} must be excluded from enumeration"
        );
    }
}
