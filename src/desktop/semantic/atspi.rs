//! Linux AT-SPI2. The parent module gates this file on `tray` or `wayland`.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    os::unix::fs::FileTypeExt,
};

use serde::{Serialize, de::DeserializeOwned};
use tokio::time::{timeout, timeout_at};
use zbus::{Address, Connection, OwnedObjectPath, OwnedVariant, connection::Builder};

use super::{
    Arc, BackgroundDiscovery, BackgroundPressOutcome, BackgroundTargetBinding, BoxFuture,
    DesktopError, EntryEvidence, EntryReason, EntrySource, EntryState, Instant, PressFence, Rect,
    STATELESS_TIMEOUT, SemanticNode, SemanticProvider, SemanticSnapshot, SnapshotBuilder,
    SnapshotLimits, SurfaceBindingRef, WindowIdentity,
    buttons::{self, Buttons},
};
use crate::{
    control::EntryEvidenceRef,
    desktop::{driver, x11},
    session::{self, Session},
};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const ACTION: &str = "org.a11y.atspi.Action";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";

// AtspiRole and the first word of AtspiStateType in atspi-constants.h.
const PASSWORD_TEXT: u32 = 40;
const PUSH_BUTTON: u32 = 43;
const APPLICATION: u32 = 75;
const HTML_CONTAINER: u32 = 25;
const EMBEDDED: u32 = 78;
const DOCUMENT_FRAME: u32 = 82;
const DOCUMENT_WEB: u32 = 95;
const TEXT: u32 = 61;
const ENTRY: u32 = 79;
const INVALID: u32 = 1;
const ACTIVE: u32 = 1 << 1;
const DEFUNCT: u32 = 1 << 6;
const EDITABLE: u32 = 1 << 7;
const ENABLED: u32 = 1 << 8;
const FOCUSED: u32 = 1 << 12;
const SHOWING: u32 = 1 << 25;
const STALE: u32 = 1 << 27;
const VISIBLE: u32 = 1 << 30;
const ON_SCREEN: u32 = VISIBLE | SHOWING;

struct AtSpi {
    clock_origin: Instant,
    address: Option<Address>,
    x11: bool,
}

pub(super) fn provider(clock_origin: Instant) -> Option<Arc<dyn SemanticProvider>> {
    let x11 = match session::resolve() {
        session::Outcome::Ready { control, .. } => control.backend == Session::X11,
        _ => std::env::var_os("DISPLAY").is_some(),
    };
    provider_for(clock_origin, x11)
}

pub(in crate::desktop) fn provider_for(
    clock_origin: Instant,
    x11: bool,
) -> Option<Arc<dyn SemanticProvider>> {
    use zbus::address::{Transport, transport::UnixSocket};

    // Don't block Session construction on a handshake or service activation.
    let address = std::env::var("AT_SPI_BUS_ADDRESS")
        .ok()
        .map(|s| s.parse::<Address>())
        .transpose()
        .ok()?;
    let endpoint = address.clone().or_else(|| Address::session().ok())?;
    if let Transport::Unix(unix) = endpoint.transport()
        && let UnixSocket::File(path) = unix.path()
        && !path.metadata().ok()?.file_type().is_socket()
    {
        return None;
    }
    Some(Arc::new(AtSpi {
        clock_origin,
        address,
        x11,
    }))
}

#[derive(Clone)]
struct Accessible {
    bus: Connection,
    destination: String,
    path: OwnedObjectPath,
}

struct NodeInfo {
    role: u32,
    protected: bool,
    web: bool,
}

impl NodeInfo {
    fn require_button(&self) -> Result<(), DesktopError> {
        if self.protected {
            return Err(buttons::protected());
        }
        if self.web {
            return Err(super::web_content());
        }
        if self.role != PUSH_BUTTON {
            return Err(super::stale_button());
        }
        Ok(())
    }
}

impl Accessible {
    async fn call<T: DeserializeOwned + zbus::Type>(
        &self,
        interface: &str,
        method: &str,
        args: &(impl Serialize + zbus::DynamicType),
    ) -> zbus::Result<T> {
        self.bus
            .call_method(
                Some(self.destination.as_str()),
                self.path.as_str(),
                Some(interface),
                method,
                args,
            )
            .await?
            .body()
            .deserialize()
    }

    async fn property<T: TryFrom<OwnedVariant, Error = zbus::Error>>(
        &self,
        name: &str,
    ) -> zbus::Result<T> {
        self.call(
            "org.freedesktop.DBus.Properties",
            "Get",
            &(ACCESSIBLE, name),
        )
        .await
        .and_then(T::try_from)
    }

    async fn children(&self) -> zbus::Result<Range<i32>> {
        let count = self.property::<i32>("ChildCount").await?;
        if count < 0 {
            return Err(zbus::Error::InvalidReply);
        }
        Ok(0..count)
    }

