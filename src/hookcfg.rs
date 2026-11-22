//! Opt-in hook install. The caller passes the config directory.
//!
//! This module does not look up the user home. Tests point it at a fixture.

use crate::error::{code, HerdError};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const CLAUDE_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "Notification",
    "Stop",
    "SessionEnd",
];

const CODEX_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "Stop",
    "SessionEnd",
];

pub fn events_for(kind: &str) -> Option<&'static [&'static str]> {
    match kind {
        "claude" => Some(CLAUDE_EVENTS),
        "codex" => Some(CODEX_EVENTS),
        _ => None,
    }
}

pub fn config_file(dir: &Path, kind: &str) -> Option<PathBuf> {
    match kind {
        "claude" => Some(dir.join("settings.json")),
        "codex" => Some(dir.join("hooks.json")),
        _ => None,
    }
}

pub fn command_line(exe: &Path, kind: &str) -> String {
    format!("{} hook {kind}", shell_quote(&exe.to_string_lossy()))
}

pub fn snippet(exe: &Path, kind: &str) -> Result<String, HerdError> {
    let events = events_for(kind).ok_or_else(|| {
        HerdError::new(code::INVALID_REQUEST, "hook kind must be claude or codex")
    })?;
    let command = command_line(exe, kind);
    let mut hooks = serde_json::Map::new();
    for event in events {
        hooks.insert((*event).to_string(), json!([group(&command)]));
    }
    let body = json!({"hooks": hooks});
    let mut text = serde_json::to_string_pretty(&body).unwrap_or_default();
    text.push('\n');
    if kind == "codex" {
        text.push_str("\n# notify, if hooks are not available, passes one JSON argument:\n# notify = [");
        text.push_str(&serde_json::to_string(&exe.to_string_lossy()).unwrap_or_default());
        text.push_str(", \"hook\", \"codex\"]\n");
    }
    Ok(text)
}

pub fn install(dir: &Path, exe: &Path, kind: &str) -> Result<String, HerdError> {
    mutate(dir, exe, kind, true)
}

pub fn uninstall(dir: &Path, exe: &Path, kind: &str) -> Result<String, HerdError> {
    mutate(dir, exe, kind, false)
}

fn mutate(dir: &Path, exe: &Path, kind: &str, add: bool) -> Result<String, HerdError> {
    let events = events_for(kind).ok_or_else(|| {
        HerdError::new(code::INVALID_REQUEST, "hook kind must be claude or codex")
    })?;
    let path = config_file(dir, kind).unwrap();
    if fs::symlink_metadata(&path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "hook config rejected: symlink",
        ));
    }
    let command = command_line(exe, kind);
    let before = fs::read_to_string(&path).unwrap_or_default();
    let mut root = if before.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(&before).map_err(|_| {
            HerdError::new(code::INVALID_REQUEST, "hook config is not json")
        })?
    };
    if !root.is_object() {
        return Err(HerdError::new(
            code::INVALID_REQUEST,
            "hook config is not an object",
        ));
    }
    let changed = if add {
        merge_in(&mut root, events, &command)
    } else {
        merge_out(&mut root, &command)
    };
    if !changed {
        return Ok(format!("unchanged: {}", path.display()));
    }
    let backup = backup_path(&path);
    if !before.is_empty() {
        fs::write(&backup, &before).map_err(|_| {
            HerdError::new(code::UNAVAILABLE, "could not write the hook backup")
        })?;
    }
    let mut after = serde_json::to_string_pretty(&root).unwrap_or_default();
    after.push('\n');
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &after).map_err(|_| {
        HerdError::new(code::UNAVAILABLE, "could not write the hook config")
    })?;
    fs::rename(&tmp, &path).map_err(|_| {
        HerdError::new(code::UNAVAILABLE, "could not write the hook config")
    })?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(format!(
        "backup: {}\n--- {}\n+++ {}\n{after}",
        backup.display(),
        path.display(),
        path.display()
    ))
}

fn group(command: &str) -> Value {
    json!({"hooks": [{"type": "command", "command": command}]})
}

fn merge_in(root: &mut Value, events: &[&str], command: &str) -> bool {
    let hooks = root
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    let mut changed = false;
    for event in events {
        let list = hooks
            .as_object_mut()
            .unwrap()
            .entry(*event)
            .or_insert_with(|| json!([]));
        if !list.is_array() {
            *list = json!([]);
        }
        if !contains_command(list, command) {
            list.as_array_mut().unwrap().push(group(command));
            changed = true;
        }
    }
    changed
}

fn merge_out(root: &mut Value, command: &str) -> bool {
    let Some(hooks) = root.get_mut("hooks").filter(|v| v.is_object()) else {
        return false;
    };
    let mut changed = false;
    let keys: Vec<String> = hooks
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    for key in keys {
        let Some(list) = hooks.get_mut(&key).and_then(|v| v.as_array_mut()) else {
            continue;
        };
        let before = list.len();
        list.retain(|entry| !contains_command(&Value::Array(vec![entry.clone()]), command) && !entry_is_command(entry, command));
        if list.len() != before {
            changed = true;
        }
    }
    changed
}

fn contains_command(value: &Value, command: &str) -> bool {
    match value {
        Value::Array(items) => items.iter().any(|item| contains_command(item, command)),
        Value::Object(map) => map.values().any(|item| contains_command(item, command))
            || map.get("command").and_then(|v| v.as_str()) == Some(command),
        _ => false,
    }
}

fn entry_is_command(value: &Value, command: &str) -> bool {
    contains_command(value, command)
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    name.push(".herd-bak");
    path.with_file_name(name)
}

fn shell_quote(text: &str) -> String {
    if text.chars().all(|ch| ch.is_ascii_alphanumeric() || "/._-+".contains(ch)) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_idempotent_and_uninstall_removes_only_our_command() {
        let dir = std::env::temp_dir().join(format!(
            "herd-hooks-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let exe = Path::new("/opt/herd/herd");
        let first = install(&dir, exe, "claude").unwrap();
        assert!(first.contains("settings.json"), "{first}");
        let text = fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(text.contains("hook claude"));
        assert!(!text.contains("sh -c"));
        let second = install(&dir, exe, "claude").unwrap();
        assert!(second.starts_with("unchanged"), "{second}");
        let removed = uninstall(&dir, exe, "claude").unwrap();
        assert!(removed.contains("backup"), "{removed}");
        let after = fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(!after.contains("hook claude"), "{after}");
        assert!(dir.join("settings.json.herd-bak").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
