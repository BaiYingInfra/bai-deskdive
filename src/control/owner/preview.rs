//! Read-only speech preparation. Never publish speculative pixels as an observation.
use super::*;
use crate::desktop::{
    SemanticSnapshot,
    semantic::{self, SemanticCoordinator},
};
use xxhash_rust::xxh3::xxh3_64;

pub(super) fn single_click(point: crate::desktop::NormPoint) -> Update {
    Update::Ready(Action::Click {
        target: Target::Point(point),
        button: crate::desktop::MouseButton::Left,
        count: 1,
    })
}

pub(super) struct Preview {
    frame_hash: u64,
    captured_at: Instant,
    tree: SemanticSnapshot,
}

#[derive(Clone)]
pub(super) struct Reader {
    provider: Arc<SemanticCoordinator>,
    binding: SurfaceBinding,
    topology: u64,
}

impl Owner {
    pub(super) fn button_reader(&self) -> Option<Reader> {
        if !cfg!(any(target_os = "linux", target_os = "windows"))
            || self.binding.kind != SurfaceKind::Native
            || self.config.task_kind != TaskKind::Run
            || self.protected_input
            || !self.config.privacy.is_default()
            || !self.desktop.capabilities().capture
            || !self.desktop.capabilities().input_injection
            || !self.authority.is_active()
        {
            return None;
        }
        Some(Reader {
            provider: self
                .preview_provider
                .get_or_init(|| semantic::platform(self.started).map(Arc::new))
                .clone()?,
            binding: self.binding,
            topology: self.topology,
        })
    }

    pub(super) fn speech_preview(&self) -> Option<oneshot::Receiver<Preview>> {
        if self.muted
            || self.status.state != Listening
            || self.job.is_some()
            || self.shell_selected()
        {
            return None;
        }
        let reader = self.button_reader()?;
        let desktop = self.desktop.clone();
        let request = self.config.capture.clone();
        let speech = self.models.speech.clone();
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let read = async {
                let (frame, tree) =
                    tokio::join!(desktop.observe_passive(request), reader.snapshot());
                let frame = frame.ok()?;
                let tree = tree?;
                let active_title = frame
                    .active_window
                    .as_ref()
                    .map(|w| w.title.as_str());
                let hotwords = extract_asr_hotwords(&tree, active_title);
                if !hotwords.is_empty() {
                    speech.set_context_prompt(hotwords);
                }
                (frame.active_window.as_ref()?.id == tree.window.id).then(|| Preview {
                    captured_at: frame.captured_at,
                    frame_hash: xxh3_64(frame.frame.as_raw()),
                    tree,
                })
            };
            tokio::select! {
                _=tx.closed()=>{},
                result=tokio::time::timeout(Duration::from_millis(400),read)=>{
                    let Ok(Some(p))=result else {return};
                    tracing::info!(target:"deskdive::control","speech_preview_ready");
                    let _=tx.send(p);
                }
            }
        });
        Some(rx)
    }
}

/// Extract comma-separated unprotected visible A11y labels plus core command
/// vocabulary for local Qwen3-ASR hotword biasing (never uses newlines).
pub(super) fn extract_asr_hotwords(tree: &SemanticSnapshot, active_title: Option<&str>) -> String {
    const MAX_WORDS: usize = 48;
    const MAX_BYTES: usize = 480;
    let allowed = tree.unprotected_ids();
    let mut words: Vec<String> = Vec::new();
    let mut out = String::new();
    let mut push = |raw: &str| {
        if words.len() >= MAX_WORDS {
            return;
        }
        let clean: String = raw
            .trim()
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, ',' | '，' | '"' | '\n' | '\r'))
            .take(24)
            .collect();
        let clean = clean.trim();
        if clean.is_empty()
            || words.iter().any(|w| w.eq_ignore_ascii_case(clean))
        {
            return;
        }
        let sep = if out.is_empty() { "" } else { ", " };
        if out.len() + sep.len() + clean.len() > MAX_BYTES {
            return;
        }
        out.push_str(sep);
        out.push_str(clean);
        words.push(clean.to_owned());
    };
    for core in [
        "Codex",
        "微信",
        "飞书",
        "白板",
        "百度搜索",
        "撤销",
        "保存文档",
        "发送",
        "新建标签页",
    ] {
        push(core);
    }
    if let Some(title) = active_title {
        push(title);
    }
    for node in &tree.nodes {
        if !allowed.contains(&node.id) {
            continue;
        }
        if !is_interactive_role(node.role.as_str()) {
            continue;
        }
        if let Some(name) = node.name.as_deref() {
            push(name);
        }
    }
    out
}