    async fn child(&self, index: i32) -> zbus::Result<Self> {
        let (destination, path): (String, OwnedObjectPath) =
            self.call(ACCESSIBLE, "GetChildAtIndex", &index).await?;
        // An embedded application is outside the checked application identity.
        if destination.is_empty() {
            return Err(zbus::Error::InvalidReply);
        }
        let mut child = Self {
            bus: self.bus.clone(),
            destination,
            path,
        };
        if self.destination != REGISTRY && child.destination != self.destination {
            if !self.destination.starts_with(':') || child.owner().await? != self.destination {
                return Err(zbus::Error::InvalidReply);
            }
            child.destination.clone_from(&self.destination);
        }
        Ok(child)
    }

    async fn state(&self) -> zbus::Result<u32> {
        let words: Vec<u32> = self.call(ACCESSIBLE, "GetState", &()).await?;
        match words.first() {
            Some(&flags) if flags & (INVALID | DEFUNCT | STALE) == 0 => Ok(flags),
            _ => Err(zbus::Error::InvalidReply),
        }
    }

    async fn info(&self) -> zbus::Result<NodeInfo> {
        let role = self.call(ACCESSIBLE, "GetRole", &()).await?;
        if role == PASSWORD_TEXT {
            return Ok(NodeInfo {
                role,
                protected: true,
                web: false,
            });
        }
        // AT-SPI has no PROTECTED state bit. Some bridges expose protection
        // as an object attribute. SENSITIVE just means interactive.
        let attrs: HashMap<String, String> = self.call(ACCESSIBLE, "GetAttributes", &()).await?;
        let protected = attrs
            .get("text-input-type")
            .is_some_and(|v| v.eq_ignore_ascii_case("password"))
            || match attrs.get("protected").map(String::as_str) {
                None => false,
                Some(v) if v == "1" || v.eq_ignore_ascii_case("true") => true,
                Some(v) if v == "0" || v.eq_ignore_ascii_case("false") => false,
                _ => return Err(zbus::Error::InvalidReply),
            };
        // Some bridges flatten the document away but retain HTML metadata.
        let web = matches!(
            role,
            HTML_CONTAINER | EMBEDDED | DOCUMENT_FRAME | DOCUMENT_WEB
        ) || attrs.contains_key("tag")
            || attrs.contains_key("html-tag")
            || attrs.get("toolkit").is_some_and(|toolkit| {
                matches!(
                    toolkit.to_ascii_lowercase().as_str(),
                    "chromium" | "electron" | "blink" | "webkit" | "gecko"
                )
            });
        Ok(NodeInfo {
            role,
            protected,
            web,
        })
    }

    async fn owner(&self) -> zbus::Result<String> {
        self.bus
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetNameOwner",
                &self.destination,
            )
            .await?
            .body()
            .deserialize()
    }

    async fn owner_pid(&self) -> zbus::Result<u32> {
        self.bus
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &self.destination,
            )
            .await?
            .body()
            .deserialize()
    }

    // The bus identifies the application process, not a particular top-level
    // window. Require matching screen coordinates as well as the X11 PID.
    async fn x11_window(&self, excluded: &[String]) -> zbus::Result<WindowIdentity> {
        let pid = self.owner_pid().await?;
        let bounds = self.bounds().await.ok_or(zbus::Error::InvalidReply)?;
        let (window, native) = x11::foreground(excluded)
            .await
            .ok_or(zbus::Error::InvalidReply)?;
        if window.process_id != Some(pid) || !native.matches(bounds) {
            return Err(zbus::Error::InvalidReply);
        }
        Ok(window)
    }

    // The AT-SPI Action interface has arbitrary provider-defined operations.
    // Accept only an unambiguous primary press on a push button.
    async fn press_index(&self) -> zbus::Result<Option<i32>> {
        let count: OwnedVariant = self
            .call(
                "org.freedesktop.DBus.Properties",
                "Get",
                &(ACTION, "NActions"),
            )
            .await?;
        let count = i32::try_from(count)?;
        if !(1..=16).contains(&count) {
            return Ok(None);
        }
        let mut primary = None;
        for index in 0..count {
            let name: String = self.call(ACTION, "GetName", &index).await?;
            if ["click", "press", "activate"]
                .iter()
                .any(|action| name.eq_ignore_ascii_case(action))
                && primary.replace(index).is_some()
            {
                return Ok(None);
            }
        }
        Ok(primary)
    }

    async fn do_action(&self, index: i32) -> zbus::Result<bool> {
        self.call(ACTION, "DoAction", &index).await
    }

    async fn bounds(&self) -> Option<Rect> {
        // Component is optional. Only request screen coordinates.
        let (x, y, width, height): (i32, i32, i32, i32) = self
            .call("org.a11y.atspi.Component", "GetExtents", &0u32)
            .await
            .ok()?;
        (x != i32::MIN && y != i32::MIN && width > 0 && height > 0).then_some(Rect {
            x,
            y,
            width: width as u32,
            height: height as u32,
        })
    }
}

// Fetch one reference at a time. GetChildren can materialize an entire
// unbounded array even if the caller only has room for one more node.
struct Walk {
    root: Option<Accessible>,
    parents: Vec<(Accessible, u32, Range<i32>)>,
    visited: HashSet<(String, OwnedObjectPath)>,
    remaining: usize,
    truncated: bool,
}

