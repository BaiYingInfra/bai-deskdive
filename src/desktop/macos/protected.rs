use super::{DesktopError, RefusalCode, TextEntryEvidence};
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    // Identity from admission, used only to detect a switch before a key down.
    static ENTRY_TARGET: TextEntryEvidence;
}

// Keep the shared Work call site source-compatible.
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(unused_imports))]
pub(crate) use with_entry_target as with_reviewed_focus;

pub(crate) async fn with_entry_target<T>(
    focus: TextEntryEvidence,
    action: impl Future<Output = T>,
) -> T {
    ENTRY_TARGET.scope(focus, action).await
}

// A Hold press runs on a separate task and needs its own target binding.
pub(crate) fn spawn_press<T: Send + 'static>(
    entry: Option<TextEntryEvidence>,
    press: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    if let Some(focus @ TextEntryEvidence::UnknownFocus { .. }) = entry {
        tokio::spawn(with_entry_target(focus, press))
    } else {
        tokio::spawn(press)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtectedEntryReason {
    SecureInput,
    Untrusted,
    SecureField,
    Unsupported,
    CannotComplete,
    QueryFailed,
}

impl ProtectedEntryReason {
    pub fn evidence(self) -> TextEntryEvidence {
        match self {
            Self::SecureInput | Self::SecureField => TextEntryEvidence::Protected,
            _ => TextEntryEvidence::Unavailable,
        }
    }
}

#[derive(PartialEq)]
pub struct Foreground<T> {
    pub pid: i32,
    pub application: String,
    pub window_id: u32,
    pub window: T,
}

pub fn merge_focus<T: PartialEq>(
    before: Foreground<T>,
    system: Result<Option<T>, ProtectedEntryReason>,
    app: Result<Option<T>, ProtectedEntryReason>,
    after: Foreground<T>,
) -> TextEntryEvidence {
    use TextEntryEvidence::*;
    if before != after
        || before.pid <= 0
        || before.window_id == 0
        || before.application.trim().is_empty()
    {
        return Unavailable;
    }
    match (system, app) {
        (Err(ProtectedEntryReason::SecureField | ProtectedEntryReason::SecureInput), _)
        | (_, Err(ProtectedEntryReason::SecureField | ProtectedEntryReason::SecureInput)) => {
            Protected
        }
        (Err(reason), _) | (_, Err(reason)) => reason.evidence(),
        (Ok(Some(a)), Ok(Some(b))) if a == b => Clear,
        (Ok(None), Ok(None)) => UnknownFocus {
            application: before.application,
            window_id: before.window_id.to_string(),
        },
        _ => Unavailable,
    }
}

pub fn ax_attribute<T>(status: i32, value: Option<T>) -> Result<Option<T>, ProtectedEntryReason> {
    const ATTRIBUTE_UNSUPPORTED: i32 = -25205;
    const NO_VALUE: i32 = -25212;
    match (status, value) {
        (0, Some(value)) => Ok(Some(value)),
        (NO_VALUE, None) => Ok(None),
        (ATTRIBUTE_UNSUPPORTED, None) => Err(ProtectedEntryReason::Unsupported),
        (AX_CANNOT_COMPLETE, None) => Err(ProtectedEntryReason::CannotComplete),
        _ => Err(ProtectedEntryReason::QueryFailed),
    }
}

// kAXErrorCannotComplete is a transient messaging failure. An invalid element,
// malformed result, identity mismatch or missing value is not that evidence.
const AX_CANNOT_COMPLETE: i32 = -25204;

// On macOS 27, AXFocusedApplication can return the app with NoValue
// when the app has no focused control.
pub fn ax_focused_application<T>(status: i32, value: Option<T>) -> Result<T, ProtectedEntryReason> {
    const NO_VALUE: i32 = -25212;
    match (status, value) {
        (0 | NO_VALUE, Some(value)) => Ok(value),
        (AX_CANNOT_COMPLETE, None) => Err(ProtectedEntryReason::CannotComplete),
        _ => Err(ProtectedEntryReason::QueryFailed),
    }
}

pub fn check_trust(
    secure_input_enabled: bool,
    ax_trusted: bool,
) -> Result<(), ProtectedEntryReason> {
    use ProtectedEntryReason::*;
    if secure_input_enabled {
        return Err(SecureInput);
    }
    if !ax_trusted {
        return Err(Untrusted);
    }
    Ok(())
}

pub fn check_roles(
    focused_role: Option<&str>,
    focused_subrole: Result<Option<&str>, ProtectedEntryReason>,
) -> Result<(), ProtectedEntryReason> {
    use ProtectedEntryReason::*;
    if focused_role == Some("AXSecureTextField") || focused_subrole == Ok(Some("AXSecureTextField"))
    {
        return Err(SecureField);
    }
    if focused_role.is_none_or(|role| role.trim().is_empty()) {
        return Err(QueryFailed);
    }
    // AXSubrole alone is optional, including when a control doesn't implement it.
    match focused_subrole {
        Err(Unsupported) | Ok(None) => Ok(()),
        Ok(Some(role)) if !role.trim().is_empty() => Ok(()),
        _ => Err(QueryFailed),
    }
}

pub fn is_protected_key_down(key: &str, cmd_held: bool) -> bool {
    if cmd_held {
        return key.eq_ignore_ascii_case("v");
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => ch != '\0' && !ch.is_control(),
        _ => key.eq_ignore_ascii_case("space"),
    }
}

pub fn check_entry(evidence: TextEntryEvidence) -> Result<(), DesktopError> {
    match &evidence {
        TextEntryEvidence::Protected => Err(DesktopError::Preflight(RefusalCode::ProtectedEntry)),
        TextEntryEvidence::Unavailable => Err(DesktopError::Unavailable(
            "Text entry blocked because AX focus could not be verified".into(),
        )),
        TextEntryEvidence::UnknownFocus {
            application,
            window_id,
        } if application.trim().is_empty()
            || !window_id.parse::<u32>().is_ok_and(|id| id > 0)
            || ENTRY_TARGET
                .try_with(|target| target != &evidence)
                .unwrap_or(false) =>
        {
            Err(DesktopError::Preflight(RefusalCode::StaleTarget))
        }
        TextEntryEvidence::Clear | TextEntryEvidence::UnknownFocus { .. } => Ok(()),
    }
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) async fn type_text<F: Future<Output = Result<TextEntryEvidence, DesktopError>>>(
    text: &str,
    mut probe: impl FnMut() -> F,
    mut post: impl FnMut(char) -> Result<(), DesktopError>,
) -> Result<(), DesktopError> {
    for ch in text.chars() {
        check_entry(probe().await?)?;
        post(ch)?;
    }
    Ok(())
}

pub(super) fn is_command(lower: &str) -> bool {
    matches!(lower, "cmd" | "command" | "meta" | "super" | "win")
}

pub(crate) async fn guard_key_down(
    key: &str,
    held: &[String],
    token: &CancellationToken,
    interrupted: &CancellationToken,
    probe: impl Future<Output = Result<TextEntryEvidence, DesktopError>>,
) -> Result<(), DesktopError> {
    let command = held.iter().any(|key| is_command(&key.to_ascii_lowercase()));
    if !is_protected_key_down(key, command) {
        return Ok(());
    }
    // Only the AX query may outlive cancellation.
    tokio::select! {
        biased;
        _ = token.cancelled() => Err(DesktopError::Cancelled),
        _ = interrupted.cancelled() => Err(DesktopError::Cancelled),
        evidence = probe => check_entry(evidence?),
    }
}

// Standalone integration tests inject synchronous, controllably blocked probes.
#[cfg(test)]
#[allow(dead_code)]
pub async fn before_key_down(
    key: &str,
    held: &[String],
    token: &CancellationToken,
    interrupted: &CancellationToken,
    probe: impl FnOnce() -> TextEntryEvidence + Send + 'static,
) -> Result<(), DesktopError> {
    guard_key_down(key, held, token, interrupted, async {
        tokio::task::spawn_blocking(probe)
            .await
            .map_err(|e| DesktopError::Backend(e.to_string()))
    })
    .await
}

/// Check before requesting any pixels and again before handing the clean
/// image to the caller. A focus change may have happened during acquisition.
pub(super) fn guard_capture(
    mut protected: impl FnMut() -> bool,
    acquire: impl FnOnce() -> Result<image::RgbaImage, DesktopError>,
) -> Result<image::RgbaImage, DesktopError> {
    use zeroize::Zeroize;

    let denied = DesktopError::Preflight(RefusalCode::ProtectedEntry);
    if protected() {
        return Err(denied);
    }
    let image = acquire()?;
    if protected() {
        image.into_raw().zeroize();
        return Err(denied);
    }
    Ok(image)
}

/// Recording and screenshots share the bounded secure-field probe. The desktop
/// and applications without a focused AX element are normal capture targets.
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
pub fn is_protected_input_active() -> bool {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
    }
    // The recording thread polls every 150 ms. Always sample Carbon directly,
    // even if the previous AX field lookup never returned. Keep its last
    // positive result until a fresh probe completes.
    if unsafe { IsSecureEventInputEnabled() != 0 } {
        return true;
    }
    static SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static SECURE: AtomicBool = AtomicBool::new(false);
    if let Ok(guard) = SLOT.try_lock() {
        let (done, wait) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("AX secure field".into())
            .spawn(move || {
                SECURE.store(secure_field(), Ordering::Release);
                drop(guard);
                let _ = done.send(());
            });
        let _ = wait.recv_timeout(std::time::Duration::from_millis(150));
    }
    SECURE.load(Ordering::Acquire) || unsafe { IsSecureEventInputEnabled() != 0 }
}

