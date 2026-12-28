use super::*;
use crate::{
    config::{
        ProbeStage, ProbeStatus, ProviderProbeResult, SecretValue, default_config_dir,
        persist::{save_recording_settings, save_runtime_settings_patch},
    },
    control::{CommandOutcome, SessionResetOutcome},
    daemon::{CurrentStatus, LocalIpcClient},
    overlay::{AssistantReply, HudOptions, companion::SkinCatalog},
    telemetry::ledger::HistoryStamp,
};
use crossterm::event::{self, Event, KeyEventKind, KeyModifiers};
use futures::{
    FutureExt, StreamExt,
    future::{BoxFuture, Fuse, FusedFuture},
    stream::FuturesUnordered,
};
use std::{collections::VecDeque, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    Check,
    Auth,
    StartDaemon,
    Request(IpcRequest),
    Probe { name: String, role: Option<String> },
}
const ANCHORS: [HudAnchor; 6] = [
    HudAnchor::TopLeft,
    HudAnchor::TopRight,
    HudAnchor::MiddleLeft,
    HudAnchor::MiddleRight,
    HudAnchor::BottomLeft,
    HudAnchor::BottomRight,
];
const STYLES: [HudStyle; 3] = [HudStyle::Pill, HudStyle::Companion, HudStyle::TrayOnly];
const RECORDING_FIELDS: [K; 3] = [K::RecDir, K::RecIncludeHud, K::RecDiskLimit];
const PREFERENCES: [Hint; 10] = [
    ("l", K::PanelLanguage),
    ("v", K::HudStyle),
    ("m", K::PanelMode),
    ("c", K::PanelPacing),
    ("k", K::PanelSkin),
    ("a", K::HudAnchor),
    ("", K::RecRow),
    ("g", K::TabMemory),
    ("h", K::TabDiagnostics),
    ("x", K::PanelResetSession),
];
impl Console {
    pub fn open(path: &Path, root: &Path, cfg: AppConfig, hud: &HudOptions) -> Self {
        let skins = SkinCatalog::new(root).and_then(|c| c.list_skins());
        let mut app = Self {
            display: Display::detect(),
            settings: RuntimeSettings {
                locale: hud.locale,
                mode: cfg.control.task_kind,
                pacing: cfg.control.pacing,
                motion_trail: cfg.ui.motion_trail,
                skin: hud.skin.clone(),
                hud_anchor: hud.anchor,
                hud_style: hud.style,
                ..Default::default()
            },
            profile: cfg.memory.profile.clone(),
            system: System {
                skins_error: skins.is_err(),
                ..Default::default()
            },
            skins: skins.unwrap_or_else(|_| vec![SkinId::default()]),
            ..Default::default()
        };
        app.models.path = path.into();
        app.models.store = Some(EnvFileStore::new(root.join("env")));
        app.models.set_config(cfg);
        app
    }
    fn live_handoff(&self) -> Option<crate::control::HandoffStatus> {
        self.status.as_ref()?.session.supervision.as_ref()?.handoff
    }

