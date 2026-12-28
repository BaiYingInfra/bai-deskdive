//! Fixed native operations. Never pass model text to a command interpreter
//! or let a child inherit the MCP transport.
use std::process::Stdio;

use tokio::process::Command;
use url::Url;

use super::*;
use crate::desktop::semantic::{
    self, BackgroundActionIntent, BackgroundPressOutcome, BackgroundTargetBinding,
    SemanticCoordinator, SemanticProvider,
};

tokio::task_local! { static BACKGROUND_PROVIDER: Arc<dyn SemanticProvider>; }

impl ControlHandle {
    /// Bind one semantic provider at session construction. Owner still
    /// enforces the same native surface and application boundaries.
    pub async fn start_with_background_provider(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        provider: Arc<dyn SemanticProvider>,
    ) -> Result<Self, ControlError> {
        BACKGROUND_PROVIDER
            .scope(
                provider,
                start_control(config, desktop, overlay, audio, models),
            )
            .await
    }
}

pub(super) struct BackgroundActions {
    settings: crate::config::BackgroundConfig,
    excluded: Vec<String>,
    provider: SemanticCoordinator,
}

impl BackgroundActions {
    pub fn new(config: &ControlConfig, desktop: &dyn DesktopBackend) -> Option<Self> {
        let settings = &config.background;
        if settings.apps.is_empty() || desktop.binding().kind != SurfaceKind::Native {
            return None;
        }
        let provider = match BACKGROUND_PROVIDER.try_with(Arc::clone) {
            Ok(provider) => SemanticCoordinator::new(provider),
            Err(_)
                if desktop
                    .capabilities()
                    .intervention
                    .is_some_and(|i| i.source == crate::desktop::InterventionSource::Fake) =>
            {
                return None;
            }
            Err(_) => semantic::platform(Instant::now())?,
        };
        Some(Self {
            settings: settings.clone(),
            excluded: config.privacy.excluded_apps.clone(),
            provider,
        })
    }
}

impl execution::Policy {
    pub(super) fn buttons(&self, app: &str) -> Result<&BackgroundActions, ControlError> {
        let Some(actions) = &self.background else {
            return Err(DesktopError::Unavailable("Background actions unavailable".into()).into());
        };
        // Private apps also appear in the capture exclusions. Preserve the
        // boundary refusal before applying the generic availability check.
        if !self.permits_app(app) {
            return Err(DesktopError::Preflight(RefusalCode::PolicyDenied).into());
        }
        semantic::check_application(app, &actions.excluded)?;
        if !actions.settings.apps.iter().any(|allowed| allowed == app) {
            return Err(
                DesktopError::Unavailable("Background application unavailable".into()).into(),
            );
        }
        Ok(actions)
    }
}

impl work::Work {
    pub(super) async fn discover_buttons(&self, app: &str) -> Result<String, ControlError> {
        let actions = self.policy.buttons(app)?;
        if self.desktop.binding() != self.binding {
            return Err(
                DesktopError::Unavailable("Background application unavailable".into()).into(),
            );
        }
        let labels = self
            .wait(actions.provider.discover_buttons(app, &actions.excluded))
            .await?;
        Ok(serde_json::to_string(&labels).expect("string labels"))
    }

    pub(super) async fn resolve_button(
        &self,
        update: &Update,
    ) -> Result<policy::PolicyAction, ControlError> {
        let BackgroundActionIntent::PressButton { application, label } =
            ControlValidation::background_intent(update)
                .ok_or_else(|| ControlError::InvalidRequest("Expected press_button".into()))?;
        let actions = self
            .policy
            .buttons(&application)
            .map_err(|error| self.button_error(error))?;
        let binding = self
            .wait(
                actions
                    .provider
                    .resolve_press(&application, &label, &actions.excluded),
            )
            .await
            .map_err(|error| self.button_error(error))?;
        Ok(policy::PolicyAction::PressButton { binding })
    }

    fn button_error(&self, error: ControlError) -> ControlError {
        if let ControlError::Desktop(DesktopError::Preflight(code)) = &error
            && let Some(attempt) = &self.attempt
        {
            return attempt.refuse(*code);
        }
        error
    }

