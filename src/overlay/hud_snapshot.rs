//! Retained HUD surface snapshot for optional Windows operator recording compositing.
//! Never affects `WDA_EXCLUDEFROMCAPTURE` or AI/MCP observations.

use std::sync::{Arc, Mutex};

use tiny_skia::Pixmap;

use super::TileSnapshot;
use crate::{
    desktop::Rect,
    recording::{RecordingError, RecordingErrorCode},
};

/// What a monitor capture omits. Passive marks are already in WGC / CAPTUREBLT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exclusion {
    All,
    TrustedOnly,
    None,
    Mixed,
}

impl Exclusion {
    /// Probe real pixels only after all three protected HWNDs read back WDA.
    pub fn verify(affinity: [bool; 3], pixels_excluded: impl FnOnce() -> bool) -> Self {
        match affinity {
            [true, true, true] if pixels_excluded() => Self::All,
            [false, false, false] => Self::None,
            _ => Self::Mixed,
        }
    }
}

#[derive(Clone, Debug)]
pub struct HudSnapshot {
    pub workspace: Rect,
    pub pill: Option<(Rect, Pixmap)>,
    pub panel: Option<(Rect, Pixmap)>,
    pub canvas: Option<(Rect, Pixmap)>,
    pub(crate) tiles: Option<TileSnapshot>,
}

struct State {
    exclusion: Option<Exclusion>,
    snapshot: Option<Arc<HudSnapshot>>,
    recording: bool,
    clean_recording: bool,
    // WGC queues frames and may reuse the previous frame. An exposed layer
    // cannot be made safe retroactively by hiding it before the next read.
    exposed: bool,
}

static HUD: Mutex<State> = Mutex::new(State {
    exclusion: None,
    snapshot: None,
    recording: false,
    clean_recording: false,
    exposed: false,
});

#[cfg(test)]
static TEST_LOCK: Mutex<()> = Mutex::new(());

pub fn overlay_excluded() -> Option<bool> {
    HUD.lock().unwrap().exclusion.map(|e| e == Exclusion::All)
}

#[must_use]
pub struct RecordingGuard(());

pub fn clean_recording() -> bool {
    HUD.lock().unwrap().clean_recording
}

pub fn begin_recording(include_hud: bool) -> RecordingGuard {
    let mut hud = HUD.lock().unwrap();
    hud.recording = true;
    hud.clean_recording = !include_hud;
    hud.exposed = hud.exclusion.is_some_and(|e| e != Exclusion::All);
    RecordingGuard(())
}

impl Drop for RecordingGuard {
    fn drop(&mut self) {
        let mut hud = HUD.lock().unwrap();
        hud.recording = false;
        hud.clean_recording = false;
        hud.exposed = false;
        hud.snapshot = None;
    }
}

#[test]
fn only_an_active_clean_recording_excludes_passive_sharing() {
    let _lock = TEST_LOCK.lock().unwrap();
    assert!(!clean_recording());
    let guard = begin_recording(false);
    assert!(clean_recording());
    clear();
    assert!(clean_recording());
    drop(guard);
    assert!(!clean_recording());
    let _guard = begin_recording(true);
    assert!(!clean_recording());
}

pub fn current() -> Option<Arc<HudSnapshot>> {
    HUD.lock().unwrap().snapshot.clone()
}

