//! Immutable session-local shortcuts. Only the expanded Update enters admission.
use std::collections::BTreeMap;

use crate::{
    control::{Action, CommandOrigin, Update},
    desktop::DesktopBackend,
};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Settings")]
pub struct Aliases {
    apps: BTreeMap<AppAliasId, App>,
    phrases: BTreeMap<String, AliasAction>,
}

impl std::fmt::Debug for Aliases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Aliases").finish_non_exhaustive()
    }
}

super::local_id!(AppAliasId);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    linux: Option<String>,
    windows: Option<String>,
    macos: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    apps: BTreeMap<AppAliasId, App>,
    #[serde(default)]
    phrases: BTreeMap<String, AliasAction>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AliasAction {
    LaunchApp(AppAliasId),
    FocusWindow(AppAliasId),
    OpenUrl(#[serde(deserialize_with = "http_url", serialize_with = "serialize_url")] Url),
    #[serde(rename = "action")]
    ExistingInstant(InstantAlias),
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InstantAlias {
    Clear,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
}

fn serialize_url<S: serde::Serializer>(url: &Url, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(url.as_str())
}

fn http_url<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Url, D::Error> {
    let raw = String::deserialize(d)?;
    let invalid = || serde::de::Error::custom("Expected a literal HTTP(S) URL");
    if raw.contains(|c: char| c.is_control() || c.is_whitespace())
        || raw.contains(['{', '}', '$', '*', '\u{60}', '\\', '|', '<', '>'])
    {
        return Err(invalid());
    }
    let url = Url::parse(&raw).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid());
    }
    Ok(url)
}

fn phrase_key(text: &str) -> Option<String> {
    if text.chars().take(81).count() > 80
        || !text.chars().all(|c| {
            c.is_alphanumeric()
                || matches!(c, ' ' | '-' | '_' | '.' | '\'' | '’' | '!' | '。' | '！')
        })
    {
        return None;
    }
    let key = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let key = key.trim_end_matches(['.', '!', '。', '！']).trim_end();
    (!key.is_empty()).then(|| key.to_owned())
}

fn reserved(key: &str) -> bool {
    let verb = key.split_whitespace().next().unwrap_or_default();
    matches!(
        verb,
        "stop"
            | "cancel"
            | "pause"
            | "resume"
            | "reset"
            | "resetsession"
            | "resetsafety"
            | "reset_session"
            | "reset_safety"
            | "reset-session"
            | "reset-safety"
            | "remember"
            | "type"
            | "dictate"
            | "输入"
            | "听写"
            | "confirm"
            | "approve"
            | "revoke"
            | "release"
            | "停止"
            | "停"
            | "取消"
            | "暂停"
            | "继续"
            | "恢复"
            | "重置"
            | "重置会话"
            | "重置安全"
            | "стоп"
            | "остановись"
            | "отмена"
            | "отмени"
            | "отменить"
            | "пауза"
            | "продолжить"
    ) || matches!(key, "emergency stop" | "экстренная остановка")
        || key.starts_with("write memory.md")
        || key.starts_with("append memory.md")
}

fn identifier(id: &str) -> bool {
    id.starts_with(|c: char| c.is_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '!'))
}

impl TryFrom<Settings> for Aliases {
    type Error = &'static str;

    fn try_from(settings: Settings) -> Result<Self, Self::Error> {
        let Settings { apps, phrases } = settings;
        for app in apps.values() {
            let targets = [&app.linux, &app.windows, &app.macos];
            if targets.iter().all(|v| v.is_none())
                || app.macos.as_ref().is_some_and(|id| {
                    !id.contains('.')
                        || id.ends_with(".app")
                        || !id.split('.').all(|part| {
                            !part.is_empty()
                                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        })
                })
                || targets
                    .into_iter()
                    .flatten()
                    .any(|target| !identifier(target))
            {
                return Err("Expected a literal application identifier");
            }
        }
        let mut aliases = Self {
            apps,
            phrases: BTreeMap::new(),
        };
        for (text, action) in phrases {
            let key = phrase_key(&text).ok_or("Invalid alias phrase")?;
            if let AliasAction::LaunchApp(id) | AliasAction::FocusWindow(id) = &action
                && !aliases.apps.contains_key(id)
            {
                return Err("Unknown application alias");
            }
            if reserved(&key) || aliases.phrases.insert(key, action).is_some() {
                return Err("Reserved or duplicate alias phrase");
            }
        }
        Ok(aliases)
    }
}

