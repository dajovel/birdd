//! Opt-in hook install. The caller passes the config directory.
//!
//! This module does not look up the user home. Tests point it at a fixture.

use crate::error::{code, HerdError};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
    let existing = fs::symlink_metadata(&path).ok();
    if let Some(meta) = &existing {
        if meta.file_type().is_symlink() {
            return Err(HerdError::new(
                code::UNAVAILABLE,
                "hook config rejected: symlink",
            ));
        }
        if !meta.file_type().is_file() {
            return Err(HerdError::new(
                code::UNAVAILABLE,
                "hook config rejected: not a file",
            ));
        }
    }
    let command = command_line(exe, kind);
    let before = match &existing {
        Some(_) => read_nofollow(&path)?,
        None => String::new(),
    };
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
    // Keep an already-private mode; anything looser becomes 0600.
    let final_mode = existing
        .as_ref()
        .map(|meta| meta.permissions().mode() & 0o777)
        .filter(|mode| mode & 0o077 == 0 && mode & 0o600 == 0o600)
        .unwrap_or(0o600);
    let backup = if before.is_empty() {
        None
    } else {
        let target = backup_target(&path);
        write_new_private(&target, before.as_bytes(), 0o600).map_err(|_| {
            HerdError::new(code::UNAVAILABLE, "could not write the hook backup")
        })?;
        Some(target)
    };
    let mut after = serde_json::to_string_pretty(&root).unwrap_or_default();
    after.push('\n');
    let tmp = temp_path(&path);
    if write_new_private(&tmp, after.as_bytes(), final_mode).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "could not write the hook config",
        ));
    }
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "could not write the hook config",
        ));
    }
    let backup_line = backup
        .map(|b| b.display().to_string())
        .unwrap_or_else(|| "none (new file)".to_string());
    Ok(format!(
        "backup: {backup_line}\n--- {}\n+++ {}\n{after}",
        path.display(),
        path.display()
    ))
}

fn read_nofollow(path: &Path) -> Result<String, HerdError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| HerdError::new(code::UNAVAILABLE, "hook config rejected: unreadable"))?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text)
        .map_err(|_| HerdError::new(code::INVALID_REQUEST, "hook config is not utf-8"))?;
    Ok(text)
}

/// Create a new file (never an existing path, never through a symlink),
/// write it, set `mode`, and sync.
fn write_new_private(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    file.write_all(bytes)?;
    if unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    file.sync_all()
}

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

