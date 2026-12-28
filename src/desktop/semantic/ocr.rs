//! Vision receives only the JPEG selected for a single clean image reply.
//! Coordinates are half-open pixels in that delivered raster, top left first.
//! There is no OCR cache, node identity, focus evidence or action conversion.
use crate::{
    desktop::{
        EntryEvidence, EntrySource, EntryState, ObservationViewport, Rect, SemanticSnapshot,
        WindowIdentity,
    },
    host::{ClientId, HostCapabilities, HostObservation, ObservationAccess},
    surface::SurfaceKind,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::Instant;

pub(crate) const BUDGET: Duration = Duration::from_millis(300);
const MAX_ROWS: usize = 60;
const MAX_REPLY: usize = 64 * 1024;
const MAX_JPEG: usize = 32 * 1024 * 1024;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Ocr,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    text: String,
    bounds: Rect,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ocr {
    source: Source,
    rows: Vec<Row>,
    truncated: bool,
}

impl std::fmt::Debug for Ocr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ocr")
            .field("rows", &self.rows.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

fn intersects(a: Rect, b: Rect) -> bool {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    a.contains(x, y) && b.contains(x, y)
}

/// Constructed from the Owner's authorized read and the viewport it issued
/// to this client. Never infer a recipient from a retained raster.
pub(crate) struct Image<'a> {
    pub client: ClientId,
    pub instance_id: uuid::Uuid,
    pub access: &'a ObservationAccess,
    pub viewport: &'a ObservationViewport,
    pub frame: &'a HostObservation,
    pub roi: Rect,
    pub crop: Rect,
    pub captured_at: Instant,
}

impl Image<'_> {
    pub(crate) fn matches(&self, caps: &HostCapabilities, current: &ObservationAccess) -> bool {
        self.access == current
            && !self.access.session_id.trim().is_empty()
            && !self.instance_id.is_nil()
            && caps.instance_id == self.instance_id
            && caps.operations.visibility_revision == Some(current.visibility_revision)
            && self.access.binding.kind == SurfaceKind::Native
            && self.access.excluded_apps.is_empty()
            && caps.operations.observe
            && caps.client_scope == self.client
            && caps.surface.kind == SurfaceKind::Native
            && caps.surface.binding_generation == self.access.binding.reference.binding_generation
            && self.viewport.source.surface_id == self.access.binding.reference.surface_id
            && self.viewport.topology_revision == self.access.topology_revision
            && self.viewport.source.observation_id.get() == self.frame.observation_id
            && self.viewport.source_bounds == self.frame.bounds
            && self.viewport.matches_crop(self.roi)
            && self.viewport.crop == self.crop
            && !self.frame.image.is_empty()
            && self.frame.image.len() <= MAX_JPEG
    }

    pub(crate) fn clear(&self, entry: &EntryEvidence, target: &WindowIdentity) -> bool {
        entry.sample.source == EntrySource::Ax
            && entry.sample.state == EntryState::Clear
            && entry.sample.reason.is_none()
            && entry.window.as_ref() == Some(target)
            && entry.sample.sampled_mono_us >= self.acquired_us()
    }

    fn acquired_us(&self) -> u64 {
        self.captured_at
            .duration_since(self.access.clock_origin)
            .as_micros() as u64
    }

    pub(crate) fn eligible(&self, snapshot: &SemanticSnapshot, entry: &EntryEvidence) -> bool {
        let Some(foreground) = self.frame.active_window.as_ref() else {
            return false;
        };
        let target = &snapshot.window;
        if snapshot.binding != self.access.binding.reference
            || snapshot.topology_revision != self.viewport.topology_revision
            || snapshot.sampled_mono_us < self.acquired_us()
            || target.id.trim().is_empty()
            || target.id != foreground.id
            || target.app.as_ref().is_none_or(|app| app.trim().is_empty())
            || target.app != foreground.app
            || target.process_id.is_none_or(|pid| pid == 0)
            || !foreground
                .bounds
                .is_some_and(|rect| intersects(self.roi, rect))
            || !self.clear(entry, target)
            || snapshot.nodes.iter().any(|node| {
                node.protected
                    && node
                        .bounds
                        .is_none_or(|bounds| intersects(bounds, self.roi))
            })
        {
            return false;
        }
        snapshot
            .nodes
            .iter()
            .filter(|node| {
                !node.protected
                    && !matches!(
                        node.role.as_str(),
                        "" | "AXWindow" | "AXGroup" | "AXApplication"
                    )
                    && node
                        .name
                        .as_ref()
                        .is_some_and(|name| !name.trim().is_empty())
                    && node
                        .bounds
                        .is_some_and(|bounds| intersects(bounds, self.roi))
            })
            .take(4)
            .count()
            < 4
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VisionReply {
    width: u32,
    height: u32,
    rows: Vec<VisionRow>,
    truncated: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VisionRow {
    text: String,
    // Vision's normalized coordinate system starts at bottom left.
    bounds: [f64; 4],
}

impl Ocr {
    pub(crate) fn decode(bytes: &[u8], raster: (u32, u32)) -> Option<Self> {
        if bytes.len() > MAX_REPLY || raster.0 == 0 || raster.1 == 0 {
            return None;
        }
        let reply: VisionReply = serde_json::from_slice(bytes).ok()?;
        if (reply.width, reply.height) != raster {
            return None;
        }
        let mut rows = Vec::with_capacity(reply.rows.len().min(MAX_ROWS));
        let mut truncated = reply.truncated;
        for row in reply.rows {
            // Match Vision's edge tolerance, including JSON roundoff. Check
            // every row, even when only the first MAX_ROWS will be returned.
            const TOLERANCE: f64 = 1e-6;
            let [x, y, w, h] = row.bounds;
            let edges = [x, y, x + w, y + h];
            if !edges
                .iter()
                .all(|edge| (-TOLERANCE..=1. + TOLERANCE).contains(edge))
            {
                return None;
            }
            let [left, bottom, right, top] = edges.map(|edge| edge.clamp(0., 1.));
            if row.text.trim().is_empty()
                || row.text.chars().any(char::is_control)
                || left >= right
                || bottom >= top
            {
                return None;
            }
            let (width, height) = (f64::from(reply.width), f64::from(reply.height));
            let x = (left * width).floor() as u32;
            let y = ((1. - top) * height).floor() as u32;
            let bounds = Rect {
                x: x.try_into().ok()?,
                y: y.try_into().ok()?,
                width: ((right * width).ceil() as u32).checked_sub(x)?,
                height: (((1. - bottom) * height).ceil() as u32).checked_sub(y)?,
            };
            if bounds.width == 0 || bounds.height == 0 {
                return None;
            }
            if rows.len() < MAX_ROWS {
                rows.push(Row {
                    text: row.text,
                    bounds,
                });
            } else {
                truncated = true;
            }
        }
        if truncated && rows.len() < MAX_ROWS {
            return None;
        }
        Some(Self {
            source: Source::Ocr,
            rows,
            truncated,
        })
    }
}

#[cfg(test)]
#[test]
fn strict_reply_checks_include_rows_past_the_display_limit() {
    use serde_json::json;
    let row = json!({"text":"A","bounds":[0.,0.,1.,1.]});
    let mut rows = vec![row.clone(); MAX_ROWS];
    let decode = |rows: &[serde_json::Value]| {
        Ocr::decode(
            &serde_json::to_vec(&json!({"width":2,"height":2,"rows":rows,"truncated":false}))
                .unwrap(),
            (2, 2),
        )
    };
    assert!(!decode(&rows).unwrap().truncated);
    rows.push(row);
    assert!(decode(&rows).unwrap().truncated);
    for invalid in [
        json!({"text":"  ","bounds":[0.,0.,1.,1.]}),
        json!({"text":"a\n","bounds":[0.,0.,1.,1.]}),
        json!({"text":"A","bounds":[0.,0.,0.,1.]}),
        json!({"text":"A","bounds":[0.,0.,1.,1.],"extra":true}),
    ] {
        rows[MAX_ROWS] = invalid;
        assert!(decode(&rows).is_none());
    }
}

#[cfg(unix)]
const HELPER_ARG: &str = "--deskdive-vision-helper";
#[cfg(unix)]
static HELPER: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Dispatch before parsing CLI options, just like the UIA helper. Embedders
/// without this entry point cannot accidentally start a second application.
#[cfg(target_os = "macos")]
pub fn try_run_helper() -> Option<std::process::ExitCode> {
    use std::{
        io::{self, Read, Write},
        process::ExitCode,
    };
    if !std::env::args_os().skip(1).eq([HELPER_ARG]) {
        let _ = HELPER.set(std::env::current_exe().ok()?);
        return None;
    }

    unsafe extern "C" {
        fn dd_vision_ocr(jpeg: *const u8, len: usize, out: *mut u8, capacity: usize) -> usize;
    }
    let mut jpeg = Vec::new();
    if io::stdin()
        .lock()
        .take(MAX_JPEG as u64 + 1)
        .read_to_end(&mut jpeg)
        .is_err()
        || jpeg.is_empty()
        || jpeg.len() > MAX_JPEG
    {
        return Some(ExitCode::FAILURE);
    }
    let mut reply = vec![0u8; MAX_REPLY];
    // The bridge borrows both buffers synchronously in this child only.
    let count =
        unsafe { dd_vision_ocr(jpeg.as_ptr(), jpeg.len(), reply.as_mut_ptr(), reply.len()) };
    Some(
        if count > 0 && count <= MAX_REPLY && io::stdout().lock().write_all(&reply[..count]).is_ok()
        {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        },
    )
}

#[cfg(unix)]
pub(crate) async fn recognize(
    image: &Image<'_>,
    deadline: Instant,
    retirement: std::sync::Arc<tokio::sync::RwLock<()>>,
) -> Option<Ocr> {
    use crate::desktop::semantic::RestartBackoff;
    use std::sync::LazyLock;
    use tokio::sync::Mutex;

    static CAPACITY: LazyLock<Mutex<RestartBackoff>> = LazyLock::new(Mutex::default);
    let mut command = tokio::process::Command::new(HELPER.get()?);
    command.arg(HELPER_ARG);
    let mut health = CAPACITY.try_lock().ok()?;
    if !health.ready(Instant::now()) {
        return None;
    }
    let rows = supervise(command, &image.frame.image, deadline, retirement)
        .await
        .and_then(|bytes| Ocr::decode(&bytes, image.viewport.delivered_raster));
    if rows.is_some() {
        health.healthy();
    } else {
        health.failed(Instant::now());
    }
    rows
}

// The stateless line supervisor cannot acknowledge child exit to image
// retirement. Keep the binary JPEG pipe and its read lease until wait() has
// reaped the helper, even when the requesting future has already gone away.
#[cfg(all(unix, any(test, target_os = "macos")))]
pub(crate) async fn supervise(
    mut command: tokio::process::Command,
    jpeg: &[u8],
    deadline: Instant,
    retirement: std::sync::Arc<tokio::sync::RwLock<()>>,
) -> Option<Vec<u8>> {
    use std::process::Stdio;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::oneshot,
        time::sleep_until,
    };
    if jpeg.is_empty() || jpeg.len() > MAX_JPEG || Instant::now() >= deadline {
        return None;
    }
    let guard = retirement.try_read_owned().ok()?;
    let (reply, result) = oneshot::channel();
    let jpeg = jpeg.to_vec();
    // Launch can block on the OS. Never run it on the Owner's executor.
    let launch = tokio::task::spawn_blocking(move || {
        if reply.is_closed() || Instant::now() >= deadline {
            return None;
        }
        let child = command
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        Some((child, guard, reply))
    });
    tokio::spawn(async move {
        let Ok(Some((mut child, _guard, mut reply))) = launch.await else {
            return;
        };
        let response = tokio::select! {
            biased;
            _ = reply.closed() => None,
            _ = sleep_until(deadline) => None,
            output = async {
                let mut input = child.stdin.take()?;
                let mut output = child.stdout.take()?.take(MAX_REPLY as u64 + 1);
                input.write_all(&jpeg).await.ok()?;
                drop(input);
                let mut bytes = Vec::new();
                output.read_to_end(&mut bytes).await.ok()?;
                if bytes.is_empty() || bytes.len() > MAX_REPLY {
                    return None;
                }
                child.wait().await.ok()?.success().then_some(bytes)
            } => output,
        };
        if let Some(bytes) = response {
            if Instant::now() < deadline {
                let _ = reply.send(bytes);
            }
        } else if let Some(id) = child.id() {
            // Group leader has not been reaped, so the PGID is still ours.
            unsafe { libc::killpg(id as libc::pid_t, libc::SIGKILL) };
            let _ = child.wait().await;
        }
    });
    tokio::time::timeout_at(deadline, result).await.ok()?.ok()
}
