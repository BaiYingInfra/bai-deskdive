//! Restrictions on an individual proposed effect. Cleanup bypasses evaluation.
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::{AdmissionDecision, Effect, RefusalCode, ResolvedStep, StepRef};
use crate::{
    config::PrivacyConfig,
    desktop::{
        EntryEvidence, EntryPlatform as NativePlatform, Observation, RegionMap, TargetBinding,
        VisibilityOutcome, WindowIdentity, matches_app,
    },
};

mod action;
mod entry;
pub use action::{ActionClass, PolicyAction};
use entry::{EntryPlatform, ProtectedEntries};

#[cfg(test)]
mod tests;

/// Observation permissions are independent of the proposed effect and its policy gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSurface {
    Application,
    Desktop,
    PrimaryTaskbar,
    Unverified,
}

impl WindowSurface {
    /// A shell executable alone does not identify the surface it is drawing.
    pub(crate) fn from_window_class(app: Option<&str>, class: Option<&str>) -> Self {
        let shell = app.is_some_and(|id| id.eq_ignore_ascii_case("explorer.exe"));
        match class {
            Some("Progman" | "WorkerW") if shell => Self::Desktop,
            Some("Shell_TrayWnd") if shell => Self::PrimaryTaskbar,
            Some("CabinetWClass" | "ExploreWClass") => Self::Application,
            Some("Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") => {
                Self::Unverified
            }
            _ if shell => Self::Unverified,
            _ => Self::Application,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ObservationAllowlist<'a>(pub &'a PrivacyConfig);

impl ObservationAllowlist<'_> {
    pub(super) fn excludes(self, platform: NativePlatform, app: &str) -> bool {
        self.0
            .excluded_apps
            .iter()
            .any(|rule| matches_app(platform, rule, app))
    }

    /// The alias can exclude a window, but cannot stand in for its native application ID.
    pub fn check(
        self,
        app: Option<&str>,
        alias: Option<&str>,
        surface: WindowSurface,
    ) -> VisibilityOutcome {
        self.check_on(NativePlatform::default(), app, alias, surface)
    }

    fn check_on(
        self,
        platform: NativePlatform,
        app: Option<&str>,
        alias: Option<&str>,
        surface: WindowSurface,
    ) -> VisibilityOutcome {
        use VisibilityOutcome::*;
        let policy = self.0;
        let Some(app) = app.and_then(identity) else {
            return UnverifiedIdentity;
        };
        if self.excludes(platform, app) || alias.is_some_and(|name| self.excludes(platform, name)) {
            return Excluded;
        }
        let allowed = match surface {
            WindowSurface::Desktop => policy.allow_desktop,
            WindowSurface::PrimaryTaskbar => policy.allow_primary_taskbar,
            WindowSurface::Unverified => return UnverifiedIdentity,
            WindowSurface::Application => {
                !policy.has_allowlist()
                    || policy
                        .allowed_apps
                        .iter()
                        .any(|rule| matches_app(platform, rule, app))
            }
        };
        if allowed { Allowed } else { NotAllowlisted }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryDecision {
    #[serde(rename = "pass", alias = "allow")]
    Allow,
    Deny(PolicyReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSource {
    LocalPolicy,
    EntryEvidence,
    ExternalEvaluator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewReason {
    ActionRestricted,
    UnknownFocus,
    EvaluatorRequested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyReason {
    AppNotAllowed,
    RegionBlocked,
    BoundaryUnresolved,
    UrlHostNotAllowed,
    ActionNotAllowed,
    IdentityUnavailable,
    ProtectedEntry,
    EntryEvidenceRequired,
    ExternalDenied,
    EvaluatorUnavailable,
    Expired,
}

impl PolicyReason {
    pub const fn message_key(self) -> crate::i18n::MsgKey {
        match self {
            Self::AppNotAllowed => crate::i18n::MsgKey::PolicyAppNotAllowed,
            Self::RegionBlocked => crate::i18n::MsgKey::PolicyActionNotAllowed,
            Self::BoundaryUnresolved => crate::i18n::MsgKey::PolicyIdentityUnavailable,
            Self::UrlHostNotAllowed => crate::i18n::MsgKey::PolicyUrlHostNotAllowed,
            Self::ActionNotAllowed => crate::i18n::MsgKey::PolicyActionNotAllowed,
            Self::IdentityUnavailable => crate::i18n::MsgKey::PolicyIdentityUnavailable,
            Self::ProtectedEntry => crate::i18n::MsgKey::PolicyProtectedEntry,
            Self::EntryEvidenceRequired => crate::i18n::MsgKey::PolicyEntryEvidenceRequired,
            Self::ExternalDenied => crate::i18n::MsgKey::PolicyExternalDenied,
            Self::EvaluatorUnavailable => crate::i18n::MsgKey::PolicyEvaluatorUnavailable,
            Self::Expired => crate::i18n::MsgKey::PolicyExpired,
        }
    }

    pub const fn refusal_code(self) -> RefusalCode {
        match self {
            Self::BoundaryUnresolved => RefusalCode::BoundaryUnresolved,
            Self::ProtectedEntry => RefusalCode::ProtectedEntry,
            Self::EntryEvidenceRequired => RefusalCode::EntryEvidenceRequired,
            Self::EvaluatorUnavailable => RefusalCode::PolicyUnavailable,
            Self::Expired => RefusalCode::StaleContext,
            Self::AppNotAllowed
            | Self::RegionBlocked
            | Self::UrlHostNotAllowed
            | Self::ActionNotAllowed
            | Self::IdentityUnavailable
            | Self::ExternalDenied => RefusalCode::PolicyDenied,
        }
    }
}

impl BoundaryDecision {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Deny(reason), _) | (_, Self::Deny(reason)) => Self::Deny(reason),
            _ => Self::Allow,
        }
    }

    pub fn restrict(self, base: AdmissionDecision) -> Result<AdmissionDecision, RefusalCode> {
        use AdmissionDecision::*;
        match (base, self) {
            (Allow, Self::Deny(reason)) => Err(reason.refusal_code()),
            (base, _) => Ok(base),
        }
    }
}

/// The decision is valid only for the same step, target and revision.
pub struct PolicyGate {
    pub settings: crate::config::BoundariesConfig,
    pub revision: u64,
}

/// Additional Owner rules. Changes to these or BoundariesConfig require a new revision.
#[derive(Default)]
pub struct PolicyConfig {
    pub denied_apps: Vec<String>,
    pub denied_actions: Vec<ActionClass>,
}

/// Keep one per Owner session, across proposals and policy revisions.
#[derive(Default)]
pub struct PolicyState {
    pub config: PolicyConfig,
    platform: EntryPlatform,
    protected: ProtectedEntries,
}

impl PolicyState {
    fn app_platform(&self) -> NativePlatform {
        match self.platform {
            EntryPlatform::MacOs => NativePlatform::MacOs,
            EntryPlatform::Windows => NativePlatform::Windows,
            EntryPlatform::Linux => NativePlatform::Linux,
        }
    }

    pub(crate) fn for_desktop(source: crate::desktop::EntrySource) -> Self {
        Self {
            platform: match source {
                crate::desktop::EntrySource::Ax => EntryPlatform::MacOs,
                crate::desktop::EntrySource::Uia => EntryPlatform::Windows,
                _ => EntryPlatform::Linux,
            },
            ..Self::default()
        }
    }
}

/// One resolved step, including each individual Action Block step. Owner supplies
/// the earliest applicable evidence, binding and policy deadline.
#[derive(Clone, PartialEq)]
pub struct PolicyRequest {
    pub step: StepRef,
    pub action: PolicyAction,
    pub target: TargetBinding,
    /// Resolved `focus_window` target or `drag` destination (`to`), `None` for `OpenUrl`.
    pub destination: Option<WindowIdentity>,
    pub entry: Option<EntryEvidence>,
    pub expires_at: Instant,
}

fn identity(value: &str) -> Option<&str> {
    let id = value.trim();
    (!id.is_empty() && !value.contains(crate::config::policy::prohibited_identity_char))
        .then_some(id)
}

fn window_app(window: &WindowIdentity) -> Option<&str> {
    identity(&window.id)?;
    identity(window.app.as_deref()?)
}

impl PolicyRequest {
    fn app(&self) -> Option<&str> {
        let evidence = &self.target.evidence;
        let window = match &self.action {
            PolicyAction::PressButton { binding, .. } => return identity(&binding.application),
            PolicyAction::Native(ResolvedStep::LaunchApp(app)) => return identity(app),
            PolicyAction::Native(ResolvedStep::OpenUrl(_)) => return None,
            PolicyAction::Native(ResolvedStep::FocusWindow(_)) => self.destination.as_ref(),
            _ if self.action.targets_point() => evidence.hit.as_ref(),
            _ => evidence.foreground.as_ref(),
        }?;
        window_app(window)
    }

    fn url_host(&self) -> Option<String> {
        let PolicyAction::Native(ResolvedStep::OpenUrl(url)) = &self.action else {
            return None;
        };
        super::native::http_url(url)?.host_str().map(str::to_owned)
    }
}

#[must_use]
pub struct BoundDecision {
    request: PolicyRequest,
    revision: u64,
    decision: BoundaryDecision,
}

impl BoundDecision {
    pub(crate) fn request(&self) -> &PolicyRequest {
        &self.request
    }

    /// A verdict for reporting. Recheck against live evidence before dispatch.
    pub fn decision(&self) -> BoundaryDecision {
        if !self.request.action.bypasses_policy() && Instant::now() >= self.expires_at() {
            self.decision
                .combine(BoundaryDecision::Deny(PolicyReason::Expired))
        } else {
            self.decision
        }
    }

    pub fn expires_at(&self) -> Instant {
        self.request.expires_at
    }
}

impl PolicyGate {
    pub(super) fn permits_app(&self, state: &PolicyState, app: &str) -> bool {
        identity(app) == Some(app)
            && matches!(
                self.denies_app(state, ActionClass::ReadOnly, app),
                Ok(false)
            )
            && (self.settings.only_apps.is_empty()
                || self
                    .settings
                    .only_apps
                    .iter()
                    .any(|rule| matches_app(state.app_platform(), rule, app)))
    }

    pub(super) fn has_app_rules(&self, state: &PolicyState) -> bool {
        !self.settings.only_apps.is_empty()
            || !self.settings.private_apps.is_empty()
            || !self.settings.blocked_apps.is_empty()
            || !state.config.denied_apps.is_empty()
    }

    fn denies_app(
        &self,
        state: &PolicyState,
        class: ActionClass,
        app: &str,
    ) -> Result<bool, PolicyReason> {
        if self.settings.protect_password_managers && crate::desktop::is_password_manager(app) {
            return Ok(true);
        }
        if !self.has_app_rules(state) {
            return Ok(false);
        }
        let platform = state.app_platform();
        if platform == NativePlatform::Windows && class == ActionClass::LaunchApp {
            crate::desktop::win32_plan::app_target(app)
                .map_err(|_| PolicyReason::IdentityUnavailable)?;
        }
        Ok(self
            .settings
            .blocked_apps
            .iter()
            .chain(&self.settings.private_apps)
            .chain(&state.config.denied_apps)
            .any(|rule| matches_app(platform, rule, app)))
    }

    /// Without source geometry a configured pointer boundary cannot be proven.
    pub fn evaluate(
        &self,
        state: &mut PolicyState,
        request: PolicyRequest,
    ) -> impl Future<Output = BoundDecision> + Send + 'static + use<> {
        std::future::ready(self.evaluate_on(state, request, None))
    }

    pub(super) fn evaluate_on(
        &self,
        state: &mut PolicyState,
        request: PolicyRequest,
        source: Option<(&RegionMap, &Observation)>,
    ) -> BoundDecision {
        let decision = match request.action.classification() {
            None => BoundaryDecision::Allow,
            Some((_, class)) => self
                .local(state, &request, class, source)
                .unwrap_or_else(BoundaryDecision::Deny),
        };
        BoundDecision {
            request,
            revision: self.revision,
            decision,
        }
    }

    /// Check the original step, target and deadline immediately before dispatch.
    pub fn recheck(
        &self,
        state: &mut PolicyState,
        bound: &BoundDecision,
        live: &PolicyRequest,
    ) -> Result<BoundaryDecision, RefusalCode> {
        self.recheck_on(state, bound, live, None)
    }

    pub(super) fn recheck_on(
        &self,
        state: &mut PolicyState,
        bound: &BoundDecision,
        live: &PolicyRequest,
        source: Option<(&RegionMap, &Observation)>,
    ) -> Result<BoundaryDecision, RefusalCode> {
        let Some(kind @ (_, class)) = live.action.classification() else {
            return Ok(BoundaryDecision::Allow);
        };
        let original = &bound.request;
        if self.revision != bound.revision
            || original.step != live.step
            || original.action.classification() != Some(kind)
            || original.expires_at != live.expires_at
            || Instant::now() >= original.expires_at
        {
            return Err(RefusalCode::StaleContext);
        }
        if original.target != live.target
            || original.destination != live.destination
            || original.action != live.action
        {
            return Err(RefusalCode::StaleTarget);
        }
        // Apply the current floor even to equal samples. A different probe
        // may have established protection since admission.
        let local = match self.local(state, live, class, source) {
            Ok(decision) => decision,
            Err(reason) => return Ok(BoundaryDecision::Deny(reason)),
        };
        // Optional editability can change from clear to unavailable on
        // the same target. Positive protection was checked above.
        if let Some(entry) = &live.entry
            && entry.window.is_some()
            && entry.window != live.target.evidence.foreground
        {
            return Err(RefusalCode::StaleTarget);
        }
        Ok(bound.decision.combine(local))
    }

    fn local(
        &self,
        state: &mut PolicyState,
        request: &PolicyRequest,
        class: ActionClass,
        source: Option<(&RegionMap, &Observation)>,
    ) -> Result<BoundaryDecision, PolicyReason> {
        if Instant::now() >= request.expires_at {
            return Err(PolicyReason::Expired);
        }
        if request.target.observation.surface_id != request.target.evidence.binding.surface_id {
            return Err(PolicyReason::IdentityUnavailable);
        }
        // Record positive protection even if a missing identity takes precedence.
        let entry = state.check_entry(request);
        let mut apps = [None; 2];
        let mut host = None;
        if class == ActionClass::OpenUrl {
            host = Some(
                request
                    .url_host()
                    .ok_or(PolicyReason::IdentityUnavailable)?,
            );
        } else if self.has_app_rules(state) || self.settings.protect_password_managers {
            // Explicit app rules need proven identities. The preset only acts
            // on recognized identities, including on metadata-limited desktops.
            let required = self.has_app_rules(state);
            apps[0] = request.app();
            if class == ActionClass::Drag {
                apps[1] = request.destination.as_ref().and_then(window_app);
            }
            if required && (apps[0].is_none() || class == ActionClass::Drag && apps[1].is_none()) {
                return Err(PolicyReason::IdentityUnavailable);
            }
        }
        let entry = entry?;
        if !self.settings.blocked_regions.is_empty() {
            if matches!(request.action, PolicyAction::PressButton { .. }) {
                // A semantic token supplies no physical bounds.
                return Err(PolicyReason::BoundaryUnresolved);
            }
            if request.action.targets_point() {
                let missing = PolicyReason::BoundaryUnresolved;
                let (regions, frame) = source.ok_or(missing)?;
                let target = request.target.anchor.ok_or(missing)?;
                let start = frame
                    .pointer
                    .ok_or(missing)?
                    .point
                    .to_pixel(frame.bounds)
                    .map_err(|_| missing)?;
                regions.check(&frame.monitors, start, target)?;
                if let Some(end) = request.action.drag_to(frame.bounds).map_err(|_| missing)? {
                    regions.check(&frame.monitors, target, end)?;
                }
            }
        }
        let config = &state.config;
        for app in apps.into_iter().flatten() {
            if self.denies_app(state, class, app)? {
                return Err(PolicyReason::AppNotAllowed);
            }
        }
        if self.settings.blocked_actions.contains(&class) || config.denied_actions.contains(&class)
        {
            return Err(PolicyReason::ActionNotAllowed);
        }
        let allowed = &self.settings.only_apps;
        if !allowed.is_empty()
            && apps.into_iter().flatten().any(|app| {
                !allowed.iter().any(|rule| {
                    // Keep the explicit launcher command allowlist literal.
                    if class == ActionClass::LaunchApp {
                        rule == app
                    } else {
                        matches_app(state.app_platform(), rule, app)
                    }
                })
            })
        {
            return Err(PolicyReason::AppNotAllowed);
        }
        let hosts = &self.settings.open_url_hosts;
        if let Some(host) = host
            && !hosts.is_empty()
            && !hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&host))
        {
            return Err(PolicyReason::UrlHostNotAllowed);
        }
        Ok(entry)
    }
}

#[cfg(test)]
mod observation_tests {
    use super::*;
    use VisibilityOutcome::*;
    use WindowSurface::*;

