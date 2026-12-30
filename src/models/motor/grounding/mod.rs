use cache::{CachedGrounding, GroundingCache, GroundingCacheKey};
use image::{RgbaImage, imageops};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

use super::{Ctx, ModelError, MotorEvent, NormPoint, Observation, Rect, center, vision};
use crate::{
    config::{
        GroundingRefineMode as Refine, GroundingReplyFormat as Format, GroundingSpace as Space,
        VisionImageFormat,
    },
    models::GroundingCandidate,
};

pub mod cache;

pub(super) struct Client {
    pub http: vision::Http,
    pub configured_space: Option<Space>,
    pub image_format: VisionImageFormat,
    pub reply_format: Format,
    pub refine: Refine,
    pub cache: Mutex<GroundingCache>,
}

const MAX_EDGE: u32 = 1280;
type Location = (NormPoint, Option<Rect>);

impl Space {
    fn normalize_axis(
        self,
        value: f64,
        image: u32,
        crop: u32,
        source: u32,
    ) -> Result<f64, ModelError> {
        if image == 0 || crop == 0 || source == 0 {
            return Err(invalid());
        }
        let limit = match self {
            Self::Pixel => f64::from(image - 1),
            Self::Normalized => 1.,
            Self::Norm1000 => 1000.,
        };
        if !(0.0..=limit).contains(&value) {
            return Err(invalid());
        }
        if image == 1 || crop == 1 || source == 1 {
            return Ok(0.);
        }
        if !matches!(self, Self::Pixel) {
            return Ok(value / limit);
        }
        // Undo the resize before mapping the crop's inclusive centers to the source ROI.
        let crop_span = f64::from(crop - 1);
        let source_span = f64::from(source - 1);
        let pixel = (value * crop_span / limit).round();
        Ok((pixel * source_span / crop_span).round() / source_span)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopedQuery {
    query: String,
    roi: Rect,
}

fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    if !a.contains(x, y) || !b.contains(x, y) {
        return None;
    }
    Some(Rect {
        x,
        y,
        width: (a.width - x.abs_diff(a.x)).min(b.width - x.abs_diff(b.x)),
        height: (a.height - y.abs_diff(a.y)).min(b.height - y.abs_diff(b.y)),
    })
}

fn crop(obs: &Observation, roi: Rect) -> Result<Arc<RgbaImage>, ModelError> {
    let (x, y, w, h) = crate::frame::frame_roi(obs, roi)
        .ok_or_else(|| ModelError::Config("Invalid grounding region".into()))?;
    Ok(if (w, h) == obs.frame.dimensions() {
        obs.frame.clone()
    } else {
        Arc::new(imageops::crop_imm(&*obs.frame, x, y, w, h).to_image())
    })
}

fn project(point: NormPoint, from: Rect, to: Rect) -> NormPoint {
    if from == to {
        return point;
    }
    NormPoint {
        x: (f64::from(from.x) - f64::from(to.x) + point.x * f64::from(from.width - 1))
            / f64::from((to.width - 1).max(1)),
        y: (f64::from(from.y) - f64::from(to.y) + point.y * f64::from(from.height - 1))
            / f64::from((to.height - 1).max(1)),
    }
}

fn refine_region(roi: Rect, point: NormPoint) -> Result<Rect, ModelError> {
    let radius = (roi.width.min(roi.height) - 1) / 4;
    let side = 2 * radius + 1;
    let start = |origin: i32, extent: u32, center: f64| {
        let offset = (center * f64::from(extent - 1)).round() as u32;
        origin
            .checked_add_unsigned(offset.saturating_sub(radius).min(extent - side))
            .ok_or_else(invalid)
    };
    // Keep row labels visible for switches aligned along the right edge, while
    // capping width at MAX_EDGE so ultrawide displays stay at 1:1 native detail.
    let (x, width) = if point.x >= 0.75 {
        if roi.width <= MAX_EDGE {
            (roi.x, roi.width)
        } else {
            let wide = MAX_EDGE;
            let offset = (point.x * f64::from(roi.width - 1)).round() as u32;
            let left = offset
                .saturating_sub((wide * 72) / 100)
                .min(roi.width - wide);
            (roi.x.checked_add_unsigned(left).ok_or_else(invalid)?, wide)
        }
    } else {
        (start(roi.x, roi.width, point.x)?, side)
    };
    Ok(Rect {
        x,
        y: start(roi.y, roi.height, point.y)?,
        width,
        height: side,
    })
}

fn candidate_answers(
    reply: &Value,
    configured: Option<Space>,
) -> Result<(&[Value], Option<Space>), ModelError> {
    if reply.get("found") == Some(&Value::Bool(false)) {
        return Ok((&[], configured));
    }
    let Some(options) = reply.get("candidates") else {
        return Ok((std::slice::from_ref(reply), configured));
    };
    let options = options
        .as_array()
        .filter(|v| v.len() <= 64)
        .ok_or_else(invalid)?;
    if let [single] = options.as_slice() {
        candidate_label(single)?;
    }
    Ok((options, coordinate_space(reply, configured)?))
}

// Scoped to a single observation. Encode lazily so cache hits never pay for a resize.
pub(super) struct PreparedView {
    key: GroundingCacheKey,
    viewport: Arc<RgbaImage>,
    encoded: Option<(String, (u32, u32))>,
}

fn crowded(frame: &RgbaImage, point: NormPoint) -> bool {
    // Estimate local detail from repeated contrasting edges near the hit.
    let x = (point.x * f64::from(frame.width() - 1)).round() as u32;
    let y = (point.y * f64::from(frame.height() - 1)).round() as u32;
    let edges = |x, y, dx: u32, dy: u32| {
        let mut last = frame.get_pixel(x, y);
        let mut count = 0;
        for offset in 1..=48 {
            let Some(pixel) = frame.get_pixel_checked(x + offset * dx, y + offset * dy) else {
                break;
            };
            if (0..3).any(|i| pixel[i].abs_diff(last[i]) >= 32) {
                count += 1;
            }
            last = pixel;
        }
        count
    };
    edges(x.saturating_sub(24), y, 1, 0) >= 4 || edges(x, y.saturating_sub(24), 0, 1) >= 4
}

fn needs_detail(
    frame: &RgbaImage,
    size: (u32, u32),
    roi: Rect,
    point: NormPoint,
    bounds: Option<Rect>,
) -> bool {
    if size == frame.dimensions() {
        return false;
    }
    // Measure in delivered pixels. Point-only replies carry no target extent.
    let small = bounds.is_none_or(|b| {
        f64::from(b.width) * f64::from(size.0) / f64::from(roi.width) <= 24.
            || f64::from(b.height) * f64::from(size.1) / f64::from(roi.height) <= 24.
    });
    small
        && (crowded(frame, point)
            || bounds.is_none() && frame.width().max(frame.height()) / 2 >= size.0.max(size.1))
}

fn can_refine(mode: Refine, elapsed: Duration, remaining: Duration) -> Result<bool, ModelError> {
    // Include preparation and transport in the estimate, even with a fast local reply.
    let enough = remaining >= elapsed.max(Duration::from_millis(10));
    match mode {
        Refine::Off => Ok(false),
        Refine::Always if !enough => Err(ModelError::DeadlineExceeded),
        _ => Ok(enough),
    }
}

pub(super) async fn locate(
    ctx: &Ctx,
    client: &Client,
    obs: &Observation,
    query: &str,
    prepared: &mut Option<PreparedView>,
    reuse: bool,
) -> Result<Option<MotorEvent>, ModelError> {
    let scoped = query
        .trim_start()
        .starts_with('{')
        .then(|| serde_json::from_str::<ScopedQuery>(query))
        .transpose()
        .map_err(|_| ModelError::Config("Invalid scoped query".into()))?;
    let query = scoped.as_ref().map_or(query, |q| &q.query).trim();
    if query.is_empty() {
        return Err(ModelError::Config("Empty grounding query".into()));
    }
    let roi = if let Some(scope) = &scoped {
        scope.roi
    } else if let Some(window) = obs.active_window.as_ref().and_then(|w| w.bounds) {
        let Some(visible) = intersection(window, obs.bounds) else {
            return Ok(None);
        };
        visible
    } else {
        obs.bounds
    };
    let started = Instant::now();
    if prepared.as_ref().is_none_or(|view| view.key.bounds != roi) {
        let viewport = crop(obs, roi)?;
        *prepared = Some(PreparedView {
            key: GroundingCacheKey::for_view(obs, roi, &viewport, query),
            viewport,
            encoded: None,
        });
    }
    let view = prepared.as_mut().unwrap();
    if view.key.query != query {
        query.clone_into(&mut view.key.query);
    }
    let PreparedView {
        key,
        viewport,
        encoded,
    } = view;
    // Cached points are ROI-relative. Bounds already use signed desktop coordinates.
    let absolute = |point| project(point, roi, obs.bounds);
    let observation_id = obs.observation_id;
    let target = |CachedGrounding { point, bounds }| MotorEvent::Target {
        observation_id,
        point: absolute(point),
        bounds,
    };
    if let Some(hit) = client.cache.lock().unwrap().lookup(key, viewport.as_raw()) {
        return Ok(Some(target(hit)));
    }

    let requested_space = client.configured_space.unwrap_or(Space::Norm1000);
    let (url, size) = match encoded.take() {
        Some(image) => image,
        None => encode(client, viewport.clone()).await?,
    };
    if reuse {
        *encoded = Some((url.clone(), size));
    }
    let reply = request(ctx, client, url, size, query, requested_space).await?;
    let (answers, space) = candidate_answers(&reply, client.configured_space)?;
    let parse_point = |answer| {
        parse(
            answer,
            size,
            viewport.dimensions(),
            roi,
            space,
            requested_space,
        )
    };
    let [answer] = answers else {
        if answers.is_empty() || client.refine == Refine::Always {
            return Ok(None);
        }
        let mut candidates = Vec::with_capacity(answers.len());
        for candidate in answers {
            let (point, bounds) = parse_point(candidate)?.ok_or_else(invalid)?;
            candidates.push(GroundingCandidate {
                label: candidate_label(candidate)?.into(),
                point: absolute(point),
                bounds,
            });
        }
        return Ok(Some(MotorEvent::Candidates {
            observation_id,
            candidates,
        }));
    };
    let Some((mut point, mut bounds)) = parse_point(answer)? else {
        return Ok(None);
    };
    let refine = client.refine == Refine::Always
        || client.refine == Refine::Auto && needs_detail(viewport, size, roi, point, bounds);
    if refine {
        super::check_context(ctx)?;
        let now = Instant::now();
        if !can_refine(
            client.refine,
            now - started,
            ctx.deadline.saturating_duration_since(now),
        )? {
            // A short deadline should not prevent refinement on a future lookup.
            return Ok(Some(target(CachedGrounding { point, bounds })));
        }
        let region = refine_region(roi, point)?;
        let image = crop(obs, region)?;
        let dimensions = image.dimensions();
        let (url, size) = encode(client, image).await?;
        let reply = request(ctx, client, url, size, query, requested_space).await?;
        let (options, space) = candidate_answers(&reply, client.configured_space)?;
        let [single] = options else { return Ok(None) };
        let Some((refined, refined_bounds)) =
            parse(single, size, dimensions, region, space, requested_space)?
        else {
            return Ok(None);
        };
        let refined = project(refined, region, roi);
        let dx = (refined.x - point.x) * f64::from(roi.width - 1);
        let dy = (refined.y - point.y) * f64::from(roi.height - 1);
        if dx.hypot(dy) > 80.0_f64.max(0.08 * f64::from(roi.width.min(roi.height))) {
            // A sibling control may have been selected. Require a new observation.
            return Ok(None);
        }
        point = refined;
        bounds = refined_bounds;
    }
    super::check_context(ctx)?;
    let value = CachedGrounding { point, bounds };
    client
        .cache
        .lock()
        .unwrap()
        .insert(key.clone(), viewport.as_raw(), value);
    Ok(Some(target(value)))
}

async fn encode(
    client: &Client,
    frame: Arc<RgbaImage>,
) -> Result<(String, (u32, u32)), ModelError> {
    let edge = client.http.vision_max_edge.unwrap_or(MAX_EDGE);
    let image_format = client.image_format;
    tokio::task::spawn_blocking(move || vision::image_url(&frame, edge, image_format))
        .await
        .map_err(|_| ModelError::Unavailable("Image encoder stopped".into()))?
}

async fn request(
    ctx: &Ctx,
    client: &Client,
    url: String,
    size: (u32, u32),
    query: &str,
    requested_space: Space,
) -> Result<Value, ModelError> {
    let (space, kind, x, y) = match requested_space {
        Space::Pixel => ("pixel", "int", size.0 - 1, size.1 - 1),
        Space::Normalized => ("normalized", "number", 1, 1),
        Space::Norm1000 => ("norm1000", "int", 1000, 1000),
    };
    let prompt = match client.reply_format {
        Format::Json => format!(
            "Localize the UI element {query:?}.\n\
         Only when no matching element is visible, set found to false and omit coordinates.\n\
         Return only JSON. For a visible match, choose a point inside the control and return \
         {{\"x\":<{kind} 0-{x}>,\"y\":<{kind} 0-{y}>,\"space\":\"{space}\"}}.\n\
         For multiple plausible matches return a candidates array of labeled points with x and y, and space {space}. \
         Coordinates are relative to this image, from top left to bottom right."
        ),
        format => {
            let shape = match format {
                Format::BarePair => "[x,y]",
                Format::AnswerTag => r#"<answer>{"coordinate":[x,y]}</answer>"#,
                Format::ToolCall => {
                    r#"<tool_call>{"name":"computer_use","arguments":{"action":"left_click","coordinate":[x,y]}}</tool_call>"#
                }
                Format::Json => unreachable!(),
            };
            format!(
                "Localize the UI element {query:?}. Return only {shape} with {space} coordinates relative to this image, x from 0 to {x}, y from 0 to {y}. If there is no unique match, return {{\"found\":false}}."
            )
        }
    };
    super::check_context(ctx)?;
    ctx.check_budget()?;
    let result = if client.reply_format == Format::Json {
        client.http.structured(prompt, vec![url]).await?
    } else {
        let value = client.http.completion(prompt, vec![url], false).await?;
        native_coordinates(value, client.reply_format)?
    };
    Ok(result)
}

// Native grounding tags describe one point. No action enters the Brain tool protocol.
fn native_coordinates(value: Value, format: Format) -> Result<Value, ModelError> {
    let tagged = |text: &str, open: &str, close: &str| {
        let body = text
            .strip_prefix(open)
            .and_then(|s| s.strip_suffix(close))
            .ok_or_else(invalid)?;
        serde_json::from_str::<Value>(body).map_err(|_| invalid())
    };
    let mut point = if let Value::String(text) = value {
        let text = vision::answer_text(&text)?;
        if text.starts_with('{')
            && serde_json::from_str::<Value>(text).is_ok_and(|v| v == json!({"found":false}))
        {
            return Ok(json!({"found":false}));
        }
        match format {
            Format::BarePair => serde_json::from_str(text).map_err(|_| invalid())?,
            Format::AnswerTag => tagged(text, "<answer>", "</answer>")?,
            Format::ToolCall => {
                let mut call = tagged(text, "<tool_call>", "</tool_call>")?;
                if !matches!(
                    call["name"].as_str(),
                    Some("computer_use" | "computer" | "click" | "point")
                ) || call.as_object().is_none_or(|fields| fields.len() != 2)
                {
                    return Err(invalid());
                }
                let mut args = call["arguments"].take();
                let fields = args.as_object_mut().ok_or_else(invalid)?;
                if let Some(action) = fields.remove("action") {
                    match action.as_str() {
                        Some("click" | "left_click" | "mouse_move" | "point") => {}
                        Some("terminate") if fields.is_empty() => {
                            return Ok(json!({"found":false}));
                        }
                        _ => return Err(invalid()),
                    }
                }
                args
            }
            Format::Json => unreachable!(),
        }
    } else {
        value
    };
    if point == json!({"found":false}) || point.is_array() && format != Format::ToolCall {
        return Ok(point);
    }
    if format == Format::BarePair {
        return Err(invalid());
    }
    let fields = point.as_object_mut().ok_or_else(invalid)?;
    if let Some(pair) = fields.remove("coordinate")
        && fields.insert("point".into(), pair).is_some()
    {
        return Err(invalid());
    }
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "point" | "x" | "y" | "space" | "coordinate_space" | "normalized"
        )
    }) || fields.contains_key("point") && (fields.contains_key("x") || fields.contains_key("y"))
    {
        return Err(invalid());
    }
    Ok(point)
}

