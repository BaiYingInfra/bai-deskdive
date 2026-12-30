//! Catmull-Rom spline resampling for multi-polyline canvas drawing (`Action::Draw`).
use crate::desktop::NormPoint;

pub const MAX_DRAW_STROKES: usize = 32;
pub const MAX_RAW_POINTS_PER_STROKE: usize = 128;
pub const MAX_TOTAL_DRAW_SAMPLES: usize = 1024;

const MIN_SEG_DIST: f64 = 0.0015;
const CLOSE_LOOP_DIST: f64 = 0.015;

fn dist(a: NormPoint, b: NormPoint) -> f64 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    (dx * dx + dy * dy).sqrt()
}

fn clamp_unit(p: NormPoint) -> NormPoint {
    NormPoint {
        x: p.x.clamp(0.0, 1.0),
        y: p.y.clamp(0.0, 1.0),
    }
}

fn catmull_rom(p0: NormPoint, p1: NormPoint, p2: NormPoint, p3: NormPoint, t: f64) -> NormPoint {
    let t2 = t * t;
    let t3 = t2 * t;
    let interp = |a: f64, b: f64, c: f64, d: f64| {
        0.5 * ((2.0 * b)
            + (-a + c) * t
            + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2
            + (-a + 3.0 * b - 3.0 * c + d) * t3)
    };
    clamp_unit(NormPoint {
        x: interp(p0.x, p1.x, p2.x, p3.x),
        y: interp(p0.y, p1.y, p2.y, p3.y),
    })
}

/// Deduplicate dense consecutive points, detect closed loops for periodic
/// Catmull-Rom C1 smoothing, and bound total samples.
pub(crate) fn resample_stroke(points: &[NormPoint], budget: usize) -> Vec<NormPoint> {
    if points.is_empty() || budget == 0 {
        return Vec::new();
    }
    let mut clean = Vec::with_capacity(points.len());
    for &p in points {
        let p = clamp_unit(p);
        if clean
            .last()
            .is_none_or(|&prev| dist(prev, p) >= MIN_SEG_DIST)
        {
            clean.push(p);
        }
    }
    if clean.len() < 2 {
        return clean;
    }
    let closed = clean.len() >= 4 && dist(*clean.first().unwrap(), *clean.last().unwrap()) <= CLOSE_LOOP_DIST;
    if closed {
        let first = clean[0];
        *clean.last_mut().unwrap() = first;
    }
    let mut out = Vec::new();
    if clean.len() == 2 {
        let subdiv = 4usize.min(budget.saturating_sub(1)).max(1);
        for i in 0..=subdiv {
            let t = i as f64 / subdiv as f64;
            out.push(clamp_unit(NormPoint {
                x: clean[0].x + (clean[1].x - clean[0].x) * t,
                y: clean[0].y + (clean[1].y - clean[0].y) * t,
            }));
        }
        return out;
    }
    let n = if closed { clean.len() - 1 } else { clean.len() };
    let segs = if closed { n } else { n - 1 };
    let ideal_subdiv = if closed { 4usize } else { 3usize };
    let max_subdiv = (budget.saturating_sub(1) / segs.max(1)).max(1);
    let subdiv = ideal_subdiv.min(max_subdiv);
    for i in 0..segs {
        let p1 = clean[i];
        let p2 = if closed { clean[(i + 1) % n] } else { clean[i + 1] };
        let p0 = if closed {
            clean[(i + n - 1) % n]
        } else if i == 0 {
            p1
        } else {
            clean[i - 1]
        };
        let p3 = if closed {
            clean[(i + 2) % n]
        } else if i + 2 >= n {
            p2
        } else {
            clean[i + 2]
        };
        for step in 0..subdiv {
            let t = step as f64 / subdiv as f64;
            out.push(catmull_rom(p0, p1, p2, p3, t));
            if out.len() + 1 >= budget {
                break;
            }
        }
        if out.len() + 1 >= budget {
            break;
        }
    }
    let tail = if closed { clean[0] } else { *clean.last().unwrap() };
    out.push(tail);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_draw_stroke_resampling_preserves_bounds_and_closes_loops() {
        let sq = vec![
            NormPoint { x: 0.2, y: 0.2 },
            NormPoint { x: 0.6, y: 0.2 },
            NormPoint { x: 0.6, y: 0.6 },
            NormPoint { x: 0.2, y: 0.6 },
            NormPoint { x: 0.202, y: 0.203 },
        ];
        let res = resample_stroke(&sq, 64);
        assert!(res.len() >= sq.len() && res.len() <= 64);
        assert_eq!(res.first(), res.last(), "closed loop must snap shut");
        for p in &res {
            assert!((0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y));
        }

        // Open stroke stays bounded and preserves endpoints.
        let line = vec![
            NormPoint { x: 0.0, y: 0.0 },
            NormPoint { x: 0.5, y: 0.9 },
            NormPoint { x: 1.0, y: 0.1 },
        ];
        let open = resample_stroke(&line, 16);
        assert!(open.len() <= 16);
        assert_eq!(open.first(), Some(&line[0]));
        assert_eq!(open.last(), Some(&line[2]));

        // Over-budget clamping never exceeds MAX_TOTAL_DRAW_SAMPLES.
        let tiny = resample_stroke(&sq, 5);
        assert!(tiny.len() <= 5);
    }
}
