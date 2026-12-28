//! Physical-pixel Win32 desktop. No window handles cross thread boundaries.

mod capture;
mod focus;
pub(crate) mod gdi;
mod input;
mod launcher;
pub(crate) mod pixels;
pub(crate) mod wgc;

use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{Mutex, OnceLock},
};
use windows_sys::{
    Win32::{
        Foundation::{
            GetLastError, HANDLE, HWND, LPARAM, RECT, SetLastError, WAIT_ABANDONED, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{GetAsyncKeyState, IsWindowEnabled, VK_LBUTTON, VK_RBUTTON},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use super::{driver::Action, *};
use crate::control::{RefusalCode, StepRef, policy::ObservationAllowlist};
use crate::overlay::{RECORDING_TILE_EDGE, RecordingTile};
pub(super) use focus::{excluded_class, foreground_identity, visibility};
pub(crate) use focus::{registered_window, visible};
use gdi::{Dib, PhysicalPixels};
pub(crate) use input::{is_own_input, take_overlay_press};
pub(crate) use launcher::{Apartment, Launcher, ResolvedLaunch};
use win32_plan::text::{self, Editor, TextTarget, TextUnit};

pub(crate) const PIXEL_PROOF: PCWSTR = w!("DeskDive.PixelProof");
pub(crate) const WGC_DISPLAYS: PCWSTR = w!("DeskDive.WgcDisplays");
pub(crate) const PILL_PROPERTY: PCWSTR = w!("DeskDive.Pill");
pub(crate) type HideHook = Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>;
pub(crate) static VISIBILITY_HOOK: Mutex<Option<HideHook>> = Mutex::new(None);

// Back-to-back VK_PACKET bursts drop or repeat characters in Win11 Notepad; 5 ms still fails, 10 ms holds, 15 ms adds margin.
const TEXT_CHAR_GAP: std::time::Duration = std::time::Duration::from_millis(15);

tokio::task_local! {
    // Action runs a full preflight before type_text. Keep its cancellation
    // and elevation reporting for each subsequent foreground-only probe.
    static TEXT_UNIT: ();
    static ADMIT_EDITOR: AdmissionProbe;
    pub(crate) static TEXT_STEP: StepRef;
}

struct AdmissionProbe {
    step: StepRef,
    multiline: bool,
    result: std::cell::Cell<Option<Result<TextTarget, RefusalCode>>>,
}

/// Preserve the backend trait for wrappers and simulated desktops. Only a
/// Win32 driver taking this probe binds an editor to the admitting step.
pub(crate) async fn admit_text(
    step: StepRef,
    multiline: bool,
    probe: impl Future<Output = Result<TextEntryEvidence, DesktopError>>,
) -> Result<(TextEntryEvidence, Option<Result<TextTarget, RefusalCode>>), DesktopError> {
    let admission = AdmissionProbe {
        step,
        multiline,
        result: Default::default(),
    };
    ADMIT_EDITOR
        .scope(admission, async {
            let entry = probe.await?;
            Ok((entry, ADMIT_EDITOR.with(|p| p.result.take())))
        })
        .await
}

// capture_frame brackets the pixel read with two active_window calls on
// the same blocking thread. Only the post-capture WindowInfo is retained.
thread_local! {
    static AFTER_CAPTURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone)]
pub struct Win32Desktop {
    core: Arc<DesktopCore>,
    captures: Arc<capture::Captures>,
    worker: Arc<OnceLock<io::Result<FrameWorker>>>,
    capabilities: Capabilities,
    keys: Arc<Mutex<input::Keys>>,
    editor: Arc<Mutex<Option<(StepRef, Editor)>>>,
    launcher: Arc<launcher::Launcher>,
    semantics: Option<Arc<semantic::SemanticCoordinator>>,
}

fn backend(error: io::Error) -> DesktopError {
    DesktopError::Backend(error.to_string())
}

impl Win32Desktop {
    pub fn new() -> Result<Self, DesktopError> {
        Self::with_settings(&Default::default())
    }

    pub fn with_settings(settings: &crate::config::ControlSettings) -> Result<Self, DesktopError> {
        let monitoring = input::Hooks::install().is_ok();
        let desktop = Self {
            core: DesktopCore::with_source(settings.default_capture_source),
            captures: Arc::default(),
            worker: Arc::default(),
            capabilities: Capabilities {
                capture: true,
                capture_exclusion: probe_exclusion(),
                input_injection: true,
                physical_input_monitoring: monitoring,
                keyboard_confirmation: false,
                intervention: monitoring.then_some(crate::desktop::InterventionCapability {
                    source: crate::desktop::InterventionSource::Win32LowLevelHook,
                    relinquishment_bound: std::time::Duration::from_millis(100),
                }),
            },
            keys: Arc::default(),
            editor: Arc::default(),
            launcher: Arc::new(launcher::Launcher::discover()),
            semantics: semantic::platform(Instant::now()).map(Arc::new),
        };
        desktop.monitors()?;
        // Probe the actual input desktop. A service may have display metrics
        // but no permission to read pixels from the interactive session.
        if let Err(error) = Dib::capture(Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }) && error.kind() != io::ErrorKind::WouldBlock
        {
            return Err(DesktopError::Unavailable(error.to_string()));
        }
        Ok(desktop)
    }

    /// Start one local application without passing arguments to a shell.
    pub async fn launch_app(&self, target: &str) -> Result<(), DesktopError> {
        self.launcher.launch(target).await
    }
}

static APP_LAUNCHER: OnceLock<launcher::Launcher> = OnceLock::new();

/// Perform discovery once. Dispatch uses only this resolved destination.
pub(crate) async fn resolve_launch_target(target: &str) -> Result<ResolvedLaunch, DesktopError> {
    APP_LAUNCHER
        .get_or_init(launcher::Launcher::discover)
        .resolve(target)
        .await
}

fn rect(raw: RECT) -> Rect {
    Rect {
        x: raw.left,
        y: raw.top,
        width: raw.right.abs_diff(raw.left),
        height: raw.bottom.abs_diff(raw.top),
    }
}

unsafe extern "system" fn collect_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> i32 {
    // EnumDisplayMonitors invokes the callback synchronously.
    unsafe { &mut *(data as *mut Vec<HMONITOR>) }.push(monitor);
    1
}

fn monitor_info(monitor: HMONITOR) -> Result<MonitorInfo, DesktopError> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) } == 0 {
        return Err(backend(io::Error::last_os_error()));
    }
    let (mut dpi, mut vertical) = (0, 0);
    let result = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut vertical) };
    if result < 0 || dpi == 0 {
        return Err(DesktopError::Backend(format!(
            "GetDpiForMonitor: {result:#x}"
        )));
    }
    let device = info
        .szDevice
        .split(|&ch| ch == 0)
        .next()
        .unwrap_or_default();
    Ok(MonitorInfo {
        id: String::from_utf16_lossy(device),
        bounds: rect(info.monitorInfo.rcMonitor),
        scale_factor: f64::from(dpi) / 96.0,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        work_area: Some(rect(info.monitorInfo.rcWork)),
    })
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(attributes: *const std::ffi::c_void, owner: i32, name: PCWSTR) -> HANDLE;
    fn WaitForSingleObject(handle: HANDLE, milliseconds: u32) -> u32;
    fn ReleaseMutex(handle: HANDLE) -> i32;
}

