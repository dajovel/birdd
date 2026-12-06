//! Opt-in hook install. The caller passes the config directory.
//!
//! This module does not look up the user home. Tests point it at a fixture.

use crate::error::{code, BirdError};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// Bird's command is subscribed, with no matcher, to every event an agent
// documents. Those that change the state are mapped in `hooks::effect`;
// the rest are observed only.

/// Every event in Claude Code's hooks reference.
const CLAUDE_EVENTS: &[&str] = &[
    "SessionStart",
    "Setup",
    "UserPromptSubmit",
    "UserPromptExpansion",
    "PreSkillShellCommand",
    "PreToolUse",
    "PermissionRequest",
    "PermissionDenied",
    "PostToolUse",
    "PostToolUseFailure",
    "PostToolBatch",
    "Notification",
    "MessageDisplay",
    "SubagentStart",
    "SubagentStop",
    "TaskCreated",
    "TaskCompleted",
    "Stop",
    "StopFailure",
    "TeammateIdle",
    "InstructionsLoaded",
    "ConfigChange",
    "CwdChanged",
    "DirectoryAdded",
    "FileChanged",
    "WorktreeCreate",
    "WorktreeRemove",
    "PreCompact",
    "PostCompact",
    "PreModelSwitch",
    "PostModelSwitch",
    "Elicitation",
    "ElicitationResult",
    "SessionEnd",
];

/// Codex's HOOK_EVENT_NAMES. It has no Notification, PostToolUseFailure,
/// StopFailure, PermissionDenied, or StopCancelled.
const CODEX_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PreCompact",
    "PostCompact",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "Interrupt",
    "PreModelRequest",
    "PostModelRequest",
];

/// Grok's hooks guide. It reads Claude-style hook files from
/// `$GROK_HOME/hooks/*.json`; Bird's is `hooks/bird.json`, a file of its
/// own. Grok has no PermissionRequest: a prompt arrives as a Notification
/// (`permission_prompt`). SubagentEnd is only an alias of SubagentStop.
const GROK_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionDenied",
    "Stop",
    "StopFailure",
    "StopCancelled",
    "Notification",
    "SubagentStart",
    "SubagentStop",
    "PreCompact",
    "PostCompact",
];

/// The agents Bird can install hooks for.
pub const KINDS: &[&str] = &["claude", "codex", "grok"];

pub fn events_for(kind: &str) -> Option<&'static [&'static str]> {
    match kind {
        "claude" => Some(CLAUDE_EVENTS),
        "codex" => Some(CODEX_EVENTS),
        "grok" => Some(GROK_EVENTS),
        _ => None,
    }
}

pub fn config_file(dir: &Path, kind: &str) -> Option<PathBuf> {
    match kind {
        "claude" => Some(dir.join("settings.json")),
        "codex" => Some(dir.join("hooks.json")),
        "grok" => Some(dir.join("hooks").join("bird.json")),
        _ => None,
    }
}

/// The agent's own config directory: `$CLAUDE_CONFIG_DIR` or `~/.claude`,
/// `$CODEX_HOME` or `~/.codex`, `$GROK_HOME` or `~/.grok`.
pub fn default_dir(kind: &str) -> Option<PathBuf> {
    let var = match kind {
        "claude" => "CLAUDE_CONFIG_DIR",
        "codex" => "CODEX_HOME",
        "grok" => "GROK_HOME",
        _ => return None,
    };
    if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(format!(".{kind}")))
}

