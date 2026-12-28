//! Read-only compositor metadata. No dispatchers, pointer probes or X11 state.
use super::{
    LogicalOutput, Rect, VisibleWindow, WaylandMonitor, WindowInfo, is_password_manager,
    output_within, place_monitors,
};
use serde::{Deserialize, de::DeserializeOwned};
use std::{process::Command, time::Duration};

pub(super) fn detected() -> bool {
    std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok_and(|s| !s.trim().is_empty())
        || std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|s| {
            s.split(':')
                .any(|d| d.trim().eq_ignore_ascii_case("Hyprland"))
        })
}

fn query<T: DeserializeOwned>(request: &str) -> Option<T> {
    let result = output_within(
        Command::new("hyprctl").args(["-j", request]),
        Duration::from_millis(500),
    )
    .ok()?;
    if !result.status.success() {
        return None;
    }
    serde_json::from_slice(&result.stdout).ok()
}

#[derive(Deserialize)]
struct Monitor {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
    transform: u8,
    disabled: Option<bool>,
}

impl Monitor {
    fn output(self) -> Option<LogicalOutput> {
        if self.name.trim().is_empty() || !self.scale.is_finite() || self.scale <= 0. {
            return None;
        }
        let native = match self.transform {
            0 | 2 | 4 | 6 => (self.width, self.height),
            1 | 3 | 5 | 7 => (self.height, self.width),
            _ => return None,
        };
        let logical = |n| (f64::from(n) / self.scale).round() as u32;
        Some(LogicalOutput {
            name: self.name,
            logical: Rect {
                x: self.x,
                y: self.y,
                width: logical(native.0),
                height: logical(native.1),
            },
            native,
            scale: self.scale,
        })
    }
}

/// Native fallback for sessions without a usable xdg-output snapshot. Never
/// mix a partial reply with another layout or infer a primary from focus.
pub(super) fn monitors() -> Option<Vec<WaylandMonitor>> {
    let reply: Vec<Monitor> = query("monitors")?;
    let outputs = reply
        .into_iter()
        .filter(|o| o.disabled != Some(true))
        .map(Monitor::output)
        .collect::<Option<Vec<_>>>()?;
    let mut monitors = place_monitors(outputs).ok()?;
    for monitor in &mut monitors {
        monitor.info.primary = false;
    }
    Some(monitors)
}

#[derive(Deserialize)]
struct ActiveWindow {
    address: String,
    title: String,
    #[serde(flatten)]
    client: Client,
}

#[derive(Deserialize)]
struct Workspace {
    id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Workspaces {
    active_workspace: Workspace,
    special_workspace: Option<Workspace>,
}

impl Workspaces {
    fn shows(&self, id: i64) -> bool {
        self.active_workspace.id == id
            || self.special_workspace.as_ref().is_some_and(|w| w.id == id)
    }
}

#[derive(Deserialize)]
struct Client {
    class: Option<String>,
    mapped: Option<bool>,
    hidden: Option<bool>,
    at: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
    workspace: Option<Workspace>,
    pinned: Option<bool>,
}

impl Client {
    fn logical(&self) -> Option<Rect> {
        let (x, y) = self.at?;
        let (width, height) = self.size?;
        Some(Rect {
            x,
            y,
            width,
            height,
        })
    }
}

// Read native app IDs without inspecting titles. A compositor that cannot
// enumerate clients still supplies the independent foreground sample.
pub(super) fn password_manager_visible(monitors: &[WaylandMonitor], source: Rect) -> bool {
    let Some(clients) = query::<Vec<Client>>("clients") else {
        return false;
    };
    let workspaces = std::cell::LazyCell::new(|| query::<Vec<Workspaces>>("monitors"));
    clients.iter().any(|client| {
        let Some(app) = client
            .class
            .as_deref()
            .filter(|app| is_password_manager(app))
        else {
            return false;
        };
        let off_workspace = client.pinned != Some(true)
            && client.workspace.as_ref().is_some_and(|workspace| {
                workspaces.as_ref().is_some_and(|outputs| {
                    !outputs.is_empty() && !outputs.iter().any(|output| output.shows(workspace.id))
                })
            });
        let window = VisibleWindow {
            app,
            bounds: None,
            visible: client.mapped != Some(false),
            minimized: client.hidden == Some(true),
            cloaked: off_workspace,
        };
        // Windows can straddle outputs with different scale factors. Check
        // each logical overlap against that output's physical source.
        match client.logical() {
            Some(bounds) if bounds.width > 0 && bounds.height > 0 && !monitors.is_empty() => {
                monitors.iter().any(|m| {
                    m.logical.overlap_area(bounds) > 0
                        && VisibleWindow {
                            bounds: Some(m.info.bounds),
                            ..window
                        }
                        .protects(source)
                })
            }
            _ => window.protects(source),
        }
    })
}

pub(super) fn active_window(monitors: &[WaylandMonitor]) -> Option<WindowInfo> {
    let window: ActiveWindow = query("activewindow")?;
    let address = u64::from_str_radix(window.address.strip_prefix("0x")?, 16).ok()?;
    let client = window.client;
    if address == 0 || client.mapped == Some(false) || client.hidden == Some(true) {
        return None;
    }
    let bounds = client.logical().and_then(|region| {
        let mut matches = monitors
            .iter()
            .filter_map(|m| m.logical.project_region(region, m.info.bounds));
        let bounds = matches.next()?;
        matches.next().is_none().then_some(bounds)
    });
    Some(WindowInfo {
        id: window.address,
        title: window.title,
        app: client.class.filter(|name| !name.trim().is_empty()),
        editable: None,
        bounds,
    })
}