/// Owned by the HUD thread while any unprotected window is visible, or by
/// the reader through GdiFlush or closure of the one-shot WGC pool. A remap
/// waits out the read even when its async caller has already cancelled.
pub(crate) struct CaptureGuard(OwnedHandle);

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0.as_raw_handle()) };
    }
}

pub(crate) fn reserve_clean_capture() -> io::Result<CaptureGuard> {
    let handle = unsafe { CreateMutexW(null(), 0, w!("Local\\DeskDive.PassiveAnnotations")) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateMutexW returned a non-null handle owned by this caller.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 1000) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(CaptureGuard(handle)),
        WAIT_TIMEOUT => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Clean capture unavailable while another DeskDive window or capture is active",
        )),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(crate) fn exclude_from_capture(hwnd: HWND) -> bool {
    unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0 && capture_excluded(hwnd) }
}

pub(crate) fn capture_excluded(hwnd: HWND) -> bool {
    let mut actual = WDA_NONE;
    unsafe { GetWindowDisplayAffinity(hwnd, &mut actual) != 0 && actual == WDA_EXCLUDEFROMCAPTURE }
}

fn probe_exclusion() -> bool {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        );
        if hwnd.is_null() {
            return false;
        }
        let excluded = exclude_from_capture(hwnd);
        DestroyWindow(hwnd);
        excluded
    }
}