impl Walk {
    fn new(root: Accessible, limit: usize) -> Self {
        Self {
            root: Some(root),
            parents: Vec::new(),
            visited: HashSet::new(),
            remaining: limit,
            truncated: false,
        }
    }

    async fn next_ref(&mut self) -> zbus::Result<Option<(Accessible, Option<u32>)>> {
        if let Some(root) = self.root.take() {
            return Ok(Some((root, None)));
        }
        while let Some((parent, id, children)) = self.parents.last_mut() {
            if let Some(index) = children.next() {
                return Ok(Some((parent.child(index).await?, Some(*id))));
            }
            self.parents.pop();
        }
        Ok(None)
    }

    async fn next(
        &mut self,
        require_active: bool,
    ) -> zbus::Result<Option<(Accessible, Option<u32>, u32)>> {
        // Hidden and repeated references consume the same traversal budget.
        while self.remaining > 0 {
            let Some((node, parent)) = self.next_ref().await? else {
                return Ok(None);
            };
            self.remaining -= 1;
            if !self
                .visited
                .insert((node.destination.clone(), node.path.clone()))
            {
                self.truncated = true;
                continue;
            }
            let flags = node.state().await?;
            if require_active
                && parent.is_none()
                && flags & (ACTIVE | ON_SCREEN) != ACTIVE | ON_SCREEN
            {
                return Err(zbus::Error::InvalidReply);
            }
            if !require_active || flags & ON_SCREEN == ON_SCREEN {
                return Ok(Some((node, parent, flags)));
            }
        }
        self.truncated = true;
        Ok(None)
    }

    async fn descend(&mut self, node: Accessible, id: u32) -> zbus::Result<()> {
        let children = node.children().await?;
        self.parents.push((node, id, children));
        Ok(())
    }
}

impl AtSpi {
    // Each operation opens its own connection. A cancelled traversal drops
    // all outstanding work without sharing a queue with the entry probe.
    async fn connect(&self) -> zbus::Result<Connection> {
        let address = match &self.address {
            Some(address) => address.clone(),
            None => Connection::session()
                .await?
                .call_method(
                    Some("org.a11y.Bus"),
                    "/org/a11y/bus",
                    Some("org.a11y.Bus"),
                    "GetAddress",
                    &(),
                )
                .await?
                .body()
                .deserialize::<&str>()?
                .parse()?,
        };
        Builder::address(address).build().await
    }

    async fn active_window(
        &self,
        identify: bool,
        snapshot_exclusions: Option<&[String]>,
    ) -> zbus::Result<(Accessible, WindowIdentity)> {
        let registry = Accessible {
            bus: self.connect().await?,
            destination: REGISTRY.into(),
            path: ROOT.try_into()?,
        };
        for i in registry.children().await? {
            let app = registry.child(i).await?;
            for j in app.children().await? {
                let window = app.child(j).await?;
                if window.state().await? & (ACTIVE | ON_SCREEN) != ACTIVE | ON_SCREEN {
                    continue;
                }
                let identity = WindowIdentity {
                    id: format!("{}{}", window.destination, window.path),
                    // Only the registered application's name, never its window title.
                    app: if identify {
                        Some(app.property("Name").await?)
                    } else {
                        None
                    },
                    process_id: None,
                    lifetime: None,
                };
                if self.x11
                    && let Some(excluded) = snapshot_exclusions
                {
                    if super::app_excluded(excluded, || identity.app.as_deref()) {
                        return Err(zbus::Error::InvalidReply);
                    }
                    // Some window managers advertise their offscreen helper as ACTIVE.
                    // Only traverse the root with native foreground PID and geometry.
                    let Ok(native) = window.x11_window(excluded).await else {
                        continue;
                    };
                    return Ok((window, native));
                }
                return Ok((window, identity));
            }
        }
        Err(zbus::Error::InvalidReply)
    }

    async fn traverse(root: Accessible, builder: &mut SnapshotBuilder) -> zbus::Result<()> {
        let mut walk = Walk::new(root, builder.limits.nodes);
        let mut id = 0;
        while builder.can_continue() {
            let Some((node, parent, flags)) = walk.next(true).await? else {
                break;
            };
            let protected = node.info().await?.protected;
            let role = node.call(ACCESSIBLE, "GetRoleName", &()).await?;
            let name = if protected || flags & EDITABLE != 0 {
                None
            } else {
                Some(node.property::<String>("Name").await?).filter(|s| !s.is_empty())
            };
            id += 1;
            let item = SemanticNode {
                id,
                parent,
                role,
                protected,
                name,
                bounds: node.bounds().await,
            };
            let state = if protected {
                EntryState::Protected
            } else {
                EntryState::Unavailable
            };
            if builder.push(item, state) {
                walk.descend(node, id).await?;
            }
        }
        builder.snapshot.truncated |= walk.truncated;
        Ok(())
    }