/// `NAME.herd-bak`, or a timestamped sibling when that path already exists
/// (including as a symlink). An existing backup is never overwritten.
fn backup_target(path: &Path) -> PathBuf {
    let base = backup_path(path);
    if fs::symlink_metadata(&base).is_err() {
        return base;
    }
    let mut name = base.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    name.push(format!(".{}", nonce()));
    base.with_file_name(name)
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hooks".into());
    path.with_file_name(format!(".{name}.herd-{}.tmp", nonce()))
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

/// Remove only Herd's own command entries. A group that held other hooks
/// keeps them; a group (or event list) that ends up empty is dropped.
fn merge_out(root: &mut Value, command: &str) -> bool {
    let Some(hooks) = root.get_mut("hooks").and_then(|v| v.as_object_mut()) else {
        return false;
    };
    let mut changed = false;
    let mut emptied = Vec::new();
    for (key, list) in hooks.iter_mut() {
        let Some(groups) = list.as_array_mut() else {
            continue;
        };
        let before = groups.len();
        let mut inner_changed = false;
        groups.retain_mut(|group| {
            if is_our_entry(group, command) {
                return false;
            }
            if let Some(inner) = group.get_mut("hooks").and_then(|v| v.as_array_mut()) {
                let n = inner.len();
                inner.retain(|entry| !is_our_entry(entry, command));
                if inner.len() != n {
                    inner_changed = true;
                    if inner.is_empty() {
                        return false;
                    }
                }
            }
            true
        });
        if groups.len() != before || inner_changed {
            changed = true;
            if groups.is_empty() {
                emptied.push(key.clone());
            }
        }
    }
    for key in emptied {
        hooks.remove(&key);
    }
    changed
}

fn is_our_entry(value: &Value, command: &str) -> bool {
    value.get("command").and_then(|v| v.as_str()) == Some(command)
}

fn contains_command(value: &Value, command: &str) -> bool {
    match value {
        Value::Array(items) => items.iter().any(|item| contains_command(item, command)),
        Value::Object(map) => map.values().any(|item| contains_command(item, command))
            || map.get("command").and_then(|v| v.as_str()) == Some(command),
        _ => false,
    }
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

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("herd-hooks-{tag}-{}", nonce()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn backup_and_config_are_private_and_backups_are_not_clobbered() {
        let dir = scratch("modes");
        let exe = Path::new("/opt/herd/herd");
        let settings = dir.join("settings.json");
        fs::write(&settings, "{\"env\":{\"TOKEN\":\"x\"}}\n").unwrap();
        fs::set_permissions(&settings, fs::Permissions::from_mode(0o644)).unwrap();
        let old_backup = dir.join("settings.json.herd-bak");
        fs::write(&old_backup, "ORIGINAL").unwrap();
        install(&dir, exe, "claude").unwrap();
        assert_eq!(fs::read_to_string(&old_backup).unwrap(), "ORIGINAL");
        let backups: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                name.starts_with("settings.json.herd-bak.")
            })
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        assert_eq!(mode_of(&backups[0]), 0o600);
        assert!(fs::read_to_string(&backups[0]).unwrap().contains("TOKEN"));
        assert_eq!(mode_of(&settings), 0o600, "loose mode was not tightened");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        // An already-private stricter mode is kept.
        fs::set_permissions(&settings, fs::Permissions::from_mode(0o640)).unwrap();
        uninstall(&dir, exe, "claude").unwrap();
        assert_eq!(mode_of(&settings), 0o600);
        fs::set_permissions(&settings, fs::Permissions::from_mode(0o700)).unwrap();
        install(&dir, exe, "claude").unwrap();
        assert_eq!(mode_of(&settings), 0o700);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlinks_are_not_followed() {
        let dir = scratch("links");
        let exe = Path::new("/opt/herd/herd");
        let target = dir.join("elsewhere.json");
        fs::write(&target, "{}\n").unwrap();
        let settings = dir.join("settings.json");
        std::os::unix::fs::symlink(&target, &settings).unwrap();
        let err = install(&dir, exe, "claude").unwrap_err();
        assert!(err.message.contains("symlink"), "{}", err.message);
        assert_eq!(fs::read_to_string(&target).unwrap(), "{}\n");
        fs::remove_file(&settings).unwrap();

        // A planted backup symlink is neither followed nor replaced.
        fs::write(&settings, "{\"keep\":1}\n").unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, "VICTIM").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("settings.json.herd-bak")).unwrap();
        install(&dir, exe, "claude").unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "VICTIM");
        assert!(fs::symlink_metadata(dir.join("settings.json.herd-bak"))
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_keeps_neighbour_hooks_in_the_same_group() {
        let dir = scratch("neighbour");
        let exe = Path::new("/opt/herd/herd");
        let ours = command_line(exe, "claude");
        let fixture = json!({
            "hooks": {
                "Stop": [
                    {"hooks": [
                        {"type": "command", "command": ours},
                        {"type": "command", "command": "/usr/local/bin/neighbour"}
                    ]},
                    {"matcher": "x", "hooks": [{"type": "command", "command": ours}]}
                ],
                "PreToolUse": [
                    {"hooks": [{"type": "command", "command": "/usr/local/bin/other"}]}
                ],
                "SessionEnd": [
                    {"hooks": [{"type": "command", "command": ours}]}
                ]
            }
        });
        fs::write(dir.join("settings.json"), fixture.to_string()).unwrap();
        uninstall(&dir, exe, "claude").unwrap();
        let after: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(
            after["hooks"]["Stop"],
            json!([{"hooks": [{"type": "command", "command": "/usr/local/bin/neighbour"}]}])
        );
        assert_eq!(
            after["hooks"]["PreToolUse"],
            json!([{"hooks": [{"type": "command", "command": "/usr/local/bin/other"}]}])
        );
        assert!(after["hooks"].get("SessionEnd").is_none(), "{after}");
        assert!(!after.to_string().contains("hook claude"), "{after}");
        let _ = fs::remove_dir_all(&dir);
    }
}