fn window_class(hwnd: HWND) -> Option<String> {
    let mut class = [0; 256];
    let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    (len > 0).then(|| String::from_utf16_lossy(&class[..len as usize]))
}

/// Record whether focus is on the root or a specific child. Never send a
/// window message in a unit check.
fn focused_editable(hwnd: HWND, probe_scintilla: bool) -> Option<(Option<usize>, TextTarget)> {
    use TextTarget::*;
    let mut gui = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetGUIThreadInfo(0, &mut gui) == 0 || gui.hwndActive != hwnd || gui.hwndFocus.is_null() {
            return None;
        }
        let focus = gui.hwndFocus;
        if GetAncestor(focus, GA_ROOT) != hwnd
            || focus::process_id(focus)? != focus::process_id(hwnd)?
        {
            return None;
        }
        let child = (focus != hwnd).then_some(focus as usize);
        let disabled = gui.flags
            & (GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE | GUI_INMOVESIZE)
            != 0
            || IsWindowEnabled(focus) == 0
            || IsWindowEnabled(hwnd) == 0;
        let class = window_class(focus)?.to_ascii_lowercase();
        let target = if class == "edit" || class.starts_with("richedit") {
            SetLastError(0);
            let style = GetWindowLongW(focus, GWL_STYLE);
            match win32_plan::edit_style_editable(style, GetLastError()) {
                Some(_) => text::edit_target(style),
                None => Unknown,
            }
        } else if class == "scintilla" && probe_scintilla && !disabled {
            const SCI_GETREADONLY: u32 = 2140;
            let mut readonly = 0;
            let ok = SendMessageTimeoutW(
                focus,
                SCI_GETREADONLY,
                0,
                0,
                SMTO_ABORTIFHUNG,
                50,
                &mut readonly,
            );
            match (ok, readonly) {
                (0, _) => Unknown,
                (_, 0) => NativeMultiline,
                _ => ReadOnly,
            }
        } else {
            Unknown
        };
        Some((
            child,
            if disabled && target != Protected {
                ReadOnly
            } else {
                target
            },
        ))
    }
}

pub(crate) fn enumerate_monitors() -> Result<Vec<MonitorInfo>, DesktopError> {
    enumerate_topology().map(|(monitors, _)| monitors)
}

pub(crate) fn enumerate_topology() -> Result<(Vec<MonitorInfo>, u64), DesktopError> {
    let _pixels = PhysicalPixels::enter().map_err(backend)?;
    let mut handles: Vec<HMONITOR> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect_monitor),
            (&raw mut handles) as LPARAM,
        )
    };
    if ok == 0 || handles.is_empty() {
        return Err(DesktopError::Unavailable(format!(
            "EnumDisplayMonitors: {}",
            io::Error::last_os_error()
        )));
    }
    let mut monitors = handles
        .into_iter()
        .map(monitor_info)
        .collect::<Result<Vec<_>, _>>()?;
    let revision = win32_plan::scope_displays(&mut monitors);
    Ok((monitors, revision))
}

// This also covers a stand-alone observer that has no in-process HUD hook.
// A window hidden and flushed by that hook contributes no pixels.
struct Coverage {
    bounds: Rect,
    revision: u64,
    wgc_display: usize,
}

