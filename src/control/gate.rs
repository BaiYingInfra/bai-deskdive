//! Effect classification and observation checks.
use super::*;

pub(super) enum ActionProgress {
    Compared(bool),
    AwaitingCapture { before_id: u64 },
}

pub(super) struct DeferredCapture {
    before_id: u64,
    completed: Instant,
}

impl DeferredCapture {
    pub fn new(before_id: u64) -> Self {
        Self {
            before_id,
            completed: Instant::now(),
        }
    }

    pub fn accepts(&self, frame: &Observation) -> bool {
        frame.observation_id != self.before_id && frame.captured_at >= self.completed
    }
}

pub(super) fn progressed_for(is_move: bool, before: &Observation, after: &Observation) -> bool {
    if is_move
        && let (Some(prev), Some(next)) = (before.pointer, after.pointer)
        && (prev.point.x - next.point.x).hypot(prev.point.y - next.point.y) > 1e-3
    {
        return true;
    }
    progressed(before, after)
}

pub(super) fn progressed(before: &Observation, after: &Observation) -> bool {
    use crate::frame::{CaretContext, OsDelta, RoiComparison, compare_roi};
    let geometry_changed =
        before.bounds != after.bounds || before.frame.dimensions() != after.frame.dimensions();
    let delta = OsDelta::between(
        before.active_window.as_ref(),
        after.active_window.as_ref(),
        geometry_changed,
    );
    delta.focus_changed
        || delta.geometry_changed
        || before.monitors != after.monitors
        || compare_roi(before, after, before.bounds, CaretContext::Progress)
            == RoiComparison::MeaningfulChange
}

/// Local control verbs are never forwarded as remote prompts. Authority for
/// the memory store still comes exclusively from the stamped ingress origin.
pub(super) fn local_command(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let Some(verb) = words.next() else {
        return false;
    };
    match verb
        .trim_start_matches('/')
        .trim_end_matches(':')
        .to_ascii_lowercase()
        .as_str()
    {
        "remember" | "reset_session" | "resetsession" | "reset-session" | "reset_safety" => true,
        "reset" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("session") || s.eq_ignore_ascii_case("safety")),
        "write" | "append" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("memory.md")),
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    ReadOnly,
    DesktopInput,
    ExternalInput,
    StillExport,
}

impl Effect {
    pub const fn requires_execution_authority(self) -> bool {
        !matches!(self, Self::ReadOnly)
    }

    pub const fn requires_target_preflight(self) -> bool {
        self.is_actuation()
    }

    pub const fn is_actuation(self) -> bool {
        matches!(self, Self::DesktopInput | Self::ExternalInput)
    }
}

pub(super) fn effect(update: &Update) -> Effect {
    match update {
        Update::StillExport => Effect::StillExport,
        _ if matches!(ControlValidation::background_target(update), Some((_, ""))) => {
            Effect::ReadOnly
        }
        Update::SemanticAction { .. } | Update::Block(_) | Update::Hold(_) => Effect::DesktopInput,
        Update::Ready(action) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
            | Action::Draw { .. }
            | Action::Scroll { .. }
            | Action::Key { .. }
            | Action::Text(_) => Effect::DesktopInput,
            Action::Inspect { .. }
            | Action::Wait(_)
            | Action::Stop
            | Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. }
            | Action::Clear => Effect::ReadOnly,
        },
        Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_) | Update::SceneDelta { .. } => {
            Effect::ReadOnly
        }
    }
}

fn printable(key: &str) -> bool {
    key.eq_ignore_ascii_case("space")
        || (key.chars().count() == 1 && !key.starts_with(char::is_control))
}

fn command_modifier(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "cmd" | "command" | "meta" | "super" | "win"
    )
}

pub(super) fn text_payload(update: &Update) -> Option<&str> {
    match update {
        Update::Ready(Action::Text(text)) => Some(text),
        Update::SemanticAction { intent, target, .. }
            if intent.eq_ignore_ascii_case("clipboard_paste") && !target.is_empty() =>
        {
            Some(target)
        }
        _ => None,
    }
}

pub(super) fn protected_entry(update: &Update) -> bool {
    if text_payload(update).is_some() {
        return true;
    }
    match update {
        Update::SemanticAction { intent, .. } => intent.eq_ignore_ascii_case("clipboard_paste"),
        Update::Ready(Action::Key { chord }) => {
            let command = chord
                .iter()
                .position(|key| command_modifier(key))
                .unwrap_or(chord.len());
            (chord.iter().any(|k| k.eq_ignore_ascii_case("shift"))
                && chord.iter().any(|k| k.eq_ignore_ascii_case("insert")))
                || chord[..command].iter().any(|key| printable(key))
                || chord[command..]
                    .iter()
                    .any(|key| key.eq_ignore_ascii_case("v"))
        }
        _ => false,
    }
}

pub(super) enum VisibleBounds {
    Absent,
    Matched(Rect),
    Inconsistent,
}

fn valid_roi(frame: &Observation, bounds: Rect) -> bool {
    crate::frame::display_scale(frame, bounds).is_some()
        && crate::frame::frame_roi(frame, bounds).is_some()
}

