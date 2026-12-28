//! macOS Accessibility acquisition outside the capture path.
use super::*;
use crate::{
    control::EntryEvidenceRef,
    desktop::{
        TextEntryEvidence,
        macos::{
            accessibility,
            ax_worker::{native, retry_snapshot},
            protected::{self, ProtectedEntryReason},
            screens,
        },
    },
    subprocess::HelperKind,
};
use std::{collections::VecDeque, ffi::CStr, sync::LazyLock};
#[cfg(test)]
use tokio::sync::oneshot;

pub(super) fn provider(clock_origin: Instant) -> Option<Arc<dyn SemanticProvider>> {
    accessibility::trusted().then(|| Arc::new(Ax(clock_origin)) as Arc<dyn SemanticProvider>)
}

struct Ax(Instant);

// Capacity owns deadlines and restart backoff. The native thread owns the slot
// until it actually exits, even after cancellation, session teardown or timeout.
// A permanently blocked AX call therefore costs one thread process-wide, never
// a Tokio blocking-pool thread or a succession of abandoned replacement workers.
static SNAPSHOT: Mutex<()> = Mutex::const_new(());
static ENTRY: Mutex<()> = Mutex::const_new(());
static ACTION: Mutex<()> = Mutex::const_new(());

fn checked_entry() -> Result<(TextEntryEvidence, WindowIdentity), ProtectedEntryReason> {
    let result = accessibility::entry();
    match &result {
        // Positive protection must still reach the private handoff path.
        Ok((TextEntryEvidence::Protected, _)) => {}
        Ok((_, window)) if !accessibility::visible_application(window.app.as_deref()) => {
            return Err(ProtectedEntryReason::QueryFailed);
        }
        Err(reason) => {
            let stage = match reason {
                ProtectedEntryReason::SecureInput => "secure_input",
                ProtectedEntryReason::Untrusted => "trust",
                _ => "foreground_identity",
            };
            tracing::debug!(stage, ?reason, "AX entry check failed");
        }
        Ok((TextEntryEvidence::Unavailable, _)) => {
            tracing::debug!(stage = "focus_consistency", "AX entry check failed");
        }
        _ => {}
    }
    result
}

// Existing admission, per-character and per-key probes bypass the coordinator.
// Give them the same bounded execution and never convert a failure into NoValue.
pub(in crate::desktop) async fn text_entry(
    apps: &[String],
) -> (TextEntryEvidence, Option<WindowIdentity>) {
    static DRIVER: LazyLock<Capacity> = LazyLock::new(Capacity::default);
    // Secure Input remains observable even while a previous AX worker is busy.
    if let Err(reason) = accessibility::check_trust() {
        return (reason.evidence(), None);
    }
    let sample = DRIVER
        .run(STATELESS_TIMEOUT, || {
            Box::pin(native(&ENTRY, HelperKind::SemanticEntry, || {
                Ok(checked_entry())
            }))
        })
        .await;
    match sample {
        Ok(Ok((evidence, window)))
            if evidence != TextEntryEvidence::Protected
                && app_excluded(apps, || window.app.as_deref()) =>
        {
            (TextEntryEvidence::Unavailable, None)
        }
        Ok(Ok((evidence, window))) => (evidence, Some(window)),
        Ok(Err(reason)) => (reason.evidence(), None),
        Err(error) => {
            tracing::debug!(stage = "worker", %error, "AX entry check failed");
            (TextEntryEvidence::Unavailable, None)
        }
    }
}

