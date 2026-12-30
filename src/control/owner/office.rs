//! Short, explicit desktop commands. Only observations may be retried, never an input.
use super::*;
#[cfg(target_os = "linux")]
use crate::desktop::x11::clipboard::Watch;

pub(super) fn available() -> bool {
    cfg!(target_os = "linux") && std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s == "x11")
}

#[derive(PartialEq, Eq, Debug)]
enum Kind {
    Find,
    Folder,
    Cell,
    Transfer,
}

pub(super) struct Plan {
    kind: Kind,
    value: String,
    step: u8,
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
            if n.is_empty()
                || n.len() > 15
                || !n.bytes().all(|b| b.is_ascii_digit())
                || (n.len() > 1 && n.starts_with('0'))
            {
                return None;
            }
            (Kind::Cell, n)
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
            target: None,
            title: String::new(),
            before_find: None,
            destination: None,
            #[cfg(target_os = "linux")]
            clipboard: None,
        })
    }

    pub(super) fn pending(&self) -> bool {
        self.step < if self.kind == Kind::Find { 2 } else { 3 }
    }

    async fn focus_update(&self, work: &Work) -> Result<Update, ControlError> {
        dialogue::turn::resolve_app_or_window(
            work,
            instant::AppOrWindowIntent::FocusWindow(self.value.clone()),
            true,
        )
        .await?
        .ok_or_else(changed)
    }

    fn expects_focus_change(&self) -> bool {
        matches!(
            (&self.kind, self.step),
            (Kind::Folder, 1) | (Kind::Transfer, 2)
        )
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

    async fn next(&mut self, work: &mut Work) -> Result<Update, ControlError> {
        let mut paint = FindPaint::default();
        for attempt in 0..=12 {
            if attempt > 0 {
                work.wait(async {
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    Ok::<_, ModelError>(())
                })
                .await?;
            }
            let frame = match work.capture(work.capture_request.clone()).await {
                Err(ControlError::Desktop(DesktopError::Unavailable(msg)))
                    if self.expects_focus_change() && msg == crate::desktop::FOREGROUND_CHANGED =>
                {
                    continue;
                }
                result => result?,
            };
            if self.expects_focus_change() && frame.active_window.is_none() {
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
                (Kind::Folder, 1) if unchanged => continue,
                (Kind::Folder, 1)
                    if app == "thunar"
                        && matches!(title, "Create New Folder" | "新建文件夹" | "创建新文件夹")
                        && self
                            .target
                            .as_ref()
                            .is_some_and(|prev| same_process_dialog(prev, &w)) =>
                {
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
                (Kind::Transfer, 0) if browser => {
                    let Update::SemanticAction { target, .. } = self.focus_update(work).await?
                    else {
                        return Err(changed());
                    };
                    self.destination = Some(session::ButtonWindow::Focused {
                        id: target,
                        title: self.value.clone(),
                    });
                    let source = w.id.parse().map_err(|_| changed())?;
                    let watch = work
                        .wait(async move {
                            tokio::task::spawn_blocking(move || Watch::start(source))
                                .await
                                .map_err(|_| changed())
                        })
                        .await?;
                    self.clipboard = Some(Box::new(watch.ok_or_else(changed)?));
                    instant::parse("复制")
                }
                #[cfg(target_os = "linux")]
                (Kind::Transfer, 1) if unchanged => {
                    if !self.copied(work).await? {
                        continue;
                    }
                    let focus = self.focus_update(work).await?;
                    let Some(session::ButtonWindow::Focused { id, .. }) = &self.destination else {
                        return Err(changed());
                    };
                    if !matches!(&focus,Update::SemanticAction{target,..} if id==target) {
                        return Err(changed());
                    }
                    Some(focus)
                }
                (Kind::Transfer, 2) if unchanged => continue,
                #[cfg(target_os = "linux")]
                (Kind::Transfer, 2)
                    if app == "mousepad"
                        && self
                            .destination
                            .as_ref()
                            .is_some_and(|d| d.matches(&w, Some(active))) =>
                {
                    if !self.copied(work).await? {
                        return Err(changed());
                    }
                    instant::parse("粘贴")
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