impl Coverage {
    fn check_window(&self, hwnd: HWND) -> Result<(), &'static str> {
        let mut affinity = WDA_NONE;
        let known = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) != 0 };
        let hud = window_class(hwnd).as_deref() == Some("DeskDive.Layer");
        if !hud && (!known || affinity == WDA_NONE) {
            return Ok(());
        }
        let bounds = focus::outer_bounds(hwnd).ok_or("Capture exclusion bounds unavailable")?;
        if bounds.overlap_area(self.bounds) == 0 {
            return Ok(());
        }
        if !hud {
            return Err("Protected window intersects capture source");
        }
        capture::check_proof(
            known && affinity == WDA_EXCLUDEFROMCAPTURE,
            self.revision,
            unsafe { GetPropW(hwnd, PIXEL_PROOF) } as usize,
            unsafe { GetPropW(hwnd, WGC_DISPLAYS) } as usize,
            self.wgc_display,
        )
    }

    fn check(&self) -> Result<(), DesktopError> {
        let foreground = unsafe { GetForegroundWindow() };
        if visible(foreground)
            && matches!(
                focused_editable(foreground, false),
                Some((_, TextTarget::Protected))
            )
            && focus::outer_bounds(foreground).is_none_or(|r| r.overlap_area(self.bounds) > 0)
        {
            return Err(DesktopError::Unavailable("Protected password field".into()));
        }
        let mut result = Ok(());
        if !focus::all_visible(|hwnd| {
            result = self.check_window(hwnd);
            result.is_ok()
        }) {
            let reason = result.err().unwrap_or("Capture window enumeration failed");
            return Err(DesktopError::Unavailable(reason.into()));
        }
        Ok(())
    }
}

// Desktop clones share one WinRT/D3D worker. Keep the visibility hook and
// retirement guard until it releases the one-shot pool and clean-capture lock.
struct FrameRequest {
    bounds: Rect,
    output: (u32, u32),
    epoch: u64,
    reply: std::sync::mpsc::SyncSender<Result<RgbaImage, DesktopError>>,
}

struct FrameWorker {
    sender: Option<std::sync::mpsc::SyncSender<FrameRequest>>,
    join: Option<std::thread::JoinHandle<()>>,
}
impl FrameWorker {
    fn new(captures: Arc<capture::Captures>) -> io::Result<Self> {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<FrameRequest>(0);
        let join = std::thread::Builder::new()
            .name("deskdive-wgc".into())
            .spawn(move || {
                let mut cache = wgc::Observations::default();
                while let Ok(request) = receiver.recv() {
                    let read = captures.begin();
                    let result = if read.epoch() != request.epoch {
                        Err(DesktopError::Cancelled)
                    } else {
                        let result = clean_frame(&mut cache, request.bounds, request.output, &read);
                        cache.flush();
                        result
                    };
                    drop(read);
                    let _ = request.reply.send(result);
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            join: Some(join),
        })
    }
}
impl Drop for FrameWorker {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Win32Desktop {
    fn read_frame(
        &self,
        bounds: Rect,
        output: (u32, u32),
        read: &capture::Read<'_>,
    ) -> Result<RgbaImage, DesktopError> {
        let worker = self
            .worker
            .get_or_init(|| FrameWorker::new(Arc::clone(&self.captures)))
            .as_ref()
            .map_err(|e| DesktopError::Unavailable(e.to_string()))?;
        let (reply, receiver) = std::sync::mpsc::sync_channel(1);
        let stopped = || DesktopError::Unavailable("Windows capture worker stopped".into());
        worker
            .sender
            .as_ref()
            .ok_or_else(stopped)?
            .send(FrameRequest {
                bounds,
                output,
                epoch: read.epoch(),
                reply,
            })
            .map_err(|_| stopped())?;
        receiver.recv().map_err(|_| stopped())?
    }
}

fn clean_frame(
    cache: &mut wgc::Observations,
    bounds: Rect,
    output: (u32, u32),
    read: &capture::Read<'_>,
) -> Result<RgbaImage, DesktopError> {
    let _pixels = PhysicalPixels::enter().map_err(backend)?;
    let guard = reserve_clean_capture().map_err(|e| DesktopError::Unavailable(e.to_string()))?;
    if read.retired() {
        return Err(DesktopError::Cancelled);
    }
    let (monitors, revision) = enumerate_topology()?;
    let unavailable = |e: wgc::Error| match e {
        wgc::Error::Retired => DesktopError::Cancelled,
        _ => DesktopError::Unavailable(e.to_string()),
    };
    cache.topology(revision);
    let source = cache.prepare(bounds).map_err(unavailable)?;
    let wgc_display = if source.is_some() {
        monitors
            .iter()
            .position(|m| m.bounds == bounds)
            .and_then(|index| 1usize.checked_shl(index as u32))
            .ok_or_else(|| DesktopError::Unavailable("WGC display changed".into()))?
    } else {
        0
    };
    let coverage = Coverage {
        bounds,
        revision,
        wgc_display,
    };
    coverage.check()?;
    let frame = match source {
        Some(capture) => capture
            .observe(&guard, output, Some(read))
            .inspect_err(|e| cache.failed(e))
            .map_err(unavailable)?,
        None => Dib::capture(bounds).map_err(backend)?,
    };
    coverage.check()?;
    if enumerate_topology()?.1 != revision {
        return Err(DesktopError::Unavailable(
            "Display changed during capture".into(),
        ));
    }
    Ok(frame)
}

impl Driver for Win32Desktop {
    const NATIVE_SEMANTICS: bool = true;

    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn supports_bounded_hold(&self) -> bool {
        // PressedKeys retains every failed up. DesktopBackend also requires
        // live physical monitoring and an intervention bound.
        true
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        enumerate_monitors()
    }