fn evidence(
    sampled_mono_us: u64,
    result: Result<(TextEntryEvidence, WindowIdentity), ProtectedEntryReason>,
) -> EntryEvidence {
    let (value, window, source, failure) = match result {
        Ok((value, window)) => (
            value,
            Some(window),
            EntrySource::Ax,
            EntryReason::QueryFailed,
        ),
        Err(reason) => (
            reason.evidence(),
            None,
            if reason == ProtectedEntryReason::SecureInput {
                EntrySource::SecureInput
            } else {
                EntrySource::Ax
            },
            if reason == ProtectedEntryReason::Untrusted {
                EntryReason::AccessDenied
            } else {
                EntryReason::QueryFailed
            },
        ),
    };
    let (state, reason) = match value {
        TextEntryEvidence::Clear => (EntryState::Clear, None),
        TextEntryEvidence::Protected => (EntryState::Protected, None),
        TextEntryEvidence::UnknownFocus { .. } => {
            (EntryState::UnknownFocus, Some(EntryReason::NoValue))
        }
        TextEntryEvidence::Unavailable => (EntryState::Unavailable, Some(failure)),
    };
    EntryEvidence {
        window,
        sample: EntryEvidenceRef {
            sampled_mono_us,
            source,
            state,
            reason,
        },
    }
}

impl SemanticProvider for Ax {
    fn discover_buttons<'a>(
        &'a self,
        application: &'a str,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundDiscovery, DesktopError>> {
        let app = application.to_owned();
        let excluded = excluded.to_vec();
        Box::pin(native(&ACTION, HelperKind::SemanticSnapshot, move || {
            press::discover(&app, &excluded)
        }))
    }

    fn resolve_press<'a>(
        &'a self,
        application: &'a str,
        label: &'a str,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundTargetBinding, DesktopError>> {
        let app = application.to_owned();
        let label = label.to_owned();
        let excluded = excluded.to_vec();
        Box::pin(native(&ACTION, HelperKind::SemanticSnapshot, move || {
            press::resolve(&app, &label, &excluded)
        }))
    }

    fn recheck_press<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<(), DesktopError>> {
        let binding = binding.clone();
        let excluded = excluded.to_vec();
        Box::pin(native(&ACTION, HelperKind::SemanticSnapshot, move || {
            press::check(&binding, &excluded, None).map(drop)
        }))
    }

    fn press<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        self.press_fenced(
            binding,
            excluded,
            PressFence::new(Default::default(), Instant::now() + BUTTON_TIMEOUT),
        )
    }

    fn press_fenced<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
        fence: PressFence,
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        let binding = binding.clone();
        let excluded = excluded.to_vec();
        Box::pin(native(&ACTION, HelperKind::SemanticSnapshot, move || {
            press::check(&binding, &excluded, Some(fence))
        }))
    }

    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        let origin = self.0;
        Box::pin(native(&ENTRY, HelperKind::SemanticEntry, move || {
            Ok(evidence(
                origin.elapsed().as_micros() as u64,
                checked_entry(),
            ))
        }))
    }

    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        let origin = self.0;
        let apps = excluded_apps.to_vec();
        Box::pin(retry_snapshot(limits.timeout, move |deadline| {
            let apps = apps.clone();
            native(&SNAPSHOT, HelperKind::SemanticSnapshot, move || {
                let displays = screens()?;
                let (window, root) = match accessibility::root(&displays) {
                    Ok(focused) => focused,
                    Err(reason) => {
                        // A lost trust grant or Secure Input always wins over a
                        // transient failure to obtain the focused window.
                        return Ok(Err(accessibility::check_trust().err().unwrap_or(reason)));
                    }
                };
                let limits = SnapshotLimits {
                    timeout: deadline.saturating_duration_since(Instant::now()),
                    ..limits
                };
                let builder = SnapshotBuilder::new(
                    binding,
                    topology_revision,
                    window,
                    &apps,
                    limits,
                    origin,
                )?;
                let snapshot = traverse(builder, root);
                accessibility::check_trust()
                    .map_err(|_| DesktopError::Unavailable("AX protection changed".into()))?;
                if !accessibility::visible_application(snapshot.window.app.as_deref()) {
                    return Err(DesktopError::Unavailable("AX visibility changed".into()));
                }
                Ok(Ok(snapshot))
            })
        }))
    }
}

// All AX objects and autoreleased values live and die on the action thread.
// Neither resolving nor pressing consults or changes the focused application.
mod press {
    use super::*;
    use crate::desktop::macos::objc::{Id, Pool, class, msg};
    use core_graphics::{
        display::{CFArrayGetCount, CFArrayGetValueAtIndex, CGRect},
        window,
    };
    use std::ffi::{CString, c_char, c_void};

