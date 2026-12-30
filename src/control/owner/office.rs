//! Explicit desktop commands. An edit can repair one verified omission once.
mod data;
mod edit;
mod intent;
use super::*;
#[cfg(target_os = "linux")]
use crate::desktop::x11::clipboard::Watch;
use data::integer;
#[cfg(target_os = "linux")]
use data::{extract_fields, ordered_list};

pub(super) fn available() -> bool {
    cfg!(target_os = "linux") && std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s == "x11")
}

#[derive(PartialEq, Eq, Debug)]
enum Kind {
    Find,
    Folder,
    Cell,
    Transfer,
    Sort,
    Replace { descending: bool },
    Row(Vec<String>),
    Fill([String; 2]),
}

pub(super) struct Plan {
    kind: Kind,
    value: String,
    step: u8,
    edit: Option<edit::Edit>,
    pub(super) target: Option<WindowIdentity>,
    title: String,
    before_find: Option<Box<Observation>>,
    destination: Option<session::ButtonWindow>,
    #[cfg(target_os = "linux")]
    clipboard: Option<Box<Watch>>,
}

fn changed() -> ControlError {
    ControlError::InvalidRequest("Office target or clipboard could not be confirmed".into())
}

fn quoted(value: &str) -> Option<&str> {
    let s = value
        .strip_prefix('“')
        .and_then(|s| s.strip_suffix('”'))
        .or_else(|| value.strip_prefix('"')?.strip_suffix('"'))?;
    (!s.is_empty()
        && s.trim() == s
        && s.chars().count() <= 100
        && !s.contains(['“', '”', '"'])
        && !s.chars().any(char::is_control))
    .then_some(s)
}

const FOLDER_DIALOGS: [&str; 3] = ["Create New Folder", "新建文件夹", "创建新文件夹"];

#[cfg(target_os = "linux")]
async fn is_dialog(
    work: &Work,
    id: String,
    parent: Option<WindowIdentity>,
) -> Result<bool, ControlError> {
    work.wait(async move {
        tokio::task::spawn_blocking(move || {
            crate::desktop::x11::is_dialog(&id, parent.as_ref()) == Some(true)
        })
        .await
        .map_err(|_| changed())
    })
    .await
}

// Observe foreign dialog IDs only. Re-querying their window properties
// during destruction races the WM and can turn a normal close into a failure.
#[derive(Default)]
struct Recovery {
    dialogs: Vec<String>,
    last: Option<WindowIdentity>,
}

impl Recovery {
    fn observe(&mut self, id: String) {
        self.dialogs.push(id);
        self.last = None;
    }
    fn interrupted(&self) -> bool {
        !self.dialogs.is_empty()
    }
    fn blocked(&self, id: &str) -> bool {
        self.dialogs.iter().any(|d| d == id)
    }
    fn limit(&self) -> u8 {
        if self.interrupted() { 32 } else { 12 }
    }
    fn confirmed(&mut self, identity: &WindowIdentity) -> bool {
        if self.blocked(&identity.id) {
            return false;
        }
        self.last.replace(identity.clone()).as_ref() == Some(identity)
    }
}

fn same_process_dialog(prev: &WindowIdentity, w: &WindowIdentity) -> bool {
    prev.id != w.id
        && prev.process_id.is_some()
        && prev.process_id == w.process_id
        && prev.lifetime.is_some()
        && prev.lifetime == w.lifetime
}

// Chrome can drop the first dynamically mapped keysym while the find bar opens.
// Require a visible response, then recheck it once for non-ASCII input.
#[derive(Default)]
struct FindPaint {
    previous_change: bool,
}

impl FindPaint {
    fn ready(&mut self, changed: bool, ascii: bool) -> bool {
        let ready = changed && (ascii || self.previous_change);
        self.previous_change = changed;
        ready
    }
}