    fn retire_native_captures(&self) {
        self.captures.retire();
    }

    fn native_captures_idle(&self) -> bool {
        self.captures.idle()
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        self.capture_scaled(bounds, (bounds.width, bounds.height))
    }

    fn capture_scaled(&self, bounds: Rect, output: (u32, u32)) -> Result<RgbaImage, DesktopError> {
        // The blocking reader can outlive a cancelled observe() future. Nest
        // its own acknowledgement with Work/Watcher, also covering direct reads.
        AFTER_CAPTURE.set(false);
        let read = self.captures.begin();
        let hook = VISIBILITY_HOOK.lock().unwrap().clone();
        let result = if let Some(hook) = hook {
            let result = hook(true)
                .map_err(DesktopError::Unavailable)
                .and_then(|()| self.read_frame(bounds, output, &read));
            // The interprocess guard must be released before the HUD remaps.
            hook(false).map_err(DesktopError::Unavailable)?;
            result
        } else {
            self.read_frame(bounds, output, &read)
        };
        let frame = result?;
        let frame = if frame.dimensions() == output {
            frame
        } else if frame.dimensions() == (bounds.width, bounds.height) {
            image::imageops::resize(
                &frame,
                output.0,
                output.1,
                image::imageops::FilterType::Triangle,
            )
        } else {
            return Err(DesktopError::Backend("capture geometry".into()));
        };
        if read.retired() {
            return Err(DesktopError::Cancelled);
        }
        AFTER_CAPTURE.set(true);
        Ok(frame)
    }

    fn password_manager_visible(&self, source: Rect) -> bool {
        focus::password_manager_visible(source)
    }

    fn probe_app_exclusion(
        &self,
        source: Rect,
        policy: ObservationAllowlist<'_>,
    ) -> VisibilityOutcome {
        focus::app_coverage(source, policy)
    }

    fn window_visibility(
        &self,
        policy: ObservationAllowlist<'_>,
        id: &str,
        app: Option<&str>,
        _: Option<&str>,
    ) -> VisibilityOutcome {
        focus::visibility(id, app, policy)
    }

    fn active_window(
        &self,
        apps: &[String],
    ) -> Result<Option<(WindowInfo, WindowIdentity)>, DesktopError> {
        let retained = AFTER_CAPTURE.replace(false);
        let _pixels = PhysicalPixels::enter().map_err(backend)?;
        Ok(foreground_identity().map(|(hwnd, identity)| {
            // Select the display from the real foreground even if its
            // metadata is private. The driver filters the identity before
            // publication and checks coverage on the selected display.
            let app = identity.app.as_deref();
            let privacy = self.core.privacy();
            let readable = retained
                && !app.is_some_and(driver::semantic_protected)
                && !semantic::app_excluded(apps, || app)
                && (privacy.is_default()
                    || focus::visibility(&identity.id, app, ObservationAllowlist(&privacy))
                        == VisibilityOutcome::Allowed);
            (
                WindowInfo {
                    editable: readable
                        .then(|| focused_editable(hwnd, true))
                        .flatten()
                        .and_then(|(_, kind)| match kind {
                            TextTarget::Unknown => None,
                            TextTarget::ReadOnly | TextTarget::Protected => Some(false),
                            _ => Some(true),
                        }),
                    id: identity.id.clone(),
                    title: if readable {
                        focus::window_title(hwnd)
                    } else {
                        String::new()
                    },
                    app: identity.app.clone(),
                    bounds: focus::outer_bounds(hwnd),
                },
                identity,
            )
        }))
    }