    fn preferences(&self) -> Vec<Hint> {
        PREFERENCES
            .into_iter()
            .filter(|(_, k)| {
                self.settings.hud_style == HudStyle::Companion
                    || !matches!(k, K::PanelSkin | K::HudAnchor)
            })
            .collect()
    }
    fn options(&self, key: K) -> (Vec<String>, usize) {
        let ui = self.ui();
        let t = |k| ui.text(k).to_owned();
        let s = &self.settings;
        match key {
            K::PanelLanguage => (
                Locale::ALL.map(|v| ui.language(v).to_owned()).into(),
                index(&Locale::ALL, &s.locale),
            ),
            K::HudStyle => (
                [K::HudPill, K::HudCompanion, K::PanelTrayOnly]
                    .map(t)
                    .into(),
                index(&STYLES, &s.hud_style),
            ),
            K::PanelMode => (MODES.map(|v| t(v.label())).into(), index(&MODES, &s.mode)),
            K::PanelPacing => (
                PACING.map(|v| t(pacing_key(v))).into(),
                index(&PACING, &s.pacing),
            ),
            K::HudAnchor => (
                [
                    K::HudTopLeft,
                    K::HudTopRight,
                    K::HudMiddleLeft,
                    K::HudMiddleRight,
                    K::HudBottomLeft,
                    K::HudBottomRight,
                ]
                .map(t)
                .into(),
                index(&ANCHORS, &s.hud_anchor),
            ),
            K::PanelSkin => (
                self.skins
                    .iter()
                    .map(|id| {
                        if *id == SkinId::default() {
                            t(K::PanelSkinDefault)
                        } else {
                            ui.safe(id.as_str())
                        }
                    })
                    .collect(),
                index(&self.skins, &s.skin),
            ),
            _ => (vec![], 0),
        }
    }
    pub(super) fn picker(&self, page: &mut Page, key: K, i: usize) {
        let (mut options, current) = self.options(key);
        for (j, value) in options.iter_mut().enumerate() {
            if j == current {
                value.insert_str(0, "[x] ")
            } else {
                value.insert_str(0, "[ ] ")
            }
        }
        page.body = Rows::new(page.width);
        page.menu(key, options, i);
        if key == K::PanelMode
            && let Some(key) = MODES[i].description()
        {
            page.body.blank();
            page.body.push(page.ui.text(key));
        }
    }
    pub(super) fn system<'a>(&'a self, page: &mut Page, base: &'a Scroll) -> &'a Scroll {
        let ui = page.ui;
        let t = |k| ui.text(k);
        let sys = &self.system;
        if let Some((k, i)) = sys.picker {
            self.picker(page, k, i);
            return &sys.scroll;
        }
        let b = &mut page.body;
        b.heading(t(match sys.page {
            SystemPage::Preferences => K::TabSettings,
            SystemPage::Recording => K::RecRow,
            SystemPage::Memory => K::TabMemory,
            SystemPage::Diagnostics => K::TabDiagnostics,
        }));
        b.blank();
        match sys.page {
            SystemPage::Preferences => {
                for (i, (key, k)) in self.preferences().into_iter().enumerate() {
                    let (values, current) = self.options(k);
                    if matches!(k, K::TabMemory | K::TabDiagnostics) {
                        b.blank()
                    }
                    let mut label = format!("{key:1}   {}", t(k));
                    if let Some(value) = values.get(current) {
                        label.push_str(
                            &" ".repeat(
                                b.width
                                    .saturating_sub(label.width() + value.width() + 2)
                                    .max(2),
                            ),
                        );
                        label.push_str(value)
                    }
                    b.item(i == sys.selected, label);
                    if k == K::PanelSkin && !self.skins.contains(&self.settings.skin) {
                        b.push(format!(
                            "{}   {}",
                            ui.safe(self.settings.skin.as_str()),
                            t(K::SkinUnavailable)
                        ))
                    }
                }
                b.blank();
                if let Some(handoff) = self.live_handoff() {
                    b.push(t(handoff.app_scope.label()));
                }
                for key in crate::control::HandoffStatus::notices(
                    self.live_handoff(),
                    self.handoff_stop_failed,
                ) {
                    b.push(ui.text(key));
                }
                let cfg_label = if self.connection == Connection::Connected {
                    t(K::TuiClientConfigPath)
                } else {
                    t(K::CliConfiguration)
                };
                b.push(format!(
                    "{cfg_label}    {}",
                    ui.safe(&self.models.path.to_string_lossy())
                ));
                b.push(t(K::ModelsNextStart));
                if sys.skins_error {
                    b.blank();
                    b.push(t(K::SkinDiscoveryFailed))
                }
                if self.status.is_some() && self.connection != Connection::Connected {
                    page.notice = t(K::LiveStale).into()
                }
                page.hints.extend([SELECT, ("h", K::SelfCheckBtn)]);
                return base;
            }
            SystemPage::Recording => {
                let rec = &self.models.cfg.recording;
                let unlimited = t(K::RecDiskLimitOff);
                // All frozen catalogs include the retention note in parentheses.
                let limit = rec.max_disk_mb.map_or_else(
                    || unlimited.to_owned(),
                    |mb| {
                        let note = unlimited.find(['(', '（']).map_or("", |i| &unlimited[i..]);
                        format!("{mb} {note}")
                    },
                );
                let values = [
                    rec.output_dir.as_deref().unwrap_or(t(K::TuiDefault)),
                    t(if rec.include_hud { K::TuiOn } else { K::TuiOff }),
                    &limit,
                ];
                for (i, key) in RECORDING_FIELDS.into_iter().enumerate() {
                    let selected = sys.recording_field == i;
                    let editor = sys.editing.as_ref().filter(|_| selected);
                    b.field(selected, t(key), values[i], editor, false, ui);
                }
                if sys.editing.is_some() {
                    page.hints.extend(EDIT_KEYS);
                } else {
                    page.hints.extend([SELECT, BACK]);
                }
            }
            SystemPage::Memory => {
                b.push(format!(
                    "{}    {}",
                    t(K::TuiMemoryProfile),
                    self.profile.as_str()
                ));
                b.blank();
                if self.connection != Connection::Connected {
                    page.notice = t(K::LiveNeedsDaemon).into()
                }
                if sys.forget {
                    if let Some(entry) = self.entries.get(sys.entry) {
                        b.push(ui.safe(entry))
                    }
                    b.item(!sys.confirm, t(K::Cancel));
                    b.item(sys.confirm, t(K::TuiMemoryForget));
                    page.hints.extend([SELECT, BACK]);
                } else {
                    if self.entries.is_empty() {
                        b.push(t(K::TuiMemoryEmpty))
                    }
                    for (i, entry) in self.entries.iter().enumerate() {
                        b.item(sys.entry == i && sys.editing.is_none(), ui.safe(entry))
                    }
                    if let Some(e) = &sys.editing {
                        b.field(true, t(K::TuiMemoryAdd), "", Some(e), false, ui);
                        page.hints.extend(EDIT_KEYS)
                    } else {
                        page.hints.extend([
                            BACK,
                            ("+", K::TuiMemoryAdd),
                            ("-", K::TuiMemoryForget),
                            ("r", K::TuiMemoryReload),
                        ])
                    }
                }
            }
            SystemPage::Diagnostics => {
                for (key, k) in [("h", K::SelfCheckBtn), ("a", K::TuiDoctorAuth)] {
                    b.push(format!("[{key}] {}", t(k)))
                }
                b.blank();
                for line in sys.checks.lines(ui) {
                    b.push(line)
                }
                page.hints.push(BACK)
            }
        }
        &sys.scroll
    }
    pub fn paste(&mut self, text: &str) {
        match self.tab {
            Tab::Live => {
                if let Some(editor) = &mut self.prompt.editor
                    && let Some(line) = paste_line(text)
                {
                    editor.insert(line);
                }
            }
            Tab::Models => self.models.paste(text),
            Tab::System => {
                if let Some(editor) = &mut self.system.editing {
                    editor.insert(text)
                }
            }
            _ => {}
        }
    }
    pub fn handle(&mut self, key: KeyCode) -> Action {
        self.notice = None;
        let ui = self.ui();
        let scroll = &self.scroll[self.tab as usize];
        let page = scroll.page.get().max(1);
        if self.root() {
            match key {
                Char('q') => return Action::Quit,
                Char(n @ '1'..='4') => {
                    self.tab = Tab::ALL[n as usize - '1' as usize];
                    return Action::None;
                }
                KeyCode::Tab | BackTab => {
                    self.tab =
                        Tab::ALL[(self.tab as usize + if key == BackTab { 3 } else { 1 }) % 4];
                    return Action::None;
                }
                _ => {}
            }
        }
        if let Some((k, mut i)) = self.system.picker {
            if key == Esc {
                self.system.picker = None
            } else if key == Enter {
                let mut patch = RuntimeSettingsPatch::default();
                match k {
                    K::PanelLanguage => patch.locale = Some(Locale::ALL[i]),
                    K::PanelMode => patch.mode = Some(MODES[i]),
                    K::PanelPacing => patch.pacing = Some(PACING[i]),
                    K::HudStyle => patch.hud_style = Some(STYLES[i]),
                    K::HudAnchor => patch.hud_anchor = Some(ANCHORS[i]),
                    K::PanelSkin => patch.skin = self.skins.get(i).cloned(),
                    _ => {}
                }
                self.system.picker = None;
                match self.connection {
                    Connection::Connected => {
                        return Action::Request(IpcRequest::UpdateSettings(patch));
                    }
                    Connection::Stopped => self.offline_patch(patch),
                    _ => self.notice = Some(K::TuiUnavailable),
                }
            } else {
                navigate(key, &mut i, self.options(k).0.len(), page);
                self.system.picker = Some((k, i))
            }
            return Action::None;
        }
        match self.tab {
            Tab::Models => match self.models.handle(key, ui, page, &mut self.notice) {
                Ok(action) => {
                    if self.notice == Some(K::TuiSaved) && self.connection == Connection::Connected
                    {
                        self.notice = Some(K::ModelsNextStart)
                    }
                    return action;
                }
                Err(k) => self.notice = Some(k),
            },
            Tab::Live => match self.connection {
                Connection::Stopped if key == Char('s') => {
                    self.connection = Connection::Starting;
                    return Action::StartDaemon;
                }
                Connection::Unavailable(_) if key == Char('r') => {
                    return Action::Request(IpcRequest::StatusCurrent);
                }
                Connection::Connected => {
                    if let Some(action) = self.foreground_key(key, page) {
                        return action;
                    }
                    let scroll = &self.scroll[Tab::Live as usize];
                    let resumable = self
                        .status
                        .as_ref()
                        .is_some_and(|s| resumable(s.session.state));
                    match key {
                        Char('p') if !resumable => return Action::Request(IpcRequest::Pause),
                        Char('r')
                            if resumable
                                && self.live_handoff().is_some_and(|r| r.local_resume_required) =>
                        {
                            self.notice = Some(K::ReviewLocalResumeRequired);
                        }
                        Char('r') if resumable => return Action::Request(IpcRequest::Resume),
                        Char('u') => {
                            return Action::Request(IpcRequest::UpdateSettings(
                                RuntimeSettingsPatch {
                                    muted: Some(!self.settings.muted),
                                    ..Default::default()
                                },
                            ));
                        }
                        Char('x') => return Action::Request(IpcRequest::Stop),
                        Char('v') => {
                            if let Some(status) = &self.status
                                && status.recording.state != RecordingState::Unavailable
                            {
                                return Action::Request(if status.recording.is_active() {
                                    IpcRequest::RecordStop
                                } else {
                                    IpcRequest::RecordStart
                                });
                            }
                        }
                        Char('m' | 'c') => {
                            let k = if key == Char('m') {
                                K::PanelMode
                            } else {
                                K::PanelPacing
                            };
                            self.system.picker = Some((k, self.options(k).1))
                        }
                        _ => scroll.by(key),
                    }
                }
                _ => scroll.by(key),
            },
            Tab::Activity => {
                let a = &mut self.activity;
                match key {
                    Char('h') | Esc => {
                        a.usage = false;
                        a.detail = false;
                    }
                    Char('u') => {
                        a.usage = true;
                        a.detail = false;
                    }
                    _ if a.usage => a.usage_scroll.by(key),
                    Enter if !self.history.is_empty() => {
                        a.detail = true;
                        a.detail_scroll.top.set(0);
                    }
                    Char('r') => {
                        if let Some(r) = self.history.get(a.selected) {
                            if !r
                                .steps
                                .steps()
                                .iter()
                                .any(|s| s.descriptor != HistoryDescriptor::NonSpatial)
                            {
                                self.notice = Some(K::ActivityNoGeometry)
                            } else if self.connection != Connection::Connected {
                                self.notice = Some(K::LiveNeedsDaemon)
                            } else if self.status.as_ref().is_some_and(|s| {
                                !matches!(
                                    s.session.state,
                                    SessionState::Ready
                                        | SessionState::Listening
                                        | SessionState::Paused
                                )
                            }) {
                                self.notice = Some(K::PanelReplayBusy)
                            } else {
                                return Action::Request(IpcRequest::ReplayHistory {
                                    session_id: r.session_id,
                                    timestamp_ms: Some(r.timestamp_ms),
                                });
                            }
                        }
                    }
                    _ if a.detail => a.detail_scroll.by(key),
                    _ => {
                        navigate(key, &mut a.selected, self.history.len(), page);
                    }
                }
            }
            Tab::System => return self.system_key(key, page),
        }
        Action::None
    }
    fn offline_patch(&mut self, patch: RuntimeSettingsPatch) {
        let path = &self.models.path;
        let valid = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.parse().ok())
            .as_ref()
            .is_some_and(crate::config::is_v1);
        if !valid {
            self.notice = Some(K::TuiMigrationRequired);
            return;
        }
        if save_runtime_settings_patch(path, &patch).is_err() {
            self.notice = Some(K::TuiSaveFailed);
            return;
        }
        let s = &mut self.settings;
        s.locale = patch.locale.unwrap_or(s.locale);
        s.mode = patch.mode.unwrap_or(s.mode);
        s.pacing = patch.pacing.unwrap_or(s.pacing);
        s.hud_anchor = patch.hud_anchor.unwrap_or(s.hud_anchor);
        s.hud_style = patch.hud_style.unwrap_or(s.hud_style);
        if let Some(skin) = patch.skin {
            s.skin = skin
        }
        self.notice = Some(K::TuiSaved)
    }
    fn recording_key(&mut self, key: KeyCode, page: usize) {
        let ui = self.ui();
        let sys = &mut self.system;
        if key == Esc {
            if sys.editing.take().is_none() {
                sys.page = SystemPage::Preferences;
            }
            return;
        }
        if key != Enter {
            if let Some(editor) = &mut sys.editing {
                editor.key(key);
            } else {
                navigate(key, &mut sys.recording_field, RECORDING_FIELDS.len(), page);
            }
            return;
        }
        let mut next_settings = self.models.cfg.recording.clone();
        let field = RECORDING_FIELDS[sys.recording_field];
        if field == K::RecIncludeHud {
            next_settings.include_hud = !next_settings.include_hud;
        } else if let Some(editor) = &sys.editing {
            let value = editor.value.trim();
            if field == K::RecDir {
                next_settings.output_dir = (!value.is_empty()).then(|| editor.value.clone());
            } else if value.is_empty()
                || value.eq_ignore_ascii_case(ui.text(K::RecOff))
                || value.eq_ignore_ascii_case(I18nCatalog::new(Locale::En).text(K::RecOff))
            {
                next_settings.max_disk_mb = None;
            } else if let Ok(n) = value.parse::<u64>()
                && n > 0
            {
                next_settings.max_disk_mb = Some(n);
            } else {
                self.notice = Some(K::TuiSaveFailed);
                return;
            }
        } else {
            let value = if field == K::RecDir {
                next_settings.output_dir.unwrap_or_default()
            } else {
                next_settings
                    .max_disk_mb
                    .map(|mb| mb.to_string())
                    .unwrap_or_default()
            };
            sys.editing = Some(Editor::new(&value));
            return;
        }
        self.notice = Some(
            match save_recording_settings(&self.models.path, &next_settings) {
                Ok(cfg) => {
                    self.models.cfg.recording = cfg.recording;
                    sys.editing = None;
                    K::TuiSaved
                }
                Err(_) => K::TuiSaveFailed,
            },
        );
    }
    fn system_key(&mut self, k: KeyCode, page: usize) -> Action {
        if self.system.page == SystemPage::Recording {
            self.recording_key(k, page);
            return Action::None;
        }
        let connected = self.connection == Connection::Connected;
        let prefs = self.preferences();
        let sys = &mut self.system;
        if let Some(e) = &mut sys.editing {
            match k {
                Esc => sys.editing = None,
                Enter if connected && !e.value.trim().is_empty() => {
                    return Action::Request(IpcRequest::MemoryAppend {
                        profile: Some(self.profile.clone()),
                        entry: e.value.clone(),
                    });
                }
                _ => e.key(k),
            }
        } else if sys.forget {
            match k {
                Esc => sys.forget = false,
                Up | Down | Left | Right | KeyCode::Tab | BackTab => sys.confirm = !sys.confirm,
                Enter => {
                    sys.forget = false;
                    if connected && sys.confirm && self.memory_revision.is_some() {
                        return Action::Request(IpcRequest::MemoryForget {
                            profile: Some(self.profile.clone()),
                            revision: self.memory_revision,
                            index: sys.entry,
                        });
                    }
                }
                _ => {}
            }
        } else if k == Esc {
            sys.page = SystemPage::Preferences
        } else if sys.page == SystemPage::Memory {
            if connected {
                match k {
                    Char('+') => sys.editing = Some(Editor::default()),
                    Char('-') if !self.entries.is_empty() => {
                        sys.forget = true;
                        sys.confirm = false
                    }
                    Char('r') => return Action::Request(IpcRequest::MemoryReload),
                    _ => {
                        navigate(k, &mut sys.entry, self.entries.len(), page);
                    }
                }
            }
        } else if k == Char('h') || sys.page == SystemPage::Diagnostics {
            sys.page = SystemPage::Diagnostics;
            if !sys.checks.running && matches!(k, Char('h' | 'a')) {
                sys.checks = Checks {
                    running: true,
                    ..Default::default()
                };
                return if k == Char('h') {
                    Action::Check
                } else {
                    Action::Auth
                };
            }
            sys.scroll.by(k)
        } else if !navigate(k, &mut sys.selected, prefs.len(), page) {
            let pref = if k == Enter {
                prefs.get(sys.selected)
            } else {
                prefs
                    .iter()
                    .find(|(c, _)| c.chars().next().map(Char) == Some(k))
            };
            if let Some(&(_, key)) = pref {
                match key {
                    K::RecRow => sys.page = SystemPage::Recording,
                    K::TabMemory => {
                        sys.page = SystemPage::Memory;
                        if connected {
                            return Action::Request(IpcRequest::MemoryRead {
                                profile: Some(self.profile.clone()),
                            });
                        }
                    }
                    K::TabDiagnostics => sys.page = SystemPage::Diagnostics,
                    K::PanelResetSession if connected => {
                        return Action::Request(IpcRequest::ResetSession);
                    }
                    K::PanelResetSession => self.notice = Some(K::LiveNeedsDaemon),
                    _ => self.system.picker = Some((key, self.options(key).1)),
                }
            }
        }
        Action::None
    }
    fn apply_activity(&mut self, update: ActivityUpdate) {
        if let Some(usage) = update.usage {
            match usage {
                Ok(summary) => {
                    self.usage = summary;
                    self.activity.usage_error = false
                }
                Err(_) => self.activity.usage_error = true,
            }
        }
        if let Some(history) = update.history {
            match history {
                Ok(records) => {
                    self.activity.history_error = false;
                    let previous = self.history.get(self.activity.selected);
                    let same = previous.and_then(|old| {
                        records.iter().position(|r| {
                            r.session_id == old.session_id && r.timestamp_ms == old.timestamp_ms
                        })
                    });
                    if same.is_none() {
                        self.activity.detail = false
                    }
                    self.activity.selected = same.unwrap_or_default();
                    self.history = records;
                }
                Err(_) => {
                    self.activity.history_error = true;
                    self.history.clear();
                    self.activity.detail = false
                }
            }
        }
    }
    pub fn receive_current(&mut self, current: CurrentStatus) {
        self.receive_with_handoff(
            &IpcRequest::StatusCurrent,
            Ok(IpcResponse::Status(current.status)),
            current.handoff_stop_failed,
        );
    }

    pub fn receive(&mut self, request: &IpcRequest, result: io::Result<IpcResponse>) {
        self.receive_with_handoff(request, result, None);
    }

    fn receive_with_handoff(
        &mut self,
        request: &IpcRequest,
        result: io::Result<IpcResponse>,
        handoff_stop_failed: Option<bool>,
    ) {
        if matches!(request, IpcRequest::Status | IpcRequest::StatusCurrent) {
            if let Ok(IpcResponse::Status(data)) = &result
                && self
                    .status
                    .as_ref()
                    .is_some_and(|old| old.instance == data.instance)
                && data.settings.revision < self.settings.revision
            {
                return;
            }
            // A still notice belongs to one snapshot.
            if self.notice.is_some_and(|k| STILL_NOTICES.contains(&k)) {
                self.notice = None;
            }
        }
        if let IpcRequest::Shell(req) = request {
            if let Some(message) = self.prompt.receive(req, &result) {
                self.notice = Some(message);
            }
            return;
        }
        if let IpcRequest::StartPrompt {
            nonce, request_id, ..
        } = request
            && !self.prompt.finish_local(*nonce, *request_id)
        {
            return;
        }
        let status = matches!(request, IpcRequest::Status | IpcRequest::StatusCurrent);
        if status && !matches!(result, Ok(IpcResponse::Status(_))) {
            self.prompt.disconnected();
        }
        let failure = match result {
            Ok(IpcResponse::Status(data)) if status => {
                if let Some(previous) = &self.status
                    && (previous.recording.state != data.recording.state
                        || previous.recording.error_code != data.recording.error_code)
                    && (self.notice == previous.recording.ui_notice()
                        || matches!(
                            self.notice,
                            Some(
                                K::RecNoticeStarted
                                    | K::RecNoticeStopped
                                    | K::RecUnavailable
                                    | K::RecNoticeFailed
                            )
                        ))
                {
                    self.notice = None;
                }
                if let Some(notice) = data
                    .still_export
                    .filter(|notice| STILL_NOTICES.contains(&notice.message_key()))
                {
                    self.notice = Some(notice.message_key());
                }
                self.handoff_stop_failed = handoff_stop_failed == Some(true);
                if self.handoff_stop_failed {
                    self.notice = Some(K::HandoffStopFailedNotice);
                } else if matches!(
                    self.notice,
                    Some(K::ReviewLocalResumeRequired | K::HandoffStopFailedNotice)
                ) {
                    self.notice = None;
                }
                self.prompt.sync(self.status.as_ref(), &data);
                self.settings = data.settings.clone();
                self.status = Some(data);
                self.connection = Connection::Connected;
                self.system.selected = self.system.selected.min(self.preferences().len() - 1);
                return;
            }
            Ok(IpcResponse::Busy { .. }) => K::TuiBusy,
            Ok(IpcResponse::Error { code, .. }) => match code.as_str() {
                "session_busy" | "busy" => K::TuiBusy,
                "revision_conflict" => K::TuiMemoryConflict,
                "invalid_data" => K::TuiMemoryRejected,
                "history_not_found" => K::ActivityTraceMissing,
                "history_unavailable" => K::ActivityLedgerError,
                "replay_unavailable" => K::ActivityReplayUnavailable,
                "display_missing" => K::CheckDisplayMissing,
                "permission_denied" => K::TuiPermissionDenied,
                _ if matches!(
                    request,
                    IpcRequest::StartPrompt { .. } | IpcRequest::Prompt { .. }
                ) =>
                {
                    crate::overlay::foreground::shell_error_notice(&code)
                }
                _ if matches!(request, IpcRequest::RecordStart | IpcRequest::RecordStop) => {
                    K::RecNoticeFailed
                }
                _ => K::TuiUnavailable,
            },
            Err(e) => match e.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused if status => {
                    if self.connection != Connection::Starting {
                        self.connection = Connection::Stopped
                    }
                    return;
                }
                io::ErrorKind::TimedOut => K::TuiTimedOut,
                io::ErrorKind::PermissionDenied => K::TuiPermissionDenied,
                io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy => K::TuiBusy,
                _ if cfg!(windows) && e.raw_os_error() == Some(231) => K::TuiBusy,
                _ => K::TuiUnavailable,
            },
            _ if status => K::TuiUnavailable,
            Ok(IpcResponse::Recording(recording)) => {
                self.notice = recording.ui_notice().or(match request {
                    IpcRequest::RecordStart if recording.is_active() => Some(K::RecNoticeStarted),
                    IpcRequest::RecordStop if recording.state == RecordingState::Idle => {
                        Some(K::RecNoticeStopped)
                    }
                    _ if recording.state == RecordingState::Unavailable => Some(K::RecUnavailable),
                    _ => None,
                });
                if let Some(current) = &mut self.status {
                    current.recording = recording;
                }
                return;
            }
            Ok(IpcResponse::Settings(settings)) => {
                if settings.revision >= self.settings.revision {
                    self.settings = settings
                }
                self.notice = Some(K::TuiSaved);
                return;
            }
            Ok(IpcResponse::Memory {
                profile,
                revision,
                entries,
            }) => {
                self.profile = profile;
                self.memory_revision = Some(revision);
                self.system.entry = self.system.entry.min(entries.len().saturating_sub(1));
                self.entries = entries;
                if matches!(request, IpcRequest::MemoryAppend { .. }) {
                    self.system.editing = None
                }
                return;
            }
            Ok(IpcResponse::Reset(SessionResetOutcome::Reset { .. })) => {
                self.prompt = Default::default();
                K::TuiResetDone
            }
            Ok(IpcResponse::PromptReport {
                outcome:
                    CommandOutcome::Completed
                    | CommandOutcome::Planned
                    | CommandOutcome::AppliedUnverified,
                failure: None,
                text,
            }) if matches!(request, IpcRequest::StartPrompt { .. }) => {
                self.prompt.reply = text.as_deref().and_then(AssistantReply::from_text);
                return;
            }
            Ok(IpcResponse::PromptReport { .. }) => K::ActivityFailed,
            Ok(IpcResponse::CommandOutcome(outcome)) => {
                if outcome.is_success() {
                    return;
                }
                K::ActivityFailed
            }
            Ok(IpcResponse::Reset(_)) => K::TuiResetBlocked,
            Ok(IpcResponse::Accepted) if matches!(request, IpcRequest::ReplayHistory { .. }) => {
                K::ReplayHint
            }
            Ok(IpcResponse::Accepted) => return,
            _ => K::TuiUnavailable,
        };
        if status {
            self.connection = Connection::Unavailable(failure)
        } else {
            self.notice = Some(failure)
        }
    }
    pub async fn send(&mut self, ipc: &dyn DaemonIpc, request: IpcRequest) -> io::Result<()> {
        let (result, failed) = request_with_handoff(ipc, &request, None).await;
        self.receive_with_handoff(&request, result, failed);
        Ok(())
    }
}