fn at_page(tree: &SemanticSnapshot, page: &str) -> bool {
    if tree.truncated || named_buttons(tree, "返回").next().is_some() {
        return false;
    }
    let visible = tree.unprotected_ids();
    tree.nodes
        .iter()
        .filter(|n| {
            n.role == "label"
                && visible.contains(&n.id)
                && n.bounds.is_some()
                && n.name.as_deref().is_some_and(|s| {
                    s.rsplit(['·', '›', '>'])
                        .next()
                        .is_some_and(|tail| tail.trim() == page)
                })
        })
        .count()
        == 1
}

fn named_buttons<'a>(
    tree: &'a SemanticSnapshot,
    label: &'a str,
) -> impl Iterator<Item = &'a crate::desktop::semantic::SemanticNode> {
    tree.nodes.iter().filter(move |n| {
        matches!(n.role.as_str(), "push button" | "button")
            && n.name
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(label))
    })
}

fn unique_button(tree: &SemanticSnapshot, label: &str) -> Option<crate::desktop::Rect> {
    if tree.truncated {
        return None;
    }
    let mut buttons = named_buttons(tree, label);
    let node = buttons.next()?;
    if buttons.next().is_some() || !tree.unprotected_ids().contains(&node.id) {
        return None;
    }
    node.bounds
}

use crate::desktop::Rect;

fn ordinal(s: &str) -> Option<usize> {
    ["一", "二", "三", "四", "五", "六", "七", "八", "九"]
        .iter()
        .position(|&n| n == s)
        .or_else(|| s.parse::<usize>().ok()?.checked_sub(1))
}

fn spatial(label: &str) -> bool {
    let s = label.trim_end_matches('的');
    matches!(
        s,
        "中间" | "最左边" | "最右边" | "最左" | "最右" | "左上角" | "右上角" | "左下角" | "右下角"
    ) || s.ends_with("按钮左边")
        || s.ends_with("按钮右边")
        || s.starts_with('第') && (s.contains('行') || s.ends_with('个'))
}