    pub(super) async fn recheck_button(&self) -> Result<&BackgroundTargetBinding, ControlError> {
        let attempt = self.attempt.as_ref().expect("admitted button");
        if self.desktop.binding() != self.binding || self.binding.kind != SurfaceKind::Native {
            return Err(attempt.refuse(RefusalCode::SurfaceRevoked));
        }
        let binding = attempt
            .button()
            .ok_or_else(|| attempt.refuse(RefusalCode::StaleTarget))?;
        let actions = self.policy.buttons(&binding.application)?;
        self.wait(actions.provider.recheck_press(binding, &actions.excluded))
            .await
            .map_err(|error| self.button_error(error))?;
        Ok(binding)
    }

    pub(super) async fn press_button(
        &self,
        before: &Observation,
    ) -> Result<ResultMsg, ControlError> {
        let attempt = self.attempt.as_ref().expect("admitted button");
        let binding = self.recheck_button().await?;
        self.preflight(before, None).await?;
        let actions = self.policy.buttons(&binding.application)?;
        let started_at = Instant::now();
        // The worker owns cancellation at this edge. Dropping its receipt
        // via Work::wait could misreport a late invocation as never sent.
        let outcome = actions
            .provider
            .press_cancellable(
                binding,
                &actions.excluded,
                self.ctx.cancellation_token.clone(),
                self.ctx.deadline.min(attempt.deadline),
            )
            .await
            .map_err(|error| self.button_error(error.into()))?;
        let observation_id = before.observation_id;
        let (dispatch, reason) = match outcome {
            BackgroundPressOutcome::NotDispatched => {
                return Ok(ResultMsg::Failed("Background press not dispatched".into()));
            }
            BackgroundPressOutcome::Uncertain => (
                DispatchDisposition::Uncertain,
                "Background press delivery uncertain",
            ),
            BackgroundPressOutcome::AppliedUnverified => (
                DispatchDisposition::Dispatched,
                "Background press acknowledged. Effect unverified.",
            ),
        };
        attempt.mark(observation_id, dispatch);
        Ok(ResultMsg::AppliedUnverified {
            receipt: Receipt {
                observation_id,
                started_at,
                completed_at: Instant::now(),
            },
            reason: reason.into(),
        })
    }
}

#[cfg(target_os = "macos")]
use crate::desktop::macos as platform;
#[cfg(windows)]
use crate::desktop::win32 as platform;
#[cfg(any(windows, target_os = "macos"))]
pub(super) use platform::ResolvedLaunch;

/// Keep the private OS destination on the attempt. Only the resolved identity
/// enters the policy request.
pub(super) async fn resolve_launch(
    work: &work::Work,
    target: &str,
) -> Result<String, ControlError> {
    validate_target("launch_app", target)?;
    #[cfg(target_os = "linux")]
    {
        let resolved = work
            .wait(crate::desktop::xdg::resolve_launch_target(
                target.to_owned(),
            ))
            .await?;
        if let Some(id) = resolved {
            return Ok(id);
        }
        // A literal launcher argument is not proof of an installed app.
        // Never let a missing entry authorize itself via an allowlist.
        let policy = &work.policy.gate.settings;
        if (!policy.only_apps.is_empty()
            || !policy.blocked_apps.is_empty()
            || !policy.private_apps.is_empty())
            && let Some(attempt) = &work.attempt
        {
            return Err(attempt.refuse(RefusalCode::PolicyDenied));
        }
        // Keep bare IDs for launchers without identity rules. Explicit
        // .desktop aliases and ambiguous names already failed in XDG lookup.
        Ok(target.trim().to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(any(windows, target_os = "macos"))]
        if !work
            .desktop
            .capabilities()
            .intervention
            .is_some_and(|i| i.source == crate::desktop::InterventionSource::Fake)
        {
            let resolved = work.wait(platform::resolve_launch_target(target)).await?;
            let identity = resolved.identity.clone();
            if let Some(attempt) = &work.attempt {
                attempt
                    .launch
                    .set(resolved)
                    .map_err(|_| attempt.refuse(RefusalCode::StaleTarget))?;
            }
            return Ok(identity);
        }
        // A simulated plan has no destination on the host operating system.
        Ok(target.to_owned())
    }
}

