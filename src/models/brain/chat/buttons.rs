//! Experimental single row of separated, solid colour buttons.
use base64::{Engine, engine::general_purpose::STANDARD};
use image::RgbImage;
use serde_json::Value;

type Rect = (usize, usize, usize, usize);

fn runs(mask: impl Iterator<Item = bool>, min: usize) -> Vec<(usize, usize)> {
    let mut start = None;
    let mut out = vec![];
    for (i, on) in mask.chain([false]).enumerate() {
        if on {
            start.get_or_insert(i);
        } else if let Some(a) = start.take()
            && i - a >= min
        {
            out.push((a, i));
        }
    }
    out
}

fn rectangles(im: &RgbImage) -> Option<Vec<Rect>> {
    let (w, h) = (im.width() as usize, im.height() as usize);
    let mask: Vec<_> = im
        .as_raw()
        .chunks_exact(3)
        .map(|p| {
            let hi = p[0].max(p[1]).max(p[2]);
            hi > 90 && hi - p[0].min(p[1]).min(p[2]) > 70
        })
        .collect();
    let rows = runs(
        mask.chunks_exact(w)
            .map(|r| r.iter().filter(|&&b| b).count() >= w / 6),
        16,
    );
    let &[(top, bottom)] = rows.as_slice() else {
        return None;
    };
    let band = &mask[top * w..bottom * w];
    let cols = runs(
        (0..w).map(|x| band[x..].iter().step_by(w).filter(|&&b| b).count() * 2 >= bottom - top),
        20,
    );
    if !(2..=9).contains(&cols.len()) || bottom - top > h / 2 {
        return None;
    }
    let mut boxes = Vec::new();
    for (a, b) in cols {
        let filled = band
            .chunks_exact(w)
            .map(|row| row[a..b].iter().filter(|&&v| v).count())
            .sum::<usize>();
        if filled * 5 < 4 * (b - a) * (bottom - top) {
            return None;
        }
        boxes.push((a, top, b, bottom));
    }
    Some(boxes)
}

fn center(im: &RgbImage, answer: &str, command: &str) -> Option<(f64, f64)> {
    let [digit] = answer.trim().as_bytes() else {
        return None;
    };
    let index = digit.checked_sub(b'1')? as usize;
    let boxes = rectangles(im)?;
    let &(a, t, b, d) = boxes.get(index)?;
    // Independently reject inconsistent positional or primary-colour choices.
    let n = boxes.len();
    if (command.contains("中间") && index * 2 + 1 != n)
        || (command.contains("最左") && index != 0)
        || (command.contains("最右") && index + 1 != n)
    {
        return None;
    }
    for (name, k) in [("红色", 0), ("绿色", 1), ("蓝色", 2)] {
        if !command.contains(name) {
            continue;
        }
        let matching: Vec<_> = boxes
            .iter()
            .enumerate()
            .filter_map(|(i, &(l, y, r, z))| {
                let p = im
                    .get_pixel((l + (r - l) / 5) as u32, (y + (z - y) / 5) as u32)
                    .0;
                (p[k].saturating_sub(p[(k + 1) % 3].max(p[(k + 2) % 3])) > 55).then_some(i)
            })
            .collect();
        if matching != [index] {
            return None;
        }
    }
    Some((
        (a + b) as f64 / (2.0 * im.width() as f64),
        (t + d) as f64 / (2.0 * im.height() as f64),
    ))
}

pub(super) fn select(turn: &[Value], answer: &str) -> Option<(f64, f64)> {
    let content = &turn.first()?["content"];
    let data = content[1]["image_url"]["url"]
        .as_str()?
        .strip_prefix("data:image/jpeg;base64,")?;
    let bytes = STANDARD.decode(data).ok()?;
    let im = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
        .ok()?
        .into_rgb8();
    center(&im, answer, content[0]["text"].as_str()?)
}

#[test]
fn prop_button_selection() {
    for n in 2..=9 {
        let mut im = RgbImage::new(40 * n, 100);
        for i in 0..n {
            for x in 40 * i + 5..40 * i + 35 {
                for y in 20..50 {
                    im.put_pixel(x, y, image::Rgb([200, 0, 0]));
                }
            }
        }
        for i in 1..=n {
            let (x, y) = center(&im, &i.to_string(), "按钮").unwrap();
            assert_eq!(x, (i as f64 - 0.5) / n as f64);
            assert_eq!(y, 0.35);
            assert!(center(&im, &i.to_string(), "红色").is_none());
            assert!(center(&im, &i.to_string(), "蓝色").is_none());
            assert_eq!(
                center(&im, &i.to_string(), "中间").is_some(),
                i * 2 == n + 1
            );
        }
        for bad in ["0", "10", "N", "", "1,2", "1\n2", "-1"] {
            assert!(center(&im, bad, "").is_none());
        }
    }
}