// DWM metadata belongs to one observation. Distinguish missing evidence on
// both frames from a change or invalid report on either frame.
pub(super) fn visible_bounds(
    desktop: &dyn DesktopBackend,
    before: &Observation,
    after: &Observation,
) -> VisibleBounds {
    let geometry = [before, after].map(|frame| {
        desktop
            .window_geometry(frame.observation_id)
            .filter(|g| g.visible_frame_bounds.is_some())
    });
    if geometry == [None, None] {
        return VisibleBounds::Absent;
    }
    let visible = |frame: &Observation, geometry: Option<crate::desktop::WindowGeometry>| {
        let window = frame.active_window.as_ref()?;
        let outer = window.bounds?;
        let identity = desktop.window_identity(frame)?;
        let geometry = geometry?;
        let bounds = geometry.visible_frame_bounds?;
        let right = bounds
            .x
            .checked_add_unsigned(bounds.width.checked_sub(1)?)?;
        let bottom = bounds
            .y
            .checked_add_unsigned(bounds.height.checked_sub(1)?)?;
        if identity.id.trim().is_empty()
            || identity.id != window.id
            || identity.app != window.app
            || geometry.outer_bounds != outer
            || !outer.contains(bounds.x, bounds.y)
            || !outer.contains(right, bottom)
            || !valid_roi(frame, bounds)
        {
            return None;
        }
        Some((identity, bounds))
    };
    match visible(before, geometry[0]) {
        Some(pair) if visible(after, geometry[1]).as_ref() == Some(&pair) => {
            VisibleBounds::Matched(pair.1)
        }
        _ => VisibleBounds::Inconsistent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_and_paste_keep_the_original_text_and_empty_paste_stays_a_chord() {
        let payload = "A\r\nB\nC\rD😀";
        let paste = |text: &str| Update::SemanticAction {
            intent: "clipboard_paste".into(),
            target: text.into(),
            expected_effect: String::new(),
        };
        for update in [
            Update::Ready(Action::Text(payload.into())),
            paste(payload),
            Update::Ready(
                ActionBlockStep::TypeText {
                    text: payload.into(),
                }
                .into(),
            ),
        ] {
            assert!(protected_entry(&update));
            assert_eq!(text_payload(&update), Some(payload));
        }
        assert!(protected_entry(&paste("")));
        assert_eq!(text_payload(&paste("")), None);
    }

    #[test]
    fn authority_and_target_requirements_are_distinct() {
        assert!(!CommandOrigin::Companion.can_remember());
        for (effect, authority, input) in [
            (Effect::ReadOnly, false, false),
            (Effect::DesktopInput, true, true),
            (Effect::ExternalInput, true, true),
            (Effect::StillExport, true, false),
        ] {
            assert_eq!(effect.requires_execution_authority(), authority);
            assert_eq!(effect.requires_target_preflight(), input);
            assert_eq!(effect.is_actuation(), input);
        }
    }

    fn obs_with(frame: image::RgbaImage) -> Observation {
        Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: frame.width(),
                height: frame.height(),
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_capture_requires_a_new_frame_taken_after_dispatch() {
        let mut frame = obs_with(image::RgbaImage::new(12, 12));
        tokio::time::advance(Duration::from_millis(1)).await;
        let pending = DeferredCapture::new(frame.observation_id);
        frame.observation_id += 1;
        assert!(!pending.accepts(&frame));
        frame.captured_at = Instant::now();
        assert!(pending.accepts(&frame));
        frame.observation_id -= 1;
        assert!(!pending.accepts(&frame));
    }

    #[test]
    fn progress_counts_a_dot_edit_but_not_a_caret_blink() {
        // A disconnected glyph edit can include both a dot and a stem.
        let base = image::RgbaImage::from_pixel(200, 200, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());
        let paint = |blocks: &[(u32, u32, u32, u32)]| {
            let mut frame = base.clone();
            for &(x, y, w, h) in blocks {
                for row in y..y + h {
                    for col in x..x + w {
                        frame.put_pixel(col, row, image::Rgba([240, 240, 240, 255]));
                    }
                }
            }
            obs_with(frame)
        };
        assert!(progressed(&before, &paint(&[(50, 40, 4, 4)])));
        assert!(progressed(
            &before,
            &paint(&[(50, 40, 2, 2), (50, 44, 2, 10)])
        ));
        assert!(!progressed(&before, &paint(&[(50, 40, 2, 16)])));
    }

    #[test]
    fn progress_detects_a_distant_equal_luma_edit_and_preserves_skipped_rows_at_4k() {
        let before = obs_with(image::RgbaImage::from_pixel(
            3840,
            2160,
            image::Rgba([0, 128, 15, 255]),
        ));
        let mut after = before.clone();
        for y in 12..28 {
            Arc::make_mut(&mut after.frame).put_pixel(12, y, image::Rgba([255; 4]));
        }
        assert!(!progressed(&before, &after));
        Arc::make_mut(&mut after.frame).put_pixel(3839, 2159, image::Rgba([255, 0, 0, 255]));
        assert!(progressed(&before, &after));
        Arc::make_mut(&mut after.frame).put_pixel(3839, 2159, image::Rgba([3, 128, 15, 0]));
        assert!(!progressed(&before, &after));
        Arc::make_mut(&mut after.frame).put_pixel(12, 20, image::Rgba([0, 128, 15, 255]));
        assert!(progressed(&before, &after));
    }
}