pub(super) fn focused(observation: &Observation, target: &str) -> bool {
    let target = target.trim();
    if target.is_empty() {
        return false;
    }
    let needle = target.to_lowercase();
    observation.active_window.as_ref().is_some_and(|window| {
        window.id.eq_ignore_ascii_case(target)
            || window.title.trim().to_lowercase() == needle
            || window
                .app
                .as_deref()
                .is_some_and(|app| app.trim().to_lowercase() == needle)
    })
}

/// Validate a direct `focus_window` target (window title, app/class name, or
/// window ID). Subprocess fallback paths still enforce stricter CLI argument
/// checks inside [`launcher`].
pub(super) fn validate_focus_target(target: &str) -> Result<(), ControlError> {
    if target.trim().is_empty() || target.contains(|c: char| c.is_control() && c != '\t') {
        return Err(ControlError::InvalidRequest("Invalid native target".into()));
    }
    Ok(())
}

/// Verify that post-activation focus actually landed on the exact resolved
/// window ID, rejecting wrong windows even when their title matches or
/// contains the requested name.
pub(super) fn verify_focused_window_id(observation: &Observation, expected_id: &str) -> Verdict {
    match &observation.active_window {
        Some(window) if window.id.eq_ignore_ascii_case(expected_id) => Verdict::Confirmed {
            reason: "Window focused".into(),
        },
        Some(window) => Verdict::Contradicted {
            reason: format!(
                "Expected window {expected_id} to be focused, but active window is \"{}\" ({})",
                window.title, window.id
            ),
        },
        None => Verdict::Uncertain {
            reason: format!(
                "Expected window {expected_id} to be focused, but active window was unavailable"
            ),
        },
    }
}

/// ShellExecute can start a process or hand off to an existing one. Pin the
/// first unique identity match and never switch windows or repeat the launch.
pub(super) async fn reconcile_foreground(
    work: &mut work::Work,
    target: &str,
    receipt: Receipt,
) -> Result<Evidence, ControlError> {
    use crate::desktop::{FocusMatch, win32_plan};

    work.last = None;
    work.ctx.deadline = work
        .ctx
        .deadline
        .min(receipt.completed_at + Duration::from_secs(5));
    let poll = || async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok::<_, DesktopError>(())
    };
    let id = loop {
        let windows = work
            .wait(work.desktop.list_windows())
            .await?
            .ok_or_else(|| DesktopError::Unavailable("Window enumeration unavailable".into()))?;
        #[cfg(windows)]
        if let Some(app_id) = work
            .attempt
            .as_ref()
            .and_then(|attempt| attempt.launch.get())
            .and_then(ResolvedLaunch::registered_id)
        {
            // The pinned Start ID is opaque. Never wait for a fabricated
            // executable or activate another app that shares its host.
            if let Some(id) = work
                .wait(platform::registered_window(windows, app_id))
                .await?
            {
                break id;
            }
            work.wait(poll()).await?;
            continue;
        }
        match win32_plan::pick_launch_window(&windows, target)? {
            FocusMatch::Unique(window) => break window.id.clone(),
            FocusMatch::Ambiguous(_) => {
                return Err(DesktopError::Backend("Ambiguous launch window".into()).into());
            }
            FocusMatch::None => work.wait(poll()).await?,
        }
    };

    let mut activated = false;
    loop {
        let frame = work.capture_raw(work.capture_request.clone(), None).await?;
        // Let the owner process takeover queued during capture or HUD restore
        // before we request activation or publish a foreground claim.
        work.wait(async {
            tokio::task::yield_now().await;
            Ok::<_, DesktopError>(())
        })
        .await?;
        let verdict = verify_focused_window_id(&frame, &id);
        if matches!(verdict, Verdict::Confirmed { .. }) {
            let observation_id = frame.observation_id;
            work.last = Some(frame);
            return Ok(Evidence {
                observation_id,
                verdict,
                elapsed: receipt.started_at.elapsed(),
            });
        }
        if activated {
            work.wait(poll()).await?;
        } else {
            if !work.wait(work.desktop.focus_window_by_id(&id)).await? {
                return Err(
                    DesktopError::Unavailable("Window activation unavailable".into()).into(),
                );
            }
            activated = true;
        }
    }
}