// Read only the last *published* grid. A failed native upload must never
// become the baseline for a later partial update.
#[cfg(any(windows, test))]
pub(super) fn recording_tiles(
    workspace: Rect,
    layout_generation: u64,
    image: Option<&Pixmap>,
    damage: Option<&[Rect]>,
) -> Option<TileSnapshot> {
    use super::RECORDING_TILE_EDGE as EDGE;
    let previous = {
        let hud = HUD.lock().unwrap();
        if !hud.recording || hud.clean_recording {
            return None;
        }
        hud.snapshot.as_ref().and_then(|s| s.tiles.clone())
    };
    let previous = previous
        .filter(|grid| grid.workspace == workspace && grid.layout_generation == layout_generation);
    if matches!(damage, Some([])) && previous.is_some() {
        return previous;
    }
    let cols = (workspace.width as usize).div_ceil(EDGE);
    let rows = (workspace.height as usize).div_ceil(EDGE);
    let mut tiles = vec![None; cols * rows];
    if let Some(image) = image {
        // Damage includes both the erased and newly painted cue positions.
        // Read entire touched tiles once, even when several patches overlap.
        for (i, tile) in tiles.iter_mut().enumerate() {
            let x = i % cols * EDGE;
            let y = i / cols * EDGE;
            let bounds = Rect {
                x: x as i32,
                y: y as i32,
                width: EDGE as u32,
                height: EDGE as u32,
            };
            if let (Some(old), Some(patches)) = (&previous, damage)
                && !patches
                    .iter()
                    .any(|&r| super::layout::intersection(r, bounds).is_some())
            {
                *tile = old.tiles[i].clone();
            } else {
                *tile = copy_tile(image, x, y);
            }
        }
    }
    Some(TileSnapshot {
        workspace,
        layout_generation,
        tiles: tiles.into(),
    })
}

#[cfg(any(windows, test))]
fn copy_tile(image: &Pixmap, x: usize, y: usize) -> Option<super::RecordingTile> {
    use super::RECORDING_TILE_EDGE as EDGE;
    let stride = image.width() as usize;
    let width = (stride - x).min(EDGE) * 4;
    let height = (image.height() as usize - y).min(EDGE);
    let source = |row: usize| {
        let start = ((y + row) * stride + x) * 4;
        &image.data()[start..start + width]
    };
    // Most of the desktop is transparent. Allocate only for occupied tiles.
    let first = (0..height).find(|&row| source(row).iter().any(|&b| b != 0))?;
    let mut tile = Arc::new([0; EDGE * EDGE * 4]);
    let pixels = Arc::get_mut(&mut tile).unwrap();
    for row in first..height {
        let offset = row * EDGE * 4;
        pixels[offset..offset + width].copy_from_slice(source(row));
    }
    Some(tile)
}

#[test]
fn clean_recording_skips_tiles_but_latches_exposure_even_after_clear() {
    let _lock = TEST_LOCK.lock().unwrap();
    clear();
    let area = Rect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    let _guard = begin_recording(false);
    let pixels = Pixmap::new(1, 1).unwrap();
    let tiles = recording_tiles(area, 1, Some(&pixels), None);
    assert!(tiles.is_none());
    let layer = Some((area, &pixels));
    update_with_tiles(
        area,
        Exclusion::TrustedOnly,
        layer,
        None,
        true,
        layer,
        tiles,
    );
    assert!(current().is_none());
    clear();
    assert_eq!(
        for_recording(false).unwrap_err().code,
        RecordingErrorCode::CleanUnsupported
    );
}

#[test]
fn recording_keeps_one_immutable_tile_generation() {
    let _lock = TEST_LOCK.lock().unwrap();
    let area = Rect {
        x: -128,
        y: 0,
        width: 128,
        height: 128,
    };
    let _guard = begin_recording(true);
    let tile = Arc::new([0u8; 64 * 1024]);
    let publish = |layout_generation, pixels| {
        let tiles = TileSnapshot {
            workspace: area,
            layout_generation,
            tiles: Arc::from([pixels]),
        };
        update_with_tiles(area, Exclusion::All, None, None, true, None, Some(tiles));
        for_recording(true).unwrap().unwrap()
    };
    let first = publish(1, Some(tile.clone()));
    let second = publish(2, None);
    let old = first.tiles.as_ref().unwrap();
    assert_eq!(old.layout_generation, 1);
    assert!(Arc::ptr_eq(old.tiles[0].as_ref().unwrap(), &tile));
    assert!(second.tiles.as_ref().unwrap().tiles[0].is_none());
    clear();
}