fn command(path: Option<&Path>, hud: &HudOptions, session: Option<&str>) -> io::Result<Command> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.stdin(Stdio::null()).kill_on_drop(true).args([
        "--json",
        "--locale",
        hud.locale.tag(),
        "--hud-top-offset",
        &hud.top_offset.to_string(),
        "--skin",
        hud.skin.as_str(),
    ]);
    for (key, value) in [
        ("--hud-anchor", serde_json::to_value(hud.anchor)?),
        ("--hud-style", serde_json::to_value(hud.style)?),
    ] {
        if let Some(s) = value.as_str() {
            cmd.args([key, s]);
        }
    }
    if let Some(monitor) = &hud.monitor_id {
        cmd.arg(format!("--hud-monitor={monitor}"));
    }
    if let Some(scale) = hud.scale {
        cmd.args(["--hud-scale", &scale.to_string()]);
    }
    if let Some(session) = session {
        cmd.args(["--session", session]);
    }
    if let Some(path) = path {
        cmd.arg("--config").arg(path);
    }
    Ok(cmd)
}
async fn process(mut cmd: Command, action: &Action) -> Result<serde_json::Value, K> {
    match action {
        Action::Auth => {
            cmd.args(["doctor", "--auth"]);
        }
        Action::Check => {
            cmd.arg("self-check");
        }
        Action::StartDaemon => {
            cmd.args(["daemon", "start"]);
        }
        Action::Probe { name, role } => {
            cmd.args(["provider", "test", name]);
            if let Some(role) = role {
                cmd.args(["--role", role]);
            }
        }
        _ => unreachable!(),
    }
    let output = if *action == Action::StartDaemon {
        // The launcher owns the platform consent / readiness deadline.
        cmd.output().await
    } else {
        timeout(Duration::from_secs(15), cmd.output())
            .await
            .map_err(|_| K::TuiTimedOut)?
    }
    .map_err(|_| K::TuiUnavailable)?;
    let result = serde_json::from_slice::<serde_json::Value>(&output.stdout);
    if output.status.success()
        || matches!(action, Action::Probe { .. } | Action::Auth) && result.is_ok()
    {
        let mut data = result.map_err(|_| K::TuiUnavailable)?;
        if let Some(value) = data.get_mut("result").filter(|v| v.is_object()) {
            return Ok(value.take());
        }
        return Ok(data);
    }
    Err(match output.status.code() {
        Some(3) => K::LiveNeedsModel,
        Some(4) => K::CheckDesktopAccess,
        Some(5) => K::TuiBusy,
        _ if *action == Action::StartDaemon => K::LiveStartFailed,
        _ => K::CheckUnavailable,
    })
}
type Output = Result<serde_json::Value, K>;
fn decode_probe(output: Output) -> ProviderProbeResult {
    let stage = if output == Err(K::TuiTimedOut) {
        ProbeStage::Timeout
    } else {
        ProbeStage::Endpoint
    };
    output
        .ok()
        .and_then(|data| serde_json::from_value(data).ok())
        .unwrap_or(ProviderProbeResult {
            status: ProbeStatus::Failed,
            stage,
            latency_ms: None,
            http_status: None,
        })
}

