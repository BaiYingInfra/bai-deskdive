use super::{DesktopError, MonitorInfo, NormPoint, Rect};
use crate::config::BlockedRegion;
use crate::control::PolicyReason;
use std::sync::OnceLock;

type Pixel = (i32, i32);

/// The display identity and physical size are fixed by the first observation.
/// A display may move or reconnect, but its replacement cannot inherit a rule.
#[derive(Default)]
pub(crate) struct RegionMap(Vec<(BlockedRegion, OnceLock<MonitorInfo>)>);

impl RegionMap {
    pub(crate) fn new(rules: &[BlockedRegion]) -> Self {
        Self(
            rules
                .iter()
                .cloned()
                .map(|rule| (rule, OnceLock::new()))
                .collect(),
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn bind(&self, monitors: &[MonitorInfo]) {
        for (rule, original) in &self.0 {
            if original.get().is_none()
                && let Some(display) = display(rule, monitors)
            {
                let _ = original.set(display.clone());
            }
        }
    }

    pub(crate) fn check(
        &self,
        monitors: &[MonitorInfo],
        from: Pixel,
        to: Pixel,
    ) -> Result<(), PolicyReason> {
        for (rule, original) in &self.0 {
            let current = display(rule, monitors);
            let Some(rect) = current.and_then(|m| {
                let first = original.get_or_init(|| m.clone());
                if first.id != m.id
                    || first.bounds.width != m.bounds.width
                    || first.bounds.height != m.bounds.height
                {
                    return None;
                }
                resolve(rule, m.bounds)
            }) else {
                // An unrelated display stays usable if neither the old nor
                // the current footprint can intersect this path.
                if original
                    .get()
                    .is_none_or(|m| m.bounds.intersects_segment(from, to))
                    || current.is_some_and(|m| m.bounds.intersects_segment(from, to))
                {
                    return Err(PolicyReason::BoundaryUnresolved);
                }
                continue;
            };
            if rect.intersects_segment(from, to) {
                return Err(PolicyReason::RegionBlocked);
            }
        }
        Ok(())
    }
}

fn display<'a>(rule: &BlockedRegion, monitors: &'a [MonitorInfo]) -> Option<&'a MonitorInfo> {
    let mut matching = monitors.iter().filter(|m| {
        if rule.display == "primary" {
            m.primary
        } else {
            m.id == rule.display
        }
    });
    let first = matching.next()?;
    (matching.next().is_none() && !first.id.is_empty()).then_some(first)
}

fn resolve(rule: &BlockedRegion, bounds: Rect) -> Option<Rect> {
    bounds.validate().ok()?;
    if rule.width == 0
        || rule.height == 0
        || rule.x.checked_add(rule.width)? > bounds.width
        || rule.y.checked_add(rule.height)? > bounds.height
    {
        return None;
    }
    Some(Rect {
        x: bounds.x.checked_add_unsigned(rule.x)?,
        y: bounds.y.checked_add_unsigned(rule.y)?,
        width: rule.width,
        height: rule.height,
    })
}

/// Logical coordinates are local to one monitor. Dividing global offsets by a
/// monitor's scale would move the origin at every mixed-DPI boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalPoint {
    pub monitor_id: String,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone)]
pub struct CoordinateMapper {
    monitors: Vec<MonitorInfo>,
    desktop: Rect,
}

impl Rect {
    /// Clip t in [0, 1] to both half-open axis intervals. A common
    /// denominator keeps every crossing exact, including at i32 extremes.
    /// At equal t, -1 and +1 exclude the upper and lower endpoint respectively.
    pub(crate) fn intersects_segment(self, from: Pixel, to: Pixel) -> bool {
        let dx = i128::from(to.0) - i128::from(from.0);
        let dy = i128::from(to.1) - i128::from(from.1);
        let scale = dx.abs().max(1) * dy.abs().max(1);
        let (mut enter, mut leave) = ((0, 0), (scale, 0));
        for (start, delta, origin, size) in [
            (from.0, dx, self.x, self.width),
            (from.1, dy, self.y, self.height),
        ] {
            let lo = i128::from(origin) - i128::from(start);
            let hi = lo + i128::from(size);
            if delta == 0 {
                if lo > 0 || hi <= 0 {
                    return false;
                }
                continue;
            }
            let unit = scale / delta;
            if delta > 0 {
                enter = enter.max((lo * unit, 0));
                leave = leave.min((hi * unit, -1));
            } else {
                enter = enter.max((hi * unit, 1));
                leave = leave.min((lo * unit, 0));
            }
        }
        enter <= leave
    }

