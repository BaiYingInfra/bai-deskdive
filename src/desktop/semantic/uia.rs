//! Supervised UIA probes. Only a typing operation can reuse an editor helper.
//! The parent never creates a COM object or waits for an apartment to exit.

#[cfg(windows)]
use crate::desktop::win32_plan::text::Element;
#[cfg(windows)]
use std::process::ExitCode;
use std::{
    io::{self, BufRead, Read, Write},
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    control::{EntryEvidenceRef, RefusalCode},
    desktop::{
        DesktopError, EntryEvidence, EntryReason, EntrySource, EntryState, Rect, SemanticSnapshot,
        WindowIdentity,
        semantic::{
            BackgroundDiscovery, BackgroundPressOutcome, BackgroundTargetBinding, SemanticNode,
            SemanticProvider, SnapshotBuilder, SnapshotLimits,
        },
    },
    subprocess::{
        Helper, HelperConfig, HelperError, HelperKind, OsSupervisor, STATELESS_TIMEOUT, Supervisor,
    },
    surface::SurfaceBindingRef,
};

const HELPER_ARG: &str = "--deskdive-uia-helper";
const EDITOR_ARG: &str = "--deskdive-uia-editor";
const EDITOR_REPLY_LIMIT: usize = 8192;
const MAX_REQUEST: usize = 64 * 1024;
const MAX_REPLY: usize = 2 * 1024 * 1024;
// Includes starting the supervised process and enumerating its raw view.
pub(super) const BUTTON_TIMEOUT: Duration = Duration::from_millis(1500);

// A host embedding the library might not dispatch the private helper switch.
// Only advertise UIA when the executable installed the pre-CLI handler.
static HELPER_EXE: OnceLock<PathBuf> = OnceLock::new();

/// The parent and helper compete for one kernel permit. Revocation never
/// waits on the COM apartment, even if Invoke has stopped responding.
#[cfg(windows)]
pub(super) struct InvokePermit {
    handle: std::os::windows::io::OwnedHandle,
    revoked: OnceLock<bool>,
}

#[cfg(windows)]
impl std::task::Wake for InvokePermit {
    fn wake(self: Arc<Self>) {
        // Runs inside cancel(), without acquiring the fence or token lock.
        self.revoke();
    }
}

#[cfg(windows)]
impl InvokePermit {
    fn name(id: uuid::Uuid) -> Vec<u16> {
        format!("Local\\DeskDive.Press.{id}\0")
            .encode_utf16()
            .collect()
    }

