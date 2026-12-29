//! X11 client identity, distinct from the window manager's frame and title.
use super::*;
use tiny_skia::IntRect;
use x11rb::protocol::xproto::{MapState, WindowClass};

pub(super) fn window_area(g: &xproto::GetGeometryReply) -> XResult<IntRect> {
    let border = u32::from(g.border_width);
    IntRect::from_xywh(
        g.x.into(),
        g.y.into(),
        u32::from(g.width) + 2 * border,
        u32::from(g.height) + 2 * border,
    )
    .ok_or_else(|| "window bounds".into())
}

pub(super) fn parse_class(reply: &xproto::GetPropertyReply) -> (Option<String>, Option<String>) {
    // Never turn a truncated identifier or lossy decode into a different app.
    if reply.type_ != u32::from(AtomEnum::STRING)
        || reply.format != 8
        || reply.bytes_after != 0
        || !reply.value.ends_with(&[0])
        || reply.value.iter().filter(|&&b| b == 0).count() != 2
        || std::str::from_utf8(&reply.value).is_err()
    {
        return (None, None);
    }
    let (instance, class) = focus::parse_x11_wm_class(&reply.value);
    if class.as_deref().is_none_or(|name| name.trim().is_empty()) {
        return (None, None);
    }
    let instance = instance.filter(|name| !name.trim().is_empty());
    // Some toolkits set a generic class and put the native application ID
    // in the instance. Keep both names for explicit exclusions.
    if instance.as_deref().is_some_and(is_password_manager)
        && !class.as_deref().is_some_and(is_password_manager)
    {
        (class, instance)
    } else {
        (instance, class)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::desktop) struct WindowFrameBounds {
    pub client: Rect,
    pub outer: Option<Rect>,
    pub visible: Option<Rect>,
}

impl WindowFrameBounds {
    pub(in crate::desktop) fn from_extents(
        client: Rect,
        net_frame: Option<[u32; 4]>,
        gtk_frame: Option<[u32; 4]>,
    ) -> Self {
        let outer = net_frame.and_then(|[left, right, top, bottom]| {
            if left == 0 && right == 0 && top == 0 && bottom == 0 {
                return None;
            }
            Some(Rect {
                x: client.x.checked_sub(i32::try_from(left).ok()?)?,
                y: client.y.checked_sub(i32::try_from(top).ok()?)?,
                width: client.width.checked_add(left)?.checked_add(right)?,
                height: client.height.checked_add(top)?.checked_add(bottom)?,
            })
        });
        let visible = gtk_frame.and_then(|[left, right, top, bottom]| {
            if left == 0 && right == 0 && top == 0 && bottom == 0 {
                return None;
            }
            let width = client.width.checked_sub(left)?.checked_sub(right)?;
            let height = client.height.checked_sub(top)?.checked_sub(bottom)?;
            (width > 0 && height > 0).then(|| Rect {
                x: client.x.saturating_add_unsigned(left),
                y: client.y.saturating_add_unsigned(top),
                width,
                height,
            })
        });
        Self {
            client,
            outer,
            visible,
        }
    }

    pub(in crate::desktop) fn matches(self, bounds: Rect) -> bool {
        bounds == self.client || self.outer == Some(bounds) || self.visible == Some(bounds)
    }
}

impl WindowQuery<'_> {
    pub(super) fn frame_extents(&self, id: Window, atom_name: &[u8]) -> Option<[u32; 4]> {
        let atom = self.conn.intern_atom(true, atom_name).ok()?.reply().ok()?.atom;
        if atom == x11rb::NONE {
            return None;
        }
        let reply = self
            .conn
            .get_property(false, id, atom, AtomEnum::CARDINAL, 0, 4)
            .ok()?
            .reply()
            .ok()?;
        if reply.bytes_after != 0 || reply.type_ != u32::from(AtomEnum::CARDINAL) {
            return None;
        }
        let mut values = reply.value32()?;
        let extents = [values.next()?, values.next()?, values.next()?, values.next()?];
        if values.next().is_some() || extents.iter().any(|&v| v > 256) {
            return None;
        }
        Some(extents)
    }

    pub(super) fn window_frame_bounds(&self, id: Window) -> XResult<WindowFrameBounds> {
        let client = self.window_bounds(id)?;
        let net_frame = self.frame_extents(id, b"_NET_FRAME_EXTENTS");
        let gtk_frame = self.frame_extents(id, b"_GTK_FRAME_EXTENTS");
        Ok(WindowFrameBounds::from_extents(client, net_frame, gtk_frame))
    }
}