pub(super) async fn dispatch(
    work: &work::Work,
    intent: &str,
    target: &str,
) -> Result<DispatchDisposition, ControlError> {
    #[cfg(windows)]
    if intent == "open_url" {
        return work
            .wait(
                work.desktop
                    .open_url(target, work.ctx.cancellation_token.clone()),
            )
            .await;
    }
    #[cfg(any(windows, target_os = "macos"))]
    if intent == "launch_app" {
        let attempt = work.attempt.as_ref().expect("admitted step");
        let resolved = attempt
            .launch
            .get()
            .filter(|launch| launch.identity == target)
            .ok_or_else(|| attempt.refuse(RefusalCode::StaleTarget))?;
        #[cfg(windows)]
        return work
            .wait(platform::Launcher::dispatch(
                resolved,
                work.ctx.cancellation_token.clone(),
            ))
            .await;
        #[cfg(target_os = "macos")]
        {
            let mut command = Command::new("/usr/bin/open");
            command.arg(&resolved.path);
            work.wait(run_command(intent, command)).await?;
            return Ok(DispatchDisposition::Dispatched);
        }
    }
    work.wait(launch(intent, target)).await?;
    Ok(DispatchDisposition::Dispatched)
}

pub(super) async fn launch(intent: &str, target: &str) -> Result<(), ControlError> {
    run_command(intent, launcher(intent, target)?).await
}

async fn run_command(intent: &str, mut command: Command) -> Result<(), ControlError> {
    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .map_err(|err| DesktopError::Unavailable(err.to_string()))?;
    if !status.success() {
        return Err(DesktopError::Backend(format!("{intent} failed: {status}")).into());
    }
    Ok(())
}

pub(super) fn http_url(target: &str) -> Option<Url> {
    if target.contains(char::is_control) {
        return None;
    }
    let url = Url::parse(target).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.has_host()).then_some(url)
}

pub(super) fn validate_target(intent: &str, target: &str) -> Result<(), ControlError> {
    if target.trim().is_empty()
        || target.trim().starts_with('-')
        || target.contains(char::is_control)
    {
        return Err(ControlError::InvalidRequest("Invalid native target".into()));
    }
    if intent == "open_url" && http_url(target).is_none() {
        return Err(ControlError::InvalidRequest(
            "Expected an HTTP or HTTPS URL".into(),
        ));
    }
    #[cfg(windows)]
    if intent == "launch_app" {
        crate::desktop::win32_plan::app_target(target)
            .map_err(|e| ControlError::InvalidRequest(e.to_string()))?;
    }
    #[cfg(not(target_os = "windows"))]
    if intent == "launch_app" && target.contains(['/', '\\']) {
        return Err(ControlError::InvalidRequest(
            "Expected an application name".into(),
        ));
    }
    Ok(())
}