    fn delegate(fence: &super::PressFence) -> Result<Option<(uuid::Uuid, u64)>, DesktopError> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
            System::{SystemInformation::GetTickCount64, Threading::CreateSemaphoreW},
        };
        let id = uuid::Uuid::new_v4();
        let name = Self::name(id);
        let handle = unsafe { CreateSemaphoreW(std::ptr::null(), 1, 1, name.as_ptr()) };
        if handle.is_null() {
            return Err(transport_error(HelperError::Io));
        }
        let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        if existed {
            return Err(transport_error(HelperError::Io));
        }
        let mut state = fence.state.lock().unwrap();
        let remaining = fence.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || state.entered || state.permit.is_some() {
            return Ok(None);
        }
        // Register before sending the helper its id. Keep the waiter alive
        // until close(), even if the parent task never gets polled again.
        let permit = Arc::new(Self {
            handle,
            revoked: OnceLock::new(),
        });
        let waker = std::task::Waker::from(permit.clone());
        let mut cancelled = Box::pin(fence.cancel.clone().cancelled_owned());
        if cancelled
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_ready()
        {
            return Ok(None);
        }
        state.permit = Some((permit, cancelled));
        Ok(Some((
            id,
            unsafe { GetTickCount64() } + remaining.as_millis() as u64,
        )))
    }

    fn claim(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
        };
        unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    pub(super) fn revoke(&self) -> bool {
        // Cancellation and close must report the same winner of the semaphore.
        *self.revoked.get_or_init(|| self.claim())
    }

    fn open(id: uuid::Uuid) -> Option<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Threading::{OpenSemaphoreW, SYNCHRONIZATION_SYNCHRONIZE};
        let name = Self::name(id);
        let handle = unsafe { OpenSemaphoreW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        (!handle.is_null()).then(|| Self {
            handle: unsafe { OwnedHandle::from_raw_handle(handle) },
            revoked: OnceLock::new(),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "SnapshotLimits")]
struct Limits {
    nodes: usize,
    depth: usize,
    string_bytes: usize,
    timeout: Duration,
}

#[derive(Serialize, Deserialize)]
enum Query {
    FocusedEntry,
    Button {
        request: ButtonRequest,
        excluded_apps: Vec<String>,
    },
    #[cfg(windows)]
    Editor {
        classify: bool,
    },
    Snapshot {
        binding: SurfaceBindingRef,
        topology_revision: u64,
        #[cfg(windows)]
        #[serde(default)]
        privacy: crate::config::PrivacyConfig,
        excluded_apps: Vec<String>,
        #[serde(with = "Limits")]
        limits: SnapshotLimits,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum ButtonRequest {
    Discover {
        application: String,
        #[cfg(windows)]
        privacy: crate::config::PrivacyConfig,
    },
    Resolve {
        application: String,
        label: String,
    },
    Recheck(BackgroundTargetBinding),
    Press {
        binding: BackgroundTargetBinding,
        permit: uuid::Uuid,
        deadline_ms: u64,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Entry {
        window: WindowIdentity,
        protected: bool,
        #[cfg(windows)]
        element: Option<Element>,
    },
    Snapshot(SemanticSnapshot),
    Choices(BackgroundDiscovery),
    Resolved(BackgroundTargetBinding),
    Rechecked,
    Pressed(BackgroundPressOutcome),
    Refused(RefusalCode),
    ButtonUnavailable(String),
    Unavailable(EntryReason),
}

impl Reply {
    fn into_entry(self, sampled_mono_us: u64) -> Result<EntryEvidence, DesktopError> {
        let (window, state, reason) = match self {
            Self::Entry {
                window, protected, ..
            } => (
                Some(window),
                if protected {
                    EntryState::Protected
                } else {
                    EntryState::Clear
                },
                None,
            ),
            Self::Unavailable(reason) => (None, EntryState::Unavailable, Some(reason)),
            _ => return Err(transport_error(HelperError::Io)),
        };
        Ok(EntryEvidence {
            window,
            sample: EntryEvidenceRef {
                source: EntrySource::Uia,
                sampled_mono_us,
                state,
                reason,
            },
        })
    }
}

struct Client {
    executable: &'static PathBuf,
    clock_origin: Instant,
}

pub(super) fn provider(clock_origin: Instant) -> Option<Arc<dyn SemanticProvider>> {
    Some(Arc::new(Client {
        executable: HELPER_EXE.get()?,
        clock_origin,
    }))
}

fn transport_error(error: HelperError) -> DesktopError {
    match error {
        HelperError::ContainmentUnavailable => {
            DesktopError::Unavailable("helper_containment_unavailable".into())
        }
        // The coordinator backs off only the failed operation.
        _ => DesktopError::Backend(format!("UIA helper: {error:?}")),
    }
}

impl Client {
    #[cfg(windows)]
    fn privacy() -> Result<crate::config::PrivacyConfig, DesktopError> {
        crate::desktop::driver::semantic_privacy()
            .map(|policy| (*policy).clone())
            .ok_or_else(|| DesktopError::Unavailable("Ambiguous observation policy".into()))
    }

    #[cfg(windows)]
    async fn button(
        &self,
        request: ButtonRequest,
        excluded_apps: &[String],
    ) -> Result<Reply, DesktopError> {
        let (_, reply) = self
            .query(Query::Button {
                request,
                excluded_apps: excluded_apps.to_vec(),
            })
            .await?;
        match reply {
            Reply::Refused(code) => Err(DesktopError::Preflight(code)),
            Reply::ButtonUnavailable(message) => Err(DesktopError::Unavailable(message)),
            Reply::Unavailable(_) => {
                Err(DesktopError::Unavailable("UIA button unavailable".into()))
            }
            reply => Ok(reply),
        }
    }

    async fn query(&self, mut query: Query) -> Result<(u64, Reply), DesktopError> {
        let started = Instant::now();
        let (kind, timeout) = match &query {
            Query::FocusedEntry => (HelperKind::SemanticEntry, STATELESS_TIMEOUT),
            Query::Button { .. } => (HelperKind::SemanticSnapshot, BUTTON_TIMEOUT),
            #[cfg(windows)]
            Query::Editor { .. } => (HelperKind::SemanticEntry, STATELESS_TIMEOUT),
            Query::Snapshot { limits, .. } => (HelperKind::SemanticSnapshot, limits.timeout),
        };
        let mut config = HelperConfig::new(kind, self.executable.clone(), MAX_REQUEST, MAX_REPLY);
        config.args.push(HELPER_ARG.into());
        config.timeout = timeout;
        let helper = OsSupervisor
            .spawn(config, CancellationToken::new())
            .await
            .map_err(transport_error)?;
        if let Query::Snapshot { limits, .. } = &mut query {
            // Leave room for the bounded reply before the supervisor's hard stop.
            let remaining = timeout.saturating_sub(started.elapsed());
            limits.timeout = remaining - remaining / 10;
        }
        let request = serde_json::to_vec(&query).map_err(|_| transport_error(HelperError::Io))?;
        // A conservative local sampling epoch just before handoff. The child
        // measures only its own elapsed time. Never compare process Instants.
        let base_us = self.clock_origin.elapsed().as_micros() as u64;
        helper.send(request).await.map_err(transport_error)?;
        let bytes = helper.receive().await.map_err(transport_error)?;
        #[cfg(windows)]
        if let Query::Snapshot { privacy, .. }
        | Query::Button {
            request: ButtonRequest::Discover { privacy, .. },
            ..
        } = &query
            && crate::desktop::driver::semantic_privacy().as_deref() != Some(privacy)
        {
            return Err(DesktopError::Cancelled);
        }
        let (offset_us, reply): (u64, Reply) =
            serde_json::from_slice(&bytes).map_err(|_| transport_error(HelperError::Io))?;
        Ok((base_us.saturating_add(offset_us), reply))
    }
}

/// Own the transport only for one text action. An unsupported property is
/// still a fresh reply. A broken transport cannot supply a later character.
#[derive(Default)]
pub(crate) struct EditorSession {
    helper: Option<Box<dyn Helper>>,
    serial: u64,
}

impl EditorSession {
    /// Once a character query was sent, a lost or mismatched reply must
    /// stop the remaining text. Never restart the helper mid-action.
    pub(crate) fn interrupted(&self) -> bool {
        self.serial != 0 && self.helper.is_none()
    }

    async fn sample(
        &mut self,
        supervisor: &dyn Supervisor,
        executable: &std::path::Path,
    ) -> Result<Reply, DesktopError> {
        let started = Instant::now();
        let helper = match self.helper.take() {
            Some(helper) => helper,
            None if self.serial == 0 => {
                // The supervisor's framed transport keeps stdin open, bounds
                // each record and monitors the process until this handle drops.
                let mut config = HelperConfig::new(
                    HelperKind::ExternalSurface,
                    executable.into(),
                    8,
                    EDITOR_REPLY_LIMIT,
                );
                config.timeout = STATELESS_TIMEOUT;
                config.args.push(EDITOR_ARG.into());
                supervisor
                    .spawn(config, CancellationToken::new())
                    .await
                    .map_err(transport_error)?
            }
            None => return Err(transport_error(HelperError::Exited)),
        };
        self.serial += 1;
        helper
            .send(self.serial.to_be_bytes().to_vec())
            .await
            .map_err(transport_error)?;
        let bytes = helper.receive().await.map_err(transport_error)?;
        let (serial, reply): (u64, Reply) =
            serde_json::from_slice(&bytes).map_err(|_| transport_error(HelperError::Io))?;
        if serial != self.serial || started.elapsed() >= STATELESS_TIMEOUT {
            return Err(transport_error(HelperError::TimedOut));
        }
        if matches!(
            reply,
            Reply::Entry {
                protected: false,
                ..
            } | Reply::Unavailable(_)
        ) {
            self.helper = Some(helper);
        }
        Ok(reply)
    }
}

fn serve_editor(
    mut input: impl Read,
    mut output: impl Write,
    mut sample: impl FnMut() -> Reply,
) -> io::Result<()> {
    for serial in 1u64.. {
        let mut request = [0; 12];
        if input.read(&mut request[..1])? == 0 {
            return Ok(());
        }
        input.read_exact(&mut request[1..])?;
        if request[..4] != 8u32.to_be_bytes() || request[4..] != serial.to_be_bytes() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let bytes = serde_json::to_vec(&(serial, sample()))?;
        if bytes.len() > EDITOR_REPLY_LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        output.write_all(&(bytes.len() as u32).to_be_bytes())?;
        output.write_all(&bytes)?;
        output.flush()?;
    }
    Ok(())
}

#[cfg(windows)]
impl super::SemanticCoordinator {
    /// Reuse the supervised entry slot and timeout. The child never returns
    /// Name, Value, TextPattern data or the raw ARIA property string.
    pub(crate) async fn focused_editor(
        &self,
        session: Option<&mut EditorSession>,
    ) -> Result<(WindowIdentity, bool, Option<Element>), EntryReason> {
        let client = Client {
            executable: HELPER_EXE.get().ok_or(EntryReason::Unsupported)?,
            clock_origin: Instant::now(),
        };
        let reply = self
            .entry
            .run(STATELESS_TIMEOUT, || {
                Box::pin(async move {
                    match session {
                        Some(session) => session.sample(&OsSupervisor, client.executable).await,
                        None => client
                            .query(Query::Editor { classify: true })
                            .await
                            .map(|(_, reply)| reply),
                    }
                })
            })
            .await
            .map_err(|_| EntryReason::QueryFailed)?;
        match reply {
            Reply::Entry {
                window,
                protected,
                element,
            } => Ok((window, protected, element)),
            Reply::Unavailable(reason) => Err(reason),
            _ => Err(EntryReason::QueryFailed),
        }
    }
}

// AriaProperties is a semicolon-separated key/value list. A partial,
// escaped or contradictory property must never authorize a soft break.
fn aria_bool(properties: &str, key: &str) -> Option<bool> {
    if properties.len() > 4096 || properties.contains(['\\', '\0']) {
        return None;
    }
    let mut result = None;
    for pair in properties.split(';').filter(|p| !p.trim().is_empty()) {
        let (name, value) = pair.split_once('=')?;
        if name.trim().eq_ignore_ascii_case(key) {
            if result.is_some() {
                return None;
            }
            result = Some(value.trim().parse().ok()?);
        }
    }
    result
}

impl SemanticProvider for Client {
    #[cfg(windows)]
    fn discover_buttons<'a>(
        &'a self,
        application: &'a str,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundDiscovery, DesktopError>> {
        Box::pin(async move {
            let request = ButtonRequest::Discover {
                application: application.into(),
                privacy: Self::privacy()?,
            };
            match self.button(request, excluded).await? {
                Reply::Choices(labels) => Ok(labels),
                _ => Err(transport_error(HelperError::Io)),
            }
        })
    }

    #[cfg(windows)]
    fn resolve_press<'a>(
        &'a self,
        application: &'a str,
        label: &'a str,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundTargetBinding, DesktopError>> {
        Box::pin(async move {
            let request = ButtonRequest::Resolve {
                application: application.into(),
                label: label.into(),
            };
            match self.button(request, excluded).await? {
                Reply::Resolved(binding) => Ok(binding),
                _ => Err(transport_error(HelperError::Io)),
            }
        })
    }

    #[cfg(windows)]
    fn recheck_press<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<(), DesktopError>> {
        Box::pin(async move {
            match self
                .button(ButtonRequest::Recheck(binding.clone()), excluded)
                .await?
            {
                Reply::Rechecked => Ok(()),
                _ => Err(transport_error(HelperError::Io)),
            }
        })
    }

    #[cfg(windows)]
    fn press<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        self.press_fenced(
            binding,
            excluded,
            super::PressFence::new(Default::default(), Instant::now() + BUTTON_TIMEOUT),
        )
    }

    #[cfg(windows)]
    fn press_fenced<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
        fence: super::PressFence,
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        Box::pin(async move {
            let Some((permit, deadline_ms)) = InvokePermit::delegate(&fence)? else {
                return Ok(BackgroundPressOutcome::NotDispatched);
            };
            let request = ButtonRequest::Press {
                binding: binding.clone(),
                permit,
                deadline_ms,
            };
            match self.button(request, excluded).await? {
                Reply::Pressed(outcome) => Ok(outcome),
                _ => Err(transport_error(HelperError::Io)),
            }
        })
    }

    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        Box::pin(async move {
            let (sampled_mono_us, reply) = self
                .query(Query::Snapshot {
                    binding,
                    topology_revision,
                    #[cfg(windows)]
                    privacy: Self::privacy()?,
                    excluded_apps: excluded_apps.to_vec(),
                    limits,
                })
                .await?;
            match reply {
                Reply::Snapshot(mut sample) => {
                    sample.sampled_mono_us = sampled_mono_us;
                    Ok(sample)
                }
                Reply::Unavailable(reason) => Err(DesktopError::Unavailable(format!(
                    "UIA snapshot: {reason:?}"
                ))),
                _ => Err(transport_error(HelperError::Io)),
            }
        })
    }

    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        Box::pin(async move {
            let (sampled_mono_us, reply) = self.query(Query::FocusedEntry).await?;
            reply.into_entry(sampled_mono_us)
        })
    }
}

