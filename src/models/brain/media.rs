use std::{borrow::Cow, io, sync::Arc};

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageError, RgbaImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::Value;

use crate::{
    control::ResultMsg,
    desktop::NormPoint,
    models::{BrainVisual, ModelError, exchange::draw_pointing},
};

/// HTTP Brain image settings. Aggregate and Realtime set their own limits.
#[derive(Clone, Debug)]
pub struct Vision {
    pub vision_max_edge: u32,
    pub image_detail: String,
}

impl Default for Vision {
    fn default() -> Self {
        Self {
            vision_max_edge: 1280,
            image_detail: "auto".into(),
        }
    }
}

impl From<&crate::config::ProviderConfig> for Vision {
    fn from(provider: &crate::config::ProviderConfig) -> Self {
        let defaults = Self::default();
        Self {
            vision_max_edge: provider.vision_max_edge.unwrap_or(defaults.vision_max_edge),
            image_detail: provider
                .vision_detail
                .clone()
                .unwrap_or(defaults.image_detail),
        }
    }
}

impl Vision {
    pub(in crate::models) fn validate(self) -> Result<Self, ModelError> {
        if self.vision_max_edge == 0
            || !matches!(
                self.image_detail.as_str(),
                "auto" | "high" | "low" | "original"
            )
        {
            return Err(ModelError::Config(
                "Invalid brain viewport size or image detail".into(),
            ));
        }
        Ok(self)
    }
}

/// Encode off the async executor, preserving aspect ratio without upscaling.
pub async fn jpeg(frame: Arc<RgbaImage>, limit: u32) -> Result<String, ModelError> {
    encode(frame, (limit, limit), usize::MAX, None, false)
        .await
        .map(|(data, _)| data)
}

/// Snap a dimension >= 64 to the nearest multiple of 32 for ViT patch merging.
pub(in crate::models) fn snap_vit_32(dim: u32) -> u32 {
    if dim < 64 {
        return dim.max(32);
    }
    ((dim + 16) / 32) * 32
}

/// Choose a 32px-aligned native-resolution crop inside `bounds` centered near
/// `point` (`1024×384` for top/bottom chrome, `1280×384` biased 72%-left for
/// right-edge rows, else `768×512`).
pub(crate) fn focus_crop_rect(
    bounds: crate::desktop::Rect,
    point: NormPoint,
) -> crate::desktop::Rect {
    let (target_w, target_h, x_bias_pct) = if point.y < 0.14 || point.y > 0.86 {
        (snap_vit_32(1024), snap_vit_32(384), 50u32)
    } else if point.x >= 0.75 {
        (snap_vit_32(1280), snap_vit_32(384), 72u32)
    } else {
        (snap_vit_32(768), snap_vit_32(512), 50u32)
    };
    let width = target_w.min(bounds.width).max(1);
    let height = target_h.min(bounds.height).max(1);
    let px = (point.x.clamp(0.0, 1.0) * f64::from(bounds.width.saturating_sub(1))).round() as u32;
    let py = (point.y.clamp(0.0, 1.0) * f64::from(bounds.height.saturating_sub(1))).round() as u32;
    let left = px
        .saturating_sub((width * x_bias_pct) / 100)
        .min(bounds.width - width);
    let top = py.saturating_sub(height / 2).min(bounds.height - height);
    crate::desktop::Rect {
        x: bounds.x.saturating_add_unsigned(left),
        y: bounds.y.saturating_add_unsigned(top),
        width,
        height,
    }
}

/// Crop `roi` (in desktop coordinates matching `bounds`) from `frame` and
/// encode it as a base64 JPEG up to `edge` without upscaling.
pub(in crate::models) async fn crop_jpeg(
    frame: Arc<RgbaImage>,
    bounds: crate::desktop::Rect,
    roi: crate::desktop::Rect,
    edge: u32,
) -> Result<String, ModelError> {
    if bounds.width == 0 || bounds.height == 0 || roi.width == 0 || roi.height == 0 {
        return Err(ModelError::Protocol("Invalid zoom region".into()));
    }
    let rx = roi
        .x
        .checked_sub(bounds.x)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| ModelError::Protocol("Zoom region out of bounds".into()))?;
    let ry = roi
        .y
        .checked_sub(bounds.y)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| ModelError::Protocol("Zoom region out of bounds".into()))?;
    let scale_x = f64::from(frame.width()) / f64::from(bounds.width);
    let scale_y = f64::from(frame.height()) / f64::from(bounds.height);
    let fx = ((f64::from(rx) * scale_x).floor() as u32).min(frame.width().saturating_sub(1));
    let fy = ((f64::from(ry) * scale_y).floor() as u32).min(frame.height().saturating_sub(1));
    let fw = ((f64::from(roi.width) * scale_x).ceil() as u32)
        .max(1)
        .min(frame.width().saturating_sub(fx));
    let fh = ((f64::from(roi.height) * scale_y).ceil() as u32)
        .max(1)
        .min(frame.height().saturating_sub(fy));
    let cropped = tokio::task::spawn_blocking(move || {
        Arc::new(image::imageops::crop_imm(frame.as_ref(), fx, fy, fw, fh).to_image())
    })
    .await
    .map_err(|_| ModelError::Unavailable("Image cropper".into()))?;
    encode(cropped, (edge, edge), usize::MAX, None, false)
        .await
        .map(|(data, _)| data)
}