#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
fn secure_field() -> bool {
    use std::ffi::{CStr, c_char, c_void};
    type CFRef = *const c_void;
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateSystemWide() -> CFRef;
        fn AXUIElementGetTypeID() -> usize;
        fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
        fn AXUIElementCopyAttributeValue(element: CFRef, key: CFRef, value: *mut CFRef) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CFRef);
        fn CFGetTypeID(value: CFRef) -> usize;
        fn CFEqual(a: CFRef, b: CFRef) -> u8;
        fn CFStringCreateWithCString(
            allocator: CFRef,
            bytes: *const c_char,
            encoding: u32,
        ) -> CFRef;
    }

    // This module also builds standalone in the native macOS integration suite.
    struct OwnedCF(CFRef);
    impl Drop for OwnedCF {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) }
        }
    }

    impl OwnedCF {
        fn string(name: &CStr) -> Option<Self> {
            let value =
                unsafe { CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), 0x08000100) };
            (!value.is_null()).then(|| Self(value))
        }

        fn attribute(&self, name: &CStr) -> Option<Self> {
            let key = Self::string(name)?;
            let mut value = std::ptr::null();
            let status = unsafe { AXUIElementCopyAttributeValue(self.0, key.0, &mut value) };
            ax_attribute(status, (!value.is_null()).then(|| Self(value)))
                .ok()
                .flatten()
        }
    }

    unsafe {
        if AXIsProcessTrusted() == 0 {
            return false;
        }
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return false;
        }
        let system = OwnedCF(system);
        AXUIElementSetMessagingTimeout(system.0, 0.15);
        let Some(focused) = system
            .attribute(c"AXFocusedUIElement")
            .filter(|el| CFGetTypeID(el.0) == AXUIElementGetTypeID())
        else {
            return false;
        };
        AXUIElementSetMessagingTimeout(focused.0, 0.15);
        let Some(secure) = OwnedCF::string(c"AXSecureTextField") else {
            return false;
        };
        [c"AXRole", c"AXSubrole"].into_iter().any(|key| {
            focused
                .attribute(key)
                .is_some_and(|value| CFEqual(value.0, secure.0) != 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProtectedEntryReason::QueryFailed;

    #[test]
    fn protected_capture_never_acquires_and_late_protection_never_publishes() {
        let denied = guard_capture(|| true, || panic!("acquired protected pixels"));
        assert!(matches!(
            denied,
            Err(DesktopError::Preflight(RefusalCode::ProtectedEntry))
        ));
        for late in [false, true] {
            let mut probes = [false, late].into_iter();
            let result = guard_capture(
                || probes.next().unwrap(),
                || Ok(image::RgbaImage::new(1, 1)),
            );
            assert_eq!(probes.len(), 0);
            assert_eq!(result.is_ok(), !late);
        }
    }

    #[tokio::test]
    async fn hold_press_rechecks_the_target_and_honors_positive_protection() {
        let focus = TextEntryEvidence::UnknownFocus {
            application: "Editor".into(),
            window_id: "42".into(),
        };
        let expected = focus.clone();
        spawn_press(Some(focus.clone()), async move {
            check_entry(expected).unwrap();
            assert!(matches!(
                check_entry(TextEntryEvidence::Protected),
                Err(DesktopError::Preflight(RefusalCode::ProtectedEntry))
            ));
            assert!(
                check_entry(TextEntryEvidence::UnknownFocus {
                    application: "Other".into(),
                    window_id: "42".into(),
                })
                .is_err()
            );
        })
        .await
        .unwrap();
        check_entry(focus).unwrap();
    }

    #[tokio::test]
    async fn late_protection_refuses_before_posting_the_next_character() {
        for prefix in ["", "a"] {
            let mut posted = String::new();
            let mut clear = prefix.chars();
            let outcome = type_text(
                "ab",
                || {
                    let sample = if clear.next().is_some() {
                        TextEntryEvidence::Clear
                    } else {
                        TextEntryEvidence::Protected
                    };
                    std::future::ready(Ok(sample))
                },
                |ch| {
                    posted.push(ch);
                    Ok(())
                },
            )
            .await;
            assert_eq!(posted, prefix);
            assert!(
                matches!(
                    outcome,
                    Err(DesktopError::Preflight(RefusalCode::ProtectedEntry))
                ),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn only_focused_application_accepts_no_value_with_an_element() {
        for status in [0, -25212] {
            assert_eq!(ax_focused_application(status, Some(7)), Ok(7));
            assert_eq!(
                ax_focused_application::<i32>(status, None),
                Err(QueryFailed)
            );
        }
        for status in [-25205, -25204, -25211] {
            assert_eq!(ax_focused_application(status, Some(7)), Err(QueryFailed));
        }
        assert_eq!(ax_attribute(-25212, Some(7)), Err(QueryFailed));
    }
}