fn invalid() -> ModelError {
    ModelError::Protocol("Invalid grounding coordinates".into())
}

fn candidate_label(candidate: &Value) -> Result<&str, ModelError> {
    candidate["label"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(invalid)
}

fn coordinate_space(
    reply: &Value,
    mut declared: Option<Space>,
) -> Result<Option<Space>, ModelError> {
    for key in ["space", "coordinate_space", "normalized"] {
        let Some(value) = reply.get(key) else {
            continue;
        };
        let space = match (key, value) {
            ("normalized", Value::Bool(true)) => Space::Normalized,
            ("normalized", Value::Bool(false)) => Space::Pixel,
            ("normalized", _) => return Err(invalid()),
            (_, Value::Null) => continue,
            (_, Value::String(label)) => match label.as_str() {
                "pixel" | "pixels" => Space::Pixel,
                "normalized" => Space::Normalized,
                "norm1000" | "thousand" | "0-1000" => Space::Norm1000,
                _ => return Err(invalid()),
            },
            _ => return Err(invalid()),
        };
        if declared.replace(space).is_some_and(|unit| unit != space) {
            return Err(invalid());
        }
    }
    Ok(declared)
}

fn parse(
    reply: &Value,
    size: (u32, u32),
    crop: (u32, u32),
    screen: Rect,
    configured_space: Option<Space>,
    requested_space: Space,
) -> Result<Option<Location>, ModelError> {
    if reply.get("found") == Some(&Value::Bool(false))
        || reply.get("not_found") == Some(&Value::Bool(true))
    {
        return Ok(None);
    }
    let point = reply
        .get("point")
        .or_else(|| (reply.is_array() || reply.get("x").is_some()).then_some(reply))
        .filter(|v| !v.is_null())
        .map(|p| {
            if p.is_object() {
                Ok([
                    p["x"].as_f64().ok_or_else(invalid)?,
                    p["y"].as_f64().ok_or_else(invalid)?,
                ])
            } else {
                serde_json::from_value::<[f64; 2]>(p.clone()).map_err(|_| invalid())
            }
        })
        .transpose()?;
    let raw_bounds = reply
        .get("bounds")
        .or_else(|| reply.get("bbox"))
        .or_else(|| reply.get("box"))
        .filter(|v| !v.is_null());
    let bounds = raw_bounds
        .map(|v| {
            if v.is_object() {
                Ok([
                    v["x"].as_f64().ok_or_else(invalid)?,
                    v["y"].as_f64().ok_or_else(invalid)?,
                    v["width"].as_f64().ok_or_else(invalid)?,
                    v["height"].as_f64().ok_or_else(invalid)?,
                ])
            } else {
                serde_json::from_value::<[f64; 4]>(v.clone()).map_err(|_| invalid())
            }
        })
        .transpose()?;
    let mut declared = coordinate_space(reply, configured_space)?;
    for nested in [reply.get("point"), raw_bounds]
        .into_iter()
        .flatten()
        .filter(|v| v.is_object())
    {
        declared = coordinate_space(nested, declared)?;
    }
    let space = declared.unwrap_or_else(|| {
        // Older endpoints return fractional unit coordinates even for an integer prompt.
        // Integral pairs, including [1, 1], always use the requested scale.
        let mut values = point.iter().flatten().chain(bounds.iter().flatten());
        if requested_space == Space::Norm1000
            && values.clone().all(|v| (0.0..=1.0).contains(v))
            && values.any(|v| v.fract() != 0.)
        {
            Space::Normalized
        } else {
            requested_space
        }
    });
    let normalize = |x, y| -> Result<NormPoint, ModelError> {
        Ok(NormPoint {
            x: space.normalize_axis(x, size.0, crop.0, screen.width)?,
            y: space.normalize_axis(y, size.1, crop.1, screen.height)?,
        })
    };
    let rect = bounds
        .map(|[x0, y0, mut x1, mut y1]| {
            if raw_bounds.is_some_and(Value::is_object) {
                // A pixel Rect uses a count, while corner coordinates are inclusive.
                let adjustment = if matches!(space, Space::Pixel) {
                    1.
                } else {
                    0.
                };
                if x1 <= 0. || y1 <= 0. {
                    return Err(invalid());
                }
                x1 += x0 - adjustment;
                y1 += y0 - adjustment;
            }
            if x0 > x1 || y0 > y1 {
                return Err(invalid());
            }
            let a = normalize(x0, y0)?;
            let b = normalize(x1, y1)?;
            let axis = |start: f64, end: f64, origin: i32, length: u32| {
                let scale = f64::from(length - 1);
                let start = (start * scale).round() as u32;
                let end = (end * scale).round() as u32;
                Ok((
                    origin.checked_add_unsigned(start).ok_or_else(invalid)?,
                    end - start + 1,
                ))
            };
            let (x, width) = axis(a.x, b.x, screen.x, screen.width)?;
            let (y, height) = axis(a.y, b.y, screen.y, screen.height)?;
            Ok(Rect {
                x,
                y,
                width,
                height,
            })
        })
        .transpose()?;
    let point = match point {
        Some([x, y]) => normalize(x, y)?,
        None => center(rect.ok_or_else(invalid)?, screen)?,
    };
    Ok(Some((point, rect)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn auto_requires_detail_gain_and_a_second_pass_budget() {
        let roi = Rect {
            x: -80,
            y: 10,
            width: 120,
            height: 100,
        };
        let point = NormPoint { x: 0.75, y: 0.5 };
        let strip = refine_region(roi, point).unwrap();
        assert_eq!((strip.x, strip.width), (roi.x, roi.width));
        let mut frame = RgbaImage::new(120, 100);
        let small = Some(Rect {
            width: 12,
            height: 10,
            ..roi
        });
        assert!(!needs_detail(&frame, (80, 67), roi, point, small));
        for x in [75, 84, 95] {
            frame.put_pixel(x, 50, image::Rgba([255; 4]));
        }
        assert!(needs_detail(&frame, (80, 67), roi, point, small));
        assert!(!needs_detail(&frame, frame.dimensions(), roi, point, small));
        assert!(!needs_detail(&frame, (80, 67), roi, point, Some(roi)));
        let pass = Duration::from_millis(30);
        assert!(can_refine(Refine::Auto, pass, pass * 2).unwrap());
        assert!(!can_refine(Refine::Off, pass, pass * 2).unwrap());
        assert!(!can_refine(Refine::Auto, pass, pass / 2).unwrap());
        assert!(matches!(
            can_refine(Refine::Always, pass, pass / 2),
            Err(ModelError::DeadlineExceeded)
        ));
    }

    #[test]
    fn declared_units_reject_out_of_range_or_conflicting_answers() {
        let screen = Rect {
            x: -100,
            y: 30,
            width: 37,
            height: 17,
        };
        for (unit, reply) in [
            (Space::Pixel, json!({"point":[10, 1]})),
            (Space::Normalized, json!({"point":[2, 1]})),
            (Space::Norm1000, json!({"bounds":[0, 0, 1001, 1]})),
            (Space::Pixel, json!({"space":"normalized", "point":[1, 1]})),
            (
                Space::Pixel,
                json!({"space":"pixel","normalized":true,"point":[1,1]}),
            ),
            (
                Space::Norm1000,
                json!({"point":{"space":"pixel","x":1,"y":1}}),
            ),
        ] {
            assert!(matches!(
                parse(&reply, (10, 5), (19, 9), screen, Some(unit), unit),
                Err(ModelError::Protocol(_))
            ));
        }
    }

    #[test]
    fn parse_rejects_zero_raster_and_screen_dimensions_without_panicking() {
        let screen = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        assert!(matches!(
            parse(
                &json!({"x": 0, "y": 0, "space": "pixel"}),
                (0, 100),
                (100, 100),
                screen,
                None,
                Space::Norm1000,
            ),
            Err(ModelError::Protocol(_))
        ));
        assert!(matches!(
            parse(
                &json!({"x": 0.5, "y": 0.5, "bounds": [0.1, 0.1, 0.5, 0.5], "space": "normalized"}),
                (100, 100),
                (100, 100),
                Rect { width: 0, ..screen },
                None,
                Space::Norm1000,
            ),
            Err(ModelError::Protocol(_))
        ));
    }

    async fn answer(listener: &tokio::net::TcpListener, reply: Value) -> Value {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut request: Value = loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert_ne!(n, 0);
            req.extend_from_slice(&chunk[..n]);
            if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&req[..pos]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if req.len() >= pos + 4 + content_len {
                    break serde_json::from_slice(&req[pos + 4..]).unwrap();
                }
            }
        };
        let body = reply.to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        request["messages"][0]["content"].take()
    }

    fn fixture() -> (Observation, Ctx) {
        let bounds = Rect {
            x: -20,
            y: 10,
            width: 37,
            height: 17,
        };
        let obs = Observation {
            observation_id: 7,
            captured_at: tokio::time::Instant::now(),
            bounds,
            frame: Arc::new(RgbaImage::new(19, 9)),
            monitors: vec![],
            active_window: None,
            pointer: None,
        };
        let ctx = Ctx {
            budget: None,
            task_kind: Default::default(),
            command_origin: None,
            memory: Default::default(),
            session_id: "grounding".into(),
            generation_id: 1,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            cancellation_token: Default::default(),
        };

        (obs, ctx)
    }

    async fn ground(space: Option<&str>, reply: Value, projected: bool) -> (MotorEvent, String) {
        use crate::{
            config::{AppConfig, EnvFileStore},
            models::{MotorGoal, Target, routing},
        };
        use futures::{StreamExt, TryStreamExt, stream};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            answer(&listener, reply).await[0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        });
        let control = space
            .map(|s| format!("control.grounding_space = '{s}'"))
            .unwrap_or_default();
        let source = format!(
            r#"
            version = 1
            {control}
            routing.motor = "ground"
            [providers.ground]
            kind = "openai-grounding"
            model = "grounder"
            endpoint = "http://{addr}/ground"
            vision_max_edge = 10
        "#
        );
        let motor = if projected {
            let config = routing::RoutingConfig::from_toml_str(&source).unwrap();
            routing::build_models(&config).unwrap().motor
        } else {
            let app = AppConfig::from_toml_str(&source).unwrap();
            let dir = tempfile::tempdir().unwrap();
            routing::build_models_for_app(&app, &EnvFileStore::new(dir.path().join("env")))
                .unwrap()
                .motor
        };
        let (obs, ctx) = fixture();
        let goal = MotorGoal::Locate {
            query: Target::Query("Save".into()),
        };
        let event = motor
            .run(ctx, goal, stream::iter([obs]).boxed())
            .try_next()
            .await
            .unwrap()
            .unwrap();
        (event, server.await.unwrap())
    }

    #[tokio::test]
    async fn drag_uses_one_view_and_never_publishes_an_ambiguous_pair() {
        use crate::models::{MotorGoal, MotorStatus, ProfileConfig, Target, motor};
        use futures::{StreamExt, TryStreamExt, stream};

        for ambiguous in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let profile = ProfileConfig {
                adapter: "openai-grounding".into(),
                endpoint: Some(format!("http://{}", listener.local_addr().unwrap())),
                ..Default::default()
            };
            let motor = motor::build(&profile, None).unwrap();
            let server = async {
                let first = answer(&listener, json!({"point":[250,500]})).await;
                let reply = if ambiguous {
                    json!({"candidates":[{"label":"A","point":[500,500]},{"label":"B","point":[750,500]}]})
                } else {
                    json!({"point":[750,500]})
                };
                let second = answer(&listener, reply).await;
                assert_ne!(first[0], second[0]);
                assert_eq!(first[1], second[1]);
            };
            let (obs, ctx) = fixture();
            let query = |text| Target::Query(json!({"query":text, "roi":obs.bounds}).to_string());
            let goal = MotorGoal::Drag {
                from: query("start"),
                to: query("finish"),
            };
            let frames =
                stream::iter([obs]).chain(stream::poll_fn(|_| panic!("second observation")));
            let result = motor.run(ctx, goal, frames.boxed()).try_collect::<Vec<_>>();
            let ((), result) = tokio::time::timeout(Duration::from_secs(6), async {
                tokio::join!(server, result)
            })
            .await
            .unwrap();
            let events = result.unwrap();
            if ambiguous {
                assert_eq!(
                    events,
                    [MotorEvent::Finished {
                        status: MotorStatus::TargetNotFound
                    }]
                );
            } else {
                assert!(matches!(
                    events.as_slice(),
                    [
                        MotorEvent::Target {
                            observation_id: 7,
                            point: NormPoint { x: 0.25, .. },
                            ..
                        },
                        MotorEvent::Target {
                            observation_id: 7,
                            point: NormPoint { x: 0.75, .. },
                            ..
                        },
                        MotorEvent::Finished {
                            status: MotorStatus::Completed
                        }
                    ]
                ));
            }
        }
    }

    #[tokio::test]
    async fn projected_motor_uses_configured_grounding_space() {
        let (event, prompt) = ground(Some("normalized"), json!({"point":[1,1]}), true).await;
        assert!(prompt.contains(r#""space":"normalized""#));
        assert_eq!(
            event,
            MotorEvent::Target {
                observation_id: 7,
                point: NormPoint { x: 1.0, y: 1.0 },
                bounds: None,
            }
        );
    }

    #[tokio::test]
    async fn declared_units_apply_once_to_the_delivered_raster() {
        // A 37 x 17 source is captured at 19 x 9 and delivered as a 10 x 5 PNG.
        for (space, reply, expected) in [
            (
                "pixel",
                json!({"point":[1,1]}),
                NormPoint {
                    x: 1. / 9.,
                    y: 0.25,
                },
            ),
            (
                "normalized",
                json!({"x":0.5,"y":0.25}),
                NormPoint { x: 0.5, y: 0.25 },
            ),
            (
                "norm1000",
                json!({"x":500,"y":250}),
                NormPoint { x: 0.5, y: 0.25 },
            ),
        ] {
            let (event, prompt) = ground(Some(space), reply, false).await;
            assert_eq!(
                event,
                MotorEvent::Target {
                    observation_id: 7,
                    point: expected,
                    bounds: None
                }
            );
            assert!(prompt.contains(&format!(r#""space":"{space}""#)));
        }
    }

    #[tokio::test]
    async fn locate_candidates_inherits_top_level_coordinate_space() {
        let (event, _) = ground(
            None,
            json!({
                "coordinate_space": "norm1000",
                "candidates": [
                    {"label": "Save", "x": 500, "y": 800},
                    {"label": "Save as", "x": 250, "y": 100}
                ]
            }),
            false,
        )
        .await;
        match event {
            MotorEvent::Candidates {
                observation_id,
                candidates,
            } => {
                assert_eq!(observation_id, 7);
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].label, "Save");
                assert_eq!(candidates[0].point, NormPoint { x: 0.5, y: 0.8 });
            }
            other => panic!("expected candidates, got {other:?}"),
        }
    }

    #[test]
    fn prop_refine_region_bounds_ultrawide_right_edge() {
        for roi in [
            Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 1080,
            },
            Rect {
                x: -1920,
                y: 0,
                width: 3840,
                height: 1080,
            },
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ] {
            for px in [0.75, 0.82, 0.90, 0.96, 1.0] {
                for py in [0.05, 0.5, 0.95] {
                    let point = NormPoint { x: px, y: py };
                    let strip = refine_region(roi, point).unwrap();
                    let target_x = roi.x + (px * f64::from(roi.width - 1)).round() as i32;
                    let target_y = roi.y + (py * f64::from(roi.height - 1)).round() as i32;
                    assert!(strip.x >= roi.x, "strip.x left of roi");
                    assert!(strip.y >= roi.y, "strip.y above roi");
                    assert!(
                        strip.x + strip.width as i32 <= roi.x + roi.width as i32,
                        "strip right overflow"
                    );
                    assert!(
                        strip.y + strip.height as i32 <= roi.y + roi.height as i32,
                        "strip bottom overflow"
                    );
                    assert!(strip.width <= MAX_EDGE, "strip width exceeds MAX_EDGE");
                    assert!(
                        strip.contains(target_x, target_y),
                        "strip missing target ({target_x},{target_y}) in {strip:?}"
                    );
                    assert!(
                        target_x - strip.x >= 400,
                        "insufficient left label context: target_x={target_x} strip={strip:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn prop_deixis_grounding_parses_point_box_and_not_found_refusal() {
        let screen = Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        };
        let pt = parse(
            &json!({"x": 250, "y": 750}),
            (1000, 1000),
            (1000, 1000),
            screen,
            Some(Space::Norm1000),
            Space::Norm1000,
        )
        .unwrap()
        .expect("point should parse");
        assert!((pt.0.x - 0.25).abs() < 1e-6 && (pt.0.y - 0.75).abs() < 1e-6);

        let bx = parse(
            &json!({"box": [100, 200, 300, 600]}),
            (1000, 1000),
            (1000, 1000),
            screen,
            Some(Space::Norm1000),
            Space::Norm1000,
        )
        .unwrap()
        .expect("Deixis box should parse");
        assert!((bx.0.x - 0.20).abs() < 1e-3 && (bx.0.y - 0.40).abs() < 1e-3);
        assert!(bx.1.is_some());

        let refused = parse(
            &json!({"not_found": true}),
            (1000, 1000),
            (1000, 1000),
            screen,
            Some(Space::Norm1000),
            Space::Norm1000,
        )
        .unwrap();
        assert!(refused.is_none(), "not_found:true must return refusal");
    }
}