// Each three JPEG bytes occupy four bytes of padded Base64.
pub(in crate::models) const REALTIME_BASE64_LIMIT: usize = 256 * 1024;
const REALTIME_JPEG_LIMIT: usize = REALTIME_BASE64_LIMIT / 4 * 3;

impl BrainVisual<'_> {
    // Only encoded pixels leave this boundary. Source bounds, coordinates and
    // identity still describe the original capture, including on a cold route.
    pub(in crate::models) async fn http_jpeg(
        &self,
        edge: u32,
        point: Option<NormPoint>,
    ) -> Result<String, ModelError> {
        encode(
            self.source.frame.clone(),
            (edge, edge),
            usize::MAX,
            point,
            false,
        )
        .await
        .map(|(data, _)| data)
    }

    pub(in crate::models) async fn realtime_jpeg(
        &self,
        limit: Option<(u32, u32)>,
        point: Option<NormPoint>,
    ) -> Result<String, ModelError> {
        let frame = &self.source.frame;
        encode(
            frame.clone(),
            limit.unwrap_or_else(|| frame.dimensions()),
            REALTIME_JPEG_LIMIT,
            point,
            false,
        )
        .await
        .map(|(data, _)| data)
    }

    pub(in crate::models) async fn realtime_screen(
        &self,
        limit: Option<(u32, u32)>,
        evidence: bool,
    ) -> Result<(String, bool), ModelError> {
        let frame = &self.source.frame;
        encode(
            frame.clone(),
            limit.unwrap_or_else(|| frame.dimensions()),
            REALTIME_JPEG_LIMIT,
            None,
            evidence,
        )
        .await
    }
}

/// Shrink only the optional upload. Cap against the source first so that a
/// small desktop also benefits when the negotiated bounds are much larger.
pub(in crate::models) fn optional_limit(
    source: (u32, u32),
    limit: Option<(u32, u32)>,
    pressure: u8,
) -> Option<(u32, u32)> {
    if pressure == 0 {
        return limit;
    }
    let (w, h) = limit.unwrap_or(source);
    Some((
        (w.min(source.0) >> pressure).max(1),
        (h.min(source.1) >> pressure).max(1),
    ))
}

pub(in crate::models) fn fit_dimensions(
    width: u32,
    height: u32,
    (limit_w, limit_h): (u32, u32),
) -> Result<(u32, u32), ModelError> {
    if width == 0 || height == 0 {
        return Err(ModelError::Protocol("Empty screen capture".into()));
    }
    if limit_w == 0 || limit_h == 0 {
        return Err(ModelError::Config("Image limits must be positive".into()));
    }
    let ratio = 1.0_f64
        .min(f64::from(limit_w) / f64::from(width))
        .min(f64::from(limit_h) / f64::from(height));
    let new_w = ((f64::from(width) * ratio).round() as u32).max(1);
    let new_h = ((f64::from(height) * ratio).round() as u32).max(1);
    Ok((new_w, new_h))
}