fn launcher(intent: &str, target: &str) -> Result<Command, ControlError> {
    validate_target(intent, target)?;
    #[cfg(any(windows, target_os = "macos"))]
    if intent == "launch_app" {
        return Err(ControlError::InvalidRequest(
            "Expected a resolved application destination".into(),
        ));
    }
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    let mut command;
    #[cfg(target_os = "linux")]
    {
        command = match intent {
            "open_url" => Command::new("xdg-open"),
            "launch_app" => Command::new("gtk-launch"),
            "focus_window" => {
                let mut focus = Command::new("wmctrl");
                focus.arg("-a");
                focus
            }
            _ => return Err(ControlError::InvalidRequest("Unknown intent".into())),
        };
        command.arg(target);
    }
    #[cfg(target_os = "macos")]
    {
        command = Command::new("open");
        if intent == "focus_window" {
            command.arg("-a");
        }
        command.arg(target);
    }
    #[cfg(target_os = "windows")]
    {
        if intent == "focus_window" {
            command = Command::new("powershell.exe");
            command.env_remove("PSModulePath");
            command.env("DESKDIVE_FOCUS", target).args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "if (!(New-Object -ComObject WScript.Shell).AppActivate($env:DESKDIVE_FOCUS)) { exit 1 }",
            ]);
        } else {
            return Err(ControlError::InvalidRequest(
                "Native URL dispatch required".into(),
            ));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    return Err(DesktopError::Unavailable(format!("Unsupported intent: {intent}")).into());
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::WindowInfo;
    use image::RgbaImage;
    use tokio::time::Instant;

    fn observation_with_window(window: Option<WindowInfo>) -> Observation {
        Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 48,
            },
            frame: Arc::new(RgbaImage::new(64, 48)),
            monitors: Vec::new(),
            active_window: window,
            pointer: None,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_commands_keep_targets_in_one_argument() {
        for (intent, target, program, args) in [
            (
                "open_url",
                "https://example.org/?a=1&b=2",
                "xdg-open",
                vec!["https://example.org/?a=1&b=2"],
            ),
            (
                "launch_app",
                "org.example.Editor",
                "gtk-launch",
                vec!["org.example.Editor"],
            ),
            (
                "focus_window",
                "Draft & Notes",
                "wmctrl",
                vec!["-a", "Draft & Notes"],
            ),
        ] {
            let command = launcher(intent, target).unwrap();
            assert_eq!(command.as_std().get_program(), program);
            assert_eq!(command.as_std().get_args().collect::<Vec<_>>(), args);
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_launcher_is_focus_only() {
        let focus = launcher("focus_window", "Notepad").unwrap();
        assert_eq!(focus.as_std().get_program(), "powershell.exe");
        assert!(launcher("open_url", "https://example.org/?a=b&c=d").is_err());
        assert!(validate_target("launch_app", r"C:\Tools\Editor.exe").is_ok());
        assert!(validate_target("launch_app", r"..\Editor.exe").is_err());
        assert!(validate_target("launch_app", r"C:\Tools\Editor.exe --args").is_err());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn a_display_name_cannot_be_dispatched_without_its_resolved_destination() {
        assert!(validate_target("launch_app", "never-launch").is_ok());
        assert!(launcher("launch_app", "never-launch").is_err());
    }

    #[test]
    fn invalid_targets_are_rejected_before_creating_a_native_command() {
        for (intent, target) in [
            ("open_url", "file:///tmp/document"),
            ("open_url", "text without a scheme"),
            ("launch_app", "/tmp/program"),
            ("launch_app", "-h"),
            ("launch_app", " -h"),
            ("focus_window", "  "),
            ("focus_window", "foo\nbar"),
        ] {
            assert!(matches!(
                launcher(intent, target),
                Err(ControlError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn verify_focused_window_id_rejects_wrong_instance_even_with_matching_title() {
        let exact = observation_with_window(Some(WindowInfo {
            id: "0x200".into(),
            title: "Editor".into(),
            app: Some("editor.exe".into()),
            editable: None,
            bounds: None,
        }));
        assert!(matches!(
            verify_focused_window_id(&exact, "0x200"),
            Verdict::Confirmed { .. }
        ));

        let same_title_other_id = observation_with_window(Some(WindowInfo {
            id: "0x100".into(),
            title: "Editor".into(),
            app: Some("editor.exe".into()),
            editable: None,
            bounds: None,
        }));
        assert!(matches!(
            verify_focused_window_id(&same_title_other_id, "0x200"),
            Verdict::Contradicted { .. }
        ));

        let substring_title_other_id = observation_with_window(Some(WindowInfo {
            id: "0x101".into(),
            title: "Editor tips".into(),
            app: Some("chrome.exe".into()),
            editable: None,
            bounds: None,
        }));
        assert!(matches!(
            verify_focused_window_id(&substring_title_other_id, "0x200"),
            Verdict::Contradicted { .. }
        ));

        let missing = observation_with_window(None);
        assert!(matches!(
            verify_focused_window_id(&missing, "0x200"),
            Verdict::Uncertain { .. }
        ));
    }

    #[test]
    fn validate_focus_target_allows_tabbed_titles_while_launcher_stays_strict() {
        assert!(validate_focus_target("Ubuntu   24.04\t[Running]").is_ok());
        assert!(validate_focus_target("- Notes").is_ok());
        for bad in ["  ", "foo\nbar", "foo\rbar", "foo\0bar"] {
            assert!(matches!(
                validate_focus_target(bad),
                Err(ControlError::InvalidRequest(_))
            ));
        }
        assert!(matches!(
            launcher("focus_window", "Ubuntu   24.04\t[Running]"),
            Err(ControlError::InvalidRequest(_))
        ));
    }
}