    pub(super) fn overlap_area(self, other: Self) -> u64 {
        let span = |a: i32, w: u32, b: i32, h: u32| {
            let end = (i64::from(a) + i64::from(w)).min(i64::from(b) + i64::from(h));
            (end - i64::from(a.max(b))).max(0) as u64
        };
        span(self.x, self.width, other.x, other.width)
            * span(self.y, self.height, other.y, other.height)
    }

    fn validate(self) -> Result<(), DesktopError> {
        if self.width == 0
            || self.height == 0
            || self.x.checked_add_unsigned(self.width - 1).is_none()
            || self.y.checked_add_unsigned(self.height - 1).is_none()
        {
            return Err(DesktopError::InvalidInput(format!("bounds {self:?}")));
        }
        Ok(())
    }

    /// Infer a Wayland scale from integer logical dimensions. Prefer the
    /// fractional-scale protocol's 1/120 steps only when both axes round-trip.
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn output_scale(self, (width, height): (u32, u32)) -> Option<f64> {
        if width == 0 || height == 0 || self.width == 0 || self.height == 0 {
            return None;
        }
        let sx = f64::from(width) / f64::from(self.width);
        let sy = f64::from(height) / f64::from(self.height);
        if (sx - sy).abs() > 0.1 {
            return None;
        }
        let inferred = (sx + sy) * 0.5;
        let scale = (inferred * 120.).round() / 120.;
        if scale > 0.
            && (f64::from(width) / scale).round() == f64::from(self.width)
            && (f64::from(height) / scale).round() == f64::from(self.height)
        {
            Some(scale)
        } else {
            Some(inferred)
        }
    }

    /// Map two half-open edges, not an offset and a separately rounded size.
    /// Reject regions that span outputs with different coordinate systems.
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn project_region(self, region: Rect, dest: Rect) -> Option<Rect> {
        let axis = |start: i32, size: u32, pos: i32, len: u32, origin: i32, pixels: u32| {
            let offset = pos.abs_diff(start);
            let end = offset.checked_add(len)?;
            if pos < start || end > size || len == 0 {
                return None;
            }
            let edge = |v: u32| {
                ((u64::from(v) * u64::from(pixels) + u64::from(size / 2)) / u64::from(size)) as u32
            };
            let first = edge(offset);
            let width = edge(end) - first;
            (width > 0).then_some((origin.checked_add_unsigned(first)?, width))
        };
        let (x, width) = axis(
            self.x,
            self.width,
            region.x,
            region.width,
            dest.x,
            dest.width,
        )?;
        let (y, height) = axis(
            self.y,
            self.height,
            region.y,
            region.height,
            dest.y,
            dest.height,
        )?;
        Some(Rect {
            x,
            y,
            width,
            height,
        })
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x.abs_diff(self.x) < self.width
            && y.abs_diff(self.y) < self.height
    }
}

impl NormPoint {
    /// Map to integer pixel centers on the original capture, endpoints inclusive.
    pub fn to_pixel(self, bounds: Rect) -> Result<(i32, i32), DesktopError> {
        bounds.validate()?;
        if !(0.0..=1.0).contains(&self.x) || !(0.0..=1.0).contains(&self.y) {
            return Err(DesktopError::InvalidInput(format!("point {self:?}")));
        }
        let axis = |v: f64, start: i32, size: u32| {
            (f64::from(start) + (v * f64::from(size - 1)).round()) as i32
        };
        Ok((
            axis(self.x, bounds.x, bounds.width),
            axis(self.y, bounds.y, bounds.height),
        ))
    }

    pub fn from_pixel(bounds: Rect, x: i32, y: i32) -> Result<Self, DesktopError> {
        bounds.validate()?;
        if !bounds.contains(x, y) {
            return Err(DesktopError::InvalidInput(format!("pixel ({x}, {y})")));
        }
        Ok(Self {
            x: f64::from(x.abs_diff(bounds.x)) / f64::from((bounds.width - 1).max(1)),
            y: f64::from(y.abs_diff(bounds.y)) / f64::from((bounds.height - 1).max(1)),
        })
    }
}

impl CoordinateMapper {
    pub fn new(monitors: Vec<MonitorInfo>) -> Result<Self, DesktopError> {
        let first = monitors
            .first()
            .ok_or_else(|| DesktopError::Unavailable("monitors".into()))?;
        let mut x = first.bounds.x;
        let mut y = first.bounds.y;
        let mut right = x;
        let mut bottom = y;
        for (i, monitor) in monitors.iter().enumerate() {
            let b = monitor.bounds;
            b.validate()?;
            if !monitor.scale_factor.is_finite()
                || monitor.scale_factor <= 0.0
                || monitors[..i].iter().any(|other| other.id == monitor.id)
            {
                return Err(DesktopError::InvalidInput(format!("monitor {monitor:?}")));
            }
            x = x.min(b.x);
            y = y.min(b.y);
            right = right.max(b.x.checked_add_unsigned(b.width - 1).unwrap());
            bottom = bottom.max(b.y.checked_add_unsigned(b.height - 1).unwrap());
        }
        let span = |a: i32, b: i32| {
            a.abs_diff(b)
                .checked_add(1)
                .ok_or_else(|| DesktopError::InvalidInput("desktop extent".into()))
        };
        Ok(Self {
            monitors,
            desktop: Rect {
                x,
                y,
                width: span(x, right)?,
                height: span(y, bottom)?,
            },
        })
    }