impl Checks {
    fn finish(&mut self, auth: bool, output: Output) {
        self.running = false;
        let data = match output {
            Ok(data) => data,
            Err(k) => {
                self.error = Some(k);
                return;
            }
        };
        if auth {
            if let Some(checks) = data["checks"].as_array().filter(|c| !c.is_empty()) {
                self.auth = Some(
                    if let Some(failed) = checks.iter().find(|c| c["ok"] != true) {
                        Err(failed["name"].as_str().unwrap_or_default().into())
                    } else {
                        Ok(checks.len())
                    },
                )
            } else {
                self.error = Some(K::CheckUnavailable)
            }
        } else if let Ok(report) = serde_json::from_value::<HudSelfCheck>(data) {
            self.report = Some(report);
        } else {
            self.error = Some(K::CheckUnavailable)
        }
    }
}
struct Restore {
    paste: bool,
}
impl Restore {
    fn restore(&self) {
        #[cfg(target_os = "macos")]
        let _ = crossterm::execute!(io::stdout(), event::DisableFocusChange);
        if self.paste {
            let _ = crossterm::execute!(io::stdout(), event::DisableBracketedPaste);
        }
        ratatui::restore()
    }
}
impl Drop for Restore {
    fn drop(&mut self) {
        self.restore()
    }
}
type InputEvents = tokio::sync::mpsc::Receiver<io::Result<Event>>;
fn input() -> InputEvents {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::task::spawn_blocking(move || {
        while !tx.is_closed() {
            let event = match event::poll(Duration::from_millis(100)) {
                Ok(false) => continue,
                Ok(true) => event::read(),
                Err(e) => Err(e),
            };
            let failed = event.is_err();
            if tx.blocking_send(event).is_err() || failed {
                break;
            }
        }
    });
    rx
}