struct JpegBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for JpegBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(self.limit - self.bytes.len());
        if len == 0 && !buf.is_empty() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(&buf[..len]);
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn encode(
    frame: Arc<RgbaImage>,
    limit: (u32, u32),
    max_bytes: usize,
    point: Option<NormPoint>,
    evidence: bool,
) -> Result<(String, bool), ModelError> {
    let (new_w, new_h) = fit_dimensions(frame.width(), frame.height(), limit)?;
    tokio::task::spawn_blocking(move || {
        let mut pixels = if frame.dimensions() != (new_w, new_h) {
            Cow::Owned(image::imageops::resize(
                frame.as_ref(),
                new_w,
                new_h,
                FilterType::Triangle,
            ))
        } else {
            Cow::Borrowed(frame.as_ref())
        };
        // A normalized cue belongs to the delivered raster. Never decorate
        // the shared capture or clone it at full resolution before shrinking.
        if let Some(point) = point {
            draw_pointing(pixels.to_mut(), point)?;
        }
        let mut output = JpegBuffer {
            bytes: Vec::with_capacity(if max_bytes == usize::MAX {
                64 * 1024
            } else {
                max_bytes
            }),
            limit: max_bytes,
        };
        loop {
            output.bytes.clear();
            match JpegEncoder::new_with_quality(&mut output, 85).encode_image(pixels.as_ref()) {
                Ok(()) => {
                    return Ok((
                        STANDARD.encode(&output.bytes),
                        pixels.dimensions() != (new_w, new_h),
                    ));
                }
                Err(ImageError::IoError(error)) if error.kind() == io::ErrorKind::FileTooLarge => {}
                Err(_) => return Err(ModelError::Protocol("Cannot encode screen capture".into())),
            }
            if evidence {
                return Err(ModelError::Unavailable(
                    "Clean frame exceeds the realtime image limit".into(),
                ));
            }
            pixels = Cow::Owned(image::imageops::resize(
                pixels.as_ref(),
                (pixels.width() * 3 / 4).max(1),
                (pixels.height() * 3 / 4).max(1),
                FilterType::Triangle,
            ));
        }
    })
    .await
    .map_err(|_| ModelError::Unavailable("Image encoder".into()))?
}

pub fn tool_result(result: ResultMsg) -> Value {
    result.wire_payload()
}