// Accept a single, unoccluded sibling grid. Tree traversal order need not
// match screen order. Ragged or overlapping rows are ambiguous.
fn grid_button(tree: &SemanticSnapshot, label: &str) -> Option<Rect> {
    if tree.truncated {
        return None;
    }
    let allowed = tree.unprotected_ids();
    let mut nodes: Vec<_> = tree
        .nodes
        .iter()
        .filter(|n| matches!(n.role.as_str(), "push button" | "button"))
        .collect();
    let parent = nodes.first()?.parent?;
    if nodes.len() > 64
        || nodes.iter().any(|n| {
            n.parent != Some(parent)
                || !allowed.contains(&n.id)
                || n.bounds.is_none()
                || n.name.is_none()
        })
    {
        return None;
    }
    nodes.sort_by_key(|n| n.bounds.unwrap().y);
    let mut rows: Vec<Vec<&semantic::SemanticNode>> = Vec::new();
    let mut bottom = i64::MIN;
    for n in nodes {
        let b = n.bounds?;
        if b.width == 0 || b.height == 0 {
            return None;
        }
        if i64::from(b.y) >= bottom {
            rows.push(Vec::new())
        }
        let row = rows.last_mut()?;
        if let Some(first) = row.first() {
            if first.bounds?.y.abs_diff(b.y) > 3 {
                return None;
            }
        }
        bottom = bottom.max(i64::from(b.y) + i64::from(b.height));
        row.push(n);
    }
    let cols = rows.first()?.len();
    for row in &mut rows {
        if row.len() != cols {
            return None;
        }
        row.sort_by_key(|n| n.bounds.unwrap().x);
        for pair in row.windows(2) {
            let a = pair[0].bounds?;
            if i64::from(a.x) + i64::from(a.width) > i64::from(pair[1].bounds?.x) {
                return None;
            }
        }
    }
    if rows.iter().skip(1).any(|row| {
        row.iter()
            .zip(&rows[0])
            .any(|(a, b)| a.bounds.unwrap().x.abs_diff(b.bounds.unwrap().x) > 3)
    }) {
        return None;
    }
    let s = label.strip_suffix('的').unwrap_or(label);
    if let Some(anchor) = s
        .strip_suffix("按钮左边")
        .or_else(|| s.strip_suffix("按钮右边"))
    {
        let base = unique_button(tree, anchor)?;
        let row = rows
            .iter()
            .find(|r| r.iter().any(|n| n.bounds == Some(base)))?;
        let index = row.iter().position(|n| n.bounds == Some(base))?;
        return row
            .get(if s.ends_with("左边") {
                index.checked_sub(1)?
            } else {
                index + 1
            })?
            .bounds;
    }
    let last = rows.len() - 1;
    let (r, col) = match s {
        "左上角" => (0, "最左"),
        "右上角" => (0, "最右"),
        "左下角" => (last, "最左"),
        "右下角" => (last, "最右"),
        _ => match s.strip_prefix('第').and_then(|s| s.split_once('行')) {
            Some((n, c)) => (ordinal(n)?, c.strip_prefix('的').unwrap_or(c)),
            None if last == 0 => (0, s),
            _ => return None,
        },
    };
    let index = match col {
        "中间" if cols % 2 == 1 => cols / 2,
        "最左" | "最左边" => 0,
        "最右" | "最右边" => cols - 1,
        _ => ordinal(
            col.strip_prefix("左边")
                .unwrap_or(col)
                .strip_prefix('第')?
                .strip_suffix('个')?,
        )?,
    };
    rows.get(r)?.get(index)?.bounds
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "push button"
            | "button"
            | "toggle button"
            | "menu item"
            | "page tab"
            | "link"
            | "check box"
            | "radio button"
            | "list item"
            | "tree item"
    )
}

fn short_role(role: &str) -> Option<&'static str> {
    Some(match role {
        "push button" | "button" | "toggle button" => "btn",
        "menu item" => "menu",
        "page tab" => "tab",
        "link" => "link",
        "text" | "entry" | "search box" => "input",
        "combo box" => "combo",
        "check box" => "check",
        "radio button" => "radio",
        "list item" | "tree item" => "item",
        _ => return None,
    })
}

fn unique_interactive_control(tree: &SemanticSnapshot, label: &str) -> Option<Rect> {
    if tree.truncated {
        return None;
    }
    let allowed = tree.unprotected_ids();
    let mut matches = tree.nodes.iter().filter(|n| {
        is_interactive_role(n.role.as_str())
            && n.name
                .as_deref()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case(label))
    });
    let node = matches.next()?;
    if matches.next().is_some() || !allowed.contains(&node.id) {
        return None;
    }
    let b = node.bounds?;
    (b.width > 0 && b.height > 0).then_some(b)
}

