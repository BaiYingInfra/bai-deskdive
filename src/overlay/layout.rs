use super::*;
use crate::config::HudAnchor;
use crate::i18n::{I18nCatalog, Locale, MsgKey};
use crate::recording::{RecordingState, RecordingStatus};
use cosmic_text::{FontSystem, Weight};

// Keep AppKit's bottom-left point coordinates out of the pixel layout.
#[cfg(any(target_os = "macos", test))]
pub(super) mod appkit_geometry {
    pub fn top_inset(
        (y, height): (f64, f64),
        (visible_y, visible_height): (f64, f64),
        safe_top: f64,
        scale: f64,
    ) -> u32 {
        let menu = (y + height) - (visible_y + visible_height);
        (menu.max(safe_top).max(0.0) * scale.max(0.0)).ceil() as u32
    }

    pub fn flip_y(primary_height: f64, top: f64, height: f64) -> f64 {
        primary_height - top - height
    }

    pub fn local_pixel(x: f64, y: f64, height: f64, scale: f64) -> (i32, i32) {
        (
            (x * scale).floor() as i32,
            ((height - y) * scale).floor() as i32,
        )
    }
}

impl PillState {
    pub fn status(&self) -> &'static str {
        use MsgKey::*;
        I18nCatalog::new(Locale::En).text(match self {
            Self::Ready => StatusReady,
            Self::Listening => StatusListening,
            Self::Reviewing(prompt) => match prompt.retired {},
            Self::Running => StatusRunning,
            Self::Paused => StatusPaused,
            Self::Editing => StatusEditing,
            Self::Terminated => StatusStopped,
        })
    }
}

/// Global face, local controls. Layout, paint and native input use the same pixels.
#[derive(Debug, Clone)]
pub struct PillLayout {
    pub bounds: Rect,
    pub scale: f32,
    pub orb: Rect,
    pub editor: Option<Rect>,
    pub stop: Option<Rect>,
    pub resume: Option<Rect>,
    pub(super) status: Rect,
    pub(super) notice: Option<MsgKey>,
    pub(super) details: Option<(Rect, String)>,
    pub(super) host: Rect,
    pub(super) locale: Locale,
    pub(super) muted: bool,
    pub(super) sharing: bool,
    pub(super) recording: Option<RecordingMark>,
    live_width: u32,
}

#[derive(Debug, Clone)]
pub(super) struct RecordingMark {
    pub elapsed: String,
    pub paused: bool,
}

pub(super) fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right =
        a.x.saturating_add_unsigned(a.width)
            .min(b.x.saturating_add_unsigned(b.width));
    let bottom =
        a.y.saturating_add_unsigned(a.height)
            .min(b.y.saturating_add_unsigned(b.height));
    (right > x && bottom > y).then(|| Rect {
        x,
        y,
        width: right.abs_diff(x),
        height: bottom.abs_diff(y),
    })
}

impl InputShape {
    pub(super) fn contains(self, x: i32, y: i32) -> bool {
        let b = self.rect;
        if !b.contains(x, y) {
            return false;
        }
        let r = self.radius_px.min(b.width / 2).min(b.height / 2) as f32;
        let dx = (x - b.x) as f32 + 0.5;
        let dy = (y - b.y) as f32 + 0.5;
        let dx = dx - dx.clamp(r, b.width as f32 - r);
        let dy = dy - dy.clamp(r, b.height as f32 - r);
        dx * dx + dy * dy <= r * r
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct InteractiveLayout {
    bounds: Rect,
    editor: Option<Rect>,
    resume: Option<Rect>,
    orb: Rect,
    pub stop: Option<(Rect, Rect)>,
}

pub const DEFAULT_TOP_OFFSET: u32 = 18;

fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        x: x as i32,
        y: y as i32,
        width,
        height,
    }
}

impl PillLayout {
    pub fn new(scene: &Scene, host: Rect) -> Self {
        Self::with_top_offset(scene, host, DEFAULT_TOP_OFFSET)
    }

    pub fn with_top_offset(scene: &Scene, host: Rect, top_offset: u32) -> Self {
        Self::with_options(
            scene,
            host,
            HudOptions {
                top_offset,
                ..Default::default()
            },
        )
    }