    type Ref = *const c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXUIElementCreateApplication(pid: i32) -> Ref;
        fn AXUIElementGetPid(element: Ref, pid: *mut i32) -> i32;
        fn AXUIElementGetTypeID() -> usize;
        fn AXUIElementSetMessagingTimeout(element: Ref, seconds: f32) -> i32;
        fn AXUIElementCopyAttributeValue(element: Ref, key: Ref, value: *mut Ref) -> i32;
        fn AXUIElementCopyAttributeValues(
            element: Ref,
            key: Ref,
            index: isize,
            count: isize,
            values: *mut Ref,
        ) -> i32;
        fn AXUIElementCopyActionNames(element: Ref, names: *mut Ref) -> i32;
        fn AXUIElementPerformAction(element: Ref, action: Ref) -> i32;
        fn AXValueGetTypeID() -> usize;
        fn AXValueGetValue(value: Ref, kind: u32, out: *mut c_void) -> u8;
        fn CGRectMakeWithDictionaryRepresentation(value: Ref, rect: *mut CGRect) -> bool;
        fn CGRectEqualToRect(a: CGRect, b: CGRect) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFGetTypeID(value: Ref) -> usize;
        fn CFArrayGetTypeID() -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(value: Ref) -> u8;
        fn CFStringGetTypeID() -> usize;
        fn CFRetain(value: Ref) -> Ref;
        fn CFRelease(value: Ref);
        fn CFEqual(a: Ref, b: Ref) -> u8;
        fn CFHash(value: Ref) -> usize;
        fn CFDictionaryGetValue(dict: Ref, key: Ref) -> Id;
    }

    struct Owned(Ref);

    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }

    fn trust() -> Result<(), DesktopError> {
        accessibility::check_trust().map_err(|reason| match reason {
            ProtectedEntryReason::SecureInput => buttons::protected(),
            _ => DesktopError::Unavailable("AX permission unavailable".into()),
        })
    }

    fn string(value: Ref) -> Result<String, DesktopError> {
        unsafe {
            if value.is_null() || CFGetTypeID(value) != CFStringGetTypeID() {
                return Err(buttons::incomplete());
            }
            let bytes = msg!(value.cast_mut(), c"lengthOfBytesUsingEncoding:", usize, usize => 4);
            let text = msg!(value.cast_mut(), c"UTF8String", *const c_char);
            if text.is_null() || bytes > MAX_DISCOVERY_BYTES {
                return Err(buttons::incomplete());
            }
            let text = CStr::from_ptr(text)
                .to_str()
                .map_err(|_| buttons::incomplete())?;
            if text.len() != bytes {
                return Err(buttons::incomplete());
            }
            Ok(text.to_owned())
        }
    }

    fn key(name: &CStr) -> Result<Ref, DesktopError> {
        let value = unsafe {
            msg!(class(c"NSString"), c"stringWithUTF8String:", Id, *const c_char => name.as_ptr())
        };
        if value.is_null() {
            return Err(buttons::incomplete());
        }
        Ok(value)
    }

    fn application(bundle: &str) -> Result<(i32, u64), DesktopError> {
        let requested = CString::new(bundle).map_err(|_| stale_button())?;
        unsafe {
            let apps = msg!(class(c"NSRunningApplication"), c"runningApplicationsWithBundleIdentifier:", Id, Ref => key(&requested)?);
            match msg!(apps, c"count", usize) {
                0 => {
                    return Err(DesktopError::Unavailable(
                        "AX application unavailable".into(),
                    ));
                }
                1 => {}
                _ => return Err(buttons::multiple()),
            }
            let app = msg!(apps, c"firstObject", Id);
            let pid = msg!(app, c"processIdentifier", i32);
            if pid <= 0 || string(msg!(app, c"bundleIdentifier", Id))? != bundle {
                return Err(stale_button());
            }
            let date = msg!(app, c"launchDate", Id);
            let time = msg!(date, c"timeIntervalSinceReferenceDate", f64);
            Ok((pid, time.to_bits()))
        }
    }

    impl Owned {
        fn from_copy(status: i32, value: Ref) -> Result<Option<Self>, DesktopError> {
            match protected::ax_attribute(status, (!value.is_null()).then(|| Self(value))) {
                Ok(value) => Ok(value),
                Err(ProtectedEntryReason::Unsupported) => Ok(None),
                Err(_) => Err(buttons::incomplete()),
            }
        }

        fn element(self, expected: i32) -> Result<Self, DesktopError> {
            let mut pid = 0;
            unsafe {
                if CFGetTypeID(self.0) != AXUIElementGetTypeID()
                    || AXUIElementGetPid(self.0, &mut pid) != 0
                    || pid != expected
                    || AXUIElementSetMessagingTimeout(self.0, 0.15) != 0
                {
                    return Err(stale_button());
                }
            }
            Ok(self)
        }

        fn attribute(&self, name: &CStr) -> Result<Option<Self>, DesktopError> {
            let mut value = std::ptr::null();
            let status = unsafe { AXUIElementCopyAttributeValue(self.0, key(name)?, &mut value) };
            Self::from_copy(status, value)
        }

        fn text(&self, name: &CStr) -> Result<Option<String>, DesktopError> {
            self.attribute(name)?
                .map(|value| string(value.0))
                .transpose()
        }

        fn role(&self) -> Result<String, DesktopError> {
            let role = self.text(c"AXRole")?.ok_or_else(buttons::incomplete)?;
            let subrole = self.text(c"AXSubrole")?;
            protected::check_roles(Some(&role), Ok(subrole.as_deref())).map_err(|reason| {
                if reason == ProtectedEntryReason::SecureField {
                    buttons::protected()
                } else {
                    buttons::incomplete()
                }
            })?;
            Ok(role)
        }

        fn values(&self, limit: usize) -> Result<Vec<Self>, DesktopError> {
            unsafe {
                if CFGetTypeID(self.0) != CFArrayGetTypeID() {
                    return Err(buttons::incomplete());
                }
                let count = CFArrayGetCount(self.0.cast());
                if count < 0 || count as usize > limit {
                    return Err(buttons::incomplete());
                }
                (0..count)
                    .map(|i| {
                        let value = CFArrayGetValueAtIndex(self.0.cast(), i);
                        if value.is_null() {
                            return Err(buttons::incomplete());
                        }
                        Ok(Self(CFRetain(value)))
                    })
                    .collect()
            }
        }

        fn children(&self, name: &CStr, limit: usize, pid: i32) -> Result<Vec<Self>, DesktopError> {
            let mut value = std::ptr::null();
            let status = unsafe {
                AXUIElementCopyAttributeValues(
                    self.0,
                    key(name)?,
                    0,
                    (limit + 1) as isize,
                    &mut value,
                )
            };
            let Some(items) = Self::from_copy(status, value)? else {
                return Ok(Vec::new());
            };
            items
                .values(limit)?
                .into_iter()
                .map(|item| item.element(pid))
                .collect()
        }

        fn enabled_button(&self) -> Result<bool, DesktopError> {
            let enabled = self
                .attribute(c"AXEnabled")?
                .ok_or_else(buttons::incomplete)?;
            unsafe {
                if CFGetTypeID(enabled.0) != CFBooleanGetTypeID()
                    || CFBooleanGetValue(enabled.0) == 0
                {
                    return Ok(false);
                }
                let mut names = std::ptr::null();
                let status = AXUIElementCopyActionNames(self.0, &mut names);
                let Some(names) = Self::from_copy(status, names)? else {
                    return Ok(false);
                };
                let press = key(c"AXPress")?;
                Ok(names
                    .values(64)?
                    .iter()
                    .any(|name| CFEqual(name.0, press) != 0))
            }
        }

        // Match one Quartz window in global points. A same-sized sibling
        // at the same position cannot be disambiguated by a title.
        fn window_id(&self, pid: i32) -> Result<u32, DesktopError> {
            let position = self.attribute(c"AXPosition")?.ok_or_else(stale_button)?;
            let size = self.attribute(c"AXSize")?.ok_or_else(stale_button)?;
            let mut frame = CGRect::default();
            unsafe {
                if CFGetTypeID(position.0) != AXValueGetTypeID()
                    || CFGetTypeID(size.0) != AXValueGetTypeID()
                    || AXValueGetValue(position.0, 1, (&raw mut frame.origin).cast()) == 0
                    || AXValueGetValue(size.0, 2, (&raw mut frame.size).cast()) == 0
                    || frame.is_empty()
                {
                    return Err(stale_button());
                }
            }
            let list = window::copy_window_info(window::kCGWindowListExcludeDesktopElements, 0)
                .ok_or_else(buttons::incomplete)?;
            let mut found = None;
            for dict in &list {
                unsafe {
                    let owner = CFDictionaryGetValue(*dict, window::kCGWindowOwnerPID.cast());
                    if msg!(owner, c"intValue", i32) != pid {
                        continue;
                    }
                    let bounds = CFDictionaryGetValue(*dict, window::kCGWindowBounds.cast());
                    let mut rect = CGRect::default();
                    if bounds.is_null()
                        || !CGRectMakeWithDictionaryRepresentation(bounds, &mut rect)
                        || !CGRectEqualToRect(frame, rect)
                    {
                        continue;
                    }
                    let number = CFDictionaryGetValue(*dict, window::kCGWindowNumber.cast());
                    let id = msg!(number, c"unsignedIntValue", u32);
                    if id == 0 || found.replace(id).is_some() {
                        return Err(buttons::multiple());
                    }
                }
            }
            found.ok_or_else(stale_button)
        }
    }

    struct Candidate {
        element: Owned,
        window: std::rc::Rc<Owned>,
        path: Vec<usize>,
    }

    impl Candidate {
        fn label(&self) -> Result<String, DesktopError> {
            if self.element.role()? != "AXButton" {
                return Err(stale_button());
            }
            match self.element.text(c"AXTitle")? {
                Some(title) if !title.is_empty() => Ok(title),
                _ => Ok(self.element.text(c"AXDescription")?.unwrap_or_default()),
            }
        }

        fn binding(
            &self,
            app: &str,
            pid: i32,
            started: u64,
        ) -> Result<BackgroundTargetBinding, DesktopError> {
            let window = self
                .element
                .attribute(c"AXWindow")?
                .ok_or_else(stale_button)?
                .element(pid)?;
            if unsafe { CFEqual(window.0, self.window.0) } == 0 || !self.element.enabled_button()? {
                return Err(stale_button());
            }
            let label = self.label()?;
            let identifier = self.element.text(c"AXIdentifier")?.unwrap_or_default();
            let hash = unsafe { CFHash(self.element.0) };
            Ok(BackgroundTargetBinding {
                application: app.to_owned(),
                pid: pid as u32,
                label,
                window_id: Some(window.window_id(pid)?.to_string()),
                element_token: format!("{started}:{hash}:{:?}:{identifier}", self.path),
                destructive_or_ambiguous: false,
                webview_interior: false,
            })
        }
    }

    fn search(
        app: &str,
        label: Option<&str>,
        excluded: &[String],
    ) -> Result<(buttons::Buttons<Candidate>, i32, u64), DesktopError> {
        check_application(app, excluded)?;
        // Discovery returns labels. A fixed press with an exact supplied
        // label is governed separately by the background action policy.
        if label.is_none() && !accessibility::visible_application(Some(app)) {
            return Err(DesktopError::Unavailable(
                "AX application is outside observation scope".into(),
            ));
        }
        trust()?;
        let (pid, started) = application(app)?;
        let raw = unsafe { AXUIElementCreateApplication(pid) };
        if raw.is_null() {
            return Err(stale_button());
        }
        let root = Owned(raw).element(pid)?;
        if root.role()? != "AXApplication" {
            return Err(stale_button());
        }
        let mut buttons = buttons::Buttons::new(app, label);
        let mut remaining = buttons::MAX_NODES;
        let mut candidates = Vec::new();
        for window in root.children(c"AXWindows", remaining, pid)? {
            if window.role()? != "AXWindow" {
                return Err(buttons::incomplete());
            }
            let window = std::rc::Rc::new(window);
            let mut queue = VecDeque::new();
            let mut descend = |parent: &Owned, path: &[usize], queue: &mut VecDeque<Candidate>| {
                let children = parent.children(c"AXChildren", remaining, pid)?;
                remaining -= children.len();
                for (i, element) in children.into_iter().enumerate() {
                    let mut path = path.to_vec();
                    path.push(i);
                    queue.push_back(Candidate {
                        element,
                        window: window.clone(),
                        path,
                    });
                }
                Ok::<_, DesktopError>(())
            };
            descend(&window, &[], &mut queue)?;
            while let Some(candidate) = queue.pop_front() {
                let role = candidate.element.role()?;
                if matches!(
                    role.as_str(),
                    "AXWebArea" | "AXWebView" | "AXHTMLContent" | "AXDocument"
                ) {
                    buttons.web = true;
                    continue;
                }
                descend(&candidate.element, &candidate.path, &mut queue)?;
                if role == "AXButton" && candidate.element.enabled_button()? {
                    candidates.push(candidate);
                }
            }
        }
        trust()?;
        for candidate in candidates {
            // Only the selected control needs a Quartz window lookup.
            buttons.consider(&candidate.label()?, candidate)?;
        }
        if application(app)? != (pid, started) {
            return Err(stale_button());
        }
        trust()?;
        Ok((buttons, pid, started))
    }

    pub(super) fn discover(
        app: &str,
        excluded: &[String],
    ) -> Result<BackgroundDiscovery, DesktopError> {
        let _pool = Pool::new();
        search(app, None, excluded)?.0.discovery()
    }

    pub(super) fn resolve(
        app: &str,
        label: &str,
        excluded: &[String],
    ) -> Result<BackgroundTargetBinding, DesktopError> {
        let _pool = Pool::new();
        let (buttons, pid, started) = search(app, Some(label), excluded)?;
        buttons.selected()?.binding(app, pid, started)
    }

    pub(super) fn check(
        expected: &BackgroundTargetBinding,
        excluded: &[String],
        fence: Option<PressFence>,
    ) -> Result<BackgroundPressOutcome, DesktopError> {
        let _pool = Pool::new();
        expected.check(excluded)?;
        let (buttons, pid, started) =
            search(&expected.application, Some(&expected.label), excluded)?;
        let target = buttons.selected()?;
        if target.binding(&expected.application, pid, started)? != *expected {
            return Err(stale_button());
        }
        let Some(fence) = fence else {
            return Ok(BackgroundPressOutcome::NotDispatched);
        };
        let action = key(c"AXPress")?;
        trust()?;
        if !fence.enter() {
            return Ok(BackgroundPressOutcome::NotDispatched);
        }
        Ok(
            if unsafe { AXUIElementPerformAction(target.element.0, action) } == 0 {
                BackgroundPressOutcome::AppliedUnverified
            } else {
                BackgroundPressOutcome::Uncertain
            },
        )
    }
}