pub(in crate::models) fn pcm(encoded: &str) -> Result<crate::models::Pcm, ModelError> {
    use super::transport::invalid_response;
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid_response())?;
    if !bytes.len().is_multiple_of(2) {
        return Err(invalid_response());
    }
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;

    #[tokio::test]
    async fn brain_visual_keeps_the_source_and_explicit_coordinates_native() {
        use crate::desktop::{MonitorInfo, Observation, Rect};
        use crate::models::BrainInput;
        let bounds = Rect {
            x: -1920,
            y: -40,
            width: 1920,
            height: 1080,
        };
        let source = Observation {
            observation_id: 17,
            captured_at: tokio::time::Instant::now(),
            bounds,
            frame: Arc::new(RgbaImage::new(320, 180)),
            monitors: vec![MonitorInfo {
                id: "left".into(),
                bounds,
                scale_factor: 1.5,
                primary: false,
                work_area: None,
            }],
            active_window: None,
            pointer: None,
        };
        let visual = BrainVisual {
            source: &source,
            scene_revision: 8,
        };
        let point = NormPoint { x: 1.0, y: 1.0 };
        let decode = |data| {
            image::load_from_memory(&STANDARD.decode(data).unwrap())
                .unwrap()
                .into_rgb8()
        };
        let clean = decode(visual.http_jpeg(160, None).await.unwrap());
        let marked = decode(
            visual
                .realtime_jpeg(Some((200, 90)), Some(point))
                .await
                .unwrap(),
        );
        assert_eq!(clean.dimensions(), (160, 90));
        assert_eq!(marked.dimensions(), clean.dimensions());
        assert_ne!(marked.get_pixel(159, 89), clean.get_pixel(159, 89));
        assert_eq!(
            decode(visual.realtime_jpeg(None, None).await.unwrap()).dimensions(),
            (320, 180)
        );
        let BrainInput::Observation {
            observation,
            scene_revision,
        } = visual.observation()
        else {
            unreachable!()
        };
        assert_eq!((observation.observation_id, scene_revision), (17, 8));
        assert_eq!(observation.captured_at, source.captured_at);
        assert_eq!(observation.bounds, bounds);
        assert_eq!(observation.monitors, source.monitors);
        assert_eq!(point.to_pixel(observation.bounds).unwrap(), (-1, 1039));
        assert!(Arc::ptr_eq(&observation.frame, &source.frame));
        assert_eq!(source.frame.dimensions(), (320, 180));
        assert!(source.frame.as_raw().iter().all(|&v| v == 0));
    }

    #[test]
    fn realtime_writer_stops_at_the_first_byte_over_the_base64_limit() {
        use std::io::Write;
        for size in [196_607, 196_608, 196_609] {
            let mut output = JpegBuffer {
                bytes: Vec::new(),
                limit: REALTIME_JPEG_LIMIT,
            };
            let bytes = vec![0; size];
            let result = output.write_all(&bytes);
            assert_eq!(result.is_ok(), STANDARD.encode(&bytes).len() <= 262_144);
            assert_eq!(output.bytes.len(), size.min(196_608));
            if size == 196_609 {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::FileTooLarge);
            }
        }
    }

    #[tokio::test]
    async fn oversized_realtime_jpeg_retries_at_three_quarters_with_identical_rgb_bytes() {
        let frame = Arc::new(RgbaImage::from_fn(512, 512, |x, y| {
            let pixel = (y * 512 + x).wrapping_mul(0x9e37_79b9).to_be_bytes();
            image::Rgba(pixel)
        }));
        let mut rgb = DynamicImage::ImageRgba8((*frame).clone()).into_rgb8();
        let mut reference = Vec::new();
        JpegEncoder::new_with_quality(&mut reference, 85)
            .encode_image(&rgb)
            .unwrap();
        assert!(reference.len() > REALTIME_JPEG_LIMIT);
        rgb = image::imageops::resize(&rgb, 384, 384, FilterType::Triangle);
        reference.clear();
        JpegEncoder::new_with_quality(&mut reference, 85)
            .encode_image(&rgb)
            .unwrap();
        assert!(reference.len() <= REALTIME_JPEG_LIMIT);
        assert!(matches!(
            encode(frame.clone(), (512, 512), REALTIME_JPEG_LIMIT, None, true).await,
            Err(ModelError::Unavailable(_))
        ));
        let (actual, reduced) = encode(frame, (512, 512), REALTIME_JPEG_LIMIT, None, false)
            .await
            .unwrap();
        assert!(reduced);
        assert!(STANDARD.decode(actual).unwrap() == reference);
    }

    #[tokio::test]
    async fn jpeg_encoding_matches_dynamic_image_reference_for_shared_frames() {
        for ((w, h), limit) in [
            ((1920, 1080), 1024),
            ((1080, 1920), 1024),
            ((1366, 768), 1024),
            ((640, 480), 1024),
            ((1, 500), 100),
        ] {
            let raw = RgbaImage::from_fn(w, h, |x, y| {
                image::Rgba([
                    ((x.wrapping_mul(17) ^ y.wrapping_mul(31)) & 0xff) as u8,
                    ((x.wrapping_add(y).wrapping_mul(13)) & 0xff) as u8,
                    ((y.wrapping_mul(7)) & 0xff) as u8,
                    (x ^ y) as u8,
                ])
            });
            let shared = Arc::new(raw);
            let _keep_shared = Arc::clone(&shared);

            let actual = jpeg(Arc::clone(&shared), limit).await.unwrap();

            let dyn_img = DynamicImage::ImageRgba8(Arc::unwrap_or_clone(shared));
            let dyn_img = if dyn_img.width().max(dyn_img.height()) > limit {
                dyn_img.resize(limit, limit, FilterType::Triangle)
            } else {
                dyn_img
            };
            let rgb = dyn_img.into_rgb8();
            let mut ref_bytes = Vec::new();
            JpegEncoder::new_with_quality(&mut ref_bytes, 85)
                .encode_image(&rgb)
                .unwrap();
            let expected = STANDARD.encode(ref_bytes);

            assert_eq!(actual, expected, "JPEG mismatch for {w}x{h} limit={limit}");
        }
    }

    #[test]
    fn focus_crop_rect_aligns_and_stays_inside_ultrawide_bounds() {
        use crate::desktop::Rect;
        assert_eq!(snap_vit_32(32), 32);
        assert_eq!(snap_vit_32(768), 768);
        assert_eq!(snap_vit_32(770), 768);
        assert_eq!(snap_vit_32(790), 800);
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 1080,
        };
        let top = focus_crop_rect(bounds, NormPoint { x: 0.5, y: 0.05 });
        assert_eq!((top.width, top.height), (1024, 384));
        let right = focus_crop_rect(bounds, NormPoint { x: 0.92, y: 0.5 });
        assert_eq!((right.width, right.height), (1280, 384));
        assert!(right.x + right.width as i32 <= 3840);
        let tx = (0.92 * 3839.0_f64).round() as i32;
        assert!(tx - right.x >= 700, "right-edge crop should keep left labels");
        let mid = focus_crop_rect(bounds, NormPoint { x: 0.5, y: 0.5 });
        assert_eq!((mid.width, mid.height), (768, 512));
    }
}