/// Read the entire clipboard or discard it, including any partial output on failure.
pub async fn read_clipboard(mut cmd: Command) -> Option<SecretValue> {
    const MAX_BYTES: u64 = 64 * 1024;
    timeout(Duration::from_millis(500), async {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut text = String::new();
        let bytes = child
            .stdout
            .take()?
            .take(MAX_BYTES + 1)
            .read_to_string(&mut text)
            .await
            .ok()?;
        if bytes as u64 > MAX_BYTES || !child.wait().await.ok()?.success() {
            return None;
        }
        Some(SecretValue::new(text))
    })
    .await
    .ok()
    .flatten()
}

type KeyResult = io::Result<Result<Option<KeyCode>, crate::cli::ExitStatusCode>>;

pub struct PendingPaste {
    read: Fuse<BoxFuture<'static, Option<SecretValue>>>,
    keys: VecDeque<KeyCode>,
    editing: bool,
}
impl Default for PendingPaste {
    fn default() -> Self {
        Self {
            read: Fuse::terminated(),
            keys: VecDeque::new(),
            editing: false,
        }
    }
}
impl PendingPaste {
    pub fn new(
        read: impl Future<Output = Option<SecretValue>> + Send + 'static,
        editing: bool,
    ) -> Self {
        Self {
            read: read.boxed().fuse(),
            keys: VecDeque::new(),
            editing,
        }
    }

