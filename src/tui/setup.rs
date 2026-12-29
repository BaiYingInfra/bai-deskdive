use super::*;
use models::{FormEvent, ProviderForm, credential};
use std::{fs, io::Write};

pub fn detect_config(path: &Path) -> io::Result<Option<AppConfig>> {
    detect_settings(path, true)
}

pub(super) fn detect_settings(path: &Path, explicit: bool) -> io::Result<Option<AppConfig>> {
    match fs::symlink_metadata(path) {
        Ok(_) => crate::cli::owner_settings(explicit.then_some(path))
            .map(Some)
            .map_err(|_| io::ErrorKind::InvalidData.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Preset {
    SglangOmni,
    Ollama,
    OpenAI,
    Anthropic,
    DeepSeek,
    Gemini,
    GeminiHttp,
    DashScope(QwenRegion),
    Custom,
    Skip,
}
impl Preset {
    pub fn choices() -> Vec<Self> {
        vec![
            Self::SglangOmni,
            Self::Ollama,
            Self::OpenAI,
            Self::Anthropic,
            Self::DeepSeek,
            Self::Gemini,
            Self::GeminiHttp,
            Self::DashScope(QwenRegion::Beijing),
            Self::Custom,
            Self::Skip,
        ]
    }
    fn kind(&self) -> &'static str {
        match self {
            Self::SglangOmni => "sglang-omni",
            Self::Ollama => "ollama",
            Self::OpenAI => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::DeepSeek => "deepseek-chat",
            Self::Gemini => "gemini-live",
            Self::GeminiHttp => "gemini-http",
            Self::DashScope(_) => "qwen-omni-realtime",
            _ => "",
        }
    }
    fn label(&self, ui: Ui) -> String {
        match self {
            Self::Custom => ui.text(K::SetupCustom).into(),
            Self::Skip => ui.text(K::SetupStep2Skip).into(),
            _ => models::protocol(self.kind(), ui),
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Step {
    #[default]
    Language,
    Model,
}
pub struct Wizard {
    pub step: Step,
    pub locale: Locale,
    pub presets: Vec<Preset>,
    pub selected: usize,
    pub display: Display,
    pub notice: Option<K>,
    pub(super) checks: Checks,
    store: EnvFileStore,
    form: Option<ProviderForm>,
    custom: Option<usize>,
    scroll: Scroll,
}
impl Default for Wizard {
    fn default() -> Self {
        Self::new(&crate::config::default_config_dir().unwrap_or_default())
    }
}
#[derive(PartialEq, Eq, Debug)]
pub enum WizardAction {
    Continue,
    SelfCheck,
    Save,
    Quit,
}
impl Wizard {
    pub fn new(root: &Path) -> Self {
        Self {
            step: Step::Language,
            locale: Locale::detect_system(),
            presets: Preset::choices(),
            selected: 0,
            display: Display::detect(),
            form: None,
            custom: None,
            notice: None,
            checks: Checks::default(),
            store: EnvFileStore::new(root.join("env")),
            scroll: Scroll::default(),
        }
    }
    fn begin_form(&mut self, kind: &str) {
        let mut form = ProviderForm::new(kind, true);
        if let Preset::DashScope(r) = self.presets[self.selected] {
            form.provider.region = Some(r)
        }
        form.refresh_source(&self.store, &AppConfig::default());
        self.form = Some(form)
    }
    pub(super) fn accepts_paste(&self) -> bool {
        self.step == Step::Model && self.form.as_ref().is_some_and(ProviderForm::accepts_paste)
    }
    pub(super) fn writing(&self) -> bool {
        self.form.as_ref().is_some_and(ProviderForm::writing)
    }
    pub fn paste(&mut self, text: &str) {
        if self.step == Step::Model
            && let Some(form) = &mut self.form
        {
            form.paste(text)
        }
    }
    pub fn handle(&mut self, key: KeyCode) -> WizardAction {
        use WizardAction::*;
        self.notice = None;
        let page = self.scroll.page.get().max(1);
        if key == Char('h') && !self.writing() && !self.checks.running {
            self.checks = Checks {
                running: true,
                ..Default::default()
            };
            return SelfCheck;
        }
        match self.step {
            Step::Language => {
                let mut i = index(&Locale::ALL, &self.locale);
                if navigate(key, &mut i, Locale::ALL.len(), page) {
                    self.locale = Locale::ALL[i]
                } else if key == Esc {
                    return Quit;
                } else if key == Enter {
                    self.step = Step::Model
                }
            }
            Step::Model => {
                if let Some(form) = &mut self.form {
                    match form.handle(
                        key,
                        self.display.ui(self.locale),
                        &AppConfig::default(),
                        &self.store,
                        page,
                    ) {
                        Ok(FormEvent::Save) => return Save,
                        Ok(FormEvent::Close) => self.form = None,
                        Err(k) => self.notice = Some(k),
                        _ => {}
                    }
                } else if let Some(i) = &mut self.custom {
                    if key == Esc {
                        self.custom = None
                    } else if key == Enter {
                        let kind = models::kinds()[*i];
                        self.custom = None;
                        self.begin_form(kind);
                    } else {
                        navigate(key, i, models::kinds().len(), page);
                    }
                } else if key == Esc {
                    self.step = Step::Language
                } else if key == Enter {
                    match &self.presets[self.selected] {
                        Preset::Custom => self.custom = Some(0),
                        Preset::Skip => return Save,
                        p => self.begin_form(p.kind()),
                    }
                } else {
                    navigate(key, &mut self.selected, self.presets.len(), page);
                }
            }
        }
        Continue
    }
    pub fn save(&self, path: &Path, store: &EnvFileStore) -> Result<AppConfig, Error> {
        let mut cfg = AppConfig::default();
        cfg.ui.locale = Some(self.locale.tag().into());
        cfg.ui.onboarding_completed = true;
        let mut pending = None;
        if let Some(form) = &self.form {
            let p = form.prepared();
            *models::route_mut(&mut cfg, form.role) = form.name.as_str().into();
            if matches!(
                crate::models::Catalog.resolve_protocol(&p)?,
                crate::models::WireProtocol::DashScopeRealtime
                    | crate::models::WireProtocol::GeminiLive
                    | crate::models::WireProtocol::OpenAiRealtime
            ) {
                cfg.routing.speech = "passthrough".into()
            }
            if let Some(key) = &form.secret {
                let name =
                    credential(&p).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
                if store
                    .lookup(&name)?
                    .is_some_and(|existing| existing.expose() != key.expose())
                {
                    return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
                }
                pending = Some((name, key));
            } else {
                store.resolve(&p)?;
            }
            cfg.providers.insert(form.name.clone(), p);
        } else if self.presets[self.selected] != Preset::Skip {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let raw = toml::to_string(&cfg)?;
        let validated = AppConfig::from_toml_str(&raw)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?
        }
        let mut file = fs::File::create_new(path)?;
        let result = (|| -> Result<(), Error> {
            file.write_all(raw.as_bytes())?;
            file.sync_all()?;
            if let Some((name, key)) = pending {
                store.store(&name, key)?
            }
            Ok(())
        })();
        drop(file);
        if result.is_err() {
            let _ = fs::remove_file(path);
        }
        result?;
        Ok(validated)
    }
    pub fn render(&self, frame: &mut Frame<'_>, notice: &str) {
        let ui = self.display.ui(self.locale);
        let t = |k| ui.text(k);
        let mut page = Page::new(ui, frame.area().width);
        match self.step {
            Step::Language => page.menu(
                K::SetupStep1,
                Locale::ALL.map(|l| ui.language(l).into()),
                index(&Locale::ALL, &self.locale),
            ),
            Step::Model => {
                if let Some(form) = &self.form {
                    form.render(&mut page)
                } else if let Some(i) = self.custom {
                    page.menu(
                        K::ModelsProtocol,
                        models::kinds()
                            .into_iter()
                            .map(|kind| models::protocol(kind, ui)),
                        i,
                    )
                } else {
                    page.menu(
                        K::SetupStep2,
                        self.presets.iter().map(|p| p.label(ui)),
                        self.selected,
                    )
                }
            }
        }
        if !self.form.as_ref().is_some_and(ProviderForm::writing) {
            page.hints.push(("h", K::SelfCheckBtn))
        }
        page.notice = if let Some(k) = self.notice {
            t(k).into()
        } else if !notice.is_empty() {
            ui.safe(notice)
        } else {
            self.checks.lines(ui).join("   /   ")
        };
        let header = Line::styled(
            format!("{}    {}/2", t(K::SetupTitle), self.step as usize + 1),
            Style::default().bold(),
        );
        page.draw(frame, header, &self.scroll)
    }
}

#[cfg(test)]
#[test]
fn ollama_save_keeps_the_draft_and_moves_to_model_id() {
    let home = tempfile::tempdir().unwrap();
    let mut wizard = Wizard::new(home.path());
    wizard.presets = vec![Preset::Ollama];
    for key in [Enter, Enter, End, Enter] {
        wizard.handle(key);
    }
    assert_eq!(wizard.step, Step::Model);
    assert_eq!(wizard.notice, Some(K::ModelsRequired));
    for key in [Enter, Char('a'), Enter, End] {
        wizard.handle(key);
    }
    assert_eq!(wizard.handle(Enter), WizardAction::Save);
    let form = wizard.form.unwrap();
    assert_eq!(form.name, "ollama");
    assert_eq!(form.provider.model.as_deref(), Some("a"));
    assert!(home.path().read_dir().unwrap().next().is_none());
}
