//! XDG base directory and desktop entry lookups shared by Linux desktop integrations.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::DesktopError;

pub(crate) fn resolve_data_home(
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, DesktopError> {
    if let Some(dir) = xdg_data_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Ok(dir);
    }
    let home = home.filter(|value| !value.is_empty()).ok_or_else(|| {
        DesktopError::Unavailable("HOME is unset; cannot locate desktop entries".into())
    })?;
    Ok(PathBuf::from(home).join(".local/share"))
}

/// XDG `applications` directories in lookup order, user directory first.
pub(crate) fn application_dirs_from(data_home: &Path, data_dirs: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = vec![data_home.join("applications")];
    let data_dirs = data_dirs
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("/usr/local/share:/usr/share");
    for dir in data_dirs.split(':') {
        let dir = dir.trim();
        if dir.is_empty() {
            continue;
        }
        let base = PathBuf::from(dir);
        if !base.is_absolute() {
            continue;
        }
        let path = base.join("applications");
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// Desktop entry directories for the current user.
pub(crate) fn application_dirs() -> Vec<PathBuf> {
    let xdg = std::env::var_os("XDG_DATA_HOME");
    let home = std::env::var_os("HOME");
    let data_dirs = std::env::var("XDG_DATA_DIRS").ok();
    resolve_data_home(xdg.as_deref(), home.as_deref())
        .map(|home| application_dirs_from(&home, data_dirs.as_deref()))
        .unwrap_or_default()
}

/// Keys of the `[Desktop Entry]` group (first value wins), or `None` without one.
pub(crate) fn parse_desktop_entry_section(content: &str) -> Option<BTreeMap<String, String>> {
    let mut in_desktop = false;
    let mut saw_desktop = false;
    let mut values = BTreeMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_desktop = trimmed == "[Desktop Entry]";
            if in_desktop {
                saw_desktop = true;
            }
            continue;
        }
        if !in_desktop || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            values
                .entry(key.trim().to_owned())
                .or_insert_with(|| value.trim().to_owned());
        }
    }
    saw_desktop.then_some(values)
}

pub(crate) async fn resolve_launch_target(target: String) -> Result<Option<String>, DesktopError> {
    tokio::task::spawn_blocking(move || {
        let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let dirs = application_dirs();
        resolve_app_id(&target, &dirs, &desktops)
    })
    .await
    .map_err(|err| DesktopError::Unavailable(err.to_string()))?
}

/// An explicit .desktop identity must exist. For ordinary launch requests
/// accept an exact ID or an unambiguous full display name. Never promote
/// an unresolved bare name into a verified policy identity.
pub(crate) fn resolve_app_id(
    target: &str,
    dirs: &[PathBuf],
    desktops: &str,
) -> Result<Option<String>, DesktopError> {
    let target = target.trim();
    let exact = target.strip_suffix(".desktop").unwrap_or(target);
    let invalid = || DesktopError::InvalidInput("Invalid desktop entry ID".into());
    if exact.is_empty() || exact.contains(['/', '\\']) || exact.starts_with('-') {
        return Err(invalid());
    }
    let names = |path: &Path| {
        if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return None;
        }
        let values = parse_desktop_entry_section(&std::fs::read_to_string(path).ok()?)?;
        visible_app_names(&values, desktops)
    };
    // XDG lookup stops at the first definition, including Hidden tombstones.
    for dir in dirs {
        let path = dir.join(format!("{exact}.desktop"));
        if path.exists() {
            return names(&path)
                .map(|_| Some(exact.to_owned()))
                .ok_or_else(invalid);
        }
    }
    if exact != target {
        return Err(invalid());
    }
    let wanted = target.to_lowercase();
    let mut seen = BTreeSet::new();
    let mut matched = None;
    let mut fallback = None;
    let mut fallback_ambiguous = false;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(id) = path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|s| s.strip_suffix(".desktop"))
            else {
                continue;
            };
            if !seen.insert(id.to_owned()) {
                continue;
            }
            let Some((primary, secondary)) = read_visible_entry(&path, desktops) else {
                continue;
            };
            if primary.contains(&wanted) {
                if matched.replace(id.to_owned()).is_some() {
                    return Err(DesktopError::InvalidInput("Ambiguous desktop entry".into()));
                }
            } else if !fallback_ambiguous && secondary.contains(&wanted) {
                if fallback.replace(id.to_owned()).is_some() {
                    fallback_ambiguous = true;
                }
            }
        }
    }
    if matched.is_some() {
        return Ok(matched);
    }
    if fallback_ambiguous {
        return Err(DesktopError::InvalidInput("Ambiguous desktop entry".into()));
    }
    Ok(fallback)
}

