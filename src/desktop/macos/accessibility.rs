//! AX objects stay on the caller's native worker, including all CF releases.
use super::*;
use crate::desktop::semantic::ax::Element;
use core_graphics::display::{CFArrayGetCount, CFArrayGetValueAtIndex};

unsafe extern "C" {
    fn AXUIElementCopyAttributeValues(
        element: CFRef,
        attribute: CFRef,
        index: isize,
        max_values: isize,
        values: *mut CFRef,
    ) -> i32;
    fn CFArrayGetTypeID() -> usize;
    fn CFRetain(value: CFRef) -> CFRef;
}

pub(in crate::desktop) fn trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

pub(in crate::desktop) fn check_trust() -> Result<(), ProtectedEntryReason> {
    protected::check_trust(unsafe { IsSecureEventInputEnabled() != 0 }, trusted())
}

pub(in crate::desktop) fn visible_application(app: Option<&str>) -> bool {
    !app.is_some_and(driver::semantic_protected)
        && driver::semantic_privacy().is_some_and(|policy| {
            ObservationAllowlist(&policy).check(app, None, WindowSurface::Application)
                == VisibilityOutcome::Allowed
        })
}

pub(in crate::desktop) fn entry()
-> Result<(TextEntryEvidence, WindowIdentity), ProtectedEntryReason> {
    check_trust()?;
    let _pool = objc::Pool::new();
    let system = OwnedCF::system()?;
    let (app, before) = system.foreground()?;
    let window = window_identity(before.pid, before.window_id);
    // A missing second sample must not downgrade a positive field probe.
    let system_focus = system.focused_control(&before);
    if matches!(system_focus, Err(ProtectedEntryReason::SecureField)) {
        return Ok((TextEntryEvidence::Protected, window));
    }
    let app_focus = app.focused_control(&before);
    if matches!(app_focus, Err(ProtectedEntryReason::SecureField)) {
        return Ok((TextEntryEvidence::Protected, window));
    }
    let after = system.foreground();
    check_trust()?;
    let (_, after) = after?;
    let mut evidence = protected::merge_focus(before, system_focus, app_focus, after);
    if let TextEntryEvidence::UnknownFocus { application, .. } = &mut evidence {
        // Bind to the captured bundle, even for a named AX window.
        let Some(bundle) = &window.app else {
            return Ok((TextEntryEvidence::Unavailable, window));
        };
        application.clone_from(bundle);
    }
    Ok((evidence, window))
}

pub(in crate::desktop) fn root(
    screens: &[Screen],
) -> Result<(WindowIdentity, impl Element), ProtectedEntryReason> {
    check_trust()?;
    let _pool = objc::Pool::new();
    let (_, focus) = OwnedCF::system()?.foreground()?;
    let window = window_identity(focus.pid, focus.window_id);
    if !visible_application(window.app.as_deref()) {
        return Err(QueryFailed);
    }
    Ok((
        window,
        Node {
            element: focus.window,
            pid: focus.pid,
            screens,
        },
    ))
}

struct Node<'a> {
    element: OwnedCF,
    pid: i32,
    screens: &'a [Screen],
}

impl Element for Node<'_> {
    fn string(&self, name: &CStr) -> Result<Option<String>, ProtectedEntryReason> {
        self.element.string(name)
    }

    fn bounds(&self, can_continue: impl FnOnce() -> bool) -> Option<Rect> {
        screen::pixel_bounds(self.screens, self.element.frame(can_continue).ok()?)
    }

    fn children(
        &self,
        limit: usize,
        mut can_continue: impl FnMut() -> bool,
    ) -> Result<Vec<Self>, ProtectedEntryReason> {
        unsafe {
            let key = CFStringCreateWithCString(std::ptr::null(), c"AXChildren".as_ptr(), UTF8);
            if key.is_null() {
                return Err(QueryFailed);
            }
            let key = OwnedCF(key);
            let mut array = std::ptr::null();
            let status = AXUIElementCopyAttributeValues(
                self.element.0,
                key.0,
                0,
                limit.try_into().map_err(|_| QueryFailed)?,
                &mut array,
            );
            let array =
                match protected::ax_attribute(status, (!array.is_null()).then(|| OwnedCF(array))) {
                    Ok(Some(array)) if CFGetTypeID(array.0) == CFArrayGetTypeID() => array,
                    Ok(None) | Err(ProtectedEntryReason::Unsupported) => return Ok(Vec::new()),
                    _ => return Err(QueryFailed),
                };
            let count = CFArrayGetCount(array.0.cast());
            if count < 0 || count as usize > limit {
                return Err(QueryFailed);
            }
            let mut children = Vec::new();
            for i in 0..count {
                if !can_continue() {
                    break;
                }
                let value = CFArrayGetValueAtIndex(array.0.cast(), i);
                if value.is_null() {
                    return Err(QueryFailed);
                }
                // Array items are borrowed. Each queued child owns one retain.
                let element = OwnedCF(CFRetain(value)).element()?;
                if element.pid()? != self.pid {
                    return Err(QueryFailed);
                }
                children.push(Self { element, ..*self });
            }
            Ok(children)
        }
    }
}