/// Compact active-window A11y digest with normalized `[x, y]` centers for VLM
/// grounding. Only includes unprotected visible interactive controls.
pub(super) fn format_a11y_controls(tree: &SemanticSnapshot, frame: &Observation) -> Option<String> {
    const MAX_CONTROLS: usize = 36;
    const MAX_BYTES: usize = 1100;
    let window = frame.active_window.as_ref()?;
    if window.id.is_empty() || window.id != tree.window.id {
        return None;
    }
    let allowed = tree.unprotected_ids();
    let mut out = String::new();
    let mut count = 0usize;
    let mut seen: Vec<(&'static str, String, i32, i32)> = Vec::new();
    for node in &tree.nodes {
        if count >= MAX_CONTROLS || out.len() >= MAX_BYTES {
            break;
        }
        if !allowed.contains(&node.id) {
            continue;
        }
        let Some(role) = short_role(node.role.as_str()) else {
            continue;
        };
        let Some(bounds) = node.bounds else {
            continue;
        };
        if bounds.width < 4 || bounds.height < 4 {
            continue;
        }
        let Some(raw_name) = node.name.as_deref() else {
            continue;
        };
        let clean: String = raw_name
            .trim()
            .chars()
            .filter(|c| !c.is_control() && *c != '"')
            .take(32)
            .collect();
        if clean.is_empty() {
            continue;
        }
        let Ok(center) = crate::models::motor::center(bounds, frame.bounds) else {
            continue;
        };
        let qx = (center.x * 100.0).round() as i32;
        let qy = (center.y * 100.0).round() as i32;
        if seen
            .iter()
            .any(|(r, n, x, y)| *r == role && *n == clean && *x == qx && *y == qy)
        {
            continue;
        }
        let entry = format!("{role}:\"{clean}\"@({:.3},{:.3})", center.x, center.y);
        let sep = if out.is_empty() { "" } else { "; " };
        if out.len() + sep.len() + entry.len() > MAX_BYTES {
            break;
        }
        out.push_str(sep);
        out.push_str(&entry);
        seen.push((role, clean, qx, qy));
        count += 1;
    }
    (!out.is_empty()).then_some(out)
}

fn locate(tree: &SemanticSnapshot, label: &str) -> Option<Rect> {
    if spatial(label) && named_buttons(tree, label).next().is_none() {
        grid_button(tree, label)
    } else {
        unique_button(tree, label)
    }
}

impl Reader {
    pub(super) async fn snapshot(&self) -> Option<SemanticSnapshot> {
        self.provider
            .semantic_only(
                false,
                self.binding,
                self.topology,
                &[],
                crate::host::observation::snapshot_limits(),
            )
            .await
            .ok()
            .flatten()
    }
    pub(super) async fn resolve_control(
        &self,
        label: &str,
        frame: &Observation,
        early: Option<Preview>,
        live: SemanticSnapshot,
    ) -> Option<Update> {
        let window = frame.active_window.as_ref()?;
        if live.window.id != window.id || live.window.id.is_empty() {
            return None;
        }
        let bounds = unique_interactive_control(&live, label)?;
        crate::models::motor::center(bounds, window.bounds?).ok()?;
        let point = crate::models::motor::center(bounds, frame.bounds).ok()?;
        let other = match early {
            Some(p)
                if p.captured_at.elapsed() < Duration::from_secs(5)
                    && p.tree.window == live.window
                    && p.tree.topology_revision == live.topology_revision
                    && p.frame_hash == xxh3_64(frame.frame.as_raw()) =>
            {
                p.tree
            }
            _ => self.snapshot().await?,
        };
        if other.window != live.window
            || other.topology_revision != live.topology_revision
            || unique_interactive_control(&other, label) != Some(bounds)
        {
            return None;
        }
        tracing::info!(target:"deskdive::control","semantic_control_matched");
        Some(single_click(point))
    }

    pub(super) async fn resolve(
        &self,
        label: &str,
        frame: &Observation,
        early: Option<Preview>,
        live: SemanticSnapshot,
        start_page: Option<&str>,
    ) -> Result<Option<Update>, ControlError> {
        if named_buttons(&live, label).next().is_none()
            && (!spatial(label)
                || !live
                    .nodes
                    .iter()
                    .any(|n| matches!(n.role.as_str(), "push button" | "button")))
        {
            return Ok(None);
        }
        self.confirm_button(label, frame, early, live, start_page)
            .await
            .map(Some)
            .ok_or_else(|| {
                ControlError::InvalidRequest("Button is ambiguous, protected or changed".into())
            })
    }

    async fn confirm_button(
        &self,
        label: &str,
        frame: &Observation,
        early: Option<Preview>,
        live: SemanticSnapshot,
        start_page: Option<&str>,
    ) -> Option<Update> {
        let window = frame.active_window.as_ref()?;
        if live.window.id != window.id || live.window.id.is_empty() {
            return None;
        }
        if let Some(page) = start_page {
            if !at_page(&live, page) || unique_button(&live, label).is_none() {
                return None;
            }
        }
        let bounds = locate(&live, label)?;
        crate::models::motor::center(bounds, window.bounds?).ok()?;
        let point = crate::models::motor::center(bounds, frame.bounds).ok()?;
        let other = match early {
            Some(p)
                if p.captured_at.elapsed() < Duration::from_secs(5)
                    && p.tree.window == live.window
                    && p.tree.topology_revision == live.topology_revision
                    && p.frame_hash == xxh3_64(frame.frame.as_raw()) =>
            {
                tracing::info!(target:"deskdive::control","speech_preview_reused");
                p.tree
            }
            _ => self.snapshot().await?,
        };
        let target_name = |tree: &SemanticSnapshot| {
            tree.nodes
                .iter()
                .find(|n| {
                    matches!(n.role.as_str(), "button" | "push button") && n.bounds == Some(bounds)
                })
                .and_then(|n| n.name.clone())
        };
        if other.window != live.window
            || other.topology_revision != live.topology_revision
            || start_page.is_some_and(|page| !at_page(&other, page))
            || locate(&other, label) != Some(bounds)
            || target_name(&other) != target_name(&live)
        {
            return None;
        }
        tracing::info!(target:"deskdive::control","semantic_button_matched");
        Some(single_click(point))
    }
}

#[test]
fn prop_exact_button_requires_one_complete_visible_match() {
    use crate::desktop::{Rect, semantic::SemanticNode};
    let bounds = Rect {
        x: 1,
        y: 2,
        width: 30,
        height: 25,
    };
    for count in 0..=3 {
        for mask in 0..8 {
            let sample = SemanticSnapshot {
                binding: SurfaceBindingRef {
                    surface_id: 1,
                    binding_generation: 1,
                },
                sampled_mono_us: 1,
                topology_revision: 1,
                window: WindowIdentity {
                    id: "1".into(),
                    app: None,
                    process_id: None,
                    lifetime: None,
                },
                truncated: mask & 1 != 0,
                nodes: (1..=count)
                    .map(|id| SemanticNode {
                        id,
                        parent: None,
                        role: "push button".into(),
                        name: Some("查询".into()),
                        protected: mask & 2 != 0,
                        bounds: (mask & 4 == 0).then_some(bounds),
                    })
                    .collect(),
            };
            assert_eq!(
                unique_button(&sample, "查询"),
                (count == 1 && mask == 0).then_some(bounds)
            );
            assert!(unique_button(&sample, "查").is_none());
            let mut page = sample;
            for node in &mut page.nodes {
                node.role = "label".into();
                node.name = Some("工作台 · 首页".into());
            }
            assert_eq!(at_page(&page, "首页"), count == 1 && mask == 0);
            assert!(!at_page(&page, "页"));
        }
    }
}

#[test]
fn prop_grid_is_order_independent_and_fails_closed() {
    use semantic::SemanticNode;
    let root = SemanticNode {
        id: 1,
        parent: None,
        role: "panel".into(),
        name: None,
        protected: false,
        bounds: None,
    };
    for cols in 1..=6 {
        let mut sample = SemanticSnapshot {
            binding: SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 1,
            },
            sampled_mono_us: 1,
            topology_revision: 1,
            window: WindowIdentity {
                id: "w".into(),
                app: None,
                process_id: None,
                lifetime: None,
            },
            truncated: false,
            nodes: vec![root.clone()],
        };
        for i in 0..cols * 3 {
            sample.nodes.push(SemanticNode {
                id: i as u32 + 2,
                parent: Some(1),
                role: "button".into(),
                name: Some(i.to_string()),
                protected: false,
                bounds: Some(Rect {
                    x: i % cols * 40,
                    y: i / cols * 30,
                    width: 32,
                    height: 20,
                }),
            });
        }
        for _ in 0..cols * 3 {
            sample.nodes[1..].rotate_left(1);
            assert_eq!(
                locate(&sample, "第二行最右边的").map(|r| r.x),
                Some((cols - 1) * 40)
            );
            assert_eq!(locate(&sample, "第三行中间的").is_some(), cols % 2 == 1);
            assert!(locate(&sample, "第四行最左边").is_none());
            assert_eq!(locate(&sample, "0按钮右边的").is_some(), cols > 1);
            assert!(locate(&sample, "0按钮左边的").is_none());
            sample.nodes[1].protected = true;
            assert!(locate(&sample, "左上角的").is_none());
            sample.nodes[1].protected = false;
        }
        sample.nodes[1].bounds = sample.nodes[2].bounds;
        assert!(locate(&sample, "右下角的").is_none());
    }
}

