use super::{DesktopError, InputSource, MouseButton, RefusalCode};
use tokio::time::Instant;

// The first click can be consumed by window activation or passed through
// to a control. Neither case proves that the control performed its action.
#[derive(Default)]
pub(super) struct Clicks {
    pub count: u8,
    next: Option<((i32, i32), bool)>,
    activation: Option<MouseButton>,
    activated_at: Option<Instant>,
}

impl Clicks {
    pub fn bind(&mut self, anchor: (i32, i32), background: bool) {
        self.next = Some((anchor, background));
    }

    pub fn begin(&mut self, point: (i32, i32), button: MouseButton) -> Result<bool, DesktopError> {
        let Some((anchor, background)) = self.next.take() else {
            return Ok(false);
        };
        if point != anchor || (background && self.count > 1) {
            return Err(DesktopError::Preflight(RefusalCode::StaleTarget));
        }
        if background {
            self.activation = Some(button);
        }
        Ok(true)
    }

    pub fn clear_target(&mut self) {
        self.next = None;
    }

    pub fn reset(&mut self) {
        self.count = 0;
        self.clear_target();
        self.activation = None;
    }

    pub fn needs_observation(&self, captured_at: Instant) -> bool {
        self.activated_at.is_some_and(|at| captured_at <= at)
    }

    pub fn released(&mut self, button: MouseButton) -> Result<(), DesktopError> {
        if self.activation != Some(button) {
            return Ok(());
        }
        self.activated_at = Some(Instant::now());
        self.reset();
        // A backend uncertainty preserves the dispatch receipt and aborts
        // any remaining click count. Only a new observation can be targeted.
        let reason =
            "First click may only have activated the window. Re-observe before clicking again.";
        tracing::info!(reason = "reobserve_after_activation", "{reason}");
        Err(DesktopError::Backend(reason.into()))
    }
}

// Hit testing only. The exclusion pass must see even the real cursor.
pub fn is_cursor(layer: i32, cursor_level: i32, owner: Option<&str>, title: Option<&str>) -> bool {
    layer == cursor_level && owner == Some("Window Server") && title == Some("Cursor")
}

// Only the registered Canvas is permanently transparent to mouse input.
pub fn is_canvas(id: u32, pid: i32, canvas: u32) -> bool {
    id != 0 && id == canvas && pid as u32 == std::process::id()
}

// Only a candidate for an independent AX hit check. Any positive alpha,
// including a nearly invisible menu, still owns the hit.
pub fn transparent_auxiliary(layer: i32, pid: i32, id: u32, alpha: Option<f64>) -> bool {
    layer != 0 && pid > 0 && pid as u32 != std::process::id() && id != 0 && alpha == Some(0.)
}

// The Dock itself, menus and other partial surfaces can take a click.
pub fn is_dock_backdrop(
    bundle: Option<&str>,
    layer: i32,
    dock_level: i32,
    exact_display: bool,
) -> bool {
    bundle == Some("com.apple.dock") && layer == dock_level && exact_display
}

#[derive(Debug, PartialEq, Eq)]
pub enum Selection {
    Skip,
    Defer,
    Take,
    Stop,
}

impl Selection {
    pub fn confirm_sibling(&self, deferred_alpha: Option<f64>) -> bool {
        *self == Self::Take && deferred_alpha.is_some_and(|alpha| alpha >= 1.0)
    }
}

// An untitled layer-zero surface may be a real document. Prefer a titled
// sibling, but never search through a different application's windows.
pub fn select_window(
    pending_pid: Option<i32>,
    pid: i32,
    bundle: Option<&str>,
    titled: bool,
    alpha: Option<f64>,
    hit: bool,
) -> Selection {
    use Selection::*;
    if !hit
        && (pid as u32 == std::process::id()
            || alpha == Some(0.0)
            || matches!(bundle, Some("com.apple.dock" | "com.apple.wallpaper.agent")))
    {
        return Skip;
    }
    if pending_pid.is_some_and(|pending| pending != pid) {
        return Stop;
    }
    // A translucent sibling over the anchor may still intercept a press.
    if !hit && !titled {
        return Defer;
    }
    Take
}

pub fn bundle_id_matches(requested: &str, native: &str) -> bool {
    requested == native && valid_bundle_id(requested)
}