    fn hit_test(&self, point: (i32, i32), _: &WindowIdentity) -> Option<WindowIdentity> {
        let _pixels = PhysicalPixels::enter().ok()?;
        focus::hit(point)
    }

    fn button_needs_release(&self, _: MouseButton) -> bool {
        true
    }

    fn visible_frame_bounds(&self, window: &WindowInfo) -> Option<Rect> {
        focus::visible_frame_bounds(&window.id)
    }

    fn preflight_target<'a>(&'a self, target: &'a TargetBinding) -> BoxFuture<'a, CheckResult> {
        if TEXT_UNIT.try_with(|_| ()).is_ok() {
            return Box::pin(async move { focus::preflight_text_unit(target) });
        }
        let desktop = self.clone();
        let target = target.clone();
        driver::blocking_preflight(move || {
            let id = target.observation.observation_id.get();
            if target.evidence.binding != desktop.binding().reference
                || target.evidence.source_revision != desktop.source_revision(id)
            {
                return CheckResult::Changed;
            }
            let Some(frame) = desktop
                .core
                .metadata()
                .into_iter()
                .find(|m| m.observation_id == id)
            else {
                return CheckResult::Unavailable;
            };
            let Ok(monitors) = desktop.monitors() else {
                return CheckResult::Unavailable;
            };
            if frame.monitors != monitors {
                return CheckResult::Changed;
            }
            focus::preflight(&target)
        })
    }

    fn dispatch_url<'a>(
        &'a self,
        url: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<crate::control::DispatchDisposition, DesktopError>> {
        Box::pin(launcher::dispatch_url(url, cancel))
    }

    async fn text_entry_evidence(&self) -> Result<TextEntryEvidence, DesktopError> {
        use semantic::SemanticProvider;
        if let Ok((step, multiline)) =
            ADMIT_EDITOR.try_with(|probe| (probe.step.clone(), probe.multiline))
        {
            let (entry, editor) = focus::admit_editor(self.semantics.as_deref(), multiline).await;
            ADMIT_EDITOR.with(|probe| {
                probe
                    .result
                    .set(Some(editor.as_ref().map(|e| e.target).map_err(|e| *e)))
            });
            *self.editor.lock().unwrap() = editor.ok().map(|editor| (step, editor));
            return Ok(entry);
        }
        if let Some((hwnd, window)) = foreground_identity()
            && matches!(
                focused_editable(hwnd, false),
                Some((_, TextTarget::Protected))
            )
        {
            return Ok(TextEntryEvidence::Protected.sampled_in(Some(window)));
        }
        let Some(provider) = &self.semantics else {
            return Ok(TextEntryEvidence::Unavailable);
        };
        Ok(match provider.focused_entry().await {
            Ok(entry) if entry.sample.state == EntryState::Protected => {
                TextEntryEvidence::Protected.sampled_in(entry.window)
            }
            Ok(entry)
                if entry.sample.state == EntryState::Clear
                    && foreground_identity()
                        .is_some_and(|(_, live)| Some(live) == entry.window) =>
            {
                TextEntryEvidence::Clear.sampled_in(entry.window)
            }
            _ => TextEntryEvidence::Unavailable,
        })
    }

    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let pixels = PhysicalPixels::enter().map_err(backend)?;
        let point = pixels.cursor().map_err(backend)?;
        let swapped = input::buttons_swapped();
        let held = |button| {
            let vk = match win32_plan::physical_button(button, swapped) {
                MouseButton::Right => VK_RBUTTON,
                _ => VK_LBUTTON,
            };
            unsafe { GetAsyncKeyState(vk.into()) < 0 }
        };
        Ok(Some((
            point.x,
            point.y,
            held(MouseButton::Left),
            held(MouseButton::Right),
        )))
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        input::move_to(x, y)
    }

    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        input::button(button, pressed)
    }