#[test]
fn prop_interactive_control_requires_unique_unprotected_match() {
    use semantic::SemanticNode;
    let b = Rect {
        x: 100,
        y: 200,
        width: 80,
        height: 30,
    };
    let make = |nodes: Vec<SemanticNode>, truncated: bool| SemanticSnapshot {
        binding: SurfaceBindingRef {
            surface_id: 1,
            binding_generation: 1,
        },
        sampled_mono_us: 1,
        topology_revision: 1,
        window: WindowIdentity {
            id: "42".into(),
            app: Some("wechat".into()),
            process_id: None,
            lifetime: None,
        },
        truncated,
        nodes,
    };
    let send = SemanticNode {
        id: 1,
        parent: None,
        role: "menu item".into(),
        name: Some("发送".into()),
        protected: false,
        bounds: Some(b),
    };
    assert_eq!(unique_interactive_control(&make(vec![send.clone()], false), "发送"), Some(b));
    assert_eq!(unique_interactive_control(&make(vec![send.clone()], true), "发送"), None);
    let mut protected = send.clone();
    protected.protected = true;
    assert_eq!(unique_interactive_control(&make(vec![protected], false), "发送"), None);
    let mut dup = send.clone();
    dup.id = 2;
    assert_eq!(unique_interactive_control(&make(vec![send, dup], false), "发送"), None);
}

