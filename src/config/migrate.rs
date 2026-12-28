use super::{
    AppConfig,
    credentials::{io_error, lock, replace, sibling, write_new},
    invalid, looks_secret,
};
use crate::models::ModelError;
use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use toml_edit::{DocumentMut, Item, Table, TableLike, Value, value};

pub struct MigrationPreview {
    pub toml: String,
    pub diff: String,
}

fn rename(table: &mut dyn TableLike, old: &str, new: &str) {
    let Some(key) = table.key(old) else { return };
    let decor = key.leaf_decor().clone();
    let item = table.remove(old).unwrap();
    table.insert(new, item);
    *table.key_mut(new).unwrap().leaf_decor_mut() = decor;
}

// One full-context hunk. Retain matching lines as context across table edits.
fn unified_diff(before: &str, after: &str) -> String {
    if before == after {
        return String::new();
    }
    let old = before.split_inclusive('\n');
    let new = after.split_inclusive('\n').collect::<Vec<_>>();
    let mut diff = format!(
        "--- a/deskdive.toml\n+++ b/deskdive.toml\n@@ -1,{} +1,{} @@\n",
        before.lines().count(),
        new.len()
    );
    let mut emit = |mark: char, line: &str| {
        diff.push(mark);
        diff.push_str(line);
        if !line.ends_with('\n') {
            diff.push_str("\n\\ No newline at end of file\n");
        }
    };
    let mut rest = &new[..];
    for line in old {
        if let Some(index) = rest.iter().position(|&s| s == line) {
            for addition in &rest[..index] {
                emit('+', addition);
            }
            emit(' ', line);
            rest = &rest[index + 1..];
        } else {
            emit('-', line);
        }
    }
    for addition in rest {
        emit('+', addition);
    }
    diff
}

/// Strip only an empty retired table. A populated table needs an operator edit.
fn remove_empty_uplinks(doc: &mut DocumentMut) -> Result<(), ModelError> {
    let Some(old) = doc.get("uplinks") else {
        return Ok(());
    };
    if !old.as_table_like().is_some_and(|table| table.is_empty()) {
        return Err(invalid(
            "Migrate [uplinks] to [shell] and [shells.<name>] before loading this file",
        ));
    }
    doc.remove("uplinks");
    Ok(())
}

pub const PREVIEW: &str = "deskdive config migrate --preview";

fn section<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut dyn TableLike, ModelError> {
    doc.entry(name)
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| invalid("Expected a configuration table"))
}

fn replace_value(item: &mut Item, mut new: Value) {
    if let Some(old) = item.as_value() {
        *new.decor_mut() = old.decor().clone();
    }
    *item = Item::Value(new);
}

fn migrate_profiles(doc: &mut DocumentMut) -> Result<(), ModelError> {
    if doc.contains_key("profiles") {
        if doc.contains_key("providers") {
            return Err(invalid("Cannot mix profiles and providers"));
        }
        rename(doc.as_table_mut(), "profiles", "providers");
        for (_, profile) in section(doc, "providers")?.iter_mut() {
            let table = profile
                .as_table_like_mut()
                .ok_or_else(|| invalid("Invalid profile"))?;
            if table.contains_key("kind") {
                return Err(invalid("Expected a profile adapter"));
            }
            rename(table, "adapter", "kind");
        }
    }
    if let Some((key, roi)) = doc.remove_entry("verify_roi") {
        let control = section(doc, "control")?;
        if control.contains_key("verify_roi") {
            return Err(invalid("Duplicate verification region"));
        }
        control.entry_format(&key).or_insert(roi);
    }
    // Grounding settings belong to the selected motor, even when it shares a provider.
    let motor = doc
        .get("routing")
        .and_then(|r| r.get("motor"))
        .and_then(|m| m.as_str().or_else(|| m.get("provider")?.as_str()))
        .map(str::to_owned);
    if let Some(name) = motor {
        for field in [
            "grounding_space",
            "grounding_max_tokens",
            "vision_format",
            "grounding_format",
            "grounding_refine",
        ] {
            if let Some((key, item)) = doc
                .get_mut("providers")
                .and_then(|p| p.get_mut(&name))
                .and_then(Item::as_table_like_mut)
                .and_then(|t| Some((t.key(field)?.clone(), t.remove(field)?)))
            {
                let control = section(doc, "control")?;
                if control.contains_key(field) {
                    return Err(invalid("Duplicate motor setting"));
                }
                control.entry_format(&key).or_insert(item);
            }
        }
    }
    Ok(())
}

