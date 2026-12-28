//! The accessible name contains only labels drawn on the annotation canvas.
use crate::{
    desktop::Rect,
    overlay::{OverlayShape, PillState, Scene},
};

pub(crate) fn labels(scene: &Scene, workspace: Rect, suppressed: bool) -> String {
    let mut name = String::new();
    if suppressed || matches!(scene.pill, PillState::Terminated) {
        return name;
    }
    for shape in &scene.shapes {
        if let OverlayShape::Label { at, text } = shape
            && let Ok((x, y)) = at.to_pixel(scene.bounds)
            && workspace.contains(x, y)
            && !text.trim().is_empty()
            && !text.contains('\0')
        {
            if !name.is_empty() {
                name.push('\n');
            }
            name.push_str(text.trim());
        }
    }
    name
}

#[derive(Default)]
pub(crate) struct Announcement {
    name: String,
    published: bool,
    notify: bool,
}

impl Announcement {
    // Hiding for capture clears the native property. Restoring the same
    // pixels must not speak the same labels again on every capture.
    pub(crate) fn update(
        &mut self,
        name: Option<String>,
        visible: bool,
        mut apply: impl FnMut(Option<&str>, bool) -> bool,
    ) {
        if let Some(name) = name
            && name != self.name
        {
            self.name = name;
            self.notify = true;
        }
        if visible && !self.name.is_empty() {
            if !self.notify && self.published {
                return;
            }
            if apply(Some(&self.name), self.notify) {
                self.published = true;
                self.notify = false;
                return;
            }
        }
        if self.published && apply(None, false) {
            self.published = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::NormPoint;

    #[test]
    fn only_visible_labels_are_combined_in_paint_order() {
        let bounds = Rect {
            x: -100,
            y: 0,
            width: 200,
            height: 100,
        };
        let label = |x, text: &str| OverlayShape::Label {
            at: NormPoint { x, y: 0.4 },
            text: text.into(),
        };
        let mut scene = Scene {
            revision: 1,
            bounds,
            pill: PillState::Ready,
            shapes: vec![
                label(0.1, "Left display"),
                label(0.6, "  Отмена "),
                OverlayShape::Box { bounds },
                label(0.7, "ignored\0suffix"),
                label(0.8, "保存"),
            ],
        };
        let workspace = Rect {
            x: 0,
            width: 100,
            ..bounds
        };
        assert_eq!(labels(&scene, workspace, false), "Отмена\n保存");
        assert_eq!(labels(&scene, workspace, true), "");
        scene.pill = PillState::Terminated;
        assert_eq!(labels(&scene, workspace, false), "");
    }

    #[test]
    fn publish_once_then_clear_on_hide_handoff_and_destroy() {
        let mut state = Announcement::default();
        let mut events = Vec::new();
        let mut update = |name: Option<&str>, visible| {
            state.update(name.map(str::to_owned), visible, |value, notify| {
                events.push((value.map(str::to_owned), notify));
                true
            });
        };
        update(Some("First"), false);
        update(None, true);
        update(Some("First"), true);
        update(None, false);
        update(None, true);
        update(Some(""), true);
        update(None, true);
        update(Some("Next"), true);
        update(Some(""), false);
        assert_eq!(
            events,
            [
                (Some("First".into()), true),
                (None, false),
                (Some("First".into()), false),
                (None, false),
                (Some("Next".into()), true),
                (None, false),
            ]
        );
    }

    #[test]
    fn failed_publication_does_not_mark_the_label_as_delivered() {
        let mut state = Announcement::default();
        state.update(Some("Name".into()), true, |_, _| false);
        assert!(!state.published);
        state.update(None, true, |name, notify| {
            assert_eq!(name, Some("Name"));
            assert!(notify);
            true
        });
        assert!(state.published);
    }
}