    pub fn with_options(scene: &Scene, host: Rect, options: HudOptions) -> Self {
        Self::layout(scene, host, options, &mut render::font_system(), true, None)
    }

    pub(super) fn layout(
        scene: &Scene,
        host: Rect,
        options: HudOptions,
        fonts: &mut FontSystem,
        can_edit: bool,
        notice: Option<MsgKey>,
    ) -> Self {
        let c = I18nCatalog::new(options.locale);
        let state = &scene.pill;
        let requested = options
            .scale
            .filter(|s| s.is_finite())
            .unwrap_or(1.)
            .clamp(0.5, 3.);
        let s = requested
            .min(host.width.max(1) as f32 / 204.)
            .min(host.height.max(1) as f32 / 44.);
        let px = |n: u32| (s * n as f32).round() as u32;
        let empty = rect(0, 0, 0, 0);
        let mut l = Self {
            bounds: empty,
            scale: s,
            host,
            orb: empty,
            status: empty,
            notice,
            details: None,
            editor: None,
            stop: None,
            resume: None,
            locale: options.locale,
            muted: false,
            sharing: false,
            recording: None,
            live_width: 0,
        };
        let stop_w = (34.
            + (render::measure_text(fonts, c.text(MsgKey::BtnStop), None, s, Weight::SEMIBOLD).0
                as f32
                / s))
            .ceil() as u32;
        let stop_w = stop_w.max(68);
        use MsgKey::*;
        let label_width = |fonts: &mut FontSystem, key| {
            (render::measure_text(fonts, c.text(key), None, s, Weight::SEMIBOLD).0 as f32 / s)
                .ceil() as u32
        };
        let stopped = *state == PillState::Terminated;
        let editing = *state == PillState::Editing;
        let paused = *state == PillState::Paused;
        let mut labels = [
            StatusReady,
            StatusListening,
            StatusMicMuted,
            StatusRunning,
            StatusPausedShort,
            PhaseThinking,
            PhaseLocating,
            PhaseMoving,
            PhaseClicking,
            PhaseDragging,
            PhaseScrolling,
            PhaseTyping,
            PhaseChecking,
        ];
        if let Some(key) = notice {
            labels.fill(key);
        } else if stopped {
            labels.fill(StatusStopped);
        }
        let longest = labels
            .iter()
            .map(|&k| label_width(fonts, k))
            .max()
            .unwrap()
            .max(72);
        let available = (host.width as f32 / s).floor() as u32;
        let secondary = !stopped && (can_edit || paused) && 94 + longest + stop_w <= available;
        let reserved = if stopped {
            54
        } else if secondary {
            94 + stop_w
        } else {
            54 + stop_w
        };
        let live_w = (reserved + longest).min(available);
        let w = if editing { 448.min(available) } else { live_w };
        let h = if !editing && live_w < reserved + longest && host.height >= px(64) {
            64
        } else {
            44
        };
        l.bounds = rect(0, 0, px(w), px(h));
        l.live_width = px(live_w);
        let control = |x: u32, width: u32| {
            rect(
                px(x),
                px((h - 32) / 2),
                px(x + width) - px(x),
                px((h + 32) / 2) - px((h - 32) / 2),
            )
        };
        l.orb = control(5, 32);
        l.status = rect(px(36), 0, px(w - reserved + 36) - px(36), px(h));
        if !stopped {
            let x = w - 6 - stop_w;
            l.stop = Some(control(x, stop_w));
            if editing {
                l.editor = Some(control(36, x - 48));
            } else if secondary {
                let action = control(x - 40, 32);
                if paused {
                    l.resume = Some(action);
                } else {
                    l.editor = Some(action);
                }
            }
        }
        l.place_pill(options.top_offset, None, None);
        l
    }