pub(in crate::desktop) trait Element: Sized {
    fn string(&self, name: &CStr) -> Result<Option<String>, ProtectedEntryReason>;
    fn bounds(&self, can_continue: impl FnOnce() -> bool) -> Option<Rect>;
    fn children(
        &self,
        limit: usize,
        can_continue: impl FnMut() -> bool,
    ) -> Result<Vec<Self>, ProtectedEntryReason>;
}

fn traverse(mut tree: SnapshotBuilder, root: impl Element) -> SemanticSnapshot {
    use ProtectedEntryReason::{SecureField, Unsupported};
    let mut queue = VecDeque::from([(None, root)]);
    while let Some((parent, element)) = queue.pop_front() {
        if !tree.can_continue() {
            break;
        }
        let Ok(Some(role)) = element.string(c"AXRole") else {
            tree.snapshot.truncated = true;
            continue;
        };
        if !tree.can_continue() {
            break;
        }
        let subrole = element.string(c"AXSubrole");
        let state = match protected::check_roles(
            Some(&role),
            subrole.as_ref().map(|s| s.as_deref()).map_err(|e| *e),
        ) {
            Ok(()) => EntryState::Clear,
            Err(SecureField) => EntryState::Protected,
            Err(_) => {
                tree.snapshot.truncated = true;
                continue;
            }
        };
        // Protection precedes even requesting a title. AXValue is never a
        // name fallback, including for apparently ordinary text controls.
        let name = if state == EntryState::Clear
            && role.len() < tree.limits.string_bytes
            && tree.can_continue()
        {
            match element.string(c"AXTitle") {
                Ok(name) => name,
                Err(Unsupported) => None,
                Err(_) => {
                    tree.snapshot.truncated = true;
                    None
                }
            }
        } else {
            None
        };
        if !tree.can_continue() {
            break;
        }
        let id = tree.snapshot.nodes.len() as u32;
        let node = SemanticNode {
            id,
            parent,
            role,
            protected: state == EntryState::Protected,
            name,
            bounds: element.bounds(|| tree.can_continue()),
        };
        if !tree.push(node, state) {
            continue;
        }
        let remaining = tree.limits.nodes - tree.snapshot.nodes.len() - queue.len();
        if remaining == 0 {
            tree.snapshot.truncated = true;
            continue;
        }
        match element.children(remaining, || tree.can_continue()) {
            Ok(children) => queue.extend(children.into_iter().map(|child| (Some(id), child))),
            Err(_) => tree.snapshot.truncated = true,
        }
    }
    tree.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use protected::Foreground;

    const LIMITS: SnapshotLimits = SnapshotLimits {
        nodes: 8,
        depth: 3,
        string_bytes: 256,
        timeout: STATELESS_TIMEOUT,
    };

    fn window() -> WindowIdentity {
        WindowIdentity {
            id: "42".into(),
            app: Some("editor".into()),
            process_id: Some(7),
            lifetime: None,
        }
    }

    fn builder(limits: SnapshotLimits) -> SnapshotBuilder {
        SnapshotBuilder::new(
            SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 1,
            },
            3,
            window(),
            &[],
            limits,
            Instant::now() - Duration::from_millis(5),
        )
        .unwrap()
    }

    #[derive(Clone, Copy)]
    enum Item {
        Window,
        Password,
        Broken,
        Field,
    }

    impl Element for Item {
        fn string(&self, name: &CStr) -> Result<Option<String>, ProtectedEntryReason> {
            let value = match name.to_bytes() {
                b"AXRole" => {
                    if matches!(self, Self::Window) {
                        "AXWindow"
                    } else {
                        "AXTextField"
                    }
                }
                b"AXSubrole" => match self {
                    Self::Password => "AXSecureTextField",
                    Self::Broken => return Err(ProtectedEntryReason::QueryFailed),
                    _ => return Err(ProtectedEntryReason::Unsupported),
                },
                b"AXTitle" => match self {
                    Self::Window => "中文",
                    Self::Field => "Address",
                    _ => panic!("requested a protected or unverified name"),
                },
                _ => panic!("unexpected attribute {name:?}"),
            };
            Ok(Some(value.into()))
        }

        fn bounds(&self, _: impl FnOnce() -> bool) -> Option<Rect> {
            None
        }

        fn children(
            &self,
            limit: usize,
            _: impl FnMut() -> bool,
        ) -> Result<Vec<Self>, ProtectedEntryReason> {
            match self {
                Self::Window => Ok([Self::Password, Self::Broken, Self::Field]
                    .into_iter()
                    .take(limit)
                    .collect()),
                Self::Field => Ok(Vec::new()),
                _ => panic!("descended into a protected or unverified control"),
            }
        }
    }

    #[test]
    fn never_requests_protected_names_children_or_editable_values() {
        let sample = traverse(builder(LIMITS), Item::Window);
        assert!(sample.truncated); // Failed subrole omitted the unverified subtree.
        assert_eq!(sample.nodes.len(), 3);
        assert!(sample.nodes[1].protected);
        assert!(sample.nodes[1].name.is_none());
        assert_eq!(sample.nodes[2].parent, Some(sample.nodes[0].id));
        assert_eq!(sample.nodes[2].name.as_deref(), Some("Address"));
    }

    #[tokio::test(start_paused = true)]
    async fn traversal_obeys_all_four_budgets() {
        for (limits, count) in [
            (SnapshotLimits { nodes: 2, ..LIMITS }, 2),
            (SnapshotLimits { depth: 0, ..LIMITS }, 1),
            (
                SnapshotLimits {
                    string_bytes: 0,
                    ..LIMITS
                },
                0,
            ),
        ] {
            let sample = traverse(builder(limits), Item::Window);
            assert!(sample.truncated);
            assert_eq!(sample.nodes.len(), count);
        }
        let sample = traverse(
            builder(SnapshotLimits {
                string_bytes: 11,
                ..LIMITS
            }),
            Item::Window,
        );
        assert!(sample.truncated);
        assert_eq!(sample.nodes[0].name.as_deref(), Some("中"));
        let tree = builder(LIMITS);
        tokio::time::advance(LIMITS.timeout).await;
        let sample = traverse(tree, Item::Window);
        assert!(sample.truncated && sample.nodes.is_empty());
        assert_eq!(sample.sampled_mono_us, 5000);
    }

    #[test]
    fn only_dual_no_value_in_a_stable_window_allows_unknown_focus() {
        let focus = |window_id| Foreground {
            pid: 7,
            application: "editor".into(),
            window_id,
            window: 42,
        };
        let none = protected::ax_attribute::<i32>(-25212, None);
        let result = |app, id| {
            let value = protected::merge_focus(focus(42), none, app, focus(id));
            evidence(5, Ok((value, window()))).sample
        };
        assert_eq!(result(none, 42).state, EntryState::UnknownFocus);
        assert_eq!(result(none, 42).reason, Some(EntryReason::NoValue));
        for sample in [
            result(none, 43),
            result(Ok(Some(1)), 42),
            result(protected::ax_attribute(-25212, Some(1)), 42),
            evidence(5, Err(ProtectedEntryReason::Untrusted)).sample,
            evidence(5, Err(ProtectedEntryReason::QueryFailed)).sample,
        ] {
            assert_eq!(sample.state, EntryState::Unavailable);
            assert_ne!(sample.reason, Some(EntryReason::NoValue));
        }
        let secure = evidence(5, Err(ProtectedEntryReason::SecureInput)).sample;
        assert_eq!(secure.source, EntrySource::SecureInput);
        assert_eq!(secure.state, EntryState::Protected);
    }

    #[tokio::test]
    async fn timed_out_traversal_keeps_its_slot_and_entry_remains_available() {
        let traversal = Capacity::default();
        let (resume, blocked) = std::sync::mpsc::channel();
        let (started, ready) = oneshot::channel();
        let stalled = traversal.run(STATELESS_TIMEOUT, || {
            Box::pin(native(&SNAPSHOT, HelperKind::SemanticSnapshot, move || {
                let _ = started.send(());
                blocked.recv().unwrap();
                Ok(1)
            }))
        });
        tokio::pin!(stalled);
        assert!(futures::poll!(&mut stalled).is_pending());
        ready.await.unwrap();
        assert_eq!(
            native(&ENTRY, HelperKind::SemanticEntry, || Ok(2))
                .await
                .unwrap(),
            2
        );
        assert!(matches!(stalled.await, Err(DesktopError::Unavailable(_))));
        assert!(
            traversal
                .run::<()>(STATELESS_TIMEOUT, || panic!("missing backoff"))
                .await
                .is_err()
        );
        assert!(
            native(&SNAPSHOT, HelperKind::SemanticSnapshot, || Ok(3))
                .await
                .is_err()
        );
        resume.send(()).unwrap();
        drop(SNAPSHOT.lock().await);
        assert_eq!(
            native(&SNAPSHOT, HelperKind::SemanticSnapshot, || Ok(4))
                .await
                .unwrap(),
            4
        );
    }
}