pub fn valid_bundle_id(id: &str) -> bool {
    id.split('.').all(|part| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

// Also passed by value to the capture bridge. Zero denotes an ordered-out surface.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FilterCacheState {
    pub generation: u64,
    pub display: u32,
    pub ids: [u32; 3],
}
impl FilterCacheState {
    pub fn covers(self, next: Self) -> bool {
        self.display == next.display
            && self.generation == next.generation
            && covers_ids(self.ids, next.ids)
    }
}

pub fn covers_ids(old: [u32; 3], next: [u32; 3]) -> bool {
    old == next || next.into_iter().all(|id| id == 0 || old.contains(&id))
}

pub fn active_ids(mut ids: [u32; 3]) -> ([u32; 3], usize) {
    ids.sort_unstable();
    let hidden = ids.partition_point(|&id| id == 0);
    ids.rotate_left(hidden);
    (ids, ids.len() - hidden)
}

// A read has one packed RGBA destination. Count even the borrowed BGRA
// surface for the duration of the copy, including its row padding.
pub fn stream_fits(width: u32, height: u32, stride: usize) -> bool {
    const PIXEL_LIMIT: usize = 33_554_432;
    let Some(row) = (width as usize).checked_mul(4) else {
        return false;
    };
    row != 0
        && height != 0
        && stride >= row
        && stride
            .checked_add(row)
            .is_some_and(|bytes| bytes <= PIXEL_LIMIT / height as usize)
}

// A visible window can have no interactive region (TrayOnly).
pub fn valid_hud(ids: [u32; 3], pill_surface: bool, panel: bool) -> bool {
    ids[0] != 0 && pill_surface == (ids[1] != 0) && panel == (ids[2] != 0)
}

pub fn event_source(pid: i64, data: i64, marker: i64) -> InputSource {
    if data == marker {
        InputSource::Synthetic
    } else if pid == 0 {
        InputSource::Physical
    } else {
        InputSource::ExternalInjected
    }
}

pub fn on_overlay(ids: [u32; 3], target: i64, inside: bool) -> bool {
    if target == 0 {
        inside
    } else {
        target == i64::from(ids[1]) || target == i64::from(ids[2])
    }
}

pub enum Hit {
    Outside,
    Panel,
    Pill,
}

// This only exempts a click from takeover. AppKit handles the control.
pub fn button_on_overlay(
    source: InputSource,
    ids: [u32; 3],
    target: i64,
    recipient: i64,
    hit: Hit,
) -> bool {
    let own = i64::from(std::process::id());
    if source != InputSource::Physical || (recipient != 0 && recipient != own) {
        return false;
    }
    let inside = match hit {
        Hit::Pill => ids[1] != 0,
        Hit::Panel => ids[2] != 0,
        Hit::Outside => false,
    };
    on_overlay(ids, target, inside)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_backdrop_requires_native_owner_level_and_exact_display_frame() {
        let dock = Some("com.apple.dock");
        assert!(is_dock_backdrop(dock, 20, 20, true));
        assert!(!is_dock_backdrop(dock, 20, 20, false));
        assert!(!is_dock_backdrop(dock, 19, 20, true));
        for app in [None, Some("Dock"), Some("com.apple.dock.example")] {
            assert!(!is_dock_backdrop(app, 20, 20, true));
        }
    }

    #[test]
    fn foreground_prefers_a_titled_sibling_without_crossing_processes() {
        use Selection::*;
        let own = std::process::id() as i32;
        let pid = own + 1;
        let editor = Some("org.example.deskdive-editor");
        assert_eq!(select_window(None, own, None, true, None, false), Skip);
        assert_eq!(
            select_window(None, pid, editor, true, Some(0.0), false),
            Skip
        );
        for app in ["com.apple.dock", "com.apple.wallpaper.agent"] {
            assert_eq!(
                select_window(None, pid, Some(app), false, None, false),
                Skip
            );
        }
        assert_eq!(select_window(None, pid, editor, false, None, false), Defer);
        assert_eq!(
            select_window(Some(pid), pid, editor, true, None, false),
            Take
        );
        assert_eq!(
            select_window(Some(pid), pid + 1, editor, true, None, false),
            Stop
        );
    }

    #[test]
    fn titled_sibling_behind_an_opaque_window_needs_ax_confirmation() {
        let pid = std::process::id() as i32 + 1;
        for (alpha, confirm) in [(Some(1.0), true), (Some(0.5), false), (None, false)] {
            assert_eq!(
                select_window(None, pid, None, false, alpha, false),
                Selection::Defer
            );
            let sibling = select_window(Some(pid), pid, None, true, Some(1.0), false);
            assert_eq!(sibling.confirm_sibling(alpha), confirm);
        }
    }

    #[test]
    fn every_nonzero_alpha_sibling_owns_the_hit_even_without_a_title() {
        use Selection::*;
        for alpha in [None, Some(1.0), Some(0.5), Some(f64::MIN_POSITIVE)] {
            assert_eq!(select_window(None, 1, None, false, alpha, true), Take);
        }
        assert_eq!(select_window(None, 1, None, true, Some(0.5), true), Take);
        assert_eq!(select_window(Some(1), 2, None, true, None, true), Stop);
    }
}