fn read_visible_entry(path: &Path, desktops: &str) -> Option<(Vec<String>, Vec<String>)> {
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let values = parse_desktop_entry_section(&std::fs::read_to_string(path).ok()?)?;
    visible_app_names(&values, desktops)?;
    let primary = values
        .iter()
        .filter(|(key, _)| *key == "Name" || key.starts_with("Name["))
        .map(|(_, name)| name.to_lowercase())
        .collect();
    let mut secondary: Vec<String> = values
        .iter()
        .filter(|(key, _)| *key == "GenericName" || key.starts_with("GenericName["))
        .map(|(_, name)| name.to_lowercase())
        .collect();
    if let Some(exec) = exec_basename(&values) {
        secondary.push(exec);
    }
    if let Some(mimes) = values.get("MimeType") {
        for mime in mimes.split(';') {
            if let Some(scheme) = mime.trim().strip_prefix("x-scheme-handler/") {
                let scheme = scheme.trim().to_ascii_lowercase();
                if !scheme.is_empty()
                    && !matches!(
                        scheme.as_str(),
                        "http" | "https" | "mailto" | "file" | "ftp" | "about" | "unknown"
                    )
                {
                    secondary.push(scheme);
                }
            }
        }
    }
    Some((primary, secondary))
}

/// Extract the lowercased executable basename from a desktop entry `Exec`
/// field, skipping leading `env` and `KEY=VALUE` assignments.
fn exec_basename(values: &BTreeMap<String, String>) -> Option<String> {
    let raw = values.get("Exec")?.trim();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = raw.chars().peekable();
    let mut quote = None;
    let mut in_token = false;
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if q == '"' && ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        in_token = true;
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        tokens.push(current);
    }
    let mut idx = 0;
    if let Some(first) = tokens.get(idx) {
        let base = first.rsplit('/').next().unwrap_or(first);
        if base == "env" {
            idx += 1;
            while let Some(tok) = tokens.get(idx) {
                let is_assign = tok
                    .split_once('=')
                    .is_some_and(|(k, _)| !k.is_empty() && !k.contains('/'));
                if is_assign {
                    idx += 1;
                } else {
                    break;
                }
            }
        }
    }
    let cmd = tokens.get(idx)?;
    let base = cmd.rsplit('/').next().unwrap_or(cmd).trim();
    (!base.is_empty()).then(|| base.to_lowercase())
}