    async fn probe(&self) -> zbus::Result<Option<(Option<WindowIdentity>, EntryState)>> {
        let (root, window) = self.active_window(false, None).await?;
        let mut walk = Walk::new(root.clone(), 256);
        while let Some((node, _, flags)) = walk.next(true).await? {
            let NodeInfo {
                role, protected, ..
            } = node.info().await?;
            if flags & FOCUSED != 0 {
                if protected {
                    // X11 already sampled the foreground. Waiting for another
                    // XID lookup could lose confirmed protection to the deadline.
                    let window = (!self.x11).then_some(window);
                    return Ok(Some((window, EntryState::Protected)));
                }
                // The top-level window can lose activation while a toolkit
                // still reports focus on its last editable child.
                const REQUIRED: u32 = FOCUSED | EDITABLE | ENABLED | ON_SCREEN;
                if matches!(role, TEXT | ENTRY)
                    && flags & REQUIRED == REQUIRED
                    && root.state().await? & (ACTIVE | ON_SCREEN) == ACTIVE | ON_SCREEN
                    && node.state().await? & REQUIRED == REQUIRED
                {
                    let window = if self.x11 {
                        root.x11_window(&[]).await?
                    } else {
                        window
                    };
                    return Ok(Some((Some(window), EntryState::Clear)));
                }
                return Ok(None);
            }
            if !protected {
                walk.descend(node, 0).await?;
            }
        }
        Ok(None)
    }
}

fn unavailable(_: zbus::Error) -> DesktopError {
    DesktopError::Unavailable("AT-SPI2 button lookup unavailable".into())
}

struct Button {
    binding: BackgroundTargetBinding,
    node: Accessible,
    index: i32,
}

impl AtSpi {
    async fn application(
        &self,
        name: &str,
        excluded: &[String],
    ) -> Result<Accessible, DesktopError> {
        super::check_application(name, excluded)?;
        let registry = Accessible {
            bus: self.connect().await.map_err(unavailable)?,
            destination: REGISTRY.into(),
            path: ROOT.try_into().map_err(unavailable)?,
        };
        let mut found = None;
        let apps = registry.children().await.map_err(unavailable)?;
        if apps.len() > buttons::MAX_NODES {
            return Err(buttons::incomplete());
        }
        for i in apps {
            let mut app = registry.child(i).await.map_err(unavailable)?;
            // Pin the unique connection before reading any application data.
            app.destination = app.owner().await.map_err(unavailable)?;
            let info = app.info().await.map_err(unavailable)?;
            if info.role != APPLICATION
                || info.protected
                || app.property::<String>("Name").await.map_err(unavailable)? != name
            {
                continue;
            }
            if info.web {
                return Err(super::web_content());
            }
            if found.replace(app).is_some() {
                return Err(buttons::multiple());
            }
        }
        found.ok_or_else(|| DesktopError::Unavailable("AT-SPI2 application unavailable".into()))
    }

    async fn buttons(
        &self,
        application: &str,
        label: Option<&str>,
        excluded: &[String],
    ) -> Result<Buttons<Button>, DesktopError> {
        let privacy = driver::semantic_privacy().ok_or_else(buttons::incomplete)?;
        if driver::semantic_protected(application) || (!self.x11 && !privacy.is_default()) {
            return Err(buttons::incomplete());
        }
        let app = self.application(application, excluded).await?;
        let pid = app.owner_pid().await.map_err(unavailable)?;
        let mut result = Buttons::new(application, label);
        let mut candidates = Vec::new();
        let mut remaining = buttons::MAX_NODES;
        let windows = app.children().await.map_err(unavailable)?;
        if windows.len() > remaining {
            return Err(buttons::incomplete());
        }
        let mut x11_bounds = Vec::new();
        let unidentified = || DesktopError::Unavailable("AT-SPI2 window unavailable".into());
        for index in windows {
            let window = app.child(index).await.map_err(unavailable)?;
            if self.x11 && (!excluded.is_empty() || !privacy.is_default()) {
                x11_bounds.push(window.bounds().await.ok_or_else(unidentified)?);
            }
            let id = format!("{}{}", window.destination, window.path);
            let mut walk = Walk::new(window, remaining);
            while let Some((node, _, flags)) = walk.next(false).await.map_err(unavailable)? {
                let info = node.info().await.map_err(unavailable)?;
                if info.protected {
                    return Err(buttons::protected());
                }
                if info.web {
                    result.web = true;
                    continue;
                }
                if flags & ON_SCREEN != ON_SCREEN {
                    continue;
                }
                if info.role == PUSH_BUTTON && flags & (ENABLED | EDITABLE) == ENABLED {
                    candidates.push((id.clone(), node.clone()));
                }
                walk.descend(node, 0).await.map_err(unavailable)?;
            }
            if walk.truncated {
                return Err(buttons::incomplete());
            }
            remaining = walk.remaining;
        }
        // A registered AT-SPI name can differ from both WM_CLASS fields.
        // Check all windows before requesting even the first button label.
        if !x11_bounds.is_empty() {
            x11::check_background_windows(pid, x11_bounds, excluded)
                .await
                .ok_or_else(unidentified)?;
        }
        for (id, node) in candidates {
            let Some(index) = node.press_index().await.map_err(unavailable)? else {
                continue;
            };
            node.info().await.map_err(unavailable)?.require_button()?;
            let name: String = node.property("Name").await.map_err(unavailable)?;
            let binding = BackgroundTargetBinding {
                application: application.to_owned(),
                pid,
                label: name.clone(),
                window_id: Some(id),
                element_token: format!("{}{}#{index}", node.destination, node.path),
                destructive_or_ambiguous: false,
                webview_interior: false,
            };
            result.consider(
                &name,
                Button {
                    binding,
                    node,
                    index,
                },
            )?;
        }
        Ok(result)
    }