/// Which of Bird's hook events are in the agent's config: `{"on",
/// "missing", "file"}`. `on` is true when any Bird entry for this agent is
/// there; `missing` lists the events without one.
pub fn status(dir: &Path, kind: &str) -> Value {
    let Some(events) = events_for(kind) else {
        return Value::Null;
    };
    let path = config_file(dir, kind).unwrap();
    let root: Value = match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => read_nofollow(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let has = |event: &str| root.pointer(&format!("/hooks/{event}")).is_some_and(|v| has_bird(v, kind));
    let missing: Vec<&str> = events.iter().copied().filter(|e| !has(e)).collect();
    json!({
        "on": missing.len() < events.len(),
        "missing": missing,
        "file": path.display().to_string(),
    })
}

/// A Bird hook command for `kind`: a program named `bird` (any path,
/// quoted or not) followed by `hook KIND`. Entries from an older Bird path
/// count too, so `off` removes them and `on` replaces them.
fn is_bird_command(command: &str, kind: &str) -> bool {
    let command = command.trim();
    let (program, rest) = if let Some(quoted) = command.strip_prefix('\'') {
        match quoted.find('\'') {
            Some(end) => (&quoted[..end], &quoted[end + 1..]),
            None => return false,
        }
    } else {
        match command.split_once(' ') {
            Some((p, r)) => (p, r),
            None => return false,
        }
    };
    Path::new(program).file_name().is_some_and(|n| n == "bird") && rest.trim() == format!("hook {kind}")
}

fn has_bird(value: &Value, kind: &str) -> bool {
    match value {
        Value::Array(items) => items.iter().any(|item| has_bird(item, kind)),
        Value::Object(map) => {
            map.get("command").and_then(|v| v.as_str()).is_some_and(|c| is_bird_command(c, kind))
                || map.values().any(|item| has_bird(item, kind))
        }
        _ => false,
    }
}

pub fn command_line(exe: &Path, kind: &str) -> String {
    format!("{} hook {kind}", shell_quote(&exe.to_string_lossy()))
}

pub fn snippet(exe: &Path, kind: &str) -> Result<String, BirdError> {
    let events = events_for(kind).ok_or_else(|| {
        BirdError::new(code::INVALID_REQUEST, "hook kind must be claude, codex or grok")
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

pub fn install(dir: &Path, exe: &Path, kind: &str) -> Result<String, BirdError> {
    mutate(dir, exe, kind, true)
}

pub fn uninstall(dir: &Path, exe: &Path, kind: &str) -> Result<String, BirdError> {
    mutate(dir, exe, kind, false)
}

fn mutate(dir: &Path, exe: &Path, kind: &str, add: bool) -> Result<String, BirdError> {
    let events = events_for(kind).ok_or_else(|| {
        BirdError::new(code::INVALID_REQUEST, "hook kind must be claude, codex or grok")
    })?;
    let path = config_file(dir, kind).unwrap();
    if add {
        if let Some(parent) = path.parent().filter(|p| !p.exists()) {
            fs::create_dir_all(parent).map_err(|_| BirdError::new(code::UNAVAILABLE, "could not create the hook config directory"))?;
        }
    }
    let existing = fs::symlink_metadata(&path).ok();
    if let Some(meta) = &existing {
        if meta.file_type().is_symlink() {
            return Err(BirdError::new(
                code::UNAVAILABLE,
                "hook config rejected: symlink",
            ));
        }
        if !meta.file_type().is_file() {
            return Err(BirdError::new(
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
            BirdError::new(code::INVALID_REQUEST, "hook config is not json")
        })?
    };
    if !root.is_object() {
        return Err(BirdError::new(
            code::INVALID_REQUEST,
            "hook config is not an object",
        ));
    }
    let original = root.clone();
    // Bird entries from another Bird path are replaced (on) or removed (off).
    merge_out(&mut root, kind);
    if add {
        merge_in(&mut root, events, &command);
    }
    if root == original {
        return Ok(format!("unchanged: {}", path.display()));
    }
    // Grok's file is Bird's own: off with nothing else in it removes it.
    if !add && kind == "grok" {
        let empty = root.as_object().is_some_and(|o| o.iter().all(|(k, v)| k == "hooks" && v.as_object().is_some_and(|h| h.is_empty())));
        if empty {
            fs::remove_file(&path).map_err(|_| BirdError::new(code::UNAVAILABLE, "could not remove the hook file"))?;
            return Ok(format!("removed: {}", path.display()));
        }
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
            BirdError::new(code::UNAVAILABLE, "could not write the hook backup")
        })?;
        Some(target)
    };
    let mut after = serde_json::to_string_pretty(&root).unwrap_or_default();
    after.push('\n');
    let tmp = temp_path(&path);
    if write_new_private(&tmp, after.as_bytes(), final_mode).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "could not write the hook config",
        ));
    }
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(BirdError::new(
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

fn read_nofollow(path: &Path) -> Result<String, BirdError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| BirdError::new(code::UNAVAILABLE, "hook config rejected: unreadable"))?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text)
        .map_err(|_| BirdError::new(code::INVALID_REQUEST, "hook config is not utf-8"))?;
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

/// `NAME.bird-bak`, or a timestamped sibling when that path already exists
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
    path.with_file_name(format!(".{name}.bird-{}.tmp", nonce()))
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

/// Remove only Bird's own command entries for `kind`. A group that held
/// other hooks keeps them; a group (or event list) that ends up empty is
/// dropped.
fn merge_out(root: &mut Value, kind: &str) -> bool {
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
            if is_our_entry(group, kind) {
                return false;
            }
            if let Some(inner) = group.get_mut("hooks").and_then(|v| v.as_array_mut()) {
                let n = inner.len();
                inner.retain(|entry| !is_our_entry(entry, kind));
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

fn is_our_entry(value: &Value, kind: &str) -> bool {
    value.get("command").and_then(|v| v.as_str()).is_some_and(|c| is_bird_command(c, kind))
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
    name.push(".bird-bak");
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
            "bird-hooks-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let exe = Path::new("/opt/bird/bird");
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
        assert!(dir.join("settings.json.bird-bak").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grok_gets_its_own_file_and_off_removes_only_ours() {
        let dir = scratch("grok");
        let exe = Path::new("/opt/bird/bird");
        // Another tool's grok hook file is never touched.
        fs::create_dir_all(dir.join("hooks")).unwrap();
        fs::write(dir.join("hooks/other.json"), "{\"hooks\":{}}").unwrap();
        assert_eq!(status(&dir, "grok")["on"], false);
        install(&dir, exe, "grok").unwrap();
        let st = status(&dir, "grok");
        assert_eq!(st["on"], true, "{st}");
        assert_eq!(st["missing"], json!([]), "{st}");
        assert!(fs::read_to_string(dir.join("hooks/bird.json")).unwrap().contains("hook grok"));
        let off = uninstall(&dir, exe, "grok").unwrap();
        assert!(off.starts_with("removed"), "{off}");
        assert!(!dir.join("hooks/bird.json").exists());
        assert!(dir.join("hooks/other.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn off_removes_bird_entries_from_any_path_and_keeps_the_rest() {
        let dir = scratch("paths");
        let settings = dir.join("settings.json");
        fs::write(
            &settings,
            r#"{"model":"x","hooks":{"Stop":[{"hooks":[{"type":"command","command":"'/old place/bird' hook claude"},{"type":"command","command":"say done"}]}],"PreToolUse":[{"hooks":[{"type":"command","command":"/usr/local/bin/bird hook claude"}]}]}}"#,
        )
        .unwrap();
        assert_eq!(status(&dir, "claude")["on"], true);
        assert_eq!(status(&dir, "codex")["on"], false, "a claude entry is not a codex one");
        install(&dir, Path::new("/opt/bird/bird"), "claude").unwrap();
        let text = fs::read_to_string(&settings).unwrap();
        assert!(!text.contains("old place") && !text.contains("/usr/local/bin/bird"), "older paths replaced: {text}");
        assert_eq!(status(&dir, "claude")["missing"], json!([]));
        uninstall(&dir, Path::new("/somewhere/else/bird"), "claude").unwrap();
        let after: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(after["model"], "x");
        assert_eq!(after["hooks"]["Stop"][0]["hooks"], json!([{"type":"command","command":"say done"}]));
        assert!(after["hooks"].get("PreToolUse").is_none());
        assert_eq!(status(&dir, "claude")["on"], false);
        assert!(!is_bird_command("notbird hook claude", "claude"));
        assert!(!is_bird_command("/x/bird hook claude --more", "claude"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bird-hooks-{tag}-{}", nonce()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    fn names(list: &[&str]) -> std::collections::BTreeSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Bird subscribes to every event each agent documents: Claude's hooks
    /// reference (34), Codex's HOOK_EVENT_NAMES (14), Grok's hooks guide
    /// with StopCancelled (15). Grok has no PermissionRequest (a prompt is a
    /// Notification), and Codex has no Notification.
    #[test]
    fn each_agent_subscribes_every_event_it_documents() {
        let claude = [
            "SessionStart", "Setup", "UserPromptSubmit", "UserPromptExpansion", "PreSkillShellCommand",
            "PreToolUse", "PermissionRequest", "PermissionDenied", "PostToolUse", "PostToolUseFailure",
            "PostToolBatch", "Notification", "MessageDisplay", "SubagentStart", "SubagentStop",
            "TaskCreated", "TaskCompleted", "Stop", "StopFailure", "TeammateIdle", "InstructionsLoaded",
            "ConfigChange", "CwdChanged", "DirectoryAdded", "FileChanged", "WorktreeCreate",
            "WorktreeRemove", "PreCompact", "PostCompact", "PreModelSwitch", "PostModelSwitch",
            "Elicitation", "ElicitationResult", "SessionEnd",
        ];
        let codex = [
            "SessionStart", "SessionEnd", "UserPromptSubmit", "PreToolUse", "PermissionRequest",
            "PostToolUse", "PreCompact", "PostCompact", "SubagentStart", "SubagentStop", "Stop",
            "Interrupt", "PreModelRequest", "PostModelRequest",
        ];
        let grok = [
            "SessionStart", "SessionEnd", "UserPromptSubmit", "PreToolUse", "PostToolUse",
            "PostToolUseFailure", "PermissionDenied", "Stop", "StopFailure", "StopCancelled",
            "Notification", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact",
        ];
        for (kind, want) in [("claude", &claude[..]), ("codex", &codex[..]), ("grok", &grok[..])] {
            let got = events_for(kind).unwrap();
            assert_eq!(names(got), names(want), "{kind}");
            assert_eq!(got.len(), want.len(), "{kind}: no event twice");
        }
        assert!(!events_for("grok").unwrap().contains(&"PermissionRequest"));
        for absent in ["Notification", "PostToolUseFailure", "StopFailure", "PermissionDenied", "StopCancelled"] {
            assert!(!events_for("codex").unwrap().contains(&absent), "codex has no {absent}");
        }
    }

    /// `bird hooks print` and `install` subscribe the same events: one group
    /// per event, no matcher, only Bird's command. Codex's print keeps the
    /// commented notify fallback for when hooks are unavailable.
    #[test]
    fn print_and_install_subscribe_every_event_with_no_matcher() {
        let exe = Path::new("/opt/bird/bird");
        for kind in KINDS {
            let events = events_for(kind).unwrap();
            let text = snippet(exe, kind).unwrap();
            let body: String = text.lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>().join("\n");
            let printed: Value = serde_json::from_str(&body).unwrap();
            let keys: Vec<&str> = printed["hooks"].as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(names(&keys), names(events), "{kind}");
            let one = json!([{"hooks": [{"type": "command", "command": command_line(exe, kind)}]}]);
            for event in events {
                assert_eq!(printed["hooks"][event], one, "{kind} {event}");
            }
            let dir = scratch(&format!("every-{kind}"));
            install(&dir, exe, kind).unwrap();
            let written: Value = serde_json::from_str(&fs::read_to_string(config_file(&dir, kind).unwrap()).unwrap()).unwrap();
            assert_eq!(written["hooks"], printed["hooks"], "{kind}");
            let st = status(&dir, kind);
            assert_eq!((st["on"].clone(), st["missing"].clone()), (json!(true), json!([])), "{kind}");
            let _ = fs::remove_dir_all(&dir);
        }
        let codex = snippet(exe, "codex").unwrap();
        assert!(codex.contains("# notify = [\"/opt/bird/bird\", \"hook\", \"codex\"]"), "{codex}");
    }

    /// A file from an older Bird, with fewer events, reads as on with the
    /// new events missing; `on` again adds them.
    #[test]
    fn an_older_install_shows_the_new_events_missing_until_on_again() {
        let dir = scratch("older");
        let exe = Path::new("/opt/bird/bird");
        let ours = command_line(exe, "grok");
        fs::create_dir_all(dir.join("hooks")).unwrap();
        let old = json!({"hooks": {"Stop": [group(&ours)], "PreToolUse": [group(&ours)], "Notification": [group(&ours)]}});
        fs::write(dir.join("hooks/bird.json"), old.to_string()).unwrap();
        let st = status(&dir, "grok");
        assert_eq!(st["on"], true, "{st}");
        let missing: Vec<&str> = st["missing"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        for new in ["StopCancelled", "StopFailure", "PermissionDenied", "PostToolUseFailure"] {
            assert!(missing.contains(&new), "{new}: {st}");
        }
        install(&dir, exe, "grok").unwrap();
        assert_eq!(status(&dir, "grok")["missing"], json!([]));
        let _ = fs::remove_dir_all(&dir);
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn backup_and_config_are_private_and_backups_are_not_clobbered() {
        let dir = scratch("modes");
        let exe = Path::new("/opt/bird/bird");
        let settings = dir.join("settings.json");
        fs::write(&settings, "{\"env\":{\"TOKEN\":\"x\"}}\n").unwrap();
        fs::set_permissions(&settings, fs::Permissions::from_mode(0o644)).unwrap();
        let old_backup = dir.join("settings.json.bird-bak");
        fs::write(&old_backup, "ORIGINAL").unwrap();
        install(&dir, exe, "claude").unwrap();
        assert_eq!(fs::read_to_string(&old_backup).unwrap(), "ORIGINAL");
        let backups: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                name.starts_with("settings.json.bird-bak.")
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
        let exe = Path::new("/opt/bird/bird");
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
        std::os::unix::fs::symlink(&victim, dir.join("settings.json.bird-bak")).unwrap();
        install(&dir, exe, "claude").unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "VICTIM");
        assert!(fs::symlink_metadata(dir.join("settings.json.bird-bak"))
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_keeps_neighbour_hooks_in_the_same_group() {
        let dir = scratch("neighbour");
        let exe = Path::new("/opt/bird/bird");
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
