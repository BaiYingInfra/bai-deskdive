//! Win32 pixel transfers. Dimensions and pitches here are physical pixels
//! and bytes respectively, independent of the calling thread's DPI.

use super::{RECORDING_TILE_EDGE as EDGE, RecordingTile, Rect};

/// A missing upload with empty damage is an incremental chrome-only update.
/// A complete repaint with no canvas withdraws the previous surface.
pub(crate) fn clear_canvas(
    damage: Option<&[Rect]>,
    previous: Option<Rect>,
    workspace: Rect,
) -> bool {
    previous.is_some_and(|old| old != workspace || damage.is_none_or(|rects| !rects.is_empty()))
}

/// Copy the visible rows of an exact-size staging texture. Never expose
/// possibly uninitialized pitch padding as a byte slice.
pub(crate) fn copy_rows<'a>(
    dst: &mut [u8],
    pitch: usize,
    size: (u32, u32),
    mut row: impl FnMut(std::ops::Range<usize>) -> Option<&'a [u8]>,
) -> bool {
    let width = size.0 as usize * 4;
    let height = size.1 as usize;
    if width == 0
        || height == 0
        || pitch < width
        || width.checked_mul(height) != Some(dst.len())
        || pitch
            .checked_mul(height)
            .is_none_or(|n| n > isize::MAX as usize)
    {
        return false;
    }
    for (i, out) in dst.chunks_exact_mut(width).enumerate() {
        let offset = i * pitch;
        let Some(input) = row(offset..offset + width) else {
            return false;
        };
        out.copy_from_slice(input);
    }
    true
}

/// The packet was just seeded from the clean desktop. A missing tile thus
/// clears old damage, including when WGC reuses a frame. Composite only the
/// current grid, in workspace coordinates, below the pill and panel.
pub(crate) fn composite_tiles(
    frame: &mut [u8],
    area: Rect,
    workspace: Rect,
    tiles: &[Option<RecordingTile>],
) {
    let columns = (workspace.width as usize).div_ceil(EDGE);
    let rows = (workspace.height as usize).div_ceil(EDGE);
    if tiles.len() != columns * rows {
        return;
    }
    let dx = i64::from(workspace.x) - i64::from(area.x);
    let dy = i64::from(workspace.y) - i64::from(area.y);
    for (index, tile) in tiles.iter().enumerate() {
        let Some(tile) = tile else { continue };
        let x = (index % columns * EDGE) as i64;
        let y = (index / columns * EDGE) as i64;
        let left = x.max(-dx);
        let top = y.max(-dy);
        let right = (x + EDGE as i64)
            .min(i64::from(workspace.width))
            .min(i64::from(area.width) - dx);
        let bottom = (y + EDGE as i64)
            .min(i64::from(workspace.height))
            .min(i64::from(area.height) - dy);
        if left >= right || top >= bottom {
            continue;
        }
        let len = (right - left) as usize * 4;
        for row in top..bottom {
            let src = ((row - y) as usize * EDGE + (left - x) as usize) * 4;
            let dst = ((row + dy) * i64::from(area.width) + left + dx) as usize * 4;
            for (out, &[r, g, b, a]) in frame[dst..dst + len]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(tile[src..src + len].as_chunks::<4>().0)
            {
                if a == 0 {
                    continue;
                }
                let inv = u16::from(255 - a);
                for (channel, color) in out.iter_mut().zip([b, g, r]) {
                    *channel = color + ((u16::from(*channel) * inv + 127) / 255) as u8;
                }
                out[3] = 255;
            }
        }
    }
}