    pub async fn console(&mut self, app: &mut Console, events: &mut InputEvents) -> KeyResult {
        let live_editor = app.tab == Tab::Live && app.prompt.editor.is_some();
        let accepts_paste = live_editor || app.tab == Tab::Models && app.models.accepts_paste();
        self.next(
            events,
            accepts_paste,
            live_editor || app.models.writing(),
            |s| app.paste(s),
        )
        .await
    }

    async fn next(
        &mut self,
        events: &mut InputEvents,
        accepts_paste: bool,
        editing: bool,
        paste: impl FnOnce(&str),
    ) -> KeyResult {
        // Check again after async replies and after every replayed key. Enter
        // can close the draft or leave it open after a validation error.
        if !accepts_paste || self.editing != editing {
            *self = Self::default();
        }
        if self.read.is_terminated()
            && let Some(key) = self.keys.pop_front()
        {
            return Ok(Ok(Some(key)));
        }
        let event = tokio::select! {
            // Honor an already buffered Escape or focus change before committing.
            biased;
            Some(event) = events.recv() => event?,
            text = &mut self.read => {
                // A failed or rejected read must never submit the previous value.
                if let Some(text) = text.filter(|text| paste_line(text.expose()).is_some()) {
                    paste(text.expose());
                    self.editing = true;
                    return Ok(Ok(self.keys.pop_front()));
                }
                self.keys.clear();
                return Ok(Ok(None));
            }
        };
        Ok(self.key(event, accepts_paste, editing, paste))
    }

    fn key(
        &mut self,
        event: Event,
        accepts_paste: bool,
        editing: bool,
        paste: impl FnOnce(&str),
    ) -> Result<Option<KeyCode>, crate::cli::ExitStatusCode> {
        // Never deliver a late clipboard result to a different field or draft.
        if matches!(event, Event::Paste(_) | Event::FocusLost) {
            *self = Self::default();
        }
        if let Event::Paste(value) = event {
            paste(SecretValue::new(value).expose());
            return Ok(None);
        }
        if let Event::Key(k) = event
            && matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        {
            if cfg!(target_os = "macos")
                && matches!(k.code, Char('v' | 'V'))
                && k.modifiers
                    .intersects(KeyModifiers::SUPER | KeyModifiers::META)
            {
                if accepts_paste && k.kind == KeyEventKind::Press {
                    *self = Self::new(read_clipboard(Command::new("/usr/bin/pbpaste")), editing);
                }
                return Ok(None);
            }
            if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == Char('c') {
                *self = Self::default();
                return Err(crate::cli::ExitStatusCode::SigInt);
            }
            if !self.read.is_terminated() {
                if matches!(
                    k.code,
                    Char(_) | Backspace | Delete | Left | Right | Home | End | Enter
                ) {
                    if self.keys.len() < 16 {
                        self.keys.push_back(k.code);
                    }
                    return Ok(None);
                }
                // Esc and field/tab navigation take effect immediately.
                *self = Self::default();
            }
            return Ok(Some(k.code));
        }
        Ok(None)
    }
}

pub async fn run(
    path: &Path,
    hud: HudOptions,
    ipc: &dyn DaemonIpc,
    ledger: &JsonlLedger,
) -> Result<crate::cli::ExitStatusCode, Error> {
    run_with_session(path, hud, None, ipc, ledger).await
}
struct ActivityUpdate {
    stamp: Option<HistoryStamp>,
    history: Option<io::Result<Vec<HistoryRecord>>>,
    usage: Option<io::Result<UsageSummary>>,
}

fn read_activity(
    ledger: &JsonlLedger,
    previous: Option<HistoryStamp>,
    usage: bool,
) -> ActivityUpdate {
    const DAYS: usize = 7;
    // Sample before reading. An append during the read invalidates the next tick.
    let mut stamp = ledger
        .history_stamp(DAYS, std::time::SystemTime::now())
        .ok();
    let history = (stamp.is_none() || stamp != previous).then(|| {
        let result = ledger.history_records(DAYS).map(|mut records| {
            records.sort_by_key(|r| std::cmp::Reverse(r.timestamp_ms));
            records
        });
        if result.is_err() {
            stamp = None;
        }
        result
    });
    ActivityUpdate {
        stamp,
        history,
        usage: usage.then(|| ledger.usage_summary(1)),
    }
}

enum Reply {
    Activity(Box<ActivityUpdate>),
    Ipc(
        IpcRequest,
        Box<io::Result<IpcResponse>>,
        Option<uuid::Uuid>,
        Option<bool>,
    ),
    Process(Action, Output),
}
async fn ipc_call(
    ipc: &dyn DaemonIpc,
    request: IpcRequest,
    instance: Option<uuid::Uuid>,
    checking: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Reply {
    let (reply, failed) = request_with_handoff(ipc, &request, checking.as_deref()).await;
    Reply::Ipc(request, Box::new(reply), instance, failed)
}

// Start a separate connection now. Only the reply waits for the console loop.
fn start_stop(ipc: &dyn DaemonIpc, instance: Option<uuid::Uuid>) -> BoxFuture<'_, Reply> {
    let Some(endpoint) = ipc.endpoint() else {
        // An in-process transport is borrowed. Poll it here before the next draw.
        let mut call = ipc_call(ipc, IpcRequest::Stop, instance, None).boxed();
        return match call.as_mut().now_or_never() {
            Some(reply) => futures::future::ready(reply).boxed(),
            None => call,
        };
    };
    let client = LocalIpcClient::new(endpoint);
    tokio::spawn(async move { client.request(IpcRequest::Stop).await })
        .map(move |result| {
            let reply = result.unwrap_or_else(|error| Err(io::Error::other(error)));
            Reply::Ipc(IpcRequest::Stop, Box::new(reply), instance, None)
        })
        .boxed()
}