    /// Move the surface only. All control rectangles stay in bitmap coordinates.
    pub(super) fn place_pill(
        &mut self,
        top_offset: u32,
        anchor: Option<HudAnchor>,
        drag: Option<(i32, i32)>,
    ) {
        use HudAnchor::*;
        let host = self.host;
        let dx = host.width.saturating_sub(self.bounds.width);
        let dy = host.height.saturating_sub(self.bounds.height);
        if let Some((x, y)) = drag {
            self.bounds.x = x.clamp(host.x, host.x.saturating_add_unsigned(dx));
            self.bounds.y = y.clamp(host.y, host.y.saturating_add_unsigned(dy));
            return;
        }
        let left = match anchor {
            Some(TopLeft | MiddleLeft | BottomLeft) => 0,
            Some(_) => dx,
            // Keep the live Stop edge when the editor or transcript grows.
            None => (host.width.saturating_sub(self.live_width) / 2 + self.live_width)
                .saturating_sub(self.bounds.width),
        };
        let top = match anchor {
            Some(MiddleLeft | MiddleRight) => dy / 2,
            Some(BottomLeft | BottomRight) => dy,
            _ => top_offset.min(dy),
        };
        self.bounds.x = host.x.saturating_add_unsigned(left);
        self.bounds.y = host.y.saturating_add_unsigned(top);
    }

    /// Shift the HUD pill clear of an automated click/target point while staying
    /// strictly inside `self.host`. Returns `true` when the pill moved.
    pub(super) fn dodge_target(&mut self, (tx, ty): (i32, i32)) -> bool {
        let pad = (14. * self.scale).round() as i32;
        let b = self.bounds;
        let expanded = Rect {
            x: b.x.saturating_sub(pad),
            y: b.y.saturating_sub(pad),
            width: b.width.saturating_add_signed(pad * 2),
            height: b.height.saturating_add_signed(pad * 2),
        };
        if !expanded.contains(tx, ty) {
            return false;
        }
        let host = self.host;
        let max_x = host.x.saturating_add_unsigned(host.width.saturating_sub(b.width));
        let max_y = host.y.saturating_add_unsigned(host.height.saturating_sub(b.height));
        let host_mid_x = host.x + (host.width as i32) / 2;
        let right_x = tx.saturating_add(pad).clamp(host.x, max_x);
        let left_x = tx
            .saturating_sub(pad)
            .saturating_sub_unsigned(b.width)
            .clamp(host.x, max_x);
        let clears_x = |cand_x: i32| {
            let right = cand_x.saturating_add_unsigned(b.width);
            tx < cand_x.saturating_sub(pad) || tx >= right.saturating_add(pad)
        };
        let preferred = if tx <= host_mid_x {
            [right_x, left_x]
        } else {
            [left_x, right_x]
        };
        for cand_x in preferred {
            if clears_x(cand_x) {
                self.bounds.x = cand_x;
                return self.bounds.x != b.x;
            }
        }
        // Fallback to vertical shift when the display is too narrow horizontally.
        let below_y = ty.saturating_add(pad).clamp(host.y, max_y);
        let above_y = ty
            .saturating_sub(pad)
            .saturating_sub_unsigned(b.height)
            .clamp(host.y, max_y);
        let clears_y = |cand_y: i32| {
            let bottom = cand_y.saturating_add_unsigned(b.height);
            ty < cand_y.saturating_sub(pad) || ty >= bottom.saturating_add(pad)
        };
        for cand_y in [below_y, above_y] {
            if clears_y(cand_y) {
                self.bounds.y = cand_y;
                return self.bounds.y != b.y;
            }
        }
        false
    }

    /// Grow into the usable space to the left of Stop. Translate the local
    /// controls by exactly the same physical pixels, even at fractional DPI.
    pub(super) fn speech_width(&mut self, fraction: f32) -> bool {
        let available = self.bounds.x.abs_diff(self.host.x) + self.bounds.width;
        let cap = ((448. * self.scale).round() as u32).min(available);
        let extra = cap.saturating_sub(self.live_width);
        let width = self.live_width + (extra as f32 * fraction).round() as u32;
        let delta = width as i32 - self.bounds.width as i32;
        self.bounds.x -= delta;
        self.bounds.width = width;
        self.status.width = self.status.width.saturating_add_signed(delta);
        for control in self.editor.iter_mut().chain(&mut self.stop) {
            control.x += delta;
        }
        width < cap
    }

