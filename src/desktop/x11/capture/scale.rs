//! XRender scaling of an already verified capture drawable.

use x11rb::protocol::{
    render::{self, ConnectionExt as _, PictOp, Pictformat, PictureWrapper, Transform},
    xproto::{PixmapWrapper, SubwindowMode},
};

use super::*;

impl Readback {
    pub(super) fn read_drawable(
        &mut self,
        conn: &RustConnection,
        drawable: Drawable,
        bounds: Rect,
        output: (u32, u32),
    ) -> XResult<RgbaImage> {
        if output == (bounds.width, bounds.height) {
            return self.read_pixels(conn, drawable, bounds);
        }
        if let Some(format) = self.render_format {
            match self.scaled(conn, drawable, bounds, output, format) {
                Ok(frame) => return Ok(frame),
                Err(error) => tracing::debug!(%error, "XRender scale unavailable"),
            }
        }
        // A named pixmap is valid only within this capture's stack checks.
        // Never substitute the root, even when the scaled readback failed.
        let frame = self.read_pixels(conn, drawable, bounds)?;
        Ok(image::imageops::resize(
            &frame,
            output.0,
            output.1,
            image::imageops::FilterType::Triangle,
        ))
    }

    fn scaled(
        &mut self,
        conn: &RustConnection,
        drawable: Drawable,
        bounds: Rect,
        (width, height): (u32, u32),
        format: Pictformat,
    ) -> XResult<RgbaImage> {
        // Render can pad out-of-range reads that GetImage would reject.
        let geometry = conn.get_geometry(drawable)?.reply()?;
        if geometry.depth != self.format.depth
            || bounds.x < 0
            || bounds.y < 0
            || bounds.x as u64 + u64::from(bounds.width) > u64::from(geometry.width)
            || bounds.y as u64 + u64::from(bounds.height) > u64::from(geometry.height)
        {
            return Err("XRender source geometry".into());
        }
        // PAD clamps to the drawable, so isolate a crop before filtering.
        let (bw, bh) = (bounds.width.try_into()?, bounds.height.try_into()?);
        let mut attrs = render::CreatePictureAux::new().repeat(render::Repeat::PAD);
        let bounded = if (bounds.x, bounds.y, bw, bh) == (0, 0, geometry.width, geometry.height) {
            attrs = attrs.subwindowmode(SubwindowMode::INCLUDE_INFERIORS);
            None
        } else {
            let (pixmap, alloc) = PixmapWrapper::create_pixmap_and_get_cookie(
                conn,
                geometry.depth,
                drawable,
                bw,
                bh,
            )?;
            let (gc, create) = xproto::GcontextWrapper::create_gc_and_get_cookie(
                conn,
                drawable,
                &xproto::CreateGCAux::new()
                    .graphics_exposures(0)
                    .subwindow_mode(SubwindowMode::INCLUDE_INFERIORS),
            )?;
            let copy = conn.copy_area(
                drawable,
                pixmap.pixmap(),
                gc.gcontext(),
                bounds.x.try_into()?,
                bounds.y.try_into()?,
                0,
                0,
                bw,
                bh,
            )?;
            for request in [alloc, create, copy] {
                request.check()?;
            }
            Some(pixmap)
        };
        let ratio = |n: u32, d: u32| {
            i32::try_from(((u64::from(n) << 16) + u64::from(d / 2)) / u64::from(d))
        };
        let transform = Transform {
            matrix11: ratio(bounds.width, width)?,
            matrix22: ratio(bounds.height, height)?,
            matrix33: 1 << 16,
            ..Default::default()
        };
        let (w, h) = (width.try_into()?, height.try_into()?);
        let (pixmap, alloc) =
            PixmapWrapper::create_pixmap_and_get_cookie(conn, geometry.depth, drawable, w, h)?;
        let (source, src) = PictureWrapper::create_picture_and_get_cookie(
            conn,
            bounded.as_ref().map_or(drawable, PixmapWrapper::pixmap),
            format,
            &attrs,
        )?;
        let (target, dst) = PictureWrapper::create_picture_and_get_cookie(
            conn,
            pixmap.pixmap(),
            format,
            &render::CreatePictureAux::new(),
        )?;
        let matrix = conn.render_set_picture_transform(source.picture(), transform)?;
        let filter = conn.render_set_picture_filter(source.picture(), b"bilinear", &[])?;
        let paint = conn.render_composite(
            PictOp::SRC,
            source.picture(),
            x11rb::NONE,
            target.picture(),
            0,
            0,
            0,
            0,
            0,
            0,
            w,
            h,
        )?;
        for request in [alloc, src, dst, matrix, filter, paint] {
            request.check()?;
        }
        self.read_pixels(
            conn,
            pixmap.pixmap(),
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(
        conn: &RustConnection,
        id: Drawable,
        (x, y, width, height): (i16, i16, u16, u16),
        color: u32,
    ) -> XResult<()> {
        let (gc, create) = xproto::GcontextWrapper::create_gc_and_get_cookie(
            conn,
            id,
            &xproto::CreateGCAux::new().foreground(color),
        )?;
        create.check()?;
        conn.poly_fill_rectangle(
            id,
            gc.gcontext(),
            &[xproto::Rectangle {
                x,
                y,
                width,
                height,
            }],
        )?
        .check()?;
        Ok(())
    }

    #[test]
    fn xrender_bilinear_crop_excludes_bright_right_and_bottom_neighbors() -> XResult<()> {
        if session::x11_display().is_none() {
            return Ok(());
        }
        let (conn, screen) = session::connect_x11()?;
        let conn = Arc::new(conn);
        let root = &conn.setup().roots[screen];
        let mut readback = Capture::new(&conn, screen)?.readback;
        let Some(format) = readback.render_format else {
            return Ok(());
        };
        // Rounding 3951/3950 to 16.16 moves the last sample past the last
        // pixel center. Exercise both axes without allocating a large square.
        for (w, h) in [(3951, 9), (9, 3951)] {
            let (pixmap, alloc) = PixmapWrapper::create_pixmap_and_get_cookie(
                &*conn,
                root.root_depth,
                root.root,
                w + 2,
                h + 2,
            )?;
            alloc.check()?;
            let id = pixmap.pixmap();
            fill(&conn, id, (0, 0, w + 2, h + 2), 0xffffff)?;
            fill(&conn, id, (1, 1, w, h), 0)?;
            let crop = Rect {
                x: 1,
                y: 1,
                width: w.into(),
                height: h.into(),
            };
            let size = (crop.width - 1, crop.height - 1);
            let scaled = readback.scaled(&conn, id, crop, size, format)?;
            assert_eq!(scaled.dimensions(), size);
            for (x, y, pixel) in scaled.enumerate_pixels() {
                assert_eq!(pixel.0, [0, 0, 0, 255], "at {x},{y}");
            }
        }
        Ok(())
    }

    #[test]
    fn xrender_cropped_pixmap_matches_unscaled_reference() -> XResult<()> {
        if session::x11_display().is_none() {
            return Ok(());
        }
        let (conn, screen) = session::connect_x11()?;
        let conn = Arc::new(conn);
        let root = &conn.setup().roots[screen];
        let mut readback = Capture::new(&conn, screen)?.readback;
        let Some(format) = readback.render_format else {
            return Ok(());
        };
        let shm = readback.segment.is_some();
        let (pixmap, alloc) = PixmapWrapper::create_pixmap_and_get_cookie(
            &*conn,
            root.root_depth,
            root.root,
            80,
            52,
        )?;
        alloc.check()?;
        let id = pixmap.pixmap();
        fill(&conn, id, (0, 0, 80, 52), 0xff0000)?;
        fill(&conn, id, (12, 10, 32, 16), 0x00ff00)?;
        fill(&conn, id, (44, 26, 32, 16), 0x0000ff)?;
        let crop = Rect {
            x: 12,
            y: 10,
            width: 64,
            height: 32,
        };
        let reference = readback.read_pixels(&conn, id, crop)?;
        // Exercise Render directly: the CPU retry must not mask a broken transform.
        let scaled = readback.scaled(&conn, id, crop, (32, 16), format)?;
        assert_eq!(scaled.dimensions(), (32, 16));
        for (x, y, pixel) in scaled.enumerate_pixels() {
            assert_eq!(pixel, reference.get_pixel(2 * x, 2 * y), "at {x},{y}");
        }
        assert_eq!(readback.segment.is_some(), shm);
        // Force a Render error and a SHM failure. The fallback must keep using
        // this private pixmap and leave the prior owned frame intact.
        readback.render_format = Some(x11rb::NONE);
        if let Some(seg) = &readback.segment {
            conn.shm_detach(seg.attachment.seg())?.check()?;
        }
        let fallback = readback.read_drawable(&conn, id, crop, (32, 16))?;
        assert_eq!(
            fallback,
            image::imageops::resize(&reference, 32, 16, image::imageops::FilterType::Triangle)
        );
        assert!(readback.segment.is_none());
        assert_eq!(scaled.get_pixel(0, 0).0, [0, 255, 0, 255]);
        Ok(())
    }
}