#[test]
fn prop_x11_frame_extents_matches_decorated_and_csd_bounds_strictly() {
    let client = Rect {
        x: 45,
        y: 69,
        width: 520,
        height: 320,
    };
    let decorated = WindowFrameBounds::from_extents(client, Some([5, 5, 29, 5]), None);
    assert!(decorated.matches(client));
    assert!(decorated.matches(Rect {
        x: 40,
        y: 40,
        width: 530,
        height: 354,
    }));
    // Even 1px off or an offscreen WM helper must be rejected.
    assert!(!decorated.matches(Rect {
        x: 40,
        y: 41,
        width: 530,
        height: 354,
    }));
    assert!(!decorated.matches(Rect {
        x: -1000,
        y: -1000,
        width: 5,
        height: 5,
    }));

    let csd = WindowFrameBounds::from_extents(
        Rect {
            x: 100,
            y: 100,
            width: 600,
            height: 400,
        },
        None,
        Some([26, 26, 23, 29]),
    );
    assert!(csd.matches(Rect {
        x: 126,
        y: 123,
        width: 548,
        height: 348,
    }));
    assert!(!csd.matches(Rect {
        x: 126,
        y: 123,
        width: 549,
        height: 348,
    }));
}

impl WindowQuery<'_> {
    pub(super) fn visibility(
        &self,
        id: Window,
        policy: ObservationAllowlist<'_>,
        app: Option<&str>,
        alias: Option<&str>,
    ) -> XResult<VisibilityOutcome> {
        // Apply the same deny-only WM_CLASS aliases as focused metadata.
        // Only the native class can grant allowlist coverage.
        if app
            .into_iter()
            .chain(alias)
            .any(|name| semantic::app_excluded(&policy.0.excluded_apps, || Some(name)))
        {
            return Ok(VisibilityOutcome::Excluded);
        }
        let surface = if policy.0.has_allowlist() {
            self.surface(id)?
        } else {
            WindowSurface::Application
        };
        Ok(policy.check(app, alias, surface))
    }

    fn surface(&self, id: Window) -> XResult<WindowSurface> {
        use WindowSurface::*;
        let atom = self
            .conn
            .intern_atom(true, b"_NET_WM_WINDOW_TYPE")?
            .reply()?
            .atom;
        if atom == x11rb::NONE {
            return Ok(Application);
        }
        let reply = self
            .conn
            .get_property(false, id, atom, AtomEnum::ATOM, 0, 32)?
            .reply()?;
        if reply.type_ == x11rb::NONE {
            return Ok(Application);
        }
        if reply.type_ != u32::from(AtomEnum::ATOM)
            || reply.format != 32
            || reply.bytes_after != 0
            || reply.value.is_empty()
        {
            return Ok(Unverified);
        }
        let mut kind = Application;
        for atom in reply.value32().into_iter().flatten() {
            let next = match self.conn.get_atom_name(atom)?.reply()?.name.as_slice() {
                b"_NET_WM_WINDOW_TYPE_DESKTOP" => Desktop,
                b"_NET_WM_WINDOW_TYPE_DOCK" => {
                    let bounds = self.window_bounds(id)?;
                    let monitors = self
                        .conn
                        .randr_get_monitors(self.root, true)?
                        .reply()?
                        .monitors;
                    if !monitors.iter().any(|m| {
                        let area = Rect {
                            x: m.x.into(),
                            y: m.y.into(),
                            width: m.width.into(),
                            height: m.height.into(),
                        };
                        m.primary
                            && area.overlap_area(bounds)
                                == u64::from(bounds.width) * u64::from(bounds.height)
                    }) {
                        return Ok(Unverified);
                    }
                    PrimaryTaskbar
                }
                _ => continue,
            };
            if kind != Application && kind != next {
                return Ok(Unverified);
            }
            kind = next;
        }
        Ok(kind)
    }

    // _NET_ACTIVE_WINDOW can still name a client after it lost keyboard focus.
    pub(super) fn raw_focus_id(&self) -> XResult<Option<Window>> {
        let id = self.conn.get_input_focus()?.reply()?.focus;
        Ok((id > 1 && id != self.root).then_some(id))
    }

    pub(super) fn focus_id(&self) -> XResult<Option<Window>> {
        if let Some(id) = self.raw_focus_id()? {
            return Ok(Some(id));
        }
        // Metadata only. A window manager hint cannot authorize input.
        Ok(self
            .property(self.root, b"_NET_ACTIVE_WINDOW", AtomEnum::WINDOW)?
            .first()
            .copied()
            .filter(|&id| id > 1 && id != self.root))
    }

    fn property(&self, id: Window, name: &[u8], kind: AtomEnum) -> XResult<Vec<u32>> {
        let atom = self.conn.intern_atom(true, name)?.reply()?.atom;
        if atom == x11rb::NONE {
            return Ok(Vec::new());
        }
        let reply = self
            .conn
            .get_property(false, id, atom, kind, 0, 64)?
            .reply()?;
        if reply.type_ != u32::from(kind) || reply.bytes_after != 0 {
            return Ok(Vec::new());
        }
        Ok(reply.value32().into_iter().flatten().collect())
    }

    pub(super) fn manager_visible(&self, id: Window, app: &str, source: Rect) -> XResult<bool> {
        let Some(attrs) = skip_missing_window(self.conn.get_window_attributes(id)?.reply())? else {
            return Ok(false);
        };
        if attrs.class != WindowClass::INPUT_OUTPUT || attrs.map_state != MapState::VIEWABLE {
            return Ok(false);
        }
        let hidden = self
            .conn
            .intern_atom(true, b"_NET_WM_STATE_HIDDEN")?
            .reply()?
            .atom;
        let minimized = hidden != x11rb::NONE
            && self
                .property(id, b"_NET_WM_STATE", AtomEnum::ATOM)?
                .contains(&hidden);
        let desktop = self.property(id, b"_NET_WM_DESKTOP", AtomEnum::CARDINAL)?;
        let cloaked = if let [workspace] = desktop.as_slice()
            && *workspace != u32::MAX
        {
            matches!(self.property(self.root, b"_NET_CURRENT_DESKTOP", AtomEnum::CARDINAL)?.as_slice(),
                [current] if current != workspace)
        } else {
            false
        };
        Ok(VisibleWindow {
            app,
            bounds: self.window_bounds(id).ok(),
            visible: true,
            minimized,
            cloaked,
        }
        .protects(source))
    }

    pub(super) fn password_manager_visible(&self, source: Rect) -> XResult<bool> {
        // Include unmanaged windows on bare X servers and clients inside
        // window manager frames. Pipeline class reads without fetching titles.
        let mut ids = self.conn.query_tree(self.root)?.reply()?.children;
        if let Ok(Some(clients)) = self.client_list() {
            ids.extend(clients);
        } else {
            // A non-EWMH window manager can still reparent clients into
            // decoration frames. Inspect the direct children of those frames.
            let trees = ids
                .iter()
                .map(|&id| self.conn.query_tree(id))
                .collect::<Result<Vec<_>, _>>()?;
            for tree in trees {
                if let Some(frame) = skip_missing_window(tree.reply())? {
                    ids.extend(frame.children);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        let mut classes = Vec::with_capacity(ids.len());
        for id in ids {
            classes.push((
                id,
                self.conn
                    .get_property(false, id, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 4096)?,
            ));
        }
        for (id, class) in classes {
            if let Some(reply) = skip_missing_window(class.reply())?
                && let (_, Some(app)) = parse_class(&reply)
                && is_password_manager(&app)
                && self.manager_visible(id, &app, source)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn client_list(&self) -> Result<Option<Vec<Window>>, DesktopError> {
        let c = self.conn;
        let atom = c
            .intern_atom(true, b"_NET_CLIENT_LIST")
            .map_err(backend)?
            .reply()
            .map_err(backend)?
            .atom;
        if atom == x11rb::NONE {
            return Ok(None);
        }
        let reply = c
            .get_property(false, self.root, atom, AtomEnum::WINDOW, 0, u32::MAX)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        if reply.type_ == x11rb::NONE {
            return Ok(None);
        }
        if reply.type_ != u32::from(AtomEnum::WINDOW)
            || reply.format != 32
            || reply.bytes_after != 0
        {
            return Err(DesktopError::Unavailable(
                "Invalid X11 _NET_CLIENT_LIST".into(),
            ));
        }
        Ok(Some(reply.value32().into_iter().flatten().collect()))
    }

    pub(super) fn wm_class(&self, id: Window) -> XResult<(Option<String>, Option<String>)> {
        let reply = self
            .conn
            .get_property(false, id, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 4096)?
            .reply()?;
        Ok(parse_class(&reply))
    }

    pub(super) fn window_bounds(&self, id: Window) -> XResult<Rect> {
        let geom = self.conn.get_geometry(id)?;
        let pos = self.conn.translate_coordinates(id, self.root, 0, 0)?;
        let (geom, pos) = (geom.reply()?, pos.reply()?);
        if !pos.same_screen || geom.root != self.root {
            return Err("window on another X screen".into());
        }
        Ok(Rect {
            x: pos.dst_x.into(),
            y: pos.dst_y.into(),
            width: geom.width.into(),
            height: geom.height.into(),
        })
    }

    fn identity(&self, id: Window) -> XResult<WindowIdentity> {
        let (instance, class) = self.wm_class(id)?;
        Ok(self.client_identity(id, class.or(instance)))
    }

    pub(super) fn client_identity(&self, id: Window, app: Option<String>) -> WindowIdentity {
        let pid = || {
            let atom = self
                .conn
                .intern_atom(true, b"_NET_WM_PID")
                .ok()?
                .reply()
                .ok()?
                .atom;
            if atom == x11rb::NONE {
                return None;
            }
            let reply = self
                .conn
                .get_property(false, id, atom, AtomEnum::CARDINAL, 0, 1)
                .ok()?
                .reply()
                .ok()?;
            if reply.bytes_after != 0 || reply.type_ != u32::from(AtomEnum::CARDINAL) {
                return None;
            }
            reply.value32()?.next().filter(|p| *p != 0)
        };
        let process_id = pid();
        // Field 22 is process start time. The comm field can contain spaces and ')'.
        let lifetime = process_id.and_then(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()?
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(19)
                .map(str::to_owned)
        });
        WindowIdentity {
            id: id.to_string(),
            app,
            process_id,
            lifetime,
        }
    }
}

impl X11Desktop {
    // Translate the intended root pixel through the topmost input child at
    // each level. A WM frame and child widgets can surround the actual client.
    pub(super) fn window_at(
        &self,
        (x, y): (i32, i32),
        foreground: &WindowIdentity,
    ) -> XResult<Option<WindowIdentity>> {
        let (x, y) = (x.try_into()?, y.try_into()?);
        let focused: Window = foreground.id.parse()?;
        let mut current = self.root;
        let mut path = Vec::new();
        loop {
            let pos = self
                .conn
                .translate_coordinates(self.root, current, x, y)?
                .reply()?;
            if !pos.same_screen {
                return Ok(None);
            }
            if pos.child == x11rb::NONE {
                break;
            }
            if pos.child == focused {
                return Ok(Some(foreground.clone()));
            }
            current = pos.child;
            path.push(current);
        }
        if path.is_empty()
            || ScreenKey::new(self.screen, self.root)
                .huds()
                .owner(path[0])
                .is_some()
        {
            return Ok(None);
        }
        let windows = self.windows();
        let clients = windows.client_list()?.unwrap_or_default();
        let managed = path.iter().copied().find(|id| clients.contains(id));
        let privacy = self.core.privacy();
        for id in path {
            if managed.is_some_and(|client| client != id) {
                continue;
            }
            let (instance, mut class) = windows.wm_class(id)?;
            if managed.is_none() && class.is_none() {
                if let Ok(atom) = self.conn.intern_atom(true, b"_NET_WM_NAME")
                    && let Ok(reply) = atom.reply()
                    && reply.atom != x11rb::NONE
                    && let Ok(prop) =
                        self.conn
                            .get_property(false, id, reply.atom, AtomEnum::ANY, 0, 256)
                    && let Ok(Some(name)) = skip_missing_window(prop.reply())
                    && decode_text_property(&name)
                        .is_some_and(|title| title.eq_ignore_ascii_case("gnome-shell"))
                {
                    class = Some("gnome-shell".to_owned());
                } else {
                    continue;
                }
            }
            if windows.visibility(
                id,
                ObservationAllowlist(&privacy),
                class.as_deref(),
                instance.as_deref(),
            )? != VisibilityOutcome::Allowed
            {
                return Ok(None);
            }
            return Ok(Some(windows.client_identity(id, class.or(instance))));
        }
        Ok(None)
    }

    pub(super) fn check_target(&self, target: &TargetBinding) -> XResult<CheckResult> {
        use CheckResult::{Changed, Unavailable};
        let id = target.observation.observation_id.get();
        let Some(meta) = self
            .core
            .metadata()
            .into_iter()
            .find(|m| m.observation_id == id)
        else {
            return Ok(Unavailable);
        };
        // Owner numbers revisions. Bind its pin to the original monitor list
        // and reject a RandR change even if it reused every output name.
        if self.displays()? != meta.monitors
            || self
                .topology
                .lock()
                .unwrap()
                .since
                .is_some_and(|since| meta.captured_at < since)
        {
            return Ok(Changed);
        }
        let pin = &target.evidence;
        let Some(foreground) = &pin.foreground else {
            return Ok(Unavailable);
        };
        // A newly mapped window can change source coverage without changing
        // keyboard focus. Recheck the original source before the input edge.
        let coverage = self.check_app_exclusion(meta.bounds, &[]);
        if coverage != CheckResult::Matched {
            return Ok(coverage);
        }
        let focus: Window = foreground.id.parse()?;
        let windows = self.windows();
        if !windows.focus_within(focus)? {
            return Ok(Changed);
        }
        let attrs = self.conn.get_window_attributes(focus)?;
        let foreground = windows.identity(focus)?;
        if attrs.reply()?.map_state != MapState::VIEWABLE {
            return Ok(Changed);
        }
        let geometry = WindowGeometry {
            outer_bounds: windows.window_bounds(focus)?,
            visible_frame_bounds: None,
        };
        let mut hit = None;
        let sample = target.anchor.map(|anchor| viewport::ResolvedPoint {
            anchor,
            region: None,
        });
        if let Some(point) = &sample {
            if pin.hit.is_none() {
                return Ok(Unavailable);
            }
            let (x, y) = point.anchor;
            if !meta.bounds.contains(x, y) || !meta.monitors.iter().any(|m| m.bounds.contains(x, y))
            {
                return Ok(Changed);
            }
            hit = self.window_at(point.anchor, &foreground)?;
            if hit.is_none() {
                return Ok(Changed);
            }
        }
        let binding = self.binding();
        let live = SurfaceEvidence {
            binding: binding.reference,
            topology_revision: pin.topology_revision,
            layout_revision: pin.layout_revision,
            source_revision: self.source_revision(id),
            foreground: Some(foreground),
            geometry: Some(geometry),
            hit,
        };
        Ok(target.check(binding.kind, None, &live, sample.as_ref()))
    }

    pub(super) fn coverage(
        &self,
        source: Rect,
        policy: ObservationAllowlist<'_>,
    ) -> XResult<VisibilityOutcome> {
        use VisibilityOutcome::{Allowed, UnverifiedIdentity};
        let region = IntRect::from_xywh(source.x, source.y, source.width, source.height)
            .ok_or("source bounds")?;
        let c = &self.conn;
        let huds = ScreenKey::new(self.screen, self.root).huds();
        let children = c.query_tree(self.root)?.reply()?.children;
        // EWMH identifies reparented clients. The root stack also contains
        // unmanaged windows, including menus and override-redirect popups.
        let mut framed = Vec::new();
        let windows = self.windows();
        for client in windows.client_list()?.unwrap_or_default() {
            if children.contains(&client)
                || c.get_window_attributes(client)?.reply()?.map_state != MapState::VIEWABLE
            {
                continue;
            }
            let mut frame = client;
            while !children.contains(&frame) {
                frame = c.query_tree(frame)?.reply()?.parent;
                if frame == self.root || frame == x11rb::NONE {
                    return Ok(UnverifiedIdentity);
                }
            }
            framed.push((frame, client));
        }
        let mut pending = Vec::new();
        for id in children {
            if !huds
                .windows
                .iter()
                .flat_map(HudWindows::surfaces)
                .any(|w| w == id)
            {
                pending.push((id, c.get_window_attributes(id)?, c.get_geometry(id)?));
            }
        }
        // Wallpaper can be drawn directly on the root, with no desktop
        // client to enumerate. Only proven opaque pixels can hide it.
        let root = &c.setup().roots[self.screen];
        let mut gaps = Vec::new();
        let opacity = if policy.0.has_allowlist() && !policy.0.allow_desktop {
            gaps.push(region);
            c.intern_atom(false, b"_NET_WM_WINDOW_OPACITY")?
                .reply()?
                .atom
        } else {
            x11rb::NONE
        };
        let mut result = Allowed;
        for (id, attrs, geom) in pending {
            let attrs = attrs.reply()?;
            if attrs.class != WindowClass::INPUT_OUTPUT || attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let geom = geom.reply()?;
            if geom.root != self.root {
                return Ok(UnverifiedIdentity);
            }
            let area = window_area(&geom)?;
            if region.intersect(&area).is_none() {
                continue;
            }
            if !gaps.is_empty() && attrs.visual == root.root_visual && geom.depth == root.root_depth
            {
                for rect in capture::contributing_shape(c, opacity, id, &geom, area, region, &gaps)?
                {
                    capture::subtract(&mut gaps, rect);
                }
            }
            let clients = framed
                .iter()
                .filter_map(|&(frame, client)| (frame == id).then_some(client));
            let mut identified = false;
            for client in clients.chain([id]) {
                let (instance, class) = windows.wm_class(client)?;
                // A bare decoration frame may lack a class. Every client
                // inside it still needs its own identity.
                if class.is_none() {
                    if client != id || !identified {
                        result = UnverifiedIdentity;
                    }
                    continue;
                }
                identified = true;
                let outcome =
                    windows.visibility(client, policy, class.as_deref(), instance.as_deref())?;
                if outcome != Allowed {
                    return Ok(outcome);
                }
            }
        }
        if result == Allowed && !gaps.is_empty() {
            return Ok(VisibilityOutcome::NotAllowlisted);
        }
        Ok(result)
    }
}