/// Lowercased `Name` values (any locale) of an application entry shown on
/// `desktops`, or `None` when the entry is hidden there or not an application.
fn visible_app_names(values: &BTreeMap<String, String>, desktops: &str) -> Option<Vec<String>> {
    let lists_current = |key: &str| {
        values.get(key).map(|list| {
            list.split(';')
                .any(|d| !d.is_empty() && desktops.split(':').any(|c| c == d))
        })
    };
    let is_true = |key: &str| values.get(key).is_some_and(|v| v == "true");
    if values.get("Type").map(String::as_str) != Some("Application")
        || is_true("NoDisplay")
        || is_true("Hidden")
        || lists_current("OnlyShowIn") == Some(false)
        || lists_current("NotShowIn") == Some(true)
    {
        return None;
    }
    Some(
        values
            .iter()
            .filter(|(key, _)| *key == "Name" || key.starts_with("Name["))
            .map(|(_, name)| name.to_lowercase())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_xdg_data_home_is_ignored() {
        assert_eq!(
            resolve_data_home(
                Some(OsStr::new("relative/data")),
                Some(OsStr::new("/home/me"))
            )
            .unwrap(),
            PathBuf::from("/home/me/.local/share")
        );
        assert_eq!(
            resolve_data_home(Some(OsStr::new("/data/home")), Some(OsStr::new("/home/me")))
                .unwrap(),
            PathBuf::from("/data/home")
        );
        assert_eq!(
            resolve_data_home(Some(OsStr::new("")), Some(OsStr::new("/home/me"))).unwrap(),
            PathBuf::from("/home/me/.local/share")
        );
        assert!(resolve_data_home(None, None).is_err());
    }

    /// A user directory and a system directory, in XDG lookup order.
    fn entries(
        user: &[(&str, &str)],
        system: &[(&str, &str)],
    ) -> (tempfile::TempDir, Vec<PathBuf>) {
        let root = tempfile::tempdir().unwrap();
        let dirs = vec![root.path().join("user"), root.path().join("system")];
        for (dir, list) in dirs.iter().zip([user, system]) {
            std::fs::create_dir(dir).unwrap();
            for (id, keys) in list {
                let body = format!("[Desktop Entry]\nType=Application\n{keys}\n");
                std::fs::write(dir.join(format!("{id}.desktop")), body).unwrap();
            }
        }
        (root, dirs)
    }

    #[test]
    fn exact_desktop_filename_resolves_only_inside_application_dirs() {
        let (root, dirs) = entries(&[], &[("org.gnome.Calculator", "Name=Calculator")]);
        std::fs::write(root.path().join("x.desktop"), "").unwrap();
        assert_eq!(
            resolve_app_id("org.gnome.Calculator.desktop", &dirs, "")
                .unwrap()
                .unwrap(),
            "org.gnome.Calculator"
        );
        assert!(resolve_app_id("../x.desktop", &dirs, "").is_err());
    }

    #[test]
    fn desktop_symlink_to_fifo_does_not_block_name_lookup() {
        let (root, dirs) = entries(&[], &[("org.gnome.Calculator", "Name=Calculator")]);
        let fifo = root.path().join("pipe");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: path is a live, NUL-terminated pathname.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        std::os::unix::fs::symlink(fifo, dirs[0].join("pipe.desktop")).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(resolve_app_id("Calculator", &dirs, "")).unwrap());
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
                .unwrap()
                .unwrap(),
            "org.gnome.Calculator"
        );
    }

    #[test]
    fn exact_ids_take_precedence_and_ambiguous_names_never_launch() {
        let (_root, dirs) = entries(
            &[("editor", "Name=Editor")],
            &[
                ("editor", "Name=Overridden"),
                ("other", "Name=Editor\nName[fr]=Bloc"),
                ("another", "Name=Bloc"),
            ],
        );
        assert_eq!(
            resolve_app_id("editor.desktop", &dirs, "")
                .unwrap()
                .unwrap(),
            "editor"
        );
        assert_eq!(
            resolve_app_id("editor", &dirs, "").unwrap().unwrap(),
            "editor"
        );
        assert!(resolve_app_id("EDITOR", &dirs, "").is_err());
        assert!(resolve_app_id("Bloc", &dirs, "").is_err());
        assert!(resolve_app_id("missing.desktop", &dirs, "").is_err());
    }

    #[test]
    fn visible_names_resolve_only_on_a_complete_match() {
        let (_root, dirs) = entries(
            &[("foo", "Name=Something Else")],
            &[
                ("bar", "Name=foo"),
                ("org.gnome.Calculator", "Name=Calculator"),
                ("calc-pro", "Name=Calculator Pro"),
                ("pro-calc", "Name=Pro Calc"),
                (
                    "brave-browser",
                    "Name=Brave Web Browser\n[Desktop Action new-window]\nName=New Window",
                ),
            ],
        );
        let resolve = |name| resolve_app_id(name, &dirs, "GNOME").unwrap();
        assert_eq!(resolve("Brave"), None);
        assert_eq!(resolve("calculator").unwrap(), "org.gnome.Calculator");
        assert_eq!(resolve("calc"), None);
        assert_eq!(resolve("calculator p"), None);
        // An existing id is kept even when another entry is named like it.
        assert_eq!(resolve("foo").unwrap(), "foo");
        // Action names and unknown names cannot establish an identity.
        assert_eq!(resolve("New Window"), None);
        assert_eq!(resolve(" Unknown App "), None);
    }

    #[test]
    fn entries_not_shown_on_the_current_desktop_are_skipped() {
        let (_root, dirs) = entries(
            &[("masked", "Name=Masked App\nHidden=true")],
            &[
                ("masked", "Name=Masked App"),
                ("brave-browser", "Name=Brave Web Browser"),
                ("brave-helper", "Name=Brave Helper\nNoDisplay=true"),
                ("old-brave", "Name=Brave\nHidden=true"),
                (
                    "org.gnome.Terminal",
                    "Name=Terminal\nOnlyShowIn=GNOME;Unity;",
                ),
                (
                    "xfce4-terminal-emulator",
                    "Name=Terminal Emulator\nName[pt]=Terminal\nOnlyShowIn=XFCE;",
                ),
                ("notes-kde", "Name=Notes\nNotShowIn=GNOME;"),
                ("notes-app", "Name=Notes App"),
            ],
        );
        std::fs::write(
            dirs[1].join("brave-docs.desktop"),
            "[Desktop Entry]\nType=Link\nName=Brave\n",
        )
        .unwrap();
        let gnome = |name| resolve_app_id(name, &dirs, "ubuntu:GNOME").unwrap();
        let xfce = |name| resolve_app_id(name, &dirs, "XFCE").unwrap();
        assert_eq!(gnome("Brave"), None);
        assert_eq!(gnome("terminal").unwrap(), "org.gnome.Terminal");
        assert_eq!(xfce("terminal").unwrap(), "xfce4-terminal-emulator");
        assert_eq!(gnome("notes"), None);
        assert_eq!(xfce("notes").unwrap(), "notes-kde");
        // The user's Hidden entry removes the system entry with the same id.
        assert_eq!(gnome("Masked App"), None);
        assert!(resolve_app_id("masked.desktop", &dirs, "XFCE").is_err());
    }

    #[test]
    fn exec_basename_and_generic_name_fallback_respect_priority_and_ambiguity() {
        let (_root, dirs) = entries(
            &[],
            &[
                (
                    "org.gnome.Nautilus",
                    "Name=Files\nGenericName=File Manager\nGenericName[zh_CN]=文件管理器\nExec=env FOO=1 \"/usr/bin/nautilus\" --new-window %U",
                ),
                (
                    "name-winner",
                    "Name=sharedcmd\nExec=/usr/bin/other-app %U",
                ),
                (
                    "exec-loser",
                    "Name=Other Display Name\nExec=/usr/bin/sharedcmd",
                ),
                ("dup-a", "Name=Dup A\nExec=/usr/bin/dupcmd"),
                ("dup-b", "Name=Dup B\nExec=/usr/local/bin/dupcmd"),
            ],
        );
        let resolve = |name| resolve_app_id(name, &dirs, "ubuntu:GNOME");
        assert_eq!(resolve("nautilus").unwrap().as_deref(), Some("org.gnome.Nautilus"));
        assert_eq!(resolve("NAUTILUS").unwrap().as_deref(), Some("org.gnome.Nautilus"));
        assert_eq!(resolve("file manager").unwrap().as_deref(), Some("org.gnome.Nautilus"));
        assert_eq!(resolve("文件管理器").unwrap().as_deref(), Some("org.gnome.Nautilus"));
        // Exact Name match takes precedence over Exec fallback.
        assert_eq!(resolve("sharedcmd").unwrap().as_deref(), Some("name-winner"));
        // Ambiguous Exec matches refuse to launch.
        assert!(resolve("dupcmd").is_err());
    }

    #[test]
    fn scheme_handler_fallback_resolves_app_schemes_without_hijacking_http() {
        let (_root, dirs) = entries(
            &[],
            &[(
                "chatgpt",
                "Name=ChatGPT\nExec=chatgpt %U\nMimeType=x-scheme-handler/codex;x-scheme-handler/http;x-scheme-handler/https;",
            )],
        );
        let resolve = |name| resolve_app_id(name, &dirs, "ubuntu:GNOME");
        assert_eq!(resolve("codex").unwrap().as_deref(), Some("chatgpt"));
        assert_eq!(resolve("Codex").unwrap().as_deref(), Some("chatgpt"));
        assert_eq!(resolve("http").unwrap(), None);
        assert_eq!(resolve("https").unwrap(), None);
    }
}