/// Call before CLI parsing, settings or runtime startup. Return the exit code
/// immediately for a helper, otherwise register this executable for the session.
#[cfg(windows)]
pub fn try_run_helper() -> Option<ExitCode> {
    if std::env::args_os().skip(1).eq([EDITOR_ARG]) {
        return Some(match native::editors() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        });
    }
    if !std::env::args_os().skip(1).eq([HELPER_ARG]) {
        let _ = HELPER_EXE.set(std::env::current_exe().ok()?);
        return None;
    }
    Some(
        match serve(io::stdin().lock(), io::stdout().lock(), native::query) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
    )
}

fn serve(
    input: impl BufRead,
    mut output: impl Write,
    run: impl FnOnce(Query) -> (u64, Reply),
) -> io::Result<()> {
    let mut line = Vec::new();
    input
        .take((MAX_REQUEST + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let reply = run(serde_json::from_slice(&line)?);
    serde_json::to_writer(&mut output, &reply)?;
    output.write_all(b"\n")?;
    output.flush()
}

/// Unknown protection is an opaque leaf. Never ask the provider for a
/// potentially private name, even temporarily, before establishing clearance.
fn push_node(
    builder: &mut SnapshotBuilder,
    id: u32,
    parent: Option<u32>,
    password: Result<bool, EntryReason>,
    describe: impl FnOnce(&mut SnapshotBuilder) -> (String, Option<String>, Option<Rect>),
) -> bool {
    let (state, (role, name, bounds)) = match password {
        Ok(false) if builder.can_continue() => (EntryState::Clear, describe(builder)),
        Ok(true) => (EntryState::Protected, ("password".into(), None, None)),
        _ => (EntryState::Unavailable, ("unknown".into(), None, None)),
    };
    builder.push(
        SemanticNode {
            id,
            parent,
            role,
            name,
            bounds,
            protected: false,
        },
        state,
    ) && state == EntryState::Clear
}

/// Map UIA control type IDs to canonical locale-independent role names
/// expected by `preview.rs`, falling back to the localized string otherwise.
fn canonical_uia_role(control_type_id: i32, localized_fallback: String) -> String {
    match control_type_id {
        50000 => "push button".into(),
        50002 => "check box".into(),
        50003 => "combo box".into(),
        50004 => "text".into(),
        50005 => "link".into(),
        50007 => "list item".into(),
        50011 => "menu item".into(),
        50013 => "radio button".into(),
        50019 => "page tab".into(),
        50020 => "label".into(),
        50021 => "tool bar".into(),
        50024 => "tree item".into(),
        50026 => "group".into(),
        50032 => "window".into(),
        50033 => "pane".into(),
        _ => localized_fallback,
    }
}

/// Non-text-entry UIA control types for which `UIA_IsPasswordPropertyId`
/// legitimately returns `NotSupported` (`EntryReason::Unsupported`).
/// Text-entry (`Edit`, `Document`, `ComboBox`), `Custom`, and unknown types
/// always fail closed.
fn is_non_password_uia_control(control_type_id: i32) -> bool {
    matches!(
        control_type_id,
        50000 // Button
            | 50002 // CheckBox
            | 50005 // Hyperlink
            | 50007 // ListItem
            | 50008 // List
            | 50009 // Menu
            | 50010 // MenuBar
            | 50011 // MenuItem
            | 50013 // RadioButton
            | 50018 // Tab
            | 50019 // TabItem
            | 50020 // Text
            | 50021 // ToolBar
            | 50023 // Tree
            | 50024 // TreeItem
            | 50026 // Group
            | 50032 // Window
            | 50033 // Pane
    )
}

fn classify_snapshot_password(
    result: Result<bool, EntryReason>,
    control_type_id: Option<i32>,
) -> Result<bool, EntryReason> {
    match result {
        Err(EntryReason::Unsupported)
            if control_type_id.is_some_and(is_non_password_uia_control) =>
        {
            Ok(false)
        }
        other => other,
    }
}

#[test]
fn prop_uia_canonical_role_is_locale_independent_and_preserves_password_fail_closed() {
    assert_eq!(canonical_uia_role(50000, "按钮".into()), "push button");
    assert_eq!(canonical_uia_role(50011, "菜单项".into()), "menu item");
    assert_eq!(canonical_uia_role(50019, "选项卡项".into()), "page tab");
    assert_eq!(canonical_uia_role(50005, "超链接".into()), "link");
    assert_eq!(canonical_uia_role(50020, "文本".into()), "label");
    assert_eq!(canonical_uia_role(50004, "编辑".into()), "text");
    assert_eq!(canonical_uia_role(50099, "自定义".into()), "自定义");

    for non_pw in [50000, 50002, 50005, 50011, 50019, 50020, 50026, 50032, 50033] {
        assert_eq!(
            classify_snapshot_password(Err(EntryReason::Unsupported), Some(non_pw)),
            Ok(false)
        );
        assert_eq!(
            classify_snapshot_password(Ok(true), Some(non_pw)),
            Ok(true)
        );
        assert_eq!(
            classify_snapshot_password(Err(EntryReason::AccessDenied), Some(non_pw)),
            Err(EntryReason::AccessDenied)
        );
    }
    for sensitive_or_unknown in [Some(50004), Some(50030), Some(50003), Some(50025), None] {
        assert_eq!(
            classify_snapshot_password(Err(EntryReason::Unsupported), sensitive_or_unknown),
            Err(EntryReason::Unsupported)
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonPasswordClearance {
    Clear,
    Protected,
    Incomplete,
}

/// UIA returns NotSupported (`EntryReason::Unsupported`) for `IsPassword` on
/// non-edit controls such as top-level windows, panes, and buttons when
/// `ignoreDefaultValue` is true. Only a confirmed `true` blocks the walk, and
/// only genuine query/access failures mark traversal incomplete.
fn classify_button_password(result: Result<bool, EntryReason>) -> ButtonPasswordClearance {
    match result {
        Ok(false) | Err(EntryReason::Unsupported) => ButtonPasswordClearance::Clear,
        Ok(true) => ButtonPasswordClearance::Protected,
        Err(_) => ButtonPasswordClearance::Incomplete,
    }
}

/// A button that does not implement `InvokePattern` (for example a toggle or
/// dropdown button) can return `NotSupported` when `ignoreDefaultValue` is
/// true. Skip it as non-invokable instead of aborting traversal for the window.
fn classify_button_invokable(result: Result<bool, EntryReason>) -> Option<bool> {
    match result {
        Ok(available) => Some(available),
        Err(EntryReason::Unsupported) => Some(false),
        Err(_) => None,
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use crate::desktop::{
        CheckResult, EntryPlatform,
        focus::executable_basename,
        matches_app,
        preflight::check_integrity,
        semantic::{
            self,
            buttons::{self, Buttons},
        },
        win32,
    };
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::Win32::{
        Foundation::{E_ACCESSDENIED, HWND},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            Variant::{VARIANT, VT_BOOL},
        },
        UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
            IUIAutomationTreeWalker, UIA_ButtonControlTypeId, UIA_ComboBoxControlTypeId,
            UIA_DocumentControlTypeId, UIA_E_NOTSUPPORTED, UIA_EditControlTypeId,
            UIA_HasKeyboardFocusPropertyId, UIA_InvokePatternId,
            UIA_IsInvokePatternAvailablePropertyId, UIA_IsPasswordPropertyId, UIA_PROPERTY_ID,
        },
    };
    use windows_sys::Win32::{
        Foundation::{FILETIME, HANDLE, LPARAM},
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
            SECURITY_MAX_SID_SIZE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
        },
        System::{
            SystemInformation::GetTickCount64,
            Threading::{
                GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId},
    };

    fn reason(error: windows::core::Error) -> EntryReason {
        match error.code() {
            E_ACCESSDENIED => EntryReason::AccessDenied,
            code if code.0 as u32 == UIA_E_NOTSUPPORTED => EntryReason::Unsupported,
            _ => EntryReason::QueryFailed,
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct WindowPin {
        hwnd: HWND,
        pid: u32,
        start: u64,
        integrity: u32,
    }

    fn integrity(process: HANDLE) -> Option<u32> {
        #[repr(C)]
        struct Label {
            header: TOKEN_MANDATORY_LABEL,
            sid: [u8; SECURITY_MAX_SID_SIZE as usize],
        }
        let mut label = Label {
            header: Default::default(),
            sid: [0; SECURITY_MAX_SID_SIZE as usize],
        };
        let mut token = std::ptr::null_mut();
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

    fn pid(hwnd: HWND) -> Option<u32> {
        let mut id = 0;
        let thread = unsafe { GetWindowThreadProcessId(hwnd.0, &mut id) };
        (thread != 0 && id != 0).then_some(id)
    }

    impl WindowPin {
        fn read(
            hwnd: HWND,
            application: &str,
            excluded: &[String],
            discovery: Option<&crate::config::PrivacyConfig>,
        ) -> Result<Option<Self>, DesktopError> {
            let Some(id) = pid(hwnd) else { return Ok(None) };
            let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id) };
            if process.is_null() {
                return Ok(None);
            }
            let process = unsafe { OwnedHandle::from_raw_handle(process) };
            let handle = process.as_raw_handle();
            let mut path = vec![0u16; 32768];
            let mut len = path.len() as u32;
            if unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) } == 0 {
                return Ok(None);
            }
            let Some(name) = String::from_utf16(&path[..len as usize])
                .ok()
                .and_then(|s| executable_basename(&s))
                .filter(|s| matches_app(EntryPlatform::Windows, application, s))
            else {
                return Ok(None);
            };
            if semantic::app_excluded(excluded, || Some(&name))
                || win32::excluded_class(hwnd.0, excluded)
                // Discovery discloses labels. Classify shell surfaces using the
                // native executable, even when the caller omitted its suffix.
                || discovery.is_some_and(|privacy| {
                    win32::visibility(
                        &format!("{:p}", hwnd.0),
                        Some(&name),
                        crate::control::policy::ObservationAllowlist(privacy),
                    ) != crate::desktop::VisibilityOutcome::Allowed
                })
            {
                return Err(DesktopError::Unavailable("Application excluded".into()));
            }
            let mut created = FILETIME::default();
            if unsafe {
                GetProcessTimes(
                    handle,
                    &mut created,
                    &mut FILETIME::default(),
                    &mut FILETIME::default(),
                    &mut FILETIME::default(),
                )
            } == 0
                || pid(hwnd) != Some(id)
                || !win32::visible(hwnd.0)
            {
                return Err(semantic::stale_button());
            }
            let start =
                (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
            let level = integrity(handle);
            if check_integrity(integrity(unsafe { GetCurrentProcess() }), level)
                != CheckResult::Matched
            {
                return Err(DesktopError::Preflight(RefusalCode::InputUnavailable));
            }
            Ok(Some(Self {
                hwnd,
                pid: id,
                start,
                integrity: level.ok_or_else(buttons::incomplete)?,
            }))
        }

        fn binding(
            self,
            application: &str,
            label: &str,
            runtime: &[i32],
        ) -> BackgroundTargetBinding {
            BackgroundTargetBinding {
                application: application.to_owned(),
                pid: self.pid,
                label: label.to_owned(),
                window_id: Some(format!("{:p}", self.hwnd.0)),
                element_token: format!("{}:{}:{runtime:?}", self.start, self.integrity),
                destructive_or_ambiguous: false,
                webview_interior: false,
            }
        }
    }

    fn windows() -> Result<Vec<HWND>, DesktopError> {
        unsafe extern "system" fn collect(raw: HANDLE, param: LPARAM) -> i32 {
            let out = unsafe { &mut *(param as *mut Vec<HWND>) };
            if win32::visible(raw) {
                if out.len() >= buttons::MAX_NODES {
                    return 0;
                }
                out.push(HWND(raw));
            }
            1
        }
        let mut out = Vec::<HWND>::new();
        if unsafe { EnumWindows(Some(collect), std::ptr::from_mut(&mut out) as LPARAM) } == 0 {
            return Err(buttons::incomplete());
        }
        Ok(out)
    }

    fn unreadable<T>(_: T) -> DesktopError {
        buttons::incomplete()
    }

    fn check_password(
        uia: &IUIAutomation,
        element: &IUIAutomationElement,
    ) -> Result<(), DesktopError> {
        match classify_button_password(boolean(uia, element, UIA_IsPasswordPropertyId, || true)) {
            ButtonPasswordClearance::Clear => Ok(()),
            ButtonPasswordClearance::Protected => Err(buttons::protected()),
            ButtonPasswordClearance::Incomplete => Err(buttons::incomplete()),
        }
    }

    fn web_view(element: &IUIAutomationElement) -> Result<bool, DesktopError> {
        let framework = unsafe { element.CurrentFrameworkId() }.map_err(unreadable)?;
        let class = unsafe { element.CurrentClassName() }.map_err(unreadable)?;
        if framework.len() > 256 || class.len() > 256 {
            return Err(buttons::incomplete());
        }
        let class = class.to_string().to_ascii_lowercase();
        Ok(matches!(
            framework.to_string().to_ascii_lowercase().as_str(),
            "chrome" | "chromium" | "edge" | "webview2" | "electron" | "webkit" | "gecko"
        ) || class.contains("webview")
            || class.starts_with("chrome_renderwidgethost"))
    }

    fn adjacent(
        result: windows::core::Result<IUIAutomationElement>,
    ) -> Result<Option<IUIAutomationElement>, DesktopError> {
        match result {
            Ok(item) => Ok(Some(item)),
            Err(error) if error.code().is_ok() => Ok(None),
            Err(_) => Err(buttons::incomplete()),
        }
    }

    struct Candidate {
        window: WindowPin,
        element: IUIAutomationElement,
    }

    impl Candidate {
        // Runtime IDs are scoped to a provider. Recheck the raw ancestors as
        // well, since a live control can have moved to another HWND.
        fn check_window(&self, uia: &IUIAutomation) -> Result<(), DesktopError> {
            let root = unsafe { uia.ElementFromHandle(self.window.hwnd) }.map_err(unreadable)?;
            let walker = unsafe { uia.RawViewWalker() }.map_err(unreadable)?;
            let mut item = self.element.clone();
            for _ in 0..buttons::MAX_NODES {
                check_password(uia, &item)?;
                if unsafe { item.CurrentControlType() }.map_err(unreadable)?
                    == UIA_DocumentControlTypeId
                    || web_view(&item)?
                {
                    return Err(semantic::web_content());
                }
                if unsafe { item.CurrentProcessId() }.map_err(unreadable)? as u32 != self.window.pid
                {
                    return Err(semantic::stale_button());
                }
                if unsafe { uia.CompareElements(&root, &item) }
                    .map_err(unreadable)?
                    .as_bool()
                {
                    return Ok(());
                }
                item = unsafe { walker.GetParentElement(&item) }.map_err(unreadable)?;
            }
            Err(buttons::incomplete())
        }

        fn identity(
            &self,
            uia: &IUIAutomation,
            application: &str,
        ) -> Result<BackgroundTargetBinding, DesktopError> {
            let element = &self.element;
            let runtime = runtime_id(element).ok_or_else(semantic::stale_button)?;
            if unsafe { element.CurrentProcessId() }.map_err(unreadable)? as u32 != self.window.pid
                || unsafe { element.CurrentControlType() }.map_err(unreadable)?
                    != UIA_ButtonControlTypeId
                || !unsafe { element.CurrentIsEnabled() }
                    .map_err(unreadable)?
                    .as_bool()
                || web_view(element)?
            {
                return Err(semantic::stale_button());
            }
            check_password(uia, element)?;
            let name = unsafe { element.CurrentName() }.map_err(unreadable)?;
            if name.len() > semantic::MAX_DISCOVERY_BYTES {
                return Err(buttons::incomplete());
            }
            let name = String::from_utf16(&name).map_err(unreadable)?;
            Ok(self.window.binding(application, &name, &runtime))
        }
    }

    fn buttons(
        uia: &IUIAutomation,
        application: &str,
        label: Option<&str>,
        excluded: &[String],
        discovery: Option<&crate::config::PrivacyConfig>,
    ) -> Result<Buttons<(BackgroundTargetBinding, Candidate)>, DesktopError> {
        semantic::check_application(application, excluded)?;
        let walker = unsafe { uia.RawViewWalker() }.map_err(unreadable)?;
        let mut buttons = Buttons::new(application, label);
        let mut candidates = Vec::new();
        let mut remaining = buttons::MAX_NODES;
        let mut process = None;
        for hwnd in windows()? {
            let Some(window) = WindowPin::read(hwnd, application, excluded, discovery)? else {
                continue;
            };
            if process
                .replace(window.pid)
                .is_some_and(|id| id != window.pid)
            {
                return Err(buttons::multiple());
            }
            let mut element = unsafe { uia.ElementFromHandle(hwnd) }.map_err(unreadable)?;
            if unsafe { element.CurrentNativeWindowHandle() }.map_err(unreadable)? != hwnd {
                return Err(semantic::stale_button());
            }
            let mut parents = Vec::new();
            // Use the raw ancestry. A filtered view can bypass a protected
            // container or expose page content as native buttons.
            'tree: loop {
                if remaining == 0 {
                    return Err(buttons::incomplete());
                }
                remaining -= 1;
                let kind = unsafe { element.CurrentControlType() }.map_err(unreadable)?;
                if kind == UIA_DocumentControlTypeId || web_view(&element)? {
                    buttons.web = true;
                } else {
                    if unsafe { element.CurrentProcessId() }.map_err(unreadable)? as u32
                        != window.pid
                    {
                        return Err(semantic::stale_button());
                    }
                    check_password(uia, &element)?;
                    if kind == UIA_ButtonControlTypeId
                        && unsafe { element.CurrentIsEnabled() }
                            .map_err(unreadable)?
                            .as_bool()
                        && classify_button_invokable(boolean(
                            uia,
                            &element,
                            UIA_IsInvokePatternAvailablePropertyId,
                            || true,
                        ))
                        .ok_or_else(buttons::incomplete)?
                    {
                        candidates.push(Candidate {
                            window,
                            element: element.clone(),
                        });
                    }
                    if let Some(child) = adjacent(unsafe { walker.GetFirstChildElement(&element) })?
                    {
                        parents.push(element);
                        element = child;
                        continue;
                    }
                }
                while !parents.is_empty() {
                    if let Some(next) = adjacent(unsafe { walker.GetNextSiblingElement(&element) })?
                    {
                        element = next;
                        continue 'tree;
                    }
                    element = parents.pop().unwrap();
                }
                break;
            }
        }
        if process.is_none() {
            return Err(DesktopError::Unavailable(
                "UIA application unavailable".into(),
            ));
        }
        for candidate in candidates {
            let pin = candidate.identity(uia, application)?;
            let label = pin.label.clone();
            buttons.consider(&label, (pin, candidate))?;
        }
        Ok(buttons)
    }

    fn button_request(
        uia: &IUIAutomation,
        request: ButtonRequest,
        excluded: &[String],
    ) -> Result<Reply, DesktopError> {
        let (expected, dispatch) = match request {
            ButtonRequest::Discover {
                application,
                privacy,
            } => {
                return buttons(uia, &application, None, excluded, Some(&privacy))?
                    .discovery()
                    .map(Reply::Choices);
            }
            ButtonRequest::Resolve { application, label } => {
                let (pin, _) =
                    buttons(uia, &application, Some(&label), excluded, None)?.selected()?;
                return Ok(Reply::Resolved(pin));
            }
            ButtonRequest::Recheck(pin) => (pin, None),
            ButtonRequest::Press {
                binding,
                permit,
                deadline_ms,
            } => (binding, Some((permit, deadline_ms))),
        };
        expected.check(excluded)?;
        let (pin, candidate) = buttons(
            uia,
            &expected.application,
            Some(&expected.label),
            excluded,
            None,
        )?
        .selected()?;
        if pin != expected {
            return Err(semantic::stale_button());
        }
        let pattern: IUIAutomationInvokePattern =
            unsafe { candidate.element.GetCurrentPatternAs(UIA_InvokePatternId) }
                .map_err(unreadable)?;
        candidate.check_window(uia)?;
        if candidate.identity(uia, &expected.application)? != expected
            || WindowPin::read(candidate.window.hwnd, &expected.application, excluded, None)?
                != Some(candidate.window)
        {
            return Err(semantic::stale_button());
        }
        let Some((id, deadline)) = dispatch else {
            return Ok(Reply::Rechecked);
        };
        let Some(permit) = InvokePermit::open(id) else {
            return Ok(Reply::Pressed(BackgroundPressOutcome::NotDispatched));
        };
        if unsafe { GetTickCount64() } >= deadline || !permit.claim() {
            return Ok(Reply::Pressed(BackgroundPressOutcome::NotDispatched));
        }
        let outcome = match unsafe { pattern.Invoke() } {
            Ok(()) => BackgroundPressOutcome::AppliedUnverified,
            Err(_) => BackgroundPressOutcome::Uncertain,
        };
        Ok(Reply::Pressed(outcome))
    }

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    fn automation() -> Result<(IUIAutomation, Apartment), EntryReason> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(reason)?;
        let apartment = Apartment;
        let uia = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(reason)?;
        Ok((uia, apartment))
    }

    pub(super) fn editors() -> io::Result<()> {
        let (uia, _apartment) = automation().map_err(|_| io::ErrorKind::Other)?;
        let result = serve_editor(io::stdin().lock(), io::stdout().lock(), || {
            focused_entry(&uia, Some(false)).unwrap_or_else(Reply::Unavailable)
        });
        drop(uia);
        result
    }

    pub(super) fn query(request: Query) -> (u64, Reply) {
        let started = Instant::now();
        let (uia, _apartment) = match automation() {
            Ok(session) => session,
            Err(reason) => return (0, Reply::Unavailable(reason)),
        };
        let sampled = started.elapsed().as_micros() as u64;
        let reply = match request {
            Query::Button {
                request,
                excluded_apps,
            } => Ok(match button_request(&uia, request, &excluded_apps) {
                Ok(reply) => reply,
                Err(DesktopError::Preflight(code)) => Reply::Refused(code),
                Err(DesktopError::Unavailable(message)) => Reply::ButtonUnavailable(message),
                Err(_) => Reply::Unavailable(EntryReason::QueryFailed),
            }),
            Query::FocusedEntry => focused_entry(&uia, None),
            Query::Editor { classify } => focused_entry(&uia, Some(classify)),
            Query::Snapshot {
                binding,
                topology_revision,
                privacy,
                excluded_apps,
                limits,
            } => snapshot(
                &uia,
                started,
                binding,
                topology_revision,
                &privacy,
                &excluded_apps,
                limits,
            ),
        };
        drop(uia);
        (sampled, reply.unwrap_or_else(Reply::Unavailable))
    }

    fn snapshot(
        uia: &IUIAutomation,
        started: Instant,
        binding: SurfaceBindingRef,
        revision: u64,
        privacy: &crate::config::PrivacyConfig,
        excluded_apps: &[String],
        mut limits: SnapshotLimits,
    ) -> Result<Reply, EntryReason> {
        let (hwnd, window) = win32::foreground_identity().ok_or(EntryReason::NoValue)?;
        if win32::excluded_class(hwnd, excluded_apps)
            || win32::visibility(
                &window.id,
                window.app.as_deref(),
                crate::control::policy::ObservationAllowlist(privacy),
            ) != crate::desktop::VisibilityOutcome::Allowed
        {
            return Err(EntryReason::Excluded);
        }
        // Bound the JSON record even with worst-case escaping.
        limits.nodes = limits.nodes.min(4096);
        limits.string_bytes = limits.string_bytes.min(128 * 1024);
        limits.timeout = limits.timeout.saturating_sub(started.elapsed());
        let mut builder = SnapshotBuilder::new(
            binding,
            revision,
            window.clone(),
            excluded_apps,
            limits,
            started,
        )
        .map_err(|_| EntryReason::Excluded)?;
        if builder.can_continue() {
            let root = unsafe { uia.ElementFromHandle(HWND(hwnd)) }.map_err(reason)?;
            if builder.can_continue() {
                let walker = unsafe { uia.RawViewWalker() }.map_err(reason)?;
                traverse(uia, &walker, root, &mut builder);
            }
        }
        if !same_foreground(&window) {
            return Err(EntryReason::FocusChanged);
        }
        Ok(Reply::Snapshot(builder.finish()))
    }

    fn same_foreground(expected: &WindowIdentity) -> bool {
        win32::foreground_identity().is_some_and(|(_, now)| now == *expected)
    }

    fn boolean(
        uia: &IUIAutomation,
        element: &IUIAutomationElement,
        property: UIA_PROPERTY_ID,
        mut budget: impl FnMut() -> bool,
    ) -> Result<bool, EntryReason> {
        if !budget() {
            return Err(EntryReason::Timeout);
        }
        // ignoreDefaultValue must be true. Otherwise unsupported IsPassword
        // can be indistinguishable from a provider-supplied false.
        let value = unsafe { element.GetCurrentPropertyValueEx(property, true) }.map_err(reason)?;
        if !budget() {
            return Err(EntryReason::Timeout);
        }
        checked_boolean(uia, &value)
    }

    fn checked_boolean(uia: &IUIAutomation, value: &VARIANT) -> Result<bool, EntryReason> {
        if unsafe { uia.CheckNotSupported(value) }
            .map_err(reason)?
            .as_bool()
        {
            return Err(EntryReason::Unsupported);
        }
        if value.vt() != VT_BOOL {
            return Err(EntryReason::NoValue);
        }
        bool::try_from(value).map_err(reason)
    }

    fn runtime_id(focus: &IUIAutomationElement) -> Option<Vec<i32>> {
        use windows::Win32::System::{Ole::*, Variant::VT_I4};
        // GetRuntimeId transfers ownership of a one-dimensional integer array.
        // Bound both iteration and the private reply, and free it on every exit.
        unsafe {
            let array = focus.GetRuntimeId().ok()?;
            if array.is_null() {
                return None;
            }
            let id = (|| {
                if SafeArrayGetDim(array) != 1
                    || SafeArrayGetVartype(array).ok()? != VT_I4
                    || SafeArrayGetElemsize(array) != size_of::<i32>() as u32
                {
                    return None;
                }
                let first = SafeArrayGetLBound(array, 1).ok()?;
                let last = SafeArrayGetUBound(array, 1).ok()?;
                if !(0..64).contains(&last.checked_sub(first)?) {
                    return None;
                }
                (first..=last)
                    .map(|i| {
                        let mut value = 0i32;
                        SafeArrayGetElement(array, &i, (&raw mut value).cast()).ok()?;
                        Some(value)
                    })
                    .collect()
            })();
            let _ = SafeArrayDestroy(array);
            id
        }
    }

    fn editor(uia: &IUIAutomation, focus: &IUIAutomationElement, classify: bool) -> Element {
        use windows::Win32::UI::Accessibility::{
            UIA_IsEnabledPropertyId, UIA_ValueIsReadOnlyPropertyId,
        };
        let enabled = boolean(uia, focus, UIA_IsEnabledPropertyId, || true);
        let readonly = boolean(uia, focus, UIA_ValueIsReadOnlyPropertyId, || true);
        let mut element = Element {
            runtime_id: runtime_id(focus).unwrap_or_default(),
            read_only: enabled == Ok(false) || readonly == Ok(true),
            editable: false,
            multiline: None,
        };
        if classify && !element.read_only {
            let kind = unsafe { focus.CurrentControlType() }.ok();
            let role = unsafe { focus.CurrentAriaRole() }
                .ok()
                .filter(|s| s.len() <= 64)
                .and_then(|s| String::from_utf16(&s).ok())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let properties = unsafe { focus.CurrentAriaProperties() }
                .ok()
                .filter(|s| s.len() <= 4096)
                .and_then(|s| String::from_utf16(&s).ok())
                .unwrap_or_default();
            element.read_only = aria_bool(&properties, "readonly") == Some(true)
                || aria_bool(&properties, "disabled") == Some(true);
            element.editable = enabled == Ok(true)
                && (kind == Some(UIA_EditControlTypeId)
                    || role == "textbox"
                    || (kind == Some(UIA_DocumentControlTypeId) && readonly == Ok(false)));
            element.multiline = if kind == Some(UIA_ComboBoxControlTypeId)
                || matches!(role.as_str(), "searchbox" | "combobox" | "url")
            {
                Some(false)
            } else {
                aria_bool(&properties, "multiline")
            };
        }
        element
    }

    fn focused_entry(uia: &IUIAutomation, classify: Option<bool>) -> Result<Reply, EntryReason> {
        let (_, window) = win32::foreground_identity().ok_or(EntryReason::NoValue)?;
        let focus = unsafe { uia.GetFocusedElement() }.map_err(reason)?;
        let protected = boolean(uia, &focus, UIA_IsPasswordPropertyId, || true)?;
        let mut element = None;
        // Retain a positive finding even if subsequent focus checks would fail.
        if !protected {
            if !boolean(uia, &focus, UIA_HasKeyboardFocusPropertyId, || true)?
                || Some(unsafe { focus.CurrentProcessId() }.map_err(reason)? as u32)
                    != window.process_id
            {
                return Err(EntryReason::FocusChanged);
            }
            element = classify.map(|classify| editor(uia, &focus, classify));
            let current = unsafe { uia.GetFocusedElement() }.map_err(reason)?;
            if !unsafe { uia.CompareElements(&focus, &current) }
                .map_err(reason)?
                .as_bool()
                || !same_foreground(&window)
            {
                return Err(EntryReason::FocusChanged);
            }
        }
        Ok(Reply::Entry {
            window,
            protected,
            element,
        })
    }

    fn describe(
        element: &IUIAutomationElement,
        builder: &mut SnapshotBuilder,
    ) -> (String, Option<String>, Option<Rect>) {
        // Bound conversion too. One extra UTF-16 unit lets SnapshotBuilder
        // detect an oversized string and truncate it at a UTF-8 boundary.
        let max = builder.limits.string_bytes + 1;
        let text = |s: windows::core::BSTR| String::from_utf16_lossy(&s[..s.len().min(max)]);
        let localized = unsafe { element.CurrentLocalizedControlType() }
            .map(text)
            .unwrap_or_default();
        let role = unsafe { element.CurrentControlType() }
            .ok()
            .map_or_else(|| localized.clone(), |k| canonical_uia_role(k.0, localized));
        // Some providers put editable text in Name. Skip it for text-entry
        // controls and for controls whose type cannot be established.
        let name = if builder.can_continue()
            && let Ok(kind) = unsafe { element.CurrentControlType() }
            && kind != UIA_EditControlTypeId
            && kind != UIA_DocumentControlTypeId
            && kind != UIA_ComboBoxControlTypeId
            && builder.can_continue()
        {
            unsafe { element.CurrentName() }
                .ok()
                .map(text)
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let bounds = builder
            .can_continue()
            .then(|| unsafe { element.CurrentBoundingRectangle() }.ok())
            .flatten()
            .filter(|r| r.left < r.right && r.top < r.bottom)
            .map(|r| Rect {
                x: r.left,
                y: r.top,
                width: r.right.abs_diff(r.left),
                height: r.bottom.abs_diff(r.top),
            });
        (role, name, bounds)
    }

    fn neighbor(
        builder: &mut SnapshotBuilder,
        read: impl FnOnce() -> windows::core::Result<IUIAutomationElement>,
    ) -> Option<IUIAutomationElement> {
        if !builder.can_continue() {
            return None;
        }
        // A successful null interface (end of this branch) is Error::empty
        // in windows-rs. Actual failing HRESULTs mean incomplete traversal.
        read()
            .inspect_err(|error| builder.snapshot.truncated |= error.code().is_err())
            .ok()
    }

    fn traverse(
        uia: &IUIAutomation,
        walker: &IUIAutomationTreeWalker,
        mut element: IUIAutomationElement,
        builder: &mut SnapshotBuilder,
    ) {
        // Walk the raw tree parent-first. A filtered walker could skip a
        // protected ancestor. Keep only the current path, never a subtree.
        let mut parents: Vec<(IUIAutomationElement, u32)> = Vec::new();
        let mut id = 0;
        while builder.can_continue() {
            id += 1;
            let kind = unsafe { element.CurrentControlType() }.ok().map(|k| k.0);
            let password = classify_snapshot_password(
                boolean(uia, &element, UIA_IsPasswordPropertyId, || {
                    builder.can_continue()
                }),
                kind,
            );
            builder.snapshot.truncated |= password.is_err();
            let parent = parents.last().map(|(_, id)| *id);
            if push_node(builder, id, parent, password, |b| describe(&element, b))
                && let Some(child) =
                    neighbor(builder, || unsafe { walker.GetFirstChildElement(&element) })
            {
                parents.push((element, id));
                element = child;
                continue;
            }
            loop {
                if parents.is_empty() || !builder.can_continue() {
                    return;
                }
                if let Some(next) = neighbor(builder, || unsafe {
                    walker.GetNextSiblingElement(&element)
                }) {
                    element = next;
                    break;
                }
                element = parents.pop().unwrap().0;
            }
        }
    }

    #[test]
    fn uia_sentinel_empty_and_coercible_integers_are_not_false() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .unwrap();
        let _apartment = Apartment;
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let unsupported = unsafe { uia.ReservedNotSupportedValue() }.unwrap();
        assert_eq!(
            checked_boolean(&uia, &unsupported.into()),
            Err(EntryReason::Unsupported)
        );
        for value in [VARIANT::default(), VARIANT::from(0i32)] {
            assert_eq!(checked_boolean(&uia, &value), Err(EntryReason::NoValue));
        }
        for value in [false, true] {
            assert_eq!(checked_boolean(&uia, &value.into()), Ok(value));
        }
    }

    #[test]
    fn uia_button_classifiers_accept_not_supported_sentinel() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .unwrap();
        let _apartment = Apartment;
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let unsupported = unsafe { uia.ReservedNotSupportedValue() }.unwrap();
        let sentinel = checked_boolean(&uia, &unsupported.into());
        assert_eq!(
            classify_button_password(sentinel),
            ButtonPasswordClearance::Clear
        );
        assert_eq!(classify_button_invokable(sentinel), Some(false));
        assert_eq!(
            classify_button_password(checked_boolean(&uia, &false.into())),
            ButtonPasswordClearance::Clear
        );
        assert_eq!(
            classify_button_password(checked_boolean(&uia, &true.into())),
            ButtonPasswordClearance::Protected
        );
        assert_eq!(
            classify_button_password(checked_boolean(&uia, &VARIANT::default())),
            ButtonPasswordClearance::Incomplete
        );
        assert_eq!(
            classify_button_invokable(checked_boolean(&uia, &true.into())),
            Some(true)
        );
        assert_eq!(
            classify_button_invokable(checked_boolean(&uia, &false.into())),
            Some(false)
        );
        assert_eq!(
            classify_button_invokable(checked_boolean(&uia, &VARIANT::default())),
            None
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn only_one_side_can_claim_the_helper_entry_permit() {
        use crate::desktop::semantic::PressFence;
        for (invoked, cancel_first) in [(true, true), (false, true), (true, false), (false, false)]
        {
            let owner = CancellationToken::new();
            let fence =
                PressFence::new(owner.child_token(), Instant::now() + Duration::from_secs(1));
            let (id, _) = InvokePermit::delegate(&fence).unwrap().unwrap();
            let helper = InvokePermit::open(id).unwrap();
            if invoked {
                assert!(helper.claim());
            }
            if cancel_first {
                owner.cancel();
                // The parent has not polled press_cancellable or closed the fence.
                assert!(!helper.claim());
            }
            if invoked {
                assert_eq!(fence.close(), BackgroundPressOutcome::Uncertain);
            } else {
                assert_eq!(fence.close(), BackgroundPressOutcome::NotDispatched);
            }
            assert!(!helper.claim());
        }
    }

    #[test]
    fn aria_multiline_requires_one_complete_bounded_property() {
        let parse = |s: &str| aria_bool(s, "multiline");
        assert_eq!(parse("required=true;multiline=true;"), Some(true));
        assert_eq!(parse("multiline=false"), Some(false));
        for raw in [
            "notmultiline=true",
            "aria-multiline=true",
            "x=multiline=true",
            "multiline=trueish",
            "multiline=true;multiline=false",
            "x=a\\;multiline=true",
            "multiline=1",
        ] {
            assert_eq!(parse(raw), None, "{raw}");
        }
        assert_eq!(
            parse(&format!("multiline=true;x={}", "a".repeat(4096))),
            None
        );
    }

    fn window() -> WindowIdentity {
        WindowIdentity {
            id: "0x42".into(),
            app: Some("editor.exe".into()),
            process_id: Some(7),
            lifetime: None,
        }
    }

    fn editor_reply(protected: bool) -> Reply {
        Reply::Entry {
            window: window(),
            protected,
            #[cfg(windows)]
            element: None,
        }
    }

    #[test]
    fn editor_wire_samples_each_request_and_rejects_replay_or_truncation() {
        let record = |n: u64| [8u32.to_be_bytes().as_slice(), &n.to_be_bytes()].concat();
        let mut samples = 0;
        let mut output = Vec::new();
        let requests = [record(1), record(2)].concat();
        serve_editor(requests.as_slice(), &mut output, || {
            samples += 1;
            editor_reply(samples == 2)
        })
        .unwrap();
        assert_eq!(samples, 2);
        let mut input = output.as_slice();
        for i in 1..=2 {
            let mut size = [0; 4];
            input.read_exact(&mut size).unwrap();
            let (bytes, rest) = input.split_at(u32::from_be_bytes(size) as usize);
            let (serial, reply): (u64, Reply) = serde_json::from_slice(bytes).unwrap();
            assert_eq!(serial, i);
            assert!(matches!(reply, Reply::Entry { protected, .. } if protected == (i == 2)));
            input = rest;
        }
        assert!(input.is_empty());
        for request in [record(2), record(1)[..11].to_vec(), vec![0; 12]] {
            assert!(serve_editor(request.as_slice(), io::sink(), || panic!()).is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn editor_transport_never_restarts_or_replays_a_failed_unit() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        #[derive(Clone, Copy)]
        enum End {
            Protected,
            UnsupportedThenProtected,
            Exit,
            Timeout,
            Replay,
        }
        struct Fixture {
            end: End,
            starts: AtomicUsize,
            requests: Arc<AtomicUsize>,
            stopped: CancellationToken,
        }
        struct Process(End, Arc<AtomicUsize>, CancellationToken);
        impl Supervisor for Fixture {
            fn spawn(
                &self,
                config: HelperConfig,
                _: CancellationToken,
            ) -> BoxFuture<'_, Result<Box<dyn Helper>, HelperError>> {
                assert_eq!(config.kind, HelperKind::ExternalSurface);
                assert_eq!(config.timeout, STATELESS_TIMEOUT);
                self.starts.fetch_add(1, SeqCst);
                let process = Process(self.end, self.requests.clone(), self.stopped.clone());
                Box::pin(async move { Ok(Box::new(process) as Box<dyn Helper>) })
            }
        }
        impl Drop for Process {
            fn drop(&mut self) {
                self.cancel();
            }
        }
        impl Helper for Process {
            fn cancel(&self) {
                self.2.cancel();
            }
            fn send(&self, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), HelperError>> {
                let n = self.1.fetch_add(1, SeqCst) + 1;
                assert_eq!(bytes, (n as u64).to_be_bytes());
                Box::pin(async { Ok(()) })
            }
            fn receive(&self) -> BoxFuture<'_, Result<Vec<u8>, HelperError>> {
                Box::pin(async move {
                    let mut serial = self.1.load(SeqCst) as u64;
                    if serial == 2 && matches!(self.0, End::UnsupportedThenProtected) {
                        return Ok(serde_json::to_vec(&(
                            serial,
                            Reply::Unavailable(EntryReason::Unsupported),
                        ))
                        .unwrap());
                    }
                    if serial == 3 {
                        match self.0 {
                            End::Protected | End::UnsupportedThenProtected => (),
                            End::Exit => return Err(HelperError::Exited),
                            End::Timeout => return std::future::pending().await,
                            End::Replay => serial -= 1,
                        }
                    }
                    Ok(serde_json::to_vec(&(serial, editor_reply(serial == 3))).unwrap())
                })
            }
        }
        for end in [
            End::Protected,
            End::UnsupportedThenProtected,
            End::Exit,
            End::Timeout,
            End::Replay,
        ] {
            let fixture = Fixture {
                end,
                starts: Default::default(),
                requests: Default::default(),
                stopped: Default::default(),
            };
            let mut session = EditorSession::default();
            let exe = std::path::Path::new("test");
            let mut prefix = String::new();
            for ch in "😀abc".chars() {
                let reply =
                    tokio::time::timeout(STATELESS_TIMEOUT, session.sample(&fixture, exe)).await;
                match reply {
                    Ok(Ok(Reply::Entry {
                        protected: false, ..
                    })) => (),
                    Ok(Ok(Reply::Unavailable(EntryReason::Unsupported))) => {
                        assert!(matches!(end, End::UnsupportedThenProtected));
                        assert!(!session.interrupted());
                    }
                    Ok(Ok(Reply::Entry {
                        protected: true, ..
                    })) => break,
                    _ => {
                        assert!(!matches!(
                            end,
                            End::Protected | End::UnsupportedThenProtected
                        ));
                        break;
                    }
                }
                prefix.push(ch);
            }
            assert_eq!(prefix, "😀a");
            assert!(session.interrupted());
            assert!(fixture.stopped.is_cancelled());
            assert!(session.sample(&fixture, exe).await.is_err());
            assert_eq!(fixture.starts.load(SeqCst), 1);
            assert_eq!(fixture.requests.load(SeqCst), 3);
        }
    }

    #[test]
    fn unsupported_failed_and_inaccessible_properties_never_verify_clear() {
        for reason in [
            EntryReason::Unsupported,
            EntryReason::AccessDenied,
            EntryReason::NoValue,
            EntryReason::QueryFailed,
            EntryReason::Timeout,
            EntryReason::FocusChanged,
        ] {
            let result = Reply::Unavailable(reason).into_entry(17).unwrap();
            assert_eq!(result.sample.state, EntryState::Unavailable);
            assert_eq!(result.sample.reason, Some(reason));
        }
        for (protected, expected) in [(true, EntryState::Protected), (false, EntryState::Clear)] {
            let reply = Reply::Entry {
                window: window(),
                protected,
                #[cfg(windows)]
                element: None,
            };
            let entry = reply.into_entry(27).unwrap();
            assert_eq!(entry.window, Some(window()));
            assert_eq!(entry.sample.state, expected);
            assert_eq!(entry.sample.sampled_mono_us, 27);
            assert_eq!(entry.sample.source, EntrySource::Uia);
        }
    }

    #[test]
    fn button_helper_wire_preserves_identity_and_exposes_no_arbitrary_method() {
        let pin = BackgroundTargetBinding {
            application: "Player.exe".into(),
            pid: 42,
            window_id: Some("0x123".into()),
            label: "Pause".into(),
            element_token: "123456:8192:[42, 7]".into(),
            destructive_or_ambiguous: false,
            webview_interior: false,
        };
        let mut input = serde_json::to_vec(&Query::Button {
            request: ButtonRequest::Recheck(pin.clone()),
            excluded_apps: vec!["Private.exe".into()],
        })
        .unwrap();
        input.push(b'\n');
        let mut output = Vec::new();
        serve(input.as_slice(), &mut output, |query| {
            let Query::Button {
                request: ButtonRequest::Recheck(received),
                excluded_apps,
            } = query
            else {
                panic!("wrong operation")
            };
            assert_eq!(received, pin);
            assert_eq!(excluded_apps, ["Private.exe"]);
            (0, Reply::Rechecked)
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<(u64, Reply)>(&output),
            Ok((0, Reply::Rechecked))
        ));
        assert!(
            serde_json::from_str::<ButtonRequest>(r#"{"Invoke":{"method":"SetFocus"}}"#).is_err()
        );
    }

    #[test]
    fn helper_serves_exactly_one_bounded_line_and_rejects_incomplete_input() {
        let mut input = serde_json::to_vec(&Query::FocusedEntry).unwrap();
        let mut output = Vec::new();
        assert!(serve(input.as_slice(), &mut output, |_| panic!()).is_err());
        let oversized = vec![b' '; MAX_REQUEST + 1];
        assert!(serve(oversized.as_slice(), &mut output, |_| panic!()).is_err());
        input.extend_from_slice(b"\nignored\n");
        serve(input.as_slice(), &mut output, |query| {
            assert!(matches!(query, Query::FocusedEntry));
            (91, Reply::Unavailable(EntryReason::Unsupported))
        })
        .unwrap();
        assert_eq!(output.pop(), Some(b'\n'));
        let (offset, reply): (u64, Reply) = serde_json::from_slice(&output).unwrap();
        assert_eq!(offset, 91);
        assert!(matches!(
            reply,
            Reply::Unavailable(EntryReason::Unsupported)
        ));
        // The unit test harness has no pre-CLI helper dispatcher.
        assert!(provider(Instant::now()).is_none());
    }

    #[test]
    fn snapshot_prunes_before_reading_private_metadata_and_preserves_marker_on_wire() {
        let mut tree = SnapshotBuilder::new(
            SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 2,
            },
            5,
            window(),
            &[],
            SnapshotLimits {
                nodes: 4,
                depth: 2,
                string_bytes: 29,
                timeout: STATELESS_TIMEOUT,
            },
            Instant::now(),
        )
        .unwrap();
        assert!(push_node(&mut tree, 1, None, Ok(false), |_| (
            "form".into(),
            None,
            None
        )));
        for (id, state) in [(2, Ok(true)), (3, Err(EntryReason::Unsupported))] {
            assert!(!push_node(&mut tree, id, Some(1), state, |_| panic!(
                "queried a private name"
            )));
        }
        assert!(!push_node(&mut tree, 4, Some(1), Ok(false), |_| {
            ("button".into(), Some("中文".into()), None)
        }));
        let wire = serde_json::to_vec(&Reply::Snapshot(tree.finish())).unwrap();
        let Reply::Snapshot(sample) = serde_json::from_slice(&wire).unwrap() else {
            panic!()
        };
        assert!(sample.truncated);
        assert!(sample.nodes[1].protected);
        assert!(!sample.nodes[2].protected);
        assert!(sample.nodes[1..3].iter().all(|node| node.name.is_none()));
        assert_eq!(sample.nodes[3].name.as_deref(), Some("中"));
        assert!(Reply::Snapshot(sample).into_entry(1).is_err());
    }

    #[test]
    fn button_traversal_treats_unsupported_password_and_invoke_properties_as_non_fatal() {
        assert_eq!(
            classify_button_password(Ok(false)),
            ButtonPasswordClearance::Clear
        );
        assert_eq!(
            classify_button_password(Err(EntryReason::Unsupported)),
            ButtonPasswordClearance::Clear
        );
        assert_eq!(
            classify_button_password(Ok(true)),
            ButtonPasswordClearance::Protected
        );
        assert_eq!(classify_button_invokable(Ok(true)), Some(true));
        assert_eq!(classify_button_invokable(Ok(false)), Some(false));
        assert_eq!(
            classify_button_invokable(Err(EntryReason::Unsupported)),
            Some(false)
        );
        for reason in [
            EntryReason::AccessDenied,
            EntryReason::NoValue,
            EntryReason::QueryFailed,
            EntryReason::Timeout,
            EntryReason::FocusChanged,
            EntryReason::Excluded,
        ] {
            assert_eq!(
                classify_button_password(Err(reason)),
                ButtonPasswordClearance::Incomplete,
                "{reason:?}"
            );
            assert_eq!(classify_button_invokable(Err(reason)), None, "{reason:?}");
        }
    }
}
