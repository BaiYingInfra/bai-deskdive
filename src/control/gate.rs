//! Effect classification, progress and repetition checks.
use super::*;

#[derive(Default)]
pub(super) struct ProgressGuard {
    ineffective: u8,
    pending: Option<(bool, Observation, Instant)>,
}

pub(super) enum ActionProgress {
    Compared(bool),
    AwaitingCapture {
        is_move: bool,
        before: Box<Observation>,
    },
}

impl ProgressGuard {
    pub fn can_defer(&self) -> bool {
        self.ineffective < 2 && self.pending.is_none()
    }

    pub fn awaiting_capture(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns true when this frame settled a deferred action.
    pub fn captured(&mut self, frame: &Observation) -> bool {
        if self.pending.as_ref().is_some_and(|(_, before, completed)| {
            before.observation_id != frame.observation_id && frame.captured_at >= *completed
        }) && let Some((is_move, before, _)) = self.pending.take()
        {
            // Only the first two samples may wait for the next capture.
            self.record(ActionProgress::Compared(progressed_for(
                is_move, &before, frame,
            )));
            return true;
        }
        false
    }

    pub fn observe(&mut self, before: &Observation, after: &Observation) {
        if self.pending.is_none() && self.ineffective > 0 && progressed(before, after) {
            self.ineffective = 0;
        }
    }

    pub fn record(&mut self, sample: ActionProgress) -> bool {
        let progress = match sample {
            ActionProgress::Compared(value) => value,
            ActionProgress::AwaitingCapture { is_move, before } => {
                // The Owner records a deferred sample only after receiving the
                // dispatch receipt, before the next capture can be requested.
                self.pending = Some((is_move, *before, Instant::now()));
                return false;
            }
        };
        self.ineffective = if progress {
            0
        } else {
            self.ineffective.saturating_add(1)
        };
        self.ineffective >= 3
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

const REPEAT_ACTION_LIMIT: usize = 4;
const REPEAT_CLICK_TOLERANCE: f64 = 0.008 + 1e-9;

#[derive(Default)]
pub(super) struct RepeatGuard {
    last: Option<Update>,
    streak: usize,
}

impl RepeatGuard {
    pub(super) fn blocks(&mut self, update: &Update) -> bool {
        if !effect(update).is_actuation() {
            return false;
        }
        if self
            .last
            .as_ref()
            .is_some_and(|last| identical(last, update))
        {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 1;
        }
        self.last = Some(update.clone());
        self.streak >= REPEAT_ACTION_LIMIT
    }

    pub(super) fn verified(
        &mut self,
        change: Option<u64>,
        result: &Result<ResultMsg, ControlError>,
    ) {
        if let Ok(ResultMsg::Verified(Evidence {
            observation_id,
            verdict: Verdict::Confirmed { .. },
            ..
        })) = result
            && Some(*observation_id) == change
        {
            self.reset();
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Only the original target can supply progress. A scene-wide comparison
/// still feeds the separate stall guard.
pub(super) fn target_change(
    before: &Observation,
    after: &Observation,
    action: &ResolvedStep,
) -> Option<u64> {
    use crate::frame::{CaretContext, RoiComparison, compare_roi};
    if before.observation_id == after.observation_id
        || after.captured_at < before.captured_at
        || before.bounds != after.bounds
        || before.monitors != after.monitors
        || before.active_window.as_ref().map(|w| &w.id)
            != after.active_window.as_ref().map(|w| &w.id)
    {
        return None;
    }
    let target = match action {
        ResolvedStep::Click { target, .. } | ResolvedStep::Scroll { target, .. } => *target,
        ResolvedStep::Drag { to, .. } => *to,
        // Owner already checked dispatch, foreground, editable evidence
        // and caret movement before confirming keyboard progress.
        ResolvedStep::Key { .. } | ResolvedStep::Text(_) => return Some(after.observation_id),
        _ => return None,
    };
    let roi = motion::target_roi(before.bounds, target, None)?;
    (compare_roi(before, after, roi, CaretContext::Progress) == RoiComparison::MeaningfulChange)
        .then_some(after.observation_id)
}

fn identical(a: &Update, b: &Update) -> bool {
    match (a, b) {
        (
            Update::Ready(Action::Click {
                target: Target::Point(a),
                button: a_button,
                count: a_count,
            }),
            Update::Ready(Action::Click {
                target: Target::Point(b),
                button: b_button,
                count: b_count,
            }),
        ) => {
            a_button == b_button
                && a_count == b_count
                && (a.x - b.x).abs() <= REPEAT_CLICK_TOLERANCE
                && (a.y - b.y).abs() <= REPEAT_CLICK_TOLERANCE
        }
        _ => a == b,
    }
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
        Update::SemanticAction { .. } | Update::Block(_) => Effect::DesktopInput,
        Update::Ready(action) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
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
    async fn a_delayed_pre_action_capture_cannot_settle_deferred_progress() {
        let mut guard = ProgressGuard::default();
        let before = obs_with(image::RgbaImage::new(12, 12));
        let mut sample = before.clone();
        sample.observation_id += 1;
        Arc::make_mut(&mut sample.frame).put_pixel(0, 0, image::Rgba([255; 4]));
        guard.record(ActionProgress::Compared(false));
        tokio::time::advance(Duration::from_millis(1)).await;
        guard.record(ActionProgress::AwaitingCapture {
            is_move: false,
            before: Box::new(before.clone()),
        });
        assert!(!guard.captured(&sample));
        guard.observe(&before, &sample);
        assert!(guard.awaiting_capture());
        sample.captured_at = Instant::now();
        sample.frame = before.frame;
        assert!(guard.captured(&sample));
        assert!(guard.record(ActionProgress::Compared(false)));
        assert!(!guard.can_defer());
    }

    #[test]
    fn progress_counts_a_dot_edit_but_not_a_caret_blink() {
        // The progress guard trusts compare_roi: a 4x4 dot appearing is real
        // progress, a blinking caret is not, and a disconnected glyph edit
        // (dot over stem, like a typed i) is progress too.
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

    fn click(x: f64, y: f64, button: MouseButton, count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y }),
            button,
            count,
        })
    }

    #[test]
    fn only_verified_changes_at_the_bound_control_reset_repetition() {
        let before = obs_with(image::RgbaImage::new(240, 180));
        let mut after = before.clone();
        after.observation_id = 2;
        let step = ResolvedStep::Click {
            target: ResolvedTarget {
                point: (60, 90),
                bounds: None,
            },
            button: MouseButton::Left,
            count: 1,
        };
        let update = click(0.25, 0.5, MouseButton::Left, 1);
        let result = |observation_id, verdict| {
            Ok(ResultMsg::Verified(Evidence {
                observation_id,
                verdict,
                elapsed: Duration::ZERO,
            }))
        };
        let confirmed = || Verdict::Confirmed {
            reason: "Value advanced".into(),
        };
        let mut guard = RepeatGuard::default();
        for _ in 0..3 {
            assert!(!guard.blocks(&update));
        }
        Arc::make_mut(&mut after.frame).put_pixel(239, 10, image::Rgba([255; 4]));
        for y in 70..90 {
            Arc::make_mut(&mut after.frame).put_pixel(60, y, image::Rgba([255; 4]));
        }
        let change = target_change(&before, &after, &step);
        assert_eq!(change, None);
        guard.verified(change, &result(2, confirmed()));
        assert!(!guard.blocks(&Update::Ready(Action::Inspect { target: None })));
        assert!(guard.blocks(&update));
        Arc::make_mut(&mut after.frame).put_pixel(66, 100, image::Rgba([255; 4]));
        let change = target_change(&before, &after, &step);
        assert_eq!(change, Some(2));
        guard.verified(change, &result(1, confirmed()));
        guard.verified(
            change,
            &result(
                2,
                Verdict::Uncertain {
                    reason: "Unknown".into(),
                },
            ),
        );
        assert!(guard.blocks(&update));
        guard.verified(change, &result(2, confirmed()));
        for _ in 0..3 {
            assert!(!guard.blocks(&update));
        }
        assert!(guard.blocks(&update));
    }

    #[test]
    fn neighboring_point_clicks_keep_the_streak_even_after_a_block() {
        let mut guard = RepeatGuard::default();
        for step in 0..5 {
            let offset = f64::from(step) * 0.004;
            let update = click(0.25 + offset, 0.5 - offset, MouseButton::Left, 1);
            assert_eq!(guard.blocks(&update), step >= 3);
        }

        let mut boundary = RepeatGuard::default();
        for step in 0..4 {
            let x = if step < 3 { 0.25 } else { 0.258 };
            assert_eq!(
                boundary.blocks(&click(x, 0.5, MouseButton::Left, 1)),
                step == 3
            );
        }
    }

    #[test]
    fn either_axis_button_or_count_can_break_a_point_click_streak() {
        let original = click(0.25, 0.5, MouseButton::Left, 1);
        for different in [
            click(0.259, 0.5, MouseButton::Left, 1),
            click(0.25, 0.509, MouseButton::Left, 1),
            click(0.25, 0.5, MouseButton::Right, 1),
            click(0.25, 0.5, MouseButton::Left, 2),
        ] {
            let mut guard = RepeatGuard::default();
            for _ in 0..3 {
                assert!(!guard.blocks(&original));
            }
            assert!(!guard.blocks(&different));
            assert!(!guard.blocks(&original));
        }
    }
}