impl Plan {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_end_matches('。');
        let (kind, value) = if let Some(t) = text
            .strip_prefix("在当前网页查找")
            .or_else(|| text.strip_prefix("页内查找"))
        {
            (Kind::Find, quoted(t)?)
        } else if let Some(t) = text
            .strip_prefix("在当前目录新建文件夹")
            .or_else(|| text.strip_prefix("新建文件夹"))
        {
            let name = quoted(t)?;
            if name.starts_with('.') || name.contains(['/', '\\']) {
                return None;
            }
            (Kind::Folder, name)
        } else if let Some(t) = text.strip_prefix("在当前单元格输入") {
            let n = t.strip_suffix("并保存")?.trim();
            if !integer(n) {
                return None;
            }
            (Kind::Cell, n)
        } else if let Some(task) = Kind::data_command(text).or_else(|| intent::parse(text)) {
            task
        } else {
            let name = quoted(
                text.strip_prefix("复制选中文本，切换到")?
                    .strip_suffix("再粘贴")?,
            )?;
            if !name.ends_with(" - Mousepad") {
                return None;
            }
            (Kind::Transfer, name)
        };
        Some(Self {
            kind,
            value: value.into(),
            step: 0,
            edit: None,
            target: None,
            title: String::new(),
            before_find: None,
            destination: None,
            #[cfg(target_os = "linux")]
            clipboard: None,
        })
    }

    pub(super) fn pending(&self) -> bool {
        if let Some(edit) = &self.edit {
            return !edit.steps.is_empty();
        }
        self.step
            < match self.kind {
                Kind::Replace { .. } | Kind::Row(_) => u8::MAX,
                Kind::Find => 2,
                Kind::Sort => 4,
                Kind::Fill(_) => 8,
                _ => 3,
            }
    }

    async fn focus_update(title: &str, work: &Work) -> Result<Update, ControlError> {
        dialogue::turn::resolve_app_or_window(
            work,
            instant::AppOrWindowIntent::FocusWindow(title.to_owned()),
            true,
        )
        .await?
        .ok_or_else(changed)
    }

    fn expects_focus_change(&self) -> bool {
        matches!((&self.kind, self.step), (Kind::Folder, 1))
            || self
                .kind
                .focus_step()
                .is_some_and(|focus| self.step == focus + 1)
    }

    #[cfg(target_os = "linux")]
    async fn copied(&mut self, work: &Work) -> Result<bool, ControlError> {
        let mut watch = self.clipboard.take().ok_or_else(changed)?;
        let (watch, copied) = work
            .wait(async move {
                tokio::task::spawn_blocking(move || {
                    let copied = watch.copied();
                    (watch, copied)
                })
                .await
                .map_err(|_| changed())
            })
            .await?;
        self.clipboard = Some(watch);
        copied.ok_or_else(changed)
    }

    #[cfg(target_os = "linux")]
    async fn begin_copy(&mut self, work: &Work, w: &WindowIdentity) -> Result<(), ControlError> {
        let source = w.id.parse().map_err(|_| changed())?;
        let watch = work
            .wait(async move {
                tokio::task::spawn_blocking(move || Watch::start(source))
                    .await
                    .map_err(|_| changed())
            })
            .await?;
        self.clipboard = Some(Box::new(watch.ok_or_else(changed)?));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn read_copy(&mut self, work: &Work) -> Result<zeroize::Zeroizing<String>, ControlError> {
        let mut watch = self.clipboard.take().ok_or_else(changed)?;
        let (watch, data) = work
            .wait(async move {
                tokio::task::spawn_blocking(move || {
                    let data = watch.read_fresh();
                    (watch, data)
                })
                .await
                .map_err(|_| changed())
            })
            .await?;
        self.clipboard = Some(watch);
        data.ok_or_else(changed)
    }

    #[cfg(target_os = "linux")]
    async fn transform(&mut self, work: &Work) -> Result<(), ControlError> {
        if self.kind == Kind::Transfer {
            return Ok(());
        }
        let data = self.read_copy(work).await?;
        let values = match &self.kind {
            Kind::Sort | Kind::Replace { .. } => {
                let mut items = ordered_list(&data).ok_or_else(changed)?;
                if matches!(self.kind, Kind::Replace { descending: true }) {
                    items = items.rsplit(", ").collect::<Vec<_>>().join(", ");
                }
                vec![items]
            }
            Kind::Fill(labels) => extract_fields(&data, labels).ok_or_else(changed)?,
            Kind::Row(labels) => extract_fields(&data, labels).ok_or_else(changed)?,
            _ => return Err(changed()),
        };
        self.edit = Some(edit::Edit::new(&self.kind, values));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn resolve_filename(&mut self, work: &Work) -> Result<(), ControlError> {
        let suffix = match self.kind {
            Kind::Row(_) => " - Gnumeric",
            Kind::Replace { .. } => " - Mousepad",
            _ => return Ok(()),
        };
        let windows = work
            .wait(work.desktop.list_windows())
            .await?
            .ok_or_else(changed)?;
        let mut matches = windows.iter().filter(|win| {
            win.title
                .trim_start_matches('*')
                .strip_suffix(suffix)
                .is_some_and(|path| path.rsplit('/').next() == Some(self.value.as_str()))
        });
        let dest = matches.next().ok_or_else(changed)?;
        if matches.next().is_some() || dest.title.starts_with('*') || dest.id.is_empty() {
            return Err(changed());
        }
        self.value = dest.title.clone();
        self.destination = Some(session::ButtonWindow::Focused {
            id: dest.id.clone(),
            title: self.value.clone(),
        });
        Ok(())
    }

    async fn next(&mut self, work: &mut Work) -> Result<Update, ControlError> {
        let mut paint = FindPaint::default();
        let mut recovery = Recovery::default();
        let mut attempt = 0;
        while attempt <= recovery.limit() {
            if attempt > 0 {
                work.wait(async {
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    Ok::<_, ModelError>(())
                })
                .await?;
            }
            attempt += 1;
            let frame = match work.capture(work.capture_request.clone()).await {
                Err(ControlError::Desktop(DesktopError::Unavailable(msg)))
                    if self.expects_focus_change() && msg == crate::desktop::FOREGROUND_CHANGED =>
                {
                    continue;
                }
                result => result?,
            };
            if self.expects_focus_change() && frame.active_window.is_none() {
                recovery.last = None;
                continue;
            }
            if frame
                .active_window
                .as_ref()
                .is_some_and(|w| recovery.blocked(&w.id))
            {
                continue;
            }
            let active = frame.active_window.as_ref().ok_or_else(changed)?;
            let w = work.desktop.window_identity(&frame).ok_or_else(changed)?;
            let app = w.app.as_deref().ok_or_else(changed)?.to_ascii_lowercase();
            let title = active.title.as_str();
            let same = self.target.as_ref() == Some(&w);
            let unchanged = same && self.title == title;
            let browser = instant::is_browser(Some(active))
                && matches!(
                    app.as_str(),
                    "google-chrome"
                        | "google-chrome-stable"
                        | "chromium"
                        | "firefox"
                        | "brave-browser"
                );
            let focus = self.kind.focus_step();
            let target = self
                .destination
                .as_ref()
                .is_some_and(|d| d.matches(&w, Some(active)));
            let folder = matches!((&self.kind, self.step), (Kind::Folder, 1));
            let expected_dialog = folder
                && app == "thunar"
                && FOLDER_DIALOGS.contains(&title)
                && self
                    .target
                    .as_ref()
                    .is_some_and(|prev| same_process_dialog(prev, &w));
            #[cfg(target_os = "linux")]
            if self.expects_focus_change() {
                if expected_dialog {
                    if (self.destination.is_some() && !target)
                        || !is_dialog(work, w.id.clone(), self.target.clone()).await?
                    {
                        return Err(changed());
                    }
                } else if !unchanged && !target {
                    if !is_dialog(work, w.id.clone(), None).await? {
                        return Err(changed());
                    }
                    recovery.observe(w.id.clone());
                    continue;
                }
                // Some WMs restore the parent, leaving the newly created child
                // behind it. Refocus once, never repeat the shortcut.
                if folder && recovery.interrupted() && unchanged && self.destination.is_none() {
                    let windows = work
                        .wait(work.desktop.list_windows())
                        .await?
                        .ok_or_else(changed)?;
                    if windows.iter().any(|win| recovery.blocked(&win.id)) {
                        continue;
                    }
                    let mut choices = windows
                        .iter()
                        .filter(|win| FOLDER_DIALOGS.contains(&win.title.as_str()));
                    let Some(child) = choices.next() else {
                        continue;
                    };
                    if choices.next().is_some()
                        || !is_dialog(work, child.id.clone(), Some(w.clone())).await?
                    {
                        return Err(changed());
                    }
                    let update = Self::focus_update(&child.title, work).await?;
                    if !matches!(&update,Update::SemanticAction{target,..} if target==&child.id) {
                        return Err(changed());
                    }
                    self.destination = Some(session::ButtonWindow::Focused {
                        id: child.id.clone(),
                        title: child.title.clone(),
                    });
                    return Ok(update);
                }
            }
            if (target || expected_dialog)
                && (recovery.interrupted() || folder)
                && !recovery.confirmed(&w)
            {
                continue;
            }
            if !target && !expected_dialog {
                recovery.last = None;
            }
            #[cfg(target_os = "linux")]
            if self.step == 0 && browser {
                self.resolve_filename(work).await?;
            }
            let update = match (&self.kind, self.step) {
                (Kind::Find, 0) if browser => {
                    self.before_find = Some(Box::new(frame.clone()));
                    instant::parse_browser("页内查找", Some(active))
                }
                (Kind::Find, 1) if unchanged => {
                    let before = self.before_find.as_deref().ok_or_else(changed)?;
                    if !paint.ready(gate::progressed(before, &frame), self.value.is_ascii()) {
                        continue;
                    }
                    self.before_find = None;
                    Some(Update::Ready(Action::Text(self.value.clone())))
                }
                (Kind::Folder, 0)
                    if app == "thunar"
                        && (title.ends_with(" - Thunar") || title.ends_with(" - 文件管理器")) =>
                {
                    Some(instant::new_folder())
                }
                (Kind::Folder, 1) if expected_dialog => {
                    Some(Update::Ready(Action::Text(self.value.clone())))
                }
                (Kind::Folder, 2) if unchanged => instant::parse("回车"),
                (Kind::Cell, 0)
                    if app == "gnumeric"
                        && title.ends_with(".gnumeric - Gnumeric")
                        && !title.starts_with('*') =>
                {
                    Some(Update::Ready(Action::Text(self.value.clone())))
                }
                (Kind::Cell, 1) if same && title.trim_start_matches('*') == self.title => {
                    instant::parse("回车")
                }
                (Kind::Cell, 2)
                    if same
                        && title.trim_start_matches('*') == self.title.trim_start_matches('*') =>
                {
                    instant::parse("保存")
                }
                #[cfg(target_os = "linux")]
                (Kind::Fill(_) | Kind::Row(_), 0) if browser => {
                    instant::parse_browser("全选", Some(active))
                }
                #[cfg(target_os = "linux")]
                (_, step) if focus == Some(step + 1) && browser && (step == 0 || unchanged) => {
                    let Update::SemanticAction { target, .. } =
                        Self::focus_update(&self.value, work).await?
                    else {
                        return Err(changed());
                    };
                    if matches!(&self.destination, Some(session::ButtonWindow::Focused{id,..}) if id!=&target)
                    {
                        return Err(changed());
                    }
                    self.destination = Some(session::ButtonWindow::Focused {
                        id: target,
                        title: self.value.clone(),
                    });
                    self.begin_copy(work, &w).await?;
                    instant::parse("复制")
                }
                #[cfg(target_os = "linux")]
                (_, step) if focus == Some(step) && unchanged => {
                    if !self.copied(work).await? {
                        continue;
                    }
                    self.transform(work).await?;
                    let focus = Self::focus_update(&self.value, work).await?;
                    let Some(session::ButtonWindow::Focused { id, .. }) = &self.destination else {
                        return Err(changed());
                    };
                    if !matches!(&focus,Update::SemanticAction{target,..} if id==target) {
                        return Err(changed());
                    }
                    Some(focus)
                }
                _ if self.expects_focus_change() && unchanged => continue,
                #[cfg(target_os = "linux")]
                (kind, _) if focus.is_some() && self.expects_focus_change() && target => {
                    let required = if matches!(kind, Kind::Fill(_) | Kind::Row(_)) {
                        "gnumeric"
                    } else {
                        "mousepad"
                    };
                    if app != required || !self.copied(work).await? {
                        return Err(changed());
                    }
                    if self.kind == Kind::Transfer {
                        instant::parse("粘贴")
                    } else {
                        self.edit_next(work, &w, false).await?
                    }
                }
                #[cfg(target_os = "linux")]
                _ if self.edit.is_some()
                    && same
                    && (title == self.value
                        || title.strip_prefix('*') == Some(self.value.as_str())) =>
                {
                    let Some(action) = self.edit_next(work, &w, title.starts_with('*')).await?
                    else {
                        continue;
                    };
                    Some(action)
                }
                _ => return Err(changed()),
            };
            let update = update.ok_or_else(changed)?;
            self.target = Some(w);
            self.title = title.to_owned();
            self.step += 1;
            return Ok(update);
        }
        Err(changed())
    }
}

impl Owner {
    pub(super) fn prepare_office(&mut self, mut plan: Plan, reply: Option<Reply<()>>) {
        let mut work = self.work();
        let origin = self.proposal_origin();
        self.job = Some(Box::pin(async move {
            let result = plan.next(&mut work).await.map(|update| (plan, update));
            (work, Completion::Office(origin, reply, result))
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_office_find_requires_paint_before_unicode_input() {
        for pattern in 0..256 {
            for ascii in [true, false] {
                let mut paint = FindPaint::default();
                for i in 0..8 {
                    let changed = pattern & (1 << i) != 0;
                    let prior = i > 0 && pattern & (1 << (i - 1)) != 0;
                    assert_eq!(paint.ready(changed, ascii), changed && (prior || ascii));
                }
            }
        }
    }

    #[test]
    fn prop_office_only_accepts_complete_instructions() {
        assert!(!instant::general_key(&instant::new_folder()));
        for name in ["数据", "Q4 results", "A1", "a-b_99"] {
            for (command, steps) in [
                (format!("在当前网页查找“{name}”"), 2),
                (format!("在当前目录新建文件夹\"{name}\""), 3),
                (format!("复制选中文本，切换到“{name} - Mousepad”再粘贴"), 3),
                ("在当前单元格输入300并保存".into(), 3),
            ] {
                assert!(instant::parse(&command).is_none());
                let mut plan = Plan::parse(&command).unwrap();
                for i in 0..=steps {
                    plan.step = i;
                    assert_eq!(plan.pending(), i < steps);
                }
                for tail in ["再删除", "，然后回车", "并保存", "并打开“另一个”", ";send"]
                {
                    assert!(Plan::parse(&format!("{command}{tail}")).is_none());
                }
            }
        }
    }

    #[test]
    fn prop_office_dialog_never_receives_input_and_resume_needs_stable_identity() {
        let mut guard = Recovery::default();
        let target = WindowIdentity {
            id: "12".into(),
            app: Some("Thunar".into()),
            process_id: Some(17),
            lifetime: Some("327".into()),
        };
        assert_eq!(guard.limit(), 12);
        for id in ["1", "2", "3", "4"] {
            guard.observe(id.into());
            assert_eq!(guard.limit(), 32);
            let popup = WindowIdentity {
                id: id.into(),
                ..target.clone()
            };
            for _ in 0..40 {
                assert!(!guard.confirmed(&popup));
            }
            assert!(!guard.confirmed(&target));
            let stale = WindowIdentity {
                lifetime: Some("333".into()),
                ..target.clone()
            };
            assert!(!guard.confirmed(&stale));
            assert!(!guard.confirmed(&target));
            assert!(guard.confirmed(&target));
        }
    }

    #[test]
    fn prop_office_dialog_requires_distinct_id_and_same_process_lifetime() {
        let src = WindowIdentity {
            id: "42".into(),
            app: Some("Thunar".into()),
            process_id: Some(2),
            lifetime: Some("99".into()),
        };
        for id in ["42", "43"] {
            for pid in [None, Some(2), Some(3)] {
                for start in [None, Some("99"), Some("100")] {
                    let dst = WindowIdentity {
                        id: id.into(),
                        process_id: pid,
                        lifetime: start.map(String::from),
                        ..src.clone()
                    };
                    assert_eq!(
                        same_process_dialog(&src, &dst),
                        id == "43" && pid == Some(2) && start == Some("99")
                    );
                }
            }
        }
    }

    #[test]
    fn prop_office_rejects_paths_and_lossy_numbers() {
        for name in [
            "",
            ".",
            "..",
            "../Q1",
            ".hidden",
            "dir/name",
            "d:\\file",
            "a\nb",
            "a”或“b",
            "a\"b",
            " a",
            "a ",
        ] {
            assert!(Plan::parse(&format!("新建文件夹“{name}”")).is_none());
        }
        for n in [
            "",
            "01",
            "-1",
            "1.1",
            "1e9",
            "=A1",
            "22\n4",
            "1234567890123456",
        ] {
            assert!(Plan::parse(&format!("在当前单元格输入{n}并保存")).is_none());
        }
    }
}