#[test]
fn recording_tiles_match_the_canvas_across_damage_clear_and_layout_changes() {
    let _lock = TEST_LOCK.lock().unwrap();
    let area = Rect {
        x: -305,
        y: 28,
        width: 259,
        height: 129,
    };
    let mut pixels = Pixmap::new(area.width, area.height).unwrap();
    let dot = |x: usize, y: usize| (y * 259 + x) * 4;
    pixels.data_mut()[dot(127, 127)..][..8].copy_from_slice(&[5, 6, 0, 10, 0, 0, 255, 255]);
    pixels.data_mut()[dot(258, 128)..][..4].copy_from_slice(&[128, 0, 0, 128]);
    let check = |grid: &TileSnapshot, image: &Pixmap| {
        assert_eq!(grid.tiles.len(), 6);
        for y in 0..256 {
            for x in 0..384 {
                let tile = &grid.tiles[(y / 128) * 3 + x / 128];
                let offset = ((y % 128) * 128 + x % 128) * 4;
                let pixel = tile
                    .as_ref()
                    .map_or(&[0; 4][..], |t| &t[offset..offset + 4]);
                if x < 259 && y < 129 {
                    assert_eq!(pixel, &image.data()[dot(x, y)..][..4]);
                } else {
                    assert_eq!(pixel, [0; 4]);
                }
            }
        }
    };
    assert!(recording_tiles(area, 1, Some(&pixels), None).is_none());
    let _guard = begin_recording(true);
    // Recording can start with a Pill-only repaint of an already visible canvas.
    let first = recording_tiles(area, 1, Some(&pixels), Some(&[])).unwrap();
    check(&first, &pixels);
    update_with_tiles(
        area,
        Exclusion::All,
        None,
        None,
        true,
        None,
        Some(first.clone()),
    );
    let unchanged = recording_tiles(area, 1, Some(&pixels), Some(&[])).unwrap();
    assert!(Arc::ptr_eq(&first.tiles, &unchanged.tiles));
    let old = pixels.clone();
    pixels.data_mut()[dot(127, 127)..][..8].fill(0);
    pixels.data_mut()[dot(1, 128)..][..4].copy_from_slice(&[0, 32, 0, 32]);
    let damage = [
        Rect {
            x: 127,
            y: 127,
            width: 2,
            height: 1,
        },
        Rect {
            x: 1,
            y: 128,
            width: 1,
            height: 1,
        },
    ];
    let next = recording_tiles(area, 1, Some(&pixels), Some(&damage)).unwrap();
    check(&first, &old);
    check(&next, &pixels);
    assert!(next.tiles[0].is_none() && next.tiles[1].is_none());
    assert!(Arc::ptr_eq(
        first.tiles[5].as_ref().unwrap(),
        next.tiles[5].as_ref().unwrap()
    ));
    let shifted = Rect { x: 100, ..area };
    for (workspace, generation) in [(shifted, 1), (area, 2)] {
        let grid = recording_tiles(workspace, generation, Some(&pixels), Some(&[])).unwrap();
        assert_eq!(
            (grid.workspace, grid.layout_generation),
            (workspace, generation)
        );
        check(&grid, &pixels);
    }
    let empty = recording_tiles(area, 1, None, None).unwrap();
    assert!(empty.tiles.iter().all(Option::is_none));
    update_with_tiles(
        area,
        Exclusion::All,
        None,
        None,
        true,
        Some((area, &old)),
        Some(empty),
    );
    let cleared = current().unwrap();
    assert!(
        cleared.canvas.is_none()
            && cleared
                .tiles
                .as_ref()
                .unwrap()
                .tiles
                .iter()
                .all(Option::is_none)
    );
    clear();
}