impl Aliases {
    pub(crate) fn matches(&self, text: &str) -> bool {
        !self.phrases.is_empty()
            && phrase_key(text).is_some_and(|key| self.phrases.contains_key(&key))
    }

    /// A matched but unauthorized/unavailable command is terminal. Only an
    /// unmatched phrase may continue through normal prompt routing.
    pub async fn resolve(
        &self,
        origin: CommandOrigin,
        addressed: bool,
        text: &str,
        desktop: &dyn DesktopBackend,
    ) -> Result<Option<Update>, &'static str> {
        let Some(action) = phrase_key(text).and_then(|key| self.phrases.get(&key)) else {
            return Ok(None);
        };
        if !(matches!(
            origin,
            CommandOrigin::Cli | CommandOrigin::Tui | CommandOrigin::LocalText
        ) || (origin == CommandOrigin::CommittedSpeech && addressed))
        {
            return Err("Alias requires operator input");
        }
        let semantic = |intent: &str, target: String, effect: &str| Update::SemanticAction {
            intent: intent.into(),
            target,
            expected_effect: effect.into(),
        };
        let update = match action {
            AliasAction::LaunchApp(id) | AliasAction::FocusWindow(id) => {
                let app = &self.apps[id];
                let platform = if cfg!(windows) {
                    &app.windows
                } else if cfg!(target_os = "macos") {
                    &app.macos
                } else {
                    &app.linux
                };
                let mut target = platform
                    .clone()
                    .ok_or("Application unavailable on this platform")?;
                if matches!(action, AliasAction::LaunchApp(_)) {
                    // An explicit desktop ID must never resolve by display name.
                    if cfg!(target_os = "linux") && !target.ends_with(".desktop") {
                        target.push_str(".desktop");
                    }
                    semantic("launch_app", target, "Application opened")
                } else {
                    // A title containing the app name is not an application identity.
                    let windows = desktop
                        .list_windows()
                        .await
                        .ok()
                        .flatten()
                        .ok_or("Window enumeration unavailable")?;
                    let app = target.strip_suffix(".desktop").unwrap_or(&target);
                    let mut matches = windows.iter().filter(|w| {
                        w.app.as_ref().is_some_and(|id| {
                            if cfg!(windows) {
                                id.eq_ignore_ascii_case(app)
                            } else {
                                id == app
                            }
                        })
                    });
                    let window = matches.next().ok_or("Application window unavailable")?;
                    if matches.next().is_some() || window.id.trim().is_empty() {
                        return Err("Ambiguous application window");
                    }
                    semantic("focus_window", window.id.clone(), "Window focused")
                }
            }
            AliasAction::OpenUrl(url) => semantic("open_url", url.to_string(), "Open URL"),
            AliasAction::ExistingInstant(instant) => match instant {
                InstantAlias::Clear => Update::Ready(Action::Clear),
                InstantAlias::ScrollUp => Update::instant_scroll(3),
                InstantAlias::ScrollDown => Update::instant_scroll(-3),
                InstantAlias::PageUp => Update::instant_scroll(8),
                InstantAlias::PageDown => Update::instant_scroll(-8),
            },
        };
        Ok(Some(update))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: &str = r#"
        [apps.editor]
        linux = "code"
        windows = "Code.exe"
        macos = "com.microsoft.VSCode"
        [phrases]
        "open my editor" = { launch_app = "editor" }
        "切换编辑器" = { focus_window = "editor" }
        "clear my annotations" = { action = "clear" }
        "go to docs" = { open_url = "https://example.org/doc" }
    "#;