    /// Keep task and handoff details clear of Stop, speech and recording.
    pub(super) fn reserve_status(
        &mut self,
        panel: &panel::QuickPanel,
        context: &HudContext,
        fonts: &mut FontSystem,
    ) {
        let catalog = I18nCatalog::new(self.locale);
        let handoff = context.handoff.or(panel.handoff);
        let mut text = panel.task_summary(catalog, handoff);
        for key in crate::control::HandoffStatus::notices(
            handoff,
            context.handoff_stop_failed || panel.handoff_stop_failed,
        ) {
            text.push('\n');
            text.push_str(catalog.text(key));
        }
        if text.is_empty() {
            return;
        }
        let px = |n: f32| (self.scale * n).round() as u32;
        if handoff.is_some_and(|r| r.local_resume_required) {
            let extra = px(480.)
                .min(self.host.width)
                .saturating_sub(self.bounds.width);
            self.bounds.width += extra;
            self.live_width += extra;
            self.status.width += extra;
            for control in self.resume.iter_mut().chain(&mut self.stop) {
                control.x += extra as i32;
            }
        }
        let margin = px(18.);
        let width = self.bounds.width.saturating_sub(2 * margin).max(1);
        let height =
            render::measure_text(fonts, &text, Some(width), self.scale, Weight::SEMIBOLD).1;
        let room = self.host.height.saturating_sub(self.bounds.height);
        let extra = (height + px(8.)).min(room);
        let area = rect(margin, self.bounds.height, width, height.min(extra));
        self.details = Some((area, text));
        self.bounds.height += extra;
        self.bounds.y = self.bounds.y.min(
            self.host
                .y
                .saturating_add_unsigned(self.host.height - self.bounds.height),
        );
    }

    pub(super) fn face_height(&self) -> u32 {
        self.details
            .as_ref()
            .map_or(self.bounds.height, |(row, _)| row.y as u32)
    }

    pub(super) fn update_recording(&mut self, recording: &RecordingStatus) {
        self.recording = recording.is_active().then(|| RecordingMark {
            elapsed: recording.formatted_elapsed(),
            paused: recording.state == RecordingState::ProtectedPaused,
        });
    }

    pub(super) fn reserve_recording(&mut self, state: &PillState) {
        let px = |n: f32| (self.scale * n).round() as u32;
        // Use a second baseline in the leading zone. Neither the desktop
        // bounds nor the local action targets depend on the elapsed digits.
        self.status.height = self.bounds.height.saturating_sub(px(16.));
        // Keep the REC clock and the sharing badge on separate baselines,
        // even at the narrowest dock. Neither changes the Stop edge.
        if self.sharing && self.recording.is_some() {
            let extra = px(18.).min(self.host.height.saturating_sub(self.bounds.height));
            self.bounds.height += extra;
            for button in self.stop.iter_mut().chain(&mut self.editor) {
                button.y += (extra / 2) as i32;
            }
        }
        if *state == PillState::Editing
            && let Some(field) = &mut self.editor
        {
            field.y = px(2.) as i32;
            field.height = px(24.);
        }
    }

    pub(super) fn radius(&self) -> u32 {
        (22. * self.scale).round() as u32
    }

    pub(super) fn local_point(&self, (x, y): (i32, i32)) -> (i32, i32) {
        (
            x.saturating_sub(self.bounds.x),
            y.saturating_sub(self.bounds.y),
        )
    }