fn migrate_control(doc: &mut DocumentMut, explicit: bool) -> Result<(), ModelError> {
    let control = section(doc, "control")?;
    let bad = || invalid("Invalid legacy control setting");
    if let Some(mode) = control.get("execution_mode") {
        let kind = match mode.as_str() {
            Some("standard") => "run",
            Some("dry_run" | "dry-run") => "plan",
            Some("guide") => "guide",
            Some("step_confirm" | "step-confirm") if explicit => "plan",
            Some("step_confirm" | "step-confirm") => return Err(invalid(PREVIEW)),
            _ => return Err(bad()),
        };
        if control.contains_key("task_kind") {
            return Err(invalid("Cannot mix task_kind and execution_mode"));
        }
        rename(control, "execution_mode", "task_kind");
        replace_value(control.get_mut("task_kind").unwrap(), kind.into());
    }
    if let Some(focus) = control.remove("unknown_text_focus") {
        match focus.as_str() {
            Some("confirm") if !explicit => return Err(invalid(PREVIEW)),
            Some("confirm" | "block") => (),
            _ => return Err(bad()),
        }
    }
    if let Some(policy) = control.remove("review_policy")
        && !matches!(policy.as_str(), Some("standard" | "reduced" | "unattended"))
    {
        return Err(bad());
    }
    for key in [
        "action_block_enabled",
        "interrupt_on_external_input",
        "mcp_ignore_pure_pointer_motion",
    ] {
        if let Some(item) = control.remove(key)
            && !item.is_bool()
        {
            return Err(bad());
        }
    }
    if let Some(limit) = control.remove("max_hold_ms")
        && !matches!(limit.as_integer(), Some(1..=1000))
    {
        return Err(bad());
    }
    // Wayland backend options are still live. Leave them in place for strict validation.
    if let Some(mut background) = control.remove("background_actions") {
        let table = background.as_table_like_mut().ok_or_else(bad)?;
        let enabled = match table.remove("enabled") {
            Some(v) => v.as_bool().ok_or_else(bad)?,
            None => false,
        };
        if let Some(confirm) = table.remove("confirm") {
            match confirm.as_str() {
                Some("always") if enabled && !explicit => return Err(invalid(PREVIEW)),
                Some("destructive" | "always") => (),
                _ => return Err(bad()),
            }
        }
        if table.iter().any(|(k, _)| k != "allowed_apps") || doc.contains_key("background") {
            return Err(bad());
        }
        rename(table, "allowed_apps", "apps");
        if enabled {
            doc["background"] = background;
        } else if let Some(apps) = table.get("apps")
            && !apps.as_array().is_some_and(|a| a.iter().all(Value::is_str))
        {
            return Err(bad());
        }
    }
    Ok(())
}

fn migrate_policy(doc: &mut DocumentMut, explicit: bool) -> Result<(), ModelError> {
    let policy = section(doc, "policy")?;
    let bad = || invalid("Invalid legacy policy");
    if let Some(external) = policy.get("external") {
        let table = external.as_table_like().ok_or_else(bad)?;
        if table
            .iter()
            .any(|(key, _)| !matches!(key, "program" | "args"))
            || table
                .get("program")
                .and_then(Item::as_str)
                .is_none_or(|s| s.trim().is_empty())
            || table
                .get("args")
                .is_some_and(|args| !args.as_array().is_some_and(|a| a.iter().all(Value::is_str)))
        {
            return Err(bad());
        }
    }
    let external = policy.remove("external").is_some();
    let verified = match policy.remove("require_verified_non_protected_entry") {
        Some(v) => v.as_bool().ok_or_else(bad)?,
        None => false,
    };
    let reviews = match policy.remove("review_actions") {
        Some(v) => !v.as_array().ok_or_else(bad)?.is_empty(),
        None => false,
    };
    if (external || reviews || verified) && !explicit {
        return Err(invalid(PREVIEW));
    }
    let fields = [
        ("allowed_apps", "only_apps"),
        ("denied_apps", "blocked_apps"),
        ("denied_actions", "blocked_actions"),
        ("allowed_url_hosts", "open_url_hosts"),
    ];
    if policy
        .iter()
        .any(|(key, _)| !fields.iter().any(|(old, _)| key == *old))
    {
        return Err(bad());
    }
    for (old, new) in fields {
        rename(policy, old, new);
    }
    if policy.is_empty() {
        doc.remove("policy");
    } else if doc.contains_key("boundaries") {
        return Err(invalid("Cannot mix policy and boundaries"));
    } else {
        rename(doc.as_table_mut(), "policy", "boundaries");
    }
    Ok(())
}