async fn request_with_handoff(
    ipc: &dyn DaemonIpc,
    request: &IpcRequest,
    checking: Option<&std::sync::atomic::AtomicBool>,
) -> (io::Result<IpcResponse>, Option<bool>) {
    if let IpcRequest::StartPrompt {
        nonce,
        request_id,
        text,
    } = request
    {
        return (
            foreground::local_prompt(ipc, *nonce, *request_id, text, checking).await,
            None,
        );
    }
    if *request == IpcRequest::StatusCurrent
        && let Some(endpoint) = ipc.endpoint()
    {
        match LocalIpcClient::new(endpoint).current_status().await {
            Ok(current) => {
                return (
                    Ok(IpcResponse::Status(current.status)),
                    current.handoff_stop_failed,
                );
            }
            // Older v2 peers may only understand Status.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                ) =>
            {
                return (ipc.request(IpcRequest::Status).await, None);
            }
            Err(e) => return (Err(e), None),
        }
    }
    (ipc.request(request.clone()).await, None)
}
pub async fn run_with_session(
    path: &Path,
    hud: HudOptions,
    session: Option<String>,
    ipc: &dyn DaemonIpc,
    ledger: &JsonlLedger,
) -> Result<crate::cli::ExitStatusCode, Error> {
    Console::run_with_config(Some(path), hud, session, ipc, ledger).await
}

impl Console {
    /// Preserve whether the operator selected a path when starting a new Owner.
    pub async fn run_with_config(
        explicit: Option<&Path>,
        hud: HudOptions,
        session: Option<String>,
        ipc: &dyn DaemonIpc,
        ledger: &JsonlLedger,
    ) -> Result<crate::cli::ExitStatusCode, Error> {
        run_console(explicit, hud, session, ipc, ledger).await
    }
}

async fn run_console(
    explicit: Option<&Path>,
    mut hud: HudOptions,
    session: Option<String>,
    ipc: &dyn DaemonIpc,
    ledger: &JsonlLedger,
) -> Result<crate::cli::ExitStatusCode, Error> {
    let root = default_config_dir().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let default = root.join("deskdive.toml");
    let path = explicit.unwrap_or(&default);
    let display = Display::detect();
    let config = setup::detect_settings(path, explicit.is_some()).map_err(|e| {
        let ui = display.ui(hud.locale);
        ui.text(if e.kind() == io::ErrorKind::InvalidData {
            K::TuiInvalidConfig
        } else {
            K::TuiConfigUnreadable
        })
        .replace("{path}", &ui.safe(&path.to_string_lossy()))
    })?;
    let mut terminal = ratatui::try_init()?;
    // An ASCII locale on Unix still needs paste boundaries to distinguish CR from Enter.
    let restore = Restore {
        paste: cfg!(unix) || !display.ascii,
    };
    if restore.paste {
        crossterm::execute!(io::stdout(), event::EnableBracketedPaste)?;
    }
    #[cfg(target_os = "macos")]
    crossterm::execute!(io::stdout(), event::EnableFocusChange)?;
    let mut events = input();
    let mut clipboard = PendingPaste::default();
    let cfg = if let Some(cfg) = config {
        cfg
    } else {
        let mut wizard = Wizard::new(&root);
        wizard.locale = hud.locale;
        let mut checks = FuturesUnordered::new();
        loop {
            terminal.draw(|frame| wizard.render(frame, ""))?;
            tokio::select! {
                input = clipboard.next(&mut events, wizard.accepts_paste(), wizard.writing(), |s| wizard.paste(s)) => {
                    let k = match input? {
                        Ok(Some(k)) => k,
                        Ok(None) => continue,
                        Err(code) => return Ok(code),
                    };
                    match wizard.handle(k){
                        WizardAction::Continue=>{}
                        WizardAction::Quit=>return Ok(crate::cli::ExitStatusCode::Ok),
                        WizardAction::SelfCheck=>{
                            hud.locale=wizard.locale;
                            checks.push(process(command(None,&hud,session.as_deref())?,&Action::Check))
                        }
                        WizardAction::Save=>match wizard.save(path,&EnvFileStore::new(root.join("env"))){
                            Ok(cfg)=>{hud.locale=wizard.locale;break cfg}
                            Err(error)=>{
                                wizard.notice=Some(if error.downcast_ref::<io::Error>().is_some_and(|e|e.kind()==io::ErrorKind::AlreadyExists){K::SetupConflict}else{K::TuiSaveFailed});
                            }
                        }
                    }
                }
                Some(result)=checks.next(),if !checks.is_empty()=>wizard.checks.finish(false,result),
            }
        }
    };
    let mut app = Console::open(path, &root, cfg, &hud);
    let mut jobs = FuturesUnordered::new();
    let mut status_in_flight = false;
    let mut history_stamp = None;
    let mut activity_pending = false;
    let mut activity_in_flight = false;
    let mut refresh = true;
    let period = Duration::from_secs(1);
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut start_pid = None;
    loop {
        if refresh && !status_in_flight {
            refresh = false;
            status_in_flight = true;
            jobs.push(ipc_call(ipc, IpcRequest::StatusCurrent, None, None).boxed());
            activity_pending = true;
        }
        if activity_pending && !activity_in_flight && matches!(app.tab, Tab::Live | Tab::Activity) {
            activity_in_flight = true;
            activity_pending = false;
            let ledger = ledger.clone();
            let previous = history_stamp.take();
            let usage = app.tab == Tab::Activity;
            jobs.push(
                async move {
                    let update = tokio::task::spawn_blocking(move || {
                        read_activity(&ledger, previous, usage)
                    })
                    .await
                    .unwrap_or_else(|e| ActivityUpdate {
                        stamp: None,
                        history: Some(Err(io::Error::other(e))),
                        usage: None,
                    });
                    Reply::Activity(Box::new(update))
                }
                .boxed(),
            );
        }
        terminal.draw(|f| {
            app.render(f);
        })?;
        tokio::select! {
            _=timer.tick()=>refresh=true,
            input = clipboard.console(&mut app, &mut events) => {
                let k = match input? {
                    Ok(Some(k)) => k,
                    Ok(None) => continue,
                    Err(code) => return Ok(code),
                };
                let old=app.tab;
                let action=app.handle(k);
                if app.tab!=old{activity_pending=true}
                match action{
                    Action::Quit=>return Ok(crate::cli::ExitStatusCode::Ok),
                    Action::None=>{}
                    Action::Request(IpcRequest::StatusCurrent)=>refresh=true,
                    Action::Request(req)=>{
                        let instance = app.status.as_ref().and_then(|s| s.instance.as_ref().map(|i| i.nonce));
                        let reply = if req == IpcRequest::Stop {
                            start_stop(ipc, instance)
                        } else {
                            ipc_call(ipc, req, instance, app.prompt.checking.clone()).boxed()
                        };
                        jobs.push(reply);
                    }
                    _=>{
                        hud.locale=app.settings.locale;hud.anchor=app.settings.hud_anchor;
                        hud.style=app.settings.hud_style;hud.skin=app.settings.skin.clone();
                        let starting = action == Action::StartDaemon;
                        // A redirected default must still be a default in the child.
                        let config = if starting { explicit } else { Some(path) };
                        let cmd=command(config,&hud,session.as_deref())?;
                        jobs.push(async move{let result=process(cmd,&action).await;Reply::Process(action,result)}.boxed())
                    }
                }
            }
            Some(reply)=jobs.next(),if !jobs.is_empty()=>match reply{
                Reply::Activity(mut update)=>{
                    activity_in_flight=false;
                    history_stamp=update.stamp.take();
                    app.apply_activity(*update);
                }
                Reply::Ipc(req,result,instance,failed)=>{
                    let result = *result;
                    if req==IpcRequest::StatusCurrent{
                        status_in_flight=false;
                        if app.connection==Connection::Starting{
                            if start_pid.is_none(){continue}
                            if let Ok(IpcResponse::Status(data))=&result && data.instance.as_ref().map(|i|i.pid)!=start_pid{
                                app.connection=Connection::Unavailable(K::TuiBusy);continue
                            }
                            app.connection=Connection::Checking;
                            start_pid=None;
                        }
                    }else{
                        if !matches!(req, IpcRequest::Shell(crate::daemon::ShellRequest::Read { .. })) {
                            refresh = true;
                        }
                        if instance!=app.status.as_ref().and_then(|s|s.instance.as_ref().map(|i|i.nonce)){continue}
                    }
                    app.receive_with_handoff(&req,result,failed);
                    if req == IpcRequest::StatusCurrent && app.connection == Connection::Connected && let Some(read) = app.prompt.read() {
                        let nonce = app.status.as_ref().and_then(|s| s.instance.as_ref().map(|i| i.nonce));
                        jobs.push(ipc_call(ipc, read, nonce, None).boxed());
                    }
                }
                Reply::Process(action,result)=>match action{
                    Action::StartDaemon=>{
                        refresh=true;
                        start_pid=result.as_ref().ok().and_then(|value|value["pid"].as_u64()).and_then(|pid|u32::try_from(pid).ok());
                        if start_pid.is_none(){app.connection=Connection::Checking;app.notice=Some(result.err().unwrap_or(K::LiveStartFailed))}
                    }
                    Action::Probe{name,role}=>{
                        app.models.probe_result(name,role,decode_probe(result));
                    }
                    _=>app.system.checks.finish(action==Action::Auth,result),
                }
            },
        }
    }
}