    pub(super) fn contains(&self, x: i32, y: i32) -> bool {
        InputShape {
            rect: rect(0, 0, self.bounds.width, self.bounds.height),
            radius_px: self.radius(),
        }
        .contains(x, y)
    }
    pub(super) fn badge(&self, fonts: &mut FontSystem, text: &str) -> Rect {
        let scale = self.scale;
        let gap = (10. * scale).round() as i32;
        let (width, height) = render::label_size(fonts, text, scale, self.host, false);
        let b = self.bounds;
        let max_x = self.host.x.saturating_add_unsigned(self.host.width - width);
        let max_y = self
            .host
            .y
            .saturating_add_unsigned(self.host.height - height);
        let x =
            b.x.saturating_add((b.width as i32 - width as i32) / 2)
                .clamp(self.host.x, max_x);
        let below_edge = b.y.saturating_add_unsigned(b.height);
        let above = b.y.saturating_sub_unsigned(height).saturating_sub(gap);
        let y = if below_edge.saturating_add(gap) <= max_y {
            below_edge.saturating_add(gap)
        } else if below_edge <= max_y {
            max_y
        } else if above >= self.host.y {
            above
        } else if b.y.saturating_sub_unsigned(height) >= self.host.y {
            self.host.y
        } else {
            above.max(self.host.y)
        };
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    pub(super) fn interactive(&self) -> InteractiveLayout {
        let local_and_screen = |r: Rect| {
            (
                r,
                Rect {
                    x: self.bounds.x.saturating_add(r.x),
                    y: self.bounds.y.saturating_add(r.y),
                    ..r
                },
            )
        };
        InteractiveLayout {
            bounds: self.bounds,
            editor: self.editor,
            resume: self.resume,
            orb: self.orb,
            stop: self.stop.map(local_and_screen),
        }
    }

    pub fn hit_test(
        &self,
        state: &PillState,
        x: i32,
        y: i32,
        _now: Instant,
        source: crate::desktop::InputSource,
    ) -> Option<OverlayEvent> {
        use OverlayEvent::*;
        if !self.contains(x, y) {
            return None;
        }
        let hit = |r: Option<Rect>| r.is_some_and(|rect| rect.contains(x, y));
        if hit(self.stop) {
            return Some(StopClicked);
        }
        // The compact surface routes its only hit through the Quick Panel.
        // It has no editor, resume control or standalone Stop button.
        self.stop?;
        if hit(self.resume) {
            return Some(ResumeClicked {
                verified_origin: source == crate::desktop::InputSource::Physical,
            });
        }
        if *state != PillState::Editing && hit(self.editor) {
            return Some(BeginEdit);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene() -> Scene {
        Scene {
            revision: 0,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1512,
                height: 982,
            },
            shapes: vec![],
            pill: PillState::Ready,
        }
    }

    #[test]
    fn top_offset_moves_the_pill_below_a_notch() {
        let workspace = Rect {
            x: 0,
            y: 0,
            width: 1512,
            height: 982,
        };
        assert_eq!(PillLayout::new(&scene(), workspace).bounds.y, 18);
        // ~32pt notch at 2x plus a small gap.
        assert_eq!(
            PillLayout::with_top_offset(&scene(), workspace, 72)
                .bounds
                .y,
            72
        );
    }

    #[test]
    fn pill_docks_on_the_host_display_not_the_virtual_desktop() {
        // A 1920x1080 primary beside a taller portrait display: the union
        // is 3000x1920, but the Pill must stay on the primary even with a
        // large offset, never in the dead space below it.
        let host = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let layout = PillLayout::with_top_offset(&scene(), host, 10_000);
        assert_eq!(layout.bounds.y + layout.bounds.height as i32, 1080);
        assert!(layout.bounds.x >= host.x);
        assert!(layout.bounds.x + layout.bounds.width as i32 <= host.x + host.width as i32);
    }

    #[test]
    fn top_offset_is_clamped_inside_the_workspace() {
        let workspace = Rect {
            x: 10,
            y: 20,
            width: 800,
            height: 100,
        };
        let layout = PillLayout::with_top_offset(&scene(), workspace, 10_000);
        assert_eq!(layout.bounds.y + layout.bounds.height as i32, 120);
    }

    #[test]
    fn fractional_edges_and_safe_area_stay_in_backing_pixels() {
        let now = Instant::now();
        for scale in [0.5, 0.75, 1., 1.25, 1.5, 2., 2.5, 3.] {
            for width in [160, 280, 320, 511, 2560] {
                let host = Rect {
                    x: -2800,
                    y: 430,
                    width,
                    height: 1440,
                };
                let options = HudOptions {
                    top_offset: 76 + 18,
                    scale: Some(scale),
                    ..Default::default()
                };
                for pill in [PillState::Running, PillState::Editing, PillState::Paused] {
                    let s = Scene { pill, ..scene() };
                    let l = PillLayout::with_options(&s, host, options.clone());
                    assert_eq!(l.bounds.y, 524);
                    assert!(
                        l.bounds.x >= host.x
                            && l.bounds.x + l.bounds.width as i32 <= host.x + width as i32
                    );
                    let mut regions = Vec::new();
                    for r in [l.editor, l.resume, l.stop].into_iter().flatten() {
                        assert!(r.x >= 0 && r.width > 0 && r.x as u32 + r.width <= l.bounds.width);
                        assert!(
                            regions
                                .iter()
                                .all(|other| intersection(*other, r).is_none())
                        );
                        regions.push(r);
                    }
                    let r = l.stop.unwrap();
                    let edge = r.x + r.width as i32;
                    assert_eq!(
                        l.hit_test(
                            &s.pill,
                            edge - 1,
                            r.y + r.height as i32 / 2,
                            now,
                            crate::desktop::InputSource::Physical
                        ),
                        Some(OverlayEvent::StopClicked)
                    );
                    assert_eq!(
                        l.hit_test(
                            &s.pill,
                            edge,
                            r.y + r.height as i32 / 2,
                            now,
                            crate::desktop::InputSource::Physical
                        ),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn unit_scale_keeps_stop_fixed_through_live_states_and_expands_only_for_typing() {
        let mut edge = None;
        for pill in [
            PillState::Ready,
            PillState::Listening,
            PillState::Running,
            PillState::Paused,
            PillState::Editing,
        ] {
            let scene = Scene { pill, ..scene() };
            let l = PillLayout::new(&scene, scene.bounds);
            let stop = l.stop.unwrap();
            assert_eq!(l.bounds.height, 44);
            assert_eq!(
                *edge.get_or_insert(l.bounds.x + stop.x),
                l.bounds.x + stop.x
            );
            if scene.pill == PillState::Editing {
                assert_eq!(l.bounds.width, 448);
            } else {
                assert!((234..320).contains(&l.bounds.width));
                assert!(l.editor.or(l.resume).is_some());
            }
        }
    }

    #[test]
    fn badge_moves_above_bottom_dock() {
        let pill = PillState::Running;
        let host = Rect {
            x: -470,
            y: 200,
            width: 280,
            height: 460,
        };
        let s = Scene { pill, ..scene() };
        let layout = PillLayout::with_options(
            &s,
            host,
            HudOptions {
                top_offset: u32::MAX,
                scale: Some(1.),
                ..Default::default()
            },
        );
        let b = layout.badge(
            &mut render::font_system(),
            "Ctrl+Alt+Shift+VeryLongShortcut",
        );
        assert!(b.x >= host.x && b.x + b.width as i32 <= host.x + host.width as i32);
        assert!(b.y >= host.y && b.y + (b.height as i32) < layout.bounds.y);
    }

    #[test]
    fn high_scale_badge_shrinks_gap_instead_of_overlapping_pill_when_space_remains_below() {
        let host = Rect {
            x: 0,
            y: 0,
            width: 840,
            height: 480,
        };
        let s = Scene {
            pill: PillState::Running,
            bounds: host,
            ..scene()
        };
        let layout = PillLayout::with_options(
            &s,
            host,
            HudOptions {
                top_offset: 0,
                scale: Some(3.),
                ..Default::default()
            },
        );
        let b = layout.badge(&mut render::font_system(), "Ctrl+A");
        assert!(b.x >= host.x && b.x + b.width as i32 <= host.x + host.width as i32);
        assert!(b.y >= layout.bounds.y + layout.bounds.height as i32);
        assert!(b.y + b.height as i32 <= host.y + host.height as i32);
    }

    #[test]
    fn prop_hud_dodge_clears_target_and_stays_in_host() {
        let host = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let s = Scene {
            pill: PillState::Running,
            bounds: host,
            ..scene()
        };
        let mut layout = PillLayout::new(&s, host);
        let orig = layout.bounds;
        // Far point does not move the pill.
        assert!(!layout.dodge_target((100, 900)));
        assert_eq!(layout.bounds, orig);
        // Point inside the pill center forces a clean dodge inside host bounds.
        let hit = (
            orig.x + orig.width as i32 / 2,
            orig.y + orig.height as i32 / 2,
        );
        assert!(layout.dodge_target(hit));
        assert!(!layout.bounds.contains(hit.0, hit.1));
        assert!(layout.bounds.x >= host.x);
        assert!(layout.bounds.x + layout.bounds.width as i32 <= host.x + host.width as i32);
        assert!(layout.bounds.y >= host.y);
        assert!(layout.bounds.y + layout.bounds.height as i32 <= host.y + host.height as i32);
    }
}