/// Check at probe, start and after every source read, including a reused WGC frame.
pub fn for_recording(include_hud: bool) -> Result<Option<Arc<HudSnapshot>>, RecordingError> {
    let hud = HUD.lock().unwrap();
    match hud.exclusion {
        Some(Exclusion::Mixed) => Err(RecordingError::new(
            RecordingErrorCode::CleanUnsupported,
            "Windows cannot verify capture exclusion for every DeskDive window",
        )),
        Some(Exclusion::All | Exclusion::TrustedOnly) if include_hud => Ok(hud.snapshot.clone()),
        _ if !include_hud
            && (hud.exposed || hud.exclusion.is_some_and(|e| e != Exclusion::All)) =>
        {
            Err(RecordingError::new(
                RecordingErrorCode::CleanUnsupported,
                "Clean recording requires Windows capture exclusion and no shared annotations",
            ))
        }
        _ => Ok(None),
    }
}

pub fn update(
    workspace: Rect,
    exclusion: Exclusion,
    pill: Option<(Rect, &Pixmap)>,
    panel: Option<(Rect, &Pixmap)>,
    clear_panel: bool,
    canvas: Option<(Rect, &Pixmap)>,
) {
    update_with_tiles(workspace, exclusion, pill, panel, clear_panel, canvas, None);
}

pub(crate) fn update_with_tiles(
    workspace: Rect,
    exclusion: Exclusion,
    pill: Option<(Rect, &Pixmap)>,
    panel: Option<(Rect, &Pixmap)>,
    clear_panel: bool,
    canvas: Option<(Rect, &Pixmap)>,
    tiles: Option<TileSnapshot>,
) {
    let mut hud = HUD.lock().unwrap();
    hud.exclusion = Some(exclusion);
    if !hud.recording {
        return;
    }
    hud.exposed |= exclusion != Exclusion::All;
    // A clean stream never composites the HUD. Keep the exposure latch above
    // this return even when the next read reuses an earlier WGC frame.
    if hud.clean_recording {
        return;
    }
    if hud
        .snapshot
        .as_ref()
        .is_some_and(|s| s.workspace != workspace)
    {
        hud.snapshot = None;
    }
    let next = Arc::make_mut(hud.snapshot.get_or_insert_with(|| {
        Arc::new(HudSnapshot {
            workspace,
            pill: None,
            panel: None,
            canvas: None,
            tiles: None,
        })
    }));
    if let Some((bounds, image)) = pill {
        next.pill = Some((bounds, image.clone()));
    }
    if clear_panel {
        next.panel = None;
    } else if let Some((bounds, image)) = panel {
        next.panel = Some((bounds, image.clone()));
    }
    if let Some(snapshot) = tiles.filter(|s| s.workspace == workspace) {
        next.tiles = Some(snapshot);
        next.canvas = None;
    } else if let Some((bounds, image)) = canvas {
        next.tiles = None;
        next.canvas = Some((bounds, image.clone()));
    }
}

pub fn clear() {
    let mut hud = HUD.lock().unwrap();
    hud.exclusion = None;
    hud.snapshot = None;
}

// tiny-skia stores premultiplied RGBA. Bounds are absolute virtual-desktop
// pixels, so clip each surface before translating into the selected monitor.
pub fn composite(frame: &mut [u8], area: Rect, hud: &HudSnapshot) {
    for (bounds, image) in [&hud.canvas, &hud.pill, &hud.panel].into_iter().flatten() {
        let dx = i64::from(bounds.x) - i64::from(area.x);
        let dy = i64::from(bounds.y) - i64::from(area.y);
        let left = dx.max(0);
        let right = (dx + i64::from(image.width())).min(i64::from(area.width));
        if right <= left {
            continue;
        }
        let bottom = (dy + i64::from(image.height())).min(i64::from(area.height));
        let n = (right - left) as usize * 4;
        for y in dy.max(0)..bottom {
            let src = ((y - dy) * i64::from(image.width()) + left - dx) as usize * 4;
            let dst = (y * i64::from(area.width) + left) as usize * 4;
            let row = image.data()[src..src + n].as_chunks::<4>().0;
            for (out, &[r, g, b, a]) in frame[dst..dst + n]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(row)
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