    #[test]
    fn private_apps_use_the_same_native_identity_for_capture_and_input() {
        let gate = PolicyGate {
            settings: crate::config::BoundariesConfig {
                private_apps: vec!["Editor".into()],
                ..Default::default()
            },
            revision: 1,
        };
        let visibility =
            crate::config::effective_visibility(&PrivacyConfig::default(), &gate.settings);
        let rules = ObservationAllowlist(&visibility.privacy);
        for (source, app, excluded) in [
            (crate::desktop::EntrySource::Uia, "EDITOR.exe", true),
            (crate::desktop::EntrySource::Uia, "MyEditor.exe", false),
            (crate::desktop::EntrySource::Ax, "org.Editor", false),
            (crate::desktop::EntrySource::Ax, "editor", false),
            (crate::desktop::EntrySource::AtSpi, "Editor.exe", false),
            (crate::desktop::EntrySource::AtSpi, "Editor", true),
        ] {
            let state = PolicyState::for_desktop(source);
            assert_eq!(
                rules.check_on(state.app_platform(), Some(app), None, Application),
                if excluded { Excluded } else { Allowed }
            );
            assert_eq!(gate.permits_app(&state, app), !excluded);
        }
    }

    #[test]
    fn shell_permissions_are_independent_and_exclusions_always_win() {
        let app = Some("explorer.exe");
        for (allow_desktop, allow_primary_taskbar) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let mut policy = PrivacyConfig {
                allowed_apps: vec!["Explorer.exe".into()],
                allow_desktop,
                allow_primary_taskbar,
                ..Default::default()
            };
            let check = |app, surface| {
                ObservationAllowlist(&policy).check_on(NativePlatform::Windows, app, None, surface)
            };
            assert_eq!(check(app, Application), Allowed);
            assert_eq!(check(app, Desktop) == Allowed, allow_desktop);
            assert_eq!(check(app, PrimaryTaskbar) == Allowed, allow_primary_taskbar);
            assert_eq!(check(app, Unverified), UnverifiedIdentity);
            assert_eq!(
                ObservationAllowlist(&policy).check_on(NativePlatform::Windows, None, app, Desktop),
                UnverifiedIdentity
            );
            policy.excluded_apps.push(" explorer.EXE ".into());
            for kind in [Application, Desktop, PrimaryTaskbar] {
                assert_eq!(
                    ObservationAllowlist(&policy).check_on(
                        NativePlatform::Windows,
                        app,
                        None,
                        kind
                    ),
                    Excluded
                );
            }
        }
    }

    #[test]
    fn actuation_and_observation_use_separate_application_rules() {
        let gate = PolicyGate {
            settings: crate::config::BoundariesConfig {
                only_apps: vec!["Player".into()],
                ..Default::default()
            },
            revision: 1,
        };
        let policy = PrivacyConfig {
            allowed_apps: vec!["Editor".into()],
            excluded_apps: vec!["Private".into()],
            ..Default::default()
        };
        let rules = ObservationAllowlist(&policy);
        let state = PolicyState::default();
        assert!(gate.permits_app(&state, "Player"));
        assert_eq!(
            rules.check(Some("Player"), Some("Editor"), Application),
            NotAllowlisted
        );
        assert!(!gate.permits_app(&state, "Editor"));
        assert_eq!(rules.check(Some("Editor"), None, Application), Allowed);
        assert_eq!(
            rules.check(Some("Editor"), Some("Private"), Application),
            Excluded
        );
        assert_eq!(
            rules.check(Some(" "), None, Application),
            UnverifiedIdentity
        );
    }
}