#[tokio::test]
async fn stop_reaches_the_daemon_before_the_console_polls_replies() {
    use crate::{
        control::SessionEvent,
        daemon::{DaemonServer, spawn_ipc_server},
        host::local::test_host,
        overlay::FakeOverlay,
    };
    let (host, _) = test_host().await;
    let mut events = host.control().events().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let server = DaemonServer::new(
        host.control().clone(),
        std::sync::Arc::new(FakeOverlay::new()),
        dir.path().join("app.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("logs")).unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    let endpoint = dir.path().join("run/test.sock");
    #[cfg(windows)]
    let endpoint = PathBuf::from(format!(r"\\.\pipe\deskdive-{}", uuid::Uuid::new_v4()));
    let task = spawn_ipc_server(&endpoint, server.clone()).unwrap();
    let nonce = server.instance().nonce;
    let ipc = LocalIpcClient::new(endpoint);
    let reply = start_stop(&ipc, Some(nonce));
    timeout(Duration::from_secs(2), async {
        while !matches!(
            events.recv().await.unwrap(),
            SessionEvent::State(SessionState::Terminated)
        ) {}
    })
    .await
    .unwrap();
    let Reply::Ipc(IpcRequest::Stop, result, Some(instance), _) = reply.await else {
        panic!("missing Stop reply");
    };
    assert_eq!(instance, nonce);
    assert_eq!(result.unwrap(), IpcResponse::Accepted);
    server.cancellation_token().cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn stop_starts_borrowed_transport_before_the_next_draw() {
    struct Borrowed(tokio::sync::Notify);
    impl DaemonIpc for Borrowed {
        fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
            Box::pin(async move {
                assert_eq!(request, IpcRequest::Stop);
                self.0.notify_one();
                tokio::task::yield_now().await;
                Ok(IpcResponse::Accepted)
            })
        }
    }
    let ipc = Borrowed(tokio::sync::Notify::new());
    let reply = start_stop(&ipc, None);
    assert!(ipc.0.notified().now_or_never().is_some());
    assert!(matches!(reply.await, Reply::Ipc(_, result, _, _) if result.is_ok()));
}

#[test]
fn live_refresh_skips_unchanged_history_and_tracks_the_entire_utc_window() {
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };
    let dir = tempfile::tempdir().unwrap();
    let ledger = JsonlLedger::new(dir.path().to_owned()).unwrap();
    let initial = read_activity(&ledger, None, false);
    assert!(initial.history.unwrap().unwrap().is_empty());
    let unchanged = read_activity(&ledger, initial.stamp, false);
    assert!(unchanged.history.is_none() && unchanged.usage.is_none());
    let now = SystemTime::now();
    let today = now.duration_since(UNIX_EPOCH).unwrap().as_secs() / 86400;
    let path = |day| {
        dir.path()
            .join(format!("history-{}.jsonl", utc_date(day * 86_400_000)))
    };
    let file = path(today - 1);
    fs::write(&file, b"").unwrap();
    let added = read_activity(&ledger, unchanged.stamp, false);
    assert!(added.history.is_some());
    let set_time = || {
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap()
    };
    set_time();
    let touched = read_activity(&ledger, added.stamp, false);
    assert!(touched.history.is_some());
    fs::write(&file, b"\n").unwrap();
    set_time();
    let resized = read_activity(&ledger, touched.stamp, false);
    assert!(resized.history.is_some());
    fs::rename(&file, path(today)).unwrap();
    let renamed = read_activity(&ledger, resized.stamp, true);
    assert!(renamed.history.is_some() && renamed.usage.is_some());
    assert!(
        ledger.history_stamp(7, now).unwrap()
            != ledger
                .history_stamp(7, now + Duration::from_secs(86_400))
                .unwrap()
    );
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn probe_subprocess_passes_only_route_selectors_and_decodes_failure_latency() {
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        r#"
       [ "$#" = 5 ] && [ "$1" = provider ] && [ "$2" = test ] &&
       [ "$3" = studio ] && [ "$4" = --role ] && [ "$5" = motor ] || exit 2
       echo 'untrusted endpoint response' >&2
       echo '{"status":"auth_required","stage":"http","http_status":401,"latency_ms":17}'
       exit 4
    "#,
        "deskdive",
    ]);
    let cfg=AppConfig::from_toml_str("version=1\n[routing]\nmotor='studio'\n[providers.studio]\nkind='openai-grounding'\nmodel='local'").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut app = Console::open(
        &dir.path().join("settings.toml"),
        dir.path(),
        cfg,
        &HudOptions::default(),
    );
    app.display = Display::default();
    for key in [Char('2'), Home, Down, Down, Down, Down] {
        app.handle(key);
    }
    let action = app.handle(Char('t'));
    assert_ne!(app.handle(Char('t')), action);
    let result = decode_probe(process(cmd, &action).await);
    assert_eq!(result.status, ProbeStatus::AuthRequired);
    assert_eq!(result.latency_ms, Some(17));
    let Action::Probe { name, role } = action else {
        panic!()
    };
    app.handle(Home);
    app.models.probe_result(name, role, result);
    let mut page = Page::new(app.ui(), 60);
    app.models.render(&mut page, &app.scroll[1]);
    assert!(!page.notice.contains("17 ms"));
    for _ in 0..4 {
        app.handle(Down);
    }
    app.models.render(&mut page, &app.scroll[1]);
    assert!(
        page.notice.contains("17 ms") && page.notice.contains(app.ui().text(K::ProbeAuthRequired))
    );
    assert!(!page.notice.contains("untrusted"));
}