    fn monitor(&self, id: &str) -> Result<&MonitorInfo, DesktopError> {
        self.monitors
            .iter()
            .find(|m| m.id == id)
            .ok_or_else(|| DesktopError::InvalidInput(format!("monitor {id}")))
    }

    /// Both rectangles are already in physical pixels. Prefer the primary
    /// display, then enumeration order, including when every overlap is zero.
    pub fn select_foreground_display(
        &self,
        foreground_bounds: Option<Rect>,
    ) -> Option<&MonitorInfo> {
        self.monitors.iter().rev().max_by_key(|monitor| {
            (
                foreground_bounds.map_or(0, |bounds| monitor.bounds.overlap_area(bounds)),
                monitor.primary,
            )
        })
    }

    pub fn bounds(&self, monitor_id: Option<&str>) -> Result<Rect, DesktopError> {
        match monitor_id {
            Some(id) => Ok(self.monitor(id)?.bounds),
            None => Ok(self.desktop),
        }
    }

    pub fn to_physical(
        &self,
        monitor_id: Option<&str>,
        point: NormPoint,
    ) -> Result<(i32, i32), DesktopError> {
        point.to_pixel(self.bounds(monitor_id)?)
    }

    pub fn to_normalized(
        &self,
        monitor_id: Option<&str>,
        x: i32,
        y: i32,
    ) -> Result<NormPoint, DesktopError> {
        NormPoint::from_pixel(self.bounds(monitor_id)?, x, y)
    }

    pub fn to_logical(
        &self,
        monitor_id: Option<&str>,
        point: NormPoint,
    ) -> Result<LogicalPoint, DesktopError> {
        let (x, y) = self.to_physical(monitor_id, point)?;
        let monitor = match monitor_id {
            Some(id) => self.monitor(id)?,
            None => self
                .monitors
                .iter()
                .find(|m| m.bounds.contains(x, y))
                .ok_or_else(|| DesktopError::InvalidInput(format!("display gap ({x}, {y})")))?,
        };
        Ok(LogicalPoint {
            monitor_id: monitor.id.clone(),
            x: f64::from(x.abs_diff(monitor.bounds.x)) / monitor.scale_factor,
            y: f64::from(y.abs_diff(monitor.bounds.y)) / monitor.scale_factor,
        })
    }