/// Startup and persistence use the same transformation. Only an explicit
/// preview can remove a legacy approval requirement. Loading never writes.
pub(super) fn parse(
    source: &str,
    explicit: bool,
) -> Result<(DocumentMut, AppConfig, bool), ModelError> {
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|e| super::parse_error(source, "Invalid configuration TOML", e.span()))?;
    let version = match doc.get("version") {
        Some(v) => v
            .as_integer()
            .filter(|v| matches!(v, 1 | 2))
            .ok_or_else(|| invalid("Unsupported configuration version"))?,
        None => 0,
    };
    let original = (version == 0).then(|| doc.to_string());
    let mut changed = version == 1;
    if version != 2 {
        remove_empty_uplinks(&mut doc)?;
        if doc.contains_key("control") {
            migrate_control(&mut doc, explicit)?;
        }
        if doc.contains_key("policy") {
            migrate_policy(&mut doc, explicit)?;
        }
        migrate_profiles(&mut doc)?;
        if let Some(v) = doc.get_mut("version") {
            replace_value(v, 2.into());
        }
    }
    let normalized = doc.to_string();
    changed |= original.is_some_and(|old| old != normalized);
    let mut app: AppConfig = toml::from_str(&normalized)
        .map_err(|e| super::parse_error(&normalized, "Invalid configuration fields", e.span()))?;
    app.version = Some(2);
    app.validate()?;
    if version == 0 {
        doc["version"] = value(2);
    }
    Ok((doc, app, changed))
}

pub fn preview_legacy_toml(source: &str) -> Result<MigrationPreview, ModelError> {
    if looks_secret(source) {
        return Err(invalid("Remove literal credentials before migration"));
    }
    let toml = parse(source, true)?.0.to_string();
    Ok(MigrationPreview {
        diff: unified_diff(source, &toml),
        toml,
    })
}

/// Recheck both sides of the preview under the write lock before backing up.
/// Returns the backup path only when the migration changed the file.
pub fn apply_migration(
    path: &Path,
    preview: &MigrationPreview,
) -> Result<Option<PathBuf>, ModelError> {
    let _guard = lock(path).map_err(io_error)?;
    let source = super::read_source(path).map_err(io_error)?;
    let current = preview_legacy_toml(&source)?;
    if current.toml != preview.toml || current.diff != preview.diff {
        return Err(invalid("Configuration changed. Preview migration again"));
    }
    if current.diff.is_empty() {
        return Ok(None);
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid("Invalid system time"))?
        .as_nanos();
    let backup = sibling(path, format!("{stamp}.bak"));
    write_new(&backup, source.as_bytes()).map_err(io_error)?;
    replace(path, current.toml.as_bytes()).map_err(io_error)?;
    Ok(Some(backup))
}

#[cfg(test)]
#[test]
fn external_policy_preview_rejects_unrecognized_fields_before_diff() {
    let source = "version=1\n[policy.external]\nprogram='helper'\nargs=['--stdio']\n";
    assert!(preview_legacy_toml(source).is_ok());
    let invalid = format!("{source}api_key='private-marker'");
    for explicit in [false, true] {
        let error = parse(&invalid, explicit).err().unwrap().to_string();
        assert!(error.contains("Invalid legacy policy"));
        assert!(!error.contains("private-marker"));
    }
    assert!(preview_legacy_toml(&invalid).is_err());
}