    fn click_count(&self, count: u8) {
        input::click_count(count)
    }

    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        input::wheel(delta)
    }

    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        self.keys.lock().unwrap().set(key, pressed)
    }

    fn key_needs_release(&self, key: &str) -> bool {
        self.keys.lock().unwrap().held(key)
    }

    async fn type_text(&self, text: &str, edge: &Action<'_, Self>) -> Result<(), DesktopError> {
        let unavailable = || DesktopError::Preflight(RefusalCode::PreflightUnavailable);
        let window = edge
            .target()
            .and_then(|pin| pin.evidence.foreground)
            .ok_or_else(unavailable)?;
        let mut editor = TEXT_STEP
            .try_with(|step| {
                let mut slot = self.editor.lock().unwrap();
                slot.take_if(|(id, _)| id == step).map(|(_, editor)| editor)
            })
            .ok()
            .flatten()
            .ok_or_else(unavailable)?;
        if editor.window != window {
            return Err(DesktopError::Preflight(RefusalCode::StaleTarget));
        }
        let mut session = semantic::uia::EditorSession::default();
        for (index, unit) in text::units(text).enumerate() {
            if index > 0 {
                tokio::time::sleep(TEXT_CHAR_GAP).await;
            }
            edge.check()?;
            let element =
                focus::live_element(self.semantics.as_deref(), &editor, &mut session).await?;
            let checked = Instant::now();
            TEXT_UNIT.scope((), edge.preflight()).await?;
            focus::check_editor(&mut editor, &window, element.as_ref())?;
            edge.check()?;
            let scalar = match (unit, editor.target) {
                (TextUnit::Scalar(ch), _) => ch,
                (TextUnit::LineBreak, TextTarget::NativeMultiline) => '\r',
                (TextUnit::LineBreak, TextTarget::WebMultiline | TextTarget::Terminal) => {
                    let result = if editor.target == TextTarget::WebMultiline {
                        self.keys.lock().unwrap().text_soft_break(edge, checked)
                    } else {
                        self.keys.lock().unwrap().text_return(edge, checked)
                    };
                    if result.is_err() && self.key_needs_release(input::TEXT_BREAK_BATCH) {
                        self.core.retain_key(input::TEXT_BREAK_BATCH);
                    }
                    result?;
                    continue;
                }
                (TextUnit::LineBreak, _) => return Err(unavailable()),
            };
            if checked.elapsed() > std::time::Duration::from_millis(8) {
                return Err(unavailable());
            }
            edge.dispatched();
            input::type_char(scalar)?;
        }
        Ok(())
    }

    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        input::events()
    }

    fn caps(&self) -> Capabilities {
        self.capabilities
    }

    async fn list_windows(&self) -> Result<Option<Vec<FocusCandidate>>, DesktopError> {
        let revision = self.visibility_revision();
        let windows = focus::list_windows().await?;
        if revision != self.visibility_revision() {
            return Err(DesktopError::Cancelled);
        }
        Ok(windows)
    }

    async fn focus_window_by_id(&self, id: &str) -> Result<bool, DesktopError> {
        focus::focus_window_by_id(id).await
    }
}

#[cfg(test)]
#[test]
fn capture_worker_rejects_requests_retired_before_dispatch() {
    let captures = Arc::new(capture::Captures::default());
    let worker = FrameWorker::new(Arc::clone(&captures)).unwrap();
    let stale = captures.begin();
    captures.retire();
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    worker
        .sender
        .as_ref()
        .unwrap()
        .send(FrameRequest {
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            output: (1, 1),
            epoch: stale.epoch(),
            reply,
        })
        .unwrap();
    assert!(matches!(
        rx.recv_timeout(std::time::Duration::from_secs(5)),
        Ok(Err(DesktopError::Cancelled))
    ));
    drop(stale);
    drop(worker);
    assert!(captures.idle());
}
