//! Bounded foreground-only matching for a solid white glyph on a colored tile.
//! No learned coordinates. The normal visual route handles other artwork.
use super::*;
use crate::desktop::Rect;
use image::RgbaImage;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Shape {
    Circle,
    Triangle,
    Star,
    Square,
}
#[derive(Clone, Copy)]
pub(super) struct Symbol {
    hue: i32,
    shape: Shape,
}

impl Symbol {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let s = text.trim().trim_end_matches(['。', '！', '.', '!']);
        let s = s.strip_prefix("请").unwrap_or(s);
        let (color, name) = s.strip_prefix("点击")?.split_once("白色")?;
        let hue = match color
            .strip_suffix("区域内的")
            .or_else(|| color.strip_suffix("区域里的"))?
            .strip_suffix('色')?
        {
            "红" => 0,
            "橙" => 30,
            "黄" => 60,
            "绿" => 135,
            "蓝" => 215,
            "紫" => 270,
            _ => return None,
        };
        let shape = match name {
            "圆圈" | "圆形" | "圆点" => Shape::Circle,
            "三角形" => Shape::Triangle,
            "星星" | "五角星" => Shape::Star,
            "正方形" | "方块" => Shape::Square,
            _ => return None,
        };
        Some(Self { hue, shape })
    }

    fn colored(self, [r, g, b, _]: [u8; 4]) -> bool {
        let (r, g, b) = (r as i32, g as i32, b as i32);
        let high = r.max(g).max(b);
        let range = high - r.min(g).min(b);
        if high < 90 || range < 75 {
            return false;
        }
        let h = if high == r {
            60 * (g - b) / range
        } else if high == g {
            120 + 60 * (b - r) / range
        } else {
            240 + 60 * (r - g) / range
        };
        ((h - self.hue + 180).rem_euclid(360) - 180).abs() <= 14
    }

    fn inside(self, x: f32, y: f32) -> bool {
        match self.shape {
            Shape::Circle => x * x + y * y <= 1.,
            Shape::Triangle => x.abs() <= (1. + y) * 0.5,
            Shape::Square => true,
            Shape::Star => {
                // Five identical sectors, each bounded by two straight edges.
                let (x, y) = (x * 0.951, 0.0955 - y * 0.9045);
                let sector = std::f32::consts::TAU / 5.;
                let a = (x.atan2(y) + sector / 2.).rem_euclid(sector) - sector / 2.;
                let (s, c) = a.abs().sin_cos();
                x.hypot(y) * (c + 2.35 * s) <= 1.
            }
        }
    }

    fn glyph(self, img: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> Option<(Rect, bool)> {
        let white = |x, y| img.get_pixel(x, y).0[..3].iter().all(|&v| v >= 205);
        let (mut left, mut top, mut right, mut bottom) = (x + w, y + h, 0, 0);
        // A one-pixel tip sets the scale of a star. Subsampling the bounds
        // can make a duplicate disappear depending on its pixel alignment.
        for j in y..y + h {
            for i in x..x + w {
                if white(i, j) {
                    left = left.min(i);
                    right = right.max(i);
                    top = top.min(j);
                    bottom = bottom.max(j);
                }
            }
        }
        if left <= x + 4
            || top <= y + 4
            || right >= x + w - 4
            || bottom >= y + h - 4
            || left >= right
            || top >= bottom
        {
            return None;
        }
        let (width, height) = (right - left + 1, bottom - top + 1);
        if width.min(height) < 22
            || width.abs_diff(height) * 4 > width.max(height)
            || !white(left + width / 2, top + height / 2)
        {
            return None;
        }
        let (mut joint, mut union) = (0, 0);
        for j in 0..32 {
            for i in 0..32 {
                let norm = |v: u32| (v as f32 + 0.5) / 16. - 1.;
                let ideal = self.inside(norm(i), norm(j));
                let seen = white(
                    left + (2 * i + 1) * width / 64,
                    top + (2 * j + 1) * height / 64,
                );
                joint += u32::from(ideal && seen);
                union += u32::from(ideal || seen);
            }
        }
        // Count plausible alternatives for ambiguity even when they are
        // below the stricter threshold required to authorize a click.
        (joint * 100 >= union * 73).then_some((
            Rect {
                x: left as i32,
                y: top as i32,
                width,
                height,
            },
            joint * 100 >= union * 86,
        ))
    }

    fn locate(self, frame: &Observation) -> Result<Option<Rect>, ControlError> {
        let Some(window) = frame.active_window.as_ref().and_then(|w| w.bounds) else {
            return Ok(None);
        };
        if frame.frame.dimensions() != (frame.bounds.width, frame.bounds.height)
            || crate::models::motor::center(window, frame.bounds).is_err()
            || u64::from(window.width) * u64::from(window.height) > 9_000_000
        {
            return Ok(None);
        }
        let ox = window.x.abs_diff(frame.bounds.x);
        let oy = window.y.abs_diff(frame.bounds.y);
        // Four-connected colored components at low resolution. Revisit only
        // compact, rectangular regions at full resolution for shape matching.
        const STEP: u32 = 5;
        let cols = (window.width / STEP) as usize;
        let rows = (window.height / STEP) as usize;
        let mut mask = vec![false; cols * rows];
        for (i, m) in mask.iter_mut().enumerate() {
            *m = self.colored(
                frame
                    .frame
                    .get_pixel(ox + (i % cols) as u32 * STEP, oy + (i / cols) as u32 * STEP)
                    .0,
            );
        }
        let mut found = None;
        let mut stack = Vec::new();
        let mut budget = 1_000_000u32;
        for start in 0..mask.len() {
            if !std::mem::take(&mut mask[start]) {
                continue;
            }
            let (mut l, mut r, mut t, mut b, mut count) = (cols, 0, rows, 0, 0);
            stack.push(start);
            while let Some(k) = stack.pop() {
                let (x, y) = (k % cols, k / cols);
                l = l.min(x);
                r = r.max(x);
                t = t.min(y);
                b = b.max(y);
                count += 1;
                let mut push = |i: usize| {
                    if std::mem::take(&mut mask[i]) {
                        stack.push(i)
                    }
                };
                if x > 0 {
                    push(k - 1)
                }
                if x + 1 < cols {
                    push(k + 1)
                }
                if y > 0 {
                    push(k - cols)
                }
                if y + 1 < rows {
                    push(k + cols)
                }
            }
            let (w, h) = (r - l + 1, b - t + 1);
            if w.min(h) < 9 || count * 10 < w * h * 7 || w.max(h) > 120 {
                continue;
            }
            let (w, h) = (w as u32 * STEP - 4, h as u32 * STEP - 4);
            let Some(left) = budget.checked_sub(w * h) else {
                return Ok(None);
            };
            budget = left;
            if let Some((mut rect, confident)) = self.glyph(
                &frame.frame,
                ox + l as u32 * STEP,
                oy + t as u32 * STEP,
                w,
                h,
            ) {
                if found.is_some() {
                    return Err(ControlError::InvalidRequest(
                        "Multiple matching symbols".into(),
                    ));
                }
                let (Some(x), Some(y)) = (
                    rect.x.checked_add(frame.bounds.x),
                    rect.y.checked_add(frame.bounds.y),
                ) else {
                    return Ok(None);
                };
                rect.x = x;
                rect.y = y;
                found = Some((rect, confident));
            }
        }
        Ok(found.and_then(|(rect, confident)| confident.then_some(rect)))
    }

    pub(super) async fn resolve(
        self,
        work: &mut Work,
        request: crate::desktop::CaptureRequest,
        frame: &Observation,
    ) -> Result<Option<Update>, ControlError> {
        let Some(rect) = self.locate(frame)? else {
            return Ok(None);
        };
        let identity = work.desktop.window_identity(frame);
        let live = work.capture(request).await?;
        if identity.as_ref().is_none_or(|w| w.id.is_empty())
            || identity != work.desktop.window_identity(&live)
            || self.locate(&live)? != Some(rect)
        {
            return Err(ControlError::InvalidRequest(
                "Symbol or window changed".into(),
            ));
        }
        let point = crate::models::motor::center(rect, live.bounds)?;
        Ok(Some(preview::single_click(point)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn prop_star_tips_survive_pixel_alignment() {
        let star = Symbol::parse("点击紫色区域内的白色星星").unwrap();
        // Rasterize straight polygon edges independently of the radial matcher.
        for radius in [28., 35., 42.] {
            for dx in 0..5 {
                let points: Vec<_> = (0..10)
                    .map(|i| {
                        let theta = i as f64 * std::f64::consts::TAU / 10.;
                        let r = if i % 2 == 0 { radius } else { radius * 0.46 };
                        (70. + dx as f64 + r * theta.sin(), 70. - r * theta.cos())
                    })
                    .collect();
                let mut img = RgbaImage::from_pixel(150, 150, Rgba([130, 30, 200, 255]));
                for y in 25..115 {
                    for x in 25..125 {
                        let (px, py) = (x as f64 + 0.5, y as f64 + 0.5);
                        let mut inside = false;
                        for i in 0..10 {
                            let (x1, y1) = points[i];
                            let (x2, y2) = points[(i + 1) % 10];
                            if (y1 > py) != (y2 > py) && px < x1 + (x2 - x1) * (py - y1) / (y2 - y1)
                            {
                                inside = !inside;
                            }
                        }
                        if inside {
                            img.put_pixel(x, y, Rgba([255; 4]));
                        }
                    }
                }
                assert!(
                    matches!(star.glyph(&img, 0, 0, 150, 150), Some((_, true))),
                    "radius={radius}, shift={dx}"
                );
            }
        }
    }

    #[test]
    fn prop_symbol_needs_one_matching_shape_inside_the_active_window() {
        let symbol = Symbol::parse("点击蓝色区域内的白色圆形").unwrap();
        for x in [0, 7, 91] {
            let mut img = RgbaImage::new(450, 180);
            for start in [x, x + 200] {
                for i in 0i32..130 {
                    for j in 0i32..120 {
                        let c = if (i - 65).pow(2) + (j - 60).pow(2) < 25 * 25 {
                            [255; 4]
                        } else {
                            [15, 95, 230, 255]
                        };
                        img.put_pixel(start + i as u32, 20 + j as u32, Rgba(c));
                    }
                }
            }
            let bounds = Rect {
                x: -450,
                y: 20,
                width: 450,
                height: 180,
            };
            let mut f = Observation {
                observation_id: 1,
                captured_at: Instant::now(),
                bounds,
                frame: Arc::new(img),
                monitors: vec![],
                pointer: None,
                active_window: Some(crate::desktop::WindowInfo {
                    id: "1".into(),
                    title: "test".into(),
                    app: None,
                    editable: None,
                    bounds: Some(bounds),
                }),
            };
            assert!(symbol.locate(&f).is_err());
            f.active_window.as_mut().unwrap().bounds = Some(Rect {
                x: bounds.x + x as i32,
                width: 170,
                ..bounds
            });
            let hit = symbol.locate(&f).unwrap().unwrap();
            assert!((hit.x + hit.width as i32 / 2 - (bounds.x + x as i32 + 65)).abs() <= 2);
            for text in [
                "点击紫色区域内的白色圆形",
                "点击蓝色区域内的白色三角形",
                "点击蓝色区域内的白色方块",
            ] {
                assert!(Symbol::parse(text).unwrap().locate(&f).unwrap().is_none());
            }
            f.active_window = None;
            assert!(symbol.locate(&f).unwrap().is_none());
        }
        for suffix in ["吗", "，然后点确定", "旁边", "的位置"] {
            assert!(Symbol::parse(&format!("点击红色区域内的白色星星{suffix}")).is_none());
        }
    }
}