    #[tokio::test]
    async fn exact_private_expansions_only_for_addressed_operators() {
        use CommandOrigin::*;
        let aliases: Aliases = toml::from_str(SETTINGS).unwrap();
        assert_eq!(format!("{aliases:?}"), "Aliases { .. }");
        let desktop = crate::desktop::FakeDesktop::new();
        let candidate = |id: &str| crate::desktop::FocusCandidate {
            id: id.into(),
            title: "Document".into(),
            class: None,
            app: Some(
                if cfg!(windows) {
                    "Code.exe"
                } else if cfg!(target_os = "macos") {
                    "com.microsoft.VSCode"
                } else {
                    "code"
                }
                .into(),
            ),
        };
        desktop.set_windows(Some(vec![candidate("42")]));
        for origin in [Cli, Tui, LocalText, CommittedSpeech] {
            let resolve = async |s: &str| {
                let update = aliases
                    .resolve(origin, origin == CommittedSpeech, s, &desktop)
                    .await
                    .unwrap();
                if let Some(update) = &update {
                    crate::control::ControlValidation::update(update).unwrap();
                }
                update
            };
            assert!(
                matches!(resolve(" OPEN  my editor! ").await, Some(Update::SemanticAction { intent, target, .. })
                if intent == "launch_app" && ["code.desktop","Code.exe","com.microsoft.VSCode"].contains(&target.as_str()))
            );
            assert!(
                matches!(resolve("切换编辑器").await, Some(Update::SemanticAction { intent, target, .. }) if intent=="focus_window" && target == "42")
            );
            assert!(
                matches!(resolve("go to docs").await, Some(Update::SemanticAction { intent, target, .. })
                if intent == "open_url" && target == "https://example.org/doc")
            );
            assert_eq!(
                resolve("clear my annotations").await,
                Some(Update::Ready(Action::Clear))
            );
            assert_eq!(resolve("please open my editor").await, None);
            assert_eq!(resolve("open my editor then quit").await, None);
        }
        desktop.set_windows(Some(vec![candidate("42"), candidate("45")]));
        assert!(
            aliases
                .resolve(Cli, false, "切换编辑器", &desktop)
                .await
                .is_err()
        );
        desktop.set_windows(Some(vec![crate::desktop::FocusCandidate {
            title: "code".into(),
            app: Some("code-other".into()),
            ..candidate("55")
        }]));
        assert!(
            aliases
                .resolve(Cli, false, "切换编辑器", &desktop)
                .await
                .is_err()
        );
        for origin in [ProvisionalSpeech, Mcp, Companion, Model, CommittedSpeech] {
            assert!(
                aliases
                    .resolve(
                        origin,
                        origin != CommittedSpeech,
                        "open my editor",
                        &desktop
                    )
                    .await
                    .is_err()
            );
        }
    }

    #[test]
    fn invalid_aliases_fail_before_the_session_starts() {
        let valid = |phrase: &str, action: &str| {
            toml::from_str::<Aliases>(&format!("[phrases]\n'{phrase}' = {{ {action} }}")).is_ok()
        };
        let clear = "action='clear'";
        for phrase in [
            " STOP! ",
            "PauSE",
            "Resume",
            "reset safety",
            "/reset_session",
            "Remember private",
            "emergency   stop",
            "停止",
            "СТОП",
            "type password",
            ".*",
            "a?b",
            "^clear$",
            "a|b",
            "",
        ] {
            assert!(!valid(phrase, clear), "{phrase}");
        }
        assert!(valid(&"界".repeat(80), clear));
        assert!(!valid(&"界".repeat(81), clear));
        for action in [
            "launch_app='missing'",
            "action='other alias'",
            "shell='cmd'",
            "open_url='file:///etc'",
            "open_url='https://example.org/{prompt}'",
            "action='clear', args=['a']",
        ] {
            assert!(!valid("test", action), "{action}");
        }
        for extra in [
            "'OPEN MY EDITOR!' = { action = 'clear' }",
            "[apps.bad]\nlinux = 'code --args'",
        ] {
            assert!(toml::from_str::<Aliases>(&format!("{SETTINGS}\n{extra}")).is_err());
        }
    }
}