    async fn checked_button(
        &self,
        binding: &BackgroundTargetBinding,
        excluded: &[String],
    ) -> Result<Button, DesktopError> {
        let button = self
            .buttons(&binding.application, Some(&binding.label), excluded)
            .await?
            .selected()?;
        if button.binding != *binding
            || button.node.owner_pid().await.map_err(unavailable)? != binding.pid
        {
            return Err(super::stale_button());
        }
        button
            .node
            .info()
            .await
            .map_err(unavailable)?
            .require_button()?;
        if button.node.state().await.map_err(unavailable)? & (ENABLED | ON_SCREEN | EDITABLE)
            != ENABLED | ON_SCREEN
            || button
                .node
                .property::<String>("Name")
                .await
                .map_err(unavailable)?
                != binding.label
            || button.node.press_index().await.map_err(unavailable)? != Some(button.index)
        {
            return Err(super::stale_button());
        }
        Ok(button)
    }
}

impl SemanticProvider for AtSpi {
    fn discover_buttons<'a>(
        &'a self,
        application: &'a str,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundDiscovery, DesktopError>> {
        Box::pin(async move { self.buttons(application, None, excluded).await?.discovery() })
    }

    fn resolve_press<'a>(
        &'a self,
        application: &'a str,
        label: &'a str,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundTargetBinding, DesktopError>> {
        Box::pin(async move {
            Ok(self
                .buttons(application, Some(label), excluded)
                .await?
                .selected()?
                .binding)
        })
    }

    fn recheck_press<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<(), DesktopError>> {
        Box::pin(async move { self.checked_button(binding, excluded).await.map(drop) })
    }

    fn press<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        self.press_fenced(
            binding,
            excluded,
            PressFence::new(Default::default(), Instant::now() + super::BUTTON_TIMEOUT),
        )
    }

    fn press_fenced<'a>(
        &'a self,
        binding: &'a BackgroundTargetBinding,
        excluded: &'a [String],
        fence: PressFence,
    ) -> BoxFuture<'a, Result<BackgroundPressOutcome, DesktopError>> {
        Box::pin(async move {
            let button = self.checked_button(binding, excluded).await?;
            if !fence.enter() {
                return Ok(BackgroundPressOutcome::NotDispatched);
            }
            Ok(match button.node.do_action(button.index).await {
                Ok(true) => BackgroundPressOutcome::AppliedUnverified,
                _ => BackgroundPressOutcome::Uncertain,
            })
        })
    }

    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        Box::pin(async move {
            // Leave time for the coordinator to revalidate a partial tree.
            let expires = Instant::now() + limits.timeout;
            let deadline = expires - limits.timeout / 10;
            let unavailable = || DesktopError::Unavailable("AT-SPI2 snapshot unavailable".into());
            let identify = async {
                if !self.x11 && driver::semantic_privacy().is_none_or(|p| !p.is_default()) {
                    return Err(zbus::Error::InvalidReply);
                }
                // X11 supplies WM_CLASS. Elsewhere the registered app name is
                // the only identity available before reading window content.
                self.active_window(!self.x11 || !excluded_apps.is_empty(), Some(excluded_apps))
                    .await
            };
            let Ok(Ok((root, window))) = timeout_at(deadline, identify).await else {
                return Err(unavailable());
            };
            let mut builder = SnapshotBuilder::new(
                binding,
                topology_revision,
                window,
                excluded_apps,
                limits,
                self.clock_origin,
            )?;
            let result = timeout_at(deadline, Self::traverse(root, &mut builder)).await;
            let mut sample = builder.finish();
            match result {
                Ok(Ok(())) => {}
                Err(_) if !sample.nodes.is_empty() => sample.truncated = true,
                _ => return Err(unavailable()),
            }
            if self.x11 {
                let current = timeout_at(expires, x11::foreground(excluded_apps)).await;
                let Ok(Some((window, bounds))) = current else {
                    return Err(unavailable());
                };
                if window != sample.window
                    || !sample
                        .nodes
                        .first()
                        .and_then(|n| n.bounds)
                        .is_some_and(|root| bounds.matches(root))
                {
                    return Err(unavailable());
                }
            }
            Ok(sample)
        })
    }

    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        Box::pin(async move {
            let unavailable = |reason| (None, EntryState::Unavailable, Some(reason));
            let (window, state, reason) = match timeout(STATELESS_TIMEOUT, self.probe()).await {
                Ok(Ok(Some((window, state)))) => (window, state, None),
                Ok(Ok(None)) => unavailable(EntryReason::Unsupported),
                Ok(Err(_)) => unavailable(EntryReason::QueryFailed),
                Err(_) => unavailable(EntryReason::Timeout),
            };
            Ok(EntryEvidence {
                window,
                sample: EntryEvidenceRef {
                    sampled_mono_us: self.clock_origin.elapsed().as_micros() as u64,
                    source: EntrySource::AtSpi,
                    state,
                    reason,
                },
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BINDING: SurfaceBindingRef = SurfaceBindingRef {
        surface_id: 9,
        binding_generation: 2,
    };
    const LIMITS: SnapshotLimits = SnapshotLimits {
        nodes: 16,
        depth: 4,
        string_bytes: 128,
        timeout: STATELESS_TIMEOUT,
    };

    #[tokio::test]
    async fn missing_bus_is_unavailable_for_both_operations() {
        let provider = AtSpi {
            clock_origin: Instant::now(),
            address: Some("unix:path=/dev/null".parse().unwrap()),
            x11: false,
        };
        assert!(matches!(
            provider.snapshot(BINDING, 8, &[], LIMITS).await,
            Err(DesktopError::Unavailable(_))
        ));
        let evidence = provider.focused_entry().await.unwrap();
        assert_eq!(evidence.sample.state, EntryState::Unavailable);
        assert_eq!(evidence.sample.source, EntrySource::AtSpi);
        assert_eq!(evidence.sample.reason, Some(EntryReason::QueryFailed));
        assert!(evidence.window.is_none());
    }

    // Only tray enables zbus/service. Exercise the actual wire calls on a
    // private bus, without inspecting or changing the workstation's focus.
    #[cfg(feature = "tray")]
    mod bus {
        use super::*;
        use crate::desktop::semantic::SemanticCoordinator;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            process::Command,
            sync::Notify,
        };

        const CONTROLS: [&str; 4] = ["/password", "/masked", "/editable", "/label"];

        #[derive(Default)]
        struct State {
            background: AtomicBool,
            duplicate: AtomicBool,
            protected: AtomicBool,
            web: AtomicBool,
            html_button: AtomicBool,
            button_reads: AtomicUsize,
            presses: AtomicUsize,
            focus: AtomicUsize,
            app_reads: AtomicUsize,
            window_reads: AtomicUsize,
            forbidden_reads: AtomicUsize,
            unidentified: AtomicBool,
            lose_focus: AtomicBool,
            cyclic: AtomicBool,
            stall: AtomicBool,
            stalled: Notify,
        }

        struct Item(&'static str, Arc<State>);

        impl Item {
            fn children(&self) -> &'static [&'static str] {
                match self.0 {
                    ROOT => &["/app"],
                    "/app" => &["/window"],
                    "/window" if self.1.background.load(Relaxed) => {
                        if self.1.duplicate.load(Relaxed) {
                            &["/button", "/second"]
                        } else if self.1.protected.load(Relaxed) {
                            &["/button", "/password"]
                        } else if self.1.web.load(Relaxed) {
                            &["/web"]
                        } else {
                            &["/button"]
                        }
                    }
                    "/web" => &["/button"],
                    "/window" if self.1.cyclic.load(Relaxed) => {
                        &["/window", "/hidden", "/offscreen", "/label", "/label"]
                    }
                    "/window" => &CONTROLS,
                    "/password" | "/masked" => {
                        self.1.forbidden_reads.fetch_add(1, Relaxed);
                        &["/secret"]
                    }
                    _ => &[],
                }
            }
        }

        #[zbus::interface(name = "org.a11y.atspi.Accessible")]
        impl Item {
            #[zbus(property)]
            fn child_count(&self) -> i32 {
                self.children().len() as i32
            }

            fn get_child_at_index(&self, index: i32) -> ((String, OwnedObjectPath),) {
                ((
                    "org.example.App".into(),
                    self.children()[index as usize].try_into().unwrap(),
                ),)
            }

            #[zbus(property)]
            fn name(&self) -> &str {
                match self.0 {
                    "/app" => {
                        self.1.app_reads.fetch_add(1, Relaxed);
                        if self.1.unidentified.load(Relaxed) {
                            " "
                        } else {
                            "Editor"
                        }
                    }
                    "/window" => {
                        self.1.window_reads.fetch_add(1, Relaxed);
                        "中文"
                    }
                    "/label" => "Done",
                    "/button" | "/second" => {
                        self.1.button_reads.fetch_add(1, Relaxed);
                        "Pause"
                    }
                    _ => {
                        self.1.forbidden_reads.fetch_add(1, Relaxed);
                        "secret"
                    }
                }
            }

            async fn get_state(&self) -> Vec<u32> {
                if self.0 == "/label" && self.1.stall.load(Relaxed) {
                    self.1.stalled.notify_one();
                    std::future::pending::<()>().await;
                }
                let flags = match self.0 {
                    "/window" if self.1.background.load(Relaxed) => 0,
                    "/window" => ACTIVE,
                    "/button" | "/second" => ENABLED,
                    "/editable" => EDITABLE | ENABLED,
                    _ => 0,
                };
                let focused = CONTROLS.get(self.1.focus.load(Relaxed)) == Some(&self.0);
                let visibility = match self.0 {
                    "/hidden" => 1 << 25,
                    "/offscreen" => 1 << 30,
                    _ => (1 << 25) | (1 << 30),
                };
                vec![flags | visibility | if focused { FOCUSED } else { 0 }, 0]
            }

            fn get_role(&self) -> u32 {
                match self.0 {
                    "/app" => 75,
                    "/button" | "/second" => 43,
                    "/web" => 95,
                    "/window" => 23,
                    "/password" => PASSWORD_TEXT,
                    "/label" => 29,
                    _ => ENTRY,
                }
            }

            fn get_role_name(&self) -> &str {
                match self.0 {
                    "/window" => "frame",
                    "/password" => "password text",
                    "/label" => "label",
                    _ => "entry",
                }
            }

            fn get_attributes(&self) -> HashMap<&str, &str> {
                if self.0 == "/button" && self.1.html_button.load(Relaxed) {
                    return HashMap::from([("tag", "button"), ("toolkit", "Chromium")]);
                }
                if self.0 == "/editable" && self.1.lose_focus.load(Relaxed) {
                    self.1.focus.store(0, Relaxed);
                }
                if self.0 == "/masked" {
                    HashMap::from([("protected", "true")])
                } else {
                    HashMap::new()
                }
            }
        }

        struct Button(Arc<State>);

        #[zbus::interface(name = "org.a11y.atspi.Action")]
        impl Button {
            #[zbus(property, name = "NActions")]
            fn count(&self) -> i32 {
                1
            }

            fn get_name(&self, index: i32) -> &str {
                assert_eq!(index, 0);
                "click"
            }

            fn do_action(&self, index: i32) -> bool {
                assert_eq!(index, 0);
                self.0.presses.fetch_add(1, Relaxed);
                true
            }
        }

        async fn fixture() -> Option<(tokio::process::Child, Connection, Arc<State>, AtSpi)> {
            let mut daemon = match Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .arg(format!(
                    "--address=unix:tmpdir={}",
                    std::env::temp_dir().display()
                ))
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                child => child.unwrap(),
            };
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .await
                .unwrap();
            let state = Arc::new(State::default());
            let mut service = Builder::address(address.trim())
                .name(REGISTRY)
                .name("org.example.App");
            for path in [
                ROOT,
                "/app",
                "/window",
                "/hidden",
                "/offscreen",
                "/button",
                "/second",
                "/web",
            ]
            .into_iter()
            .chain(CONTROLS)
            {
                service = service.serve_at(path, Item(path, state.clone()));
            }
            for path in ["/button", "/second"] {
                service = service.serve_at(path, Button(state.clone()));
            }
            let bus = service.build().await.unwrap();
            let provider = AtSpi {
                clock_origin: Instant::now(),
                address: Some(address.trim().parse().unwrap()),
                x11: false,
            };
            Some((daemon, bus, state, provider))
        }

        #[tokio::test]
        async fn background_button_uses_unique_bus_owner_without_an_active_window() {
            let Some((_daemon, bus, state, provider)) = fixture().await else {
                return;
            };
            state.background.store(true, Relaxed);
            assert!(provider.active_window(false, None).await.is_err());
            let coordinator = SemanticCoordinator::new(Arc::new(provider));
            let labels = coordinator.discover_buttons("Editor", &[]).await.unwrap();
            assert_eq!(labels.labels, ["Pause"]);
            let pin = coordinator
                .resolve_press("Editor", "Pause", &[])
                .await
                .unwrap();
            assert_eq!(pin.pid, std::process::id());
            assert!(
                pin.element_token
                    .contains(bus.unique_name().unwrap().as_str())
            );
            coordinator.recheck_press(&pin, &[]).await.unwrap();
            assert_eq!(
                coordinator.press(&pin, &[]).await.unwrap(),
                crate::desktop::semantic::BackgroundPressOutcome::AppliedUnverified
            );
            assert_eq!(state.presses.load(Relaxed), 1);
            assert_eq!(state.window_reads.load(Relaxed), 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
            let mut stale = pin.clone();
            stale.pid += 1;
            assert!(coordinator.recheck_press(&stale, &[]).await.is_err());
            assert!(coordinator.press(&stale, &[]).await.is_err());
            state.duplicate.store(true, Relaxed);
            assert!(
                coordinator
                    .resolve_press("Editor", "Pause", &[])
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("Multiple")
            );
            assert!(coordinator.press(&pin, &[]).await.is_err());
            assert_eq!(state.presses.load(Relaxed), 1);
        }

        #[tokio::test]
        async fn background_x11_refuses_unidentified_windows_before_button_names() {
            let Some((_daemon, _bus, state, mut provider)) = fixture().await else {
                return;
            };
            state.background.store(true, Relaxed);
            provider.x11 = true;
            let excluded = ["Private".into()];
            assert!(matches!(
                provider.discover_buttons("Editor", &excluded).await,
                Err(DesktopError::Unavailable(_))
            ));
            assert_eq!(state.button_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn background_refuses_protected_apps_and_web_content_before_button_names() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            state.background.store(true, Relaxed);
            let coordinator = SemanticCoordinator::new(Arc::new(provider));
            assert!(
                coordinator
                    .discover_buttons("Editor", &["EDITOR".into()])
                    .await
                    .is_err()
            );
            assert_eq!(state.app_reads.load(Relaxed), 0);
            state.protected.store(true, Relaxed);
            assert!(matches!(
                coordinator.resolve_press("Editor", "Pause", &[]).await,
                Err(DesktopError::Preflight(
                    crate::control::RefusalCode::ProtectedEntry
                ))
            ));
            assert!(coordinator.discover_buttons("Editor", &[]).await.is_err());
            state.protected.store(false, Relaxed);
            state.web.store(true, Relaxed);
            assert!(
                coordinator
                    .resolve_press("Editor", "Pause", &[])
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("WebView")
            );
            state.web.store(false, Relaxed);
            state.html_button.store(true, Relaxed);
            assert!(
                coordinator
                    .discover_buttons("Editor", &[])
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("WebView")
            );
            assert_eq!(state.button_reads.load(Relaxed), 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
            assert_eq!(state.presses.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn cycles_and_duplicates_do_not_hide_visible_siblings_or_expose_hidden_names() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            state.cyclic.store(true, Relaxed);
            let sample = provider.snapshot(BINDING, 8, &[], LIMITS).await.unwrap();
            assert!(sample.truncated);
            assert_eq!(sample.nodes.len(), 2);
            assert_eq!(sample.nodes[1].name.as_deref(), Some("Done"));
            assert_eq!(state.window_reads.load(Relaxed), 1);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn protection_precedes_names_and_descent() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            let sample = provider.snapshot(BINDING, 8, &[], LIMITS).await.unwrap();
            assert_eq!(sample.binding, BINDING);
            assert!(!sample.truncated);
            assert_eq!(sample.nodes.len(), 5);
            for node in &sample.nodes[1..=2] {
                assert!(node.protected && node.name.is_none());
                assert_eq!(node.parent, Some(sample.nodes[0].id));
            }
            assert!(sample.nodes[3].name.is_none());
            assert_eq!(sample.nodes[4].name.as_deref(), Some("Done"));
            assert!(!serde_json::to_string(&sample).unwrap().contains("secret"));
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
            assert_eq!(state.app_reads.load(Relaxed), 1);
        }

        #[tokio::test]
        async fn exclusions_are_checked_before_window_content() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            let excluded = [" EDITOR ".into()];
            for unknown in [false, true] {
                state.unidentified.store(unknown, Relaxed);
                assert!(matches!(
                    provider.snapshot(BINDING, 8, &excluded, LIMITS).await,
                    Err(DesktopError::Unavailable(_))
                ));
            }
            assert_eq!(state.app_reads.load(Relaxed), 2);
            assert_eq!(state.window_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn node_depth_and_string_limits_truncate() {
            let Some((_daemon, _bus, _state, provider)) = fixture().await else {
                return;
            };
            for (limits, count) in [
                (SnapshotLimits { nodes: 2, ..LIMITS }, 2),
                (SnapshotLimits { depth: 0, ..LIMITS }, 1),
                (
                    SnapshotLimits {
                        string_bytes: 8,
                        ..LIMITS
                    },
                    1,
                ),
            ] {
                let sample = provider.snapshot(BINDING, 8, &[], limits).await.unwrap();
                assert!(sample.truncated);
                assert_eq!(sample.nodes.len(), count);
                if limits.string_bytes == 8 {
                    assert_eq!(sample.nodes[0].name.as_deref(), Some("中"));
                }
            }
        }

        #[tokio::test]
        async fn only_verified_editable_focus_is_clear() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            use EntryState::*;
            for (index, expected) in [Protected, Protected, Clear, Unavailable, Unavailable]
                .into_iter()
                .enumerate()
            {
                state.focus.store(index, Relaxed);
                let entry = provider.focused_entry().await.unwrap();
                assert_eq!(entry.sample.state, expected);
                assert_eq!(entry.sample.reason.is_some(), expected == Unavailable);
            }
            state.focus.store(2, Relaxed);
            state.lose_focus.store(true, Relaxed);
            assert_eq!(
                provider.focused_entry().await.unwrap().sample.state,
                Unavailable
            );
            assert_eq!(state.window_reads.load(Relaxed), 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn stalled_snapshot_truncates_independently_of_entry_probe() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            state.stall.store(true, Relaxed);
            let provider = SemanticCoordinator::new(Arc::new(provider));
            let mut snapshot = provider.snapshot(BINDING, 8, &[], LIMITS);
            tokio::select! {
                _ = state.stalled.notified() => {}
                result = &mut snapshot => panic!("unexpected completion: {result:?}"),
            }
            let entry = provider.focused_entry().await.unwrap();
            assert_eq!(entry.sample.state, EntryState::Protected);
            let sample = snapshot.await.unwrap();
            assert_eq!(sample.nodes.len(), 4);
            assert!(sample.truncated);
        }

        #[tokio::test]
        async fn hung_focus_query_is_unavailable() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            state.focus.store(3, Relaxed);
            state.stall.store(true, Relaxed);
            let evidence = provider.focused_entry().await.unwrap();
            assert_eq!(evidence.sample.state, EntryState::Unavailable);
            assert_eq!(evidence.sample.reason, Some(EntryReason::Timeout));
        }
    }
}