    pub fn from_logical(
        &self,
        monitor_id: Option<&str>,
        point: &LogicalPoint,
    ) -> Result<NormPoint, DesktopError> {
        let m = self.monitor(&point.monitor_id)?;
        let axis = |v: f64, start: i32, size: u32| {
            let px = (v * m.scale_factor).round();
            if v < 0.0 || !(0.0..f64::from(size)).contains(&px) {
                return Err(DesktopError::InvalidInput(format!(
                    "logical point {point:?}"
                )));
            }
            Ok((f64::from(start) + px) as i32)
        };
        self.to_normalized(
            monitor_id,
            axis(point.x, m.bounds.x, m.bounds.width)?,
            axis(point.y, m.bounds.y, m.bounds.height)?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_clipping_includes_only_left_and_top_edges() {
        let r = Rect {
            x: -10,
            y: -5,
            width: 10,
            height: 5,
        };
        for (a, b, expected) in [
            ((-20, -3), (10, -3), true),
            ((-20, -5), (0, -5), true),
            ((-10, -7), (-10, 7), true),
            ((-20, 0), (10, 0), false),
            ((0, -9), (0, 10), false),
            ((-11, -4), (-9, -6), true),
            ((-1, -6), (1, -4), false),
            ((0, 0), (0, 0), false),
            ((-10, -5), (-10, -5), true),
            ((i32::MIN, i32::MIN), (i32::MAX, i32::MAX), true),
        ] {
            assert_eq!(r.intersects_segment(a, b), expected, "{a:?} to {b:?}");
            assert_eq!(r.intersects_segment(b, a), expected, "{b:?} to {a:?}");
        }
    }

    #[test]
    fn display_loss_resize_invalid_extents_and_reconnection_never_retarget_a_rule() {
        let mut left = MonitorInfo {
            id: "left".into(),
            bounds: Rect {
                x: -100,
                y: -50,
                width: 100,
                height: 100,
            },
            primary: true,
            scale_factor: 2.0,
            work_area: None,
        };
        let rule = BlockedRegion {
            display: "primary".into(),
            x: 10,
            y: 20,
            width: 1,
            height: 1,
        };
        let regions = RegionMap::new(std::slice::from_ref(&rule));
        let check = |screens: &[MonitorInfo]| regions.check(screens, (-100, -30), (-50, -30));
        let unresolved = Err(PolicyReason::BoundaryUnresolved);
        assert_eq!(
            check(std::slice::from_ref(&left)),
            Err(PolicyReason::RegionBlocked)
        );
        assert_eq!(check(&[]), unresolved);
        let replacement = MonitorInfo {
            id: "other".into(),
            ..left.clone()
        };
        assert_eq!(check(&[replacement]), unresolved);
        left.bounds.width += 1;
        assert_eq!(check(std::slice::from_ref(&left)), unresolved);
        left.bounds.width -= 1;
        assert_eq!(
            check(std::slice::from_ref(&left)),
            Err(PolicyReason::RegionBlocked)
        );
        left.bounds.x = 100;
        assert_eq!(
            regions.check(std::slice::from_ref(&left), (100, -30), (150, -30)),
            Err(PolicyReason::RegionBlocked)
        );
        for bad in [
            BlockedRegion {
                x: u32::MAX,
                ..rule.clone()
            },
            BlockedRegion {
                width: 0,
                ..rule.clone()
            },
            BlockedRegion {
                height: 0,
                ..rule.clone()
            },
            BlockedRegion { y: 100, ..rule },
        ] {
            assert_eq!(
                RegionMap::new(&[bad]).check(std::slice::from_ref(&left), (110, -30), (110, -30)),
                unresolved
            );
        }
    }

    #[test]
    fn foreground_uses_signed_physical_area_and_stable_ties() {
        let display = |x, primary, scale_factor| MonitorInfo {
            id: format!("{x}"),
            bounds: Rect {
                x,
                y: -50,
                width: 100,
                height: 100,
            },
            primary,
            scale_factor,
            work_area: None,
        };
        let left = display(-100, false, 2.0);
        let primary = display(0, true, 1.0);
        let map = CoordinateMapper::new(vec![left.clone(), primary.clone()]).unwrap();
        let window = Rect {
            x: -51,
            y: -80,
            width: 100,
            height: 50,
        };
        assert_eq!(map.select_foreground_display(Some(window)), Some(&left));
        for bounds in [
            None,
            Some(Rect { x: -50, ..window }),
            Some(Rect { x: -200, ..window }),
            Some(Rect {
                height: 0,
                ..window
            }),
        ] {
            assert_eq!(map.select_foreground_display(bounds), Some(&primary));
        }
        let map = CoordinateMapper::new(vec![left.clone(), display(0, false, 1.0)]).unwrap();
        assert_eq!(
            map.select_foreground_display(Some(Rect { x: -50, ..window })),
            Some(&left)
        );
        assert_eq!(map.select_foreground_display(None), Some(&left));
    }

    #[test]
    fn overlap_uses_wide_edges_and_areas() {
        let full = Rect {
            x: i32::MIN + 1,
            y: i32::MIN + 1,
            width: u32::MAX,
            height: u32::MAX,
        };
        assert_eq!(full.overlap_area(full), u64::from(u32::MAX).pow(2));
        let last = Rect {
            x: i32::MAX,
            y: i32::MAX,
            width: 1,
            height: 1,
        };
        assert_eq!(full.overlap_area(last), 1);
    }

    #[test]
    fn one_pixel_axis_is_well_defined() {
        let b = Rect {
            x: -1,
            y: -2,
            width: 1,
            height: 1,
        };
        assert_eq!(NormPoint { x: 1.0, y: 1.0 }.to_pixel(b).unwrap(), (-1, -2));
        assert_eq!(
            NormPoint::from_pixel(b, -1, -2).unwrap(),
            NormPoint { x: 0.0, y: 0.0 }
        );
        assert!(
            NormPoint {
                x: f64::NAN,
                y: 0.5
            }
            .to_pixel(b)
            .is_err()
        );
        assert!(
            NormPoint { x: 0.0, y: 0.5 }
                .to_pixel(Rect { width: 0, ..b })
                .is_err()
        );
    }

    #[test]
    fn virtual_bounds_reject_overflow() {
        let monitor = |x: i32| MonitorInfo {
            id: x.to_string(),
            bounds: Rect {
                x,
                y: 0,
                width: 1,
                height: 1,
            },
            scale_factor: 1.0,
            primary: false,
            work_area: None,
        };
        assert!(CoordinateMapper::new(vec![monitor(i32::MIN), monitor(i32::MAX)]).is_err());
    }
}