#[test]
fn prop_a11y_digest_excludes_protected_and_normalizes_coords() {
    use semantic::SemanticNode;
    let frame = Observation {
        observation_id: 7,
        captured_at: Instant::now(),
        bounds: Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 500,
        },
        frame: Arc::new(image::RgbaImage::new(1000, 500)),
        active_window: Some(crate::desktop::WindowInfo {
            id: "42".into(),
            title: "WeChat".into(),
            app: Some("wechat".into()),
            editable: None,
            bounds: Some(Rect {
                x: 0,
                y: 0,
                width: 1000,
                height: 500,
            }),
        }),
        pointer: None,
        monitors: Vec::new(),
    };
    let tree = SemanticSnapshot {
        binding: SurfaceBindingRef {
            surface_id: 1,
            binding_generation: 1,
        },
        sampled_mono_us: 1,
        topology_revision: 1,
        window: WindowIdentity {
            id: "42".into(),
            app: Some("wechat".into()),
            process_id: None,
            lifetime: None,
        },
        truncated: false,
        nodes: vec![
            SemanticNode {
                id: 1,
                parent: None,
                role: "push button".into(),
                name: Some("发送".into()),
                protected: false,
                bounds: Some(Rect {
                    x: 450,
                    y: 225,
                    width: 100,
                    height: 50,
                }),
            },
            SemanticNode {
                id: 2,
                parent: None,
                role: "entry".into(),
                name: Some("密码".into()),
                protected: true,
                bounds: Some(Rect {
                    x: 100,
                    y: 100,
                    width: 200,
                    height: 30,
                }),
            },
        ],
    };
    let digest = format_a11y_controls(&tree, &frame).unwrap();
    assert!(digest.contains("btn:\"发送\"@(0.500,0.500)"), "{digest}");
    assert!(!digest.contains("密码"), "protected nodes must never leak: {digest}");
}
