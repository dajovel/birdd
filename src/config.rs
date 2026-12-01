//! User on/off flag. Missing file, missing field, or false means disabled.
//!
//! The file is `$XDG_CONFIG_HOME/bird/config.json`, or `~/.config/bird/config.json`
//! when `XDG_CONFIG_HOME` is unset. Keys:
//!
//! - `enabled` (default false)
//! - `sounds`, `notifications` (default false, independent of `enabled`)
//! - `sound_events`, `notification_events`: `{ "done": bool, "blocked": bool }`,
//!   each event defaulting to true once its master flag is on.
//! - `show_last_screen` (default true): clients show an exited agent's last
//!   screen in its preview. Only a real boolean `false` turns it off.
//!
//! - `notify`: webhook settings (see `notify.rs`).
//! - `inbox`: `{ "enabled": bool, "max_entries": N }` (see `inbox.rs`), off by default.
//!
//! Writing one key keeps the others.
//!
//! Bird was called Herd. While `bird/config.json` does not exist, the old
//! `herd/config.json` next to it is read (never written), and the first write
//! starts from its keys.

use crate::error::{code, BirdError};
use crate::runtime;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const FILE_NAME: &str = "config.json";

pub fn disabled_error() -> BirdError {
    BirdError::new(
        code::DISABLED,
        "Bird is disabled. Run bird enable before starting new work.",
    )
}

pub fn is_enabled() -> bool {
    config_file().map(|path| flag_is_true(&path)).unwrap_or(false)
}

/// The file to read: Bird's own, else the one from before the rename.
fn config_file() -> Option<PathBuf> {
    let dir = config_dir().ok()?;
    let own = dir.join(FILE_NAME);
    if fs::symlink_metadata(&own).is_ok() {
        return Some(own);
    }
    let legacy = legacy_dir(&dir).join(FILE_NAME);
    if fs::symlink_metadata(&legacy).is_ok() {
        return Some(legacy);
    }
    Some(own)
}

/// `herd` next to `bird`: where the config lived before the rename.
fn legacy_dir(dir: &Path) -> PathBuf {
    dir.parent().map(|p| p.join("herd")).unwrap_or_else(|| dir.join("herd"))
}

pub fn set_enabled(enabled: bool) -> Result<(), BirdError> {
    let dir = config_dir()?;
    write_flag(&dir, enabled)
}

/// The settings `bird config KEY on|off` and `config.set` may change.
pub const SETTINGS: &[&str] = &["sounds", "notifications", "show_last_screen"];

/// Set `sounds`, `notifications`, or `show_last_screen`, keeping every other key.
pub fn set_flag(key: &str, on: bool) -> Result<(), BirdError> {
    if !SETTINGS.contains(&key) {
        return Err(BirdError::new(code::INVALID_REQUEST, "unknown config key"));
    }
    let dir = config_dir()?;
    write_key(&dir, key, Value::Bool(on))
}

/// Alert settings. Everything is off unless the file says otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Alerts {
    pub sounds: bool,
    pub notifications: bool,
    pub sound_done: bool,
    pub sound_blocked: bool,
    pub notify_done: bool,
    pub notify_blocked: bool,
}

pub fn alerts() -> Alerts {
    config_file()
        .and_then(|path| read_object(&path))
        .map(|value| alerts_from(&value))
        .unwrap_or_default()
}

/// Show an exited agent's last screen in previews (default true).
pub fn show_last_screen() -> bool {
    config_file()
        .and_then(|path| read_object(&path))
        .map(|value| show_last_screen_from(&value))
        .unwrap_or(true)
}

fn show_last_screen_from(value: &Value) -> bool {
    value.get("show_last_screen").and_then(Value::as_bool) != Some(false)
}

/// The `notify` object of the config file (webhook settings; see
/// `notify.rs`). Null when absent.
pub fn notify_object() -> Value {
    config_file()
        .and_then(|path| read_object(&path))
        .and_then(|value| value.get("notify").cloned())
        .unwrap_or(Value::Null)
}

/// Set one key of the `notify` object (`Value::Null` removes it), keeping
/// every other key.
pub fn set_notify_key(key: &str, value: Value) -> Result<(), BirdError> {
    let dir = config_dir()?;
    let mut object = notify_object().as_object().cloned().unwrap_or_default();
    if value.is_null() {
        object.remove(key);
    } else {
        object.insert(key.to_string(), value);
    }
    write_key(&dir, "notify", Value::Object(object))
}

/// The `inbox` object of the config file (see `inbox.rs`). Null when absent.
pub fn inbox_object() -> Value {
    config_file()
        .and_then(|path| read_object(&path))
        .and_then(|value| value.get("inbox").cloned())
        .unwrap_or(Value::Null)
}

/// Set one key of the `inbox` object, keeping every other key.
pub fn set_inbox_key(key: &str, value: Value) -> Result<(), BirdError> {
    let dir = config_dir()?;
    let mut object = inbox_object().as_object().cloned().unwrap_or_default();
    object.insert(key.to_string(), value);
    write_key(&dir, "inbox", Value::Object(object))
}

/// Set one per-event alert switch: `group` is `sound_events` or
/// `notification_events`, `event` is `done` or `blocked`.
pub fn set_event(group: &str, event: &str, on: bool) -> Result<(), BirdError> {
    if !matches!(group, "sound_events" | "notification_events") || !matches!(event, "done" | "blocked") {
        return Err(BirdError::new(code::INVALID_REQUEST, "unknown config key"));
    }
    let dir = config_dir()?;
    let current = config_file().and_then(|path| read_object(&path)).and_then(|v| v.get(group).cloned());
    let mut object = current.and_then(|v| v.as_object().cloned()).unwrap_or_default();
    object.insert(event.to_string(), Value::Bool(on));
    write_key(&dir, group, Value::Object(object))
}

/// The app's own settings (`tui` object): mouse (default off), ascii
/// glyphs (off), motion (off), leader (`C-]`), attach (`rendered`, or
/// `passthrough` to hand the whole terminal to the pane like `bird attach`),
/// labels (`words`, or `shapes`: the Agents list shows only the coloured
/// state shapes).
pub fn tui_object() -> Value {
    let raw = config_file()
        .and_then(|path| read_object(&path))
        .and_then(|value| value.get("tui").cloned())
        .unwrap_or(Value::Null);
    tui_from(&raw)
}

/// The `tui` object with defaults filled in, from the raw config value.
fn tui_from(raw: &Value) -> Value {
    let flag = |k: &str| raw.get(k).and_then(Value::as_bool) == Some(true);
    let leader = raw.get("leader").and_then(Value::as_str).and_then(|l| parse_leader(l).ok()).map(|(name, _)| name).unwrap_or_else(|| "C-]".to_string());
    let attach = raw.get("attach").and_then(Value::as_str).filter(|a| *a == "passthrough").unwrap_or("rendered");
    let labels = raw.get("labels").and_then(Value::as_str).filter(|a| *a == "shapes").unwrap_or("words");
    serde_json::json!({"mouse": flag("mouse"), "ascii": flag("ascii"), "motion": flag("motion"), "leader": leader, "attach": attach, "labels": labels})
}

/// The per-event alert switches as written (true unless set false),
/// whether or not their master switch is on.
pub fn event_switches() -> Value {
    let raw = config_file().and_then(|path| read_object(&path)).unwrap_or(Value::Null);
    let get = |g: &str, e: &str| raw.get(g).and_then(|v| v.get(e)).and_then(Value::as_bool) != Some(false);
    serde_json::json!({
        "sound_events": {"done": get("sound_events", "done"), "blocked": get("sound_events", "blocked")},
        "notification_events": {"done": get("notification_events", "done"), "blocked": get("notification_events", "blocked")},
    })
}

/// Leaders the app accepts for leaving an attached pane.
pub const TUI_LEADERS: &[&str] = &["C-]", "C-^", "C-_"];

/// Ctrl keys that would break things as the leader, and why: the leader is
/// swallowed (pressed twice to send it), so these would stop reaching the
/// agent or the terminal.
pub const LEADER_REFUSED: &[(char, &str)] = &[
    ('c', "Ctrl-C interrupts the agent"),
    ('d', "Ctrl-D ends input"),
    ('h', "Ctrl-H is Backspace"),
    ('i', "Ctrl-I is Tab"),
    ('j', "Ctrl-J is Enter (newline)"),
    ('m', "Ctrl-M is Enter"),
    ('[', "Ctrl-[ is Esc"),
    ('q', "Ctrl-Q is terminal flow control (resume)"),
    ('s', "Ctrl-S is terminal flow control (it freezes the screen)"),
    ('z', "Ctrl-Z suspends"),
    ('\\', "Ctrl-\\ quits (SIGQUIT)"),
    ('@', "Ctrl-@ is a NUL byte"),
];

/// The leader as written (`C-b`, `Ctrl-b`, `ctrl+B`, `^B`, `C-]`) to its
/// stored name (`C-b`, `C-]`) and its byte. Only a Ctrl key: a letter, or
/// `]`, `^`, `_`; never one of `LEADER_REFUSED`, a plain key, or a named
/// key such as Enter, Esc, Tab, or Space.
pub fn parse_leader(text: &str) -> Result<(String, u8), String> {
    let t = text.trim();
    let lower = t.to_ascii_lowercase();
    let key = ["ctrl-", "ctrl+", "control-", "control+", "c-", "^"].iter().find_map(|p| lower.strip_prefix(p).map(|_| &t[p.len()..]));
    let Some(key) = key.filter(|k| k.chars().count() == 1) else {
        return Err(format!("{t:?}: the leader must be a Ctrl key, such as C-] (the default), C-b, or C-a; plain keys, Enter, Esc, Tab, and Space would stop reaching the agent"));
    };
    let c = key.chars().next().unwrap().to_ascii_lowercase();
    if let Some((_, why)) = LEADER_REFUSED.iter().find(|(k, _)| *k == c) {
        return Err(format!("{t:?}: {why}; pick another Ctrl key, such as C-] (the default), C-b, or C-a"));
    }
    match c {
        'a'..='z' => Ok((format!("C-{c}"), c as u8 - b'a' + 1)),
        ']' => Ok(("C-]".into(), 0x1d)),
        '^' => Ok(("C-^".into(), 0x1e)),
        '_' => Ok(("C-_".into(), 0x1f)),
        _ => Err(format!("{t:?}: not a Ctrl key; use C- and a letter, ], ^, or _ (C-] is the default)")),
    }
}

/// How the leader reads on screen: `Ctrl-]`, `Ctrl-b`.
pub fn leader_label(byte: u8) -> String {
    match byte {
        1..=26 => format!("Ctrl-{}", (b'a' + byte - 1) as char),
        0x1c => "Ctrl-\\".into(),
        0x1d => "Ctrl-]".into(),
        0x1e => "Ctrl-^".into(),
        0x1f => "Ctrl-_".into(),
        b => format!("0x{b:02x}"),
    }
}

/// Set one key of the `tui` object: mouse, ascii, motion (booleans) or
/// leader (a Ctrl key: see `parse_leader`; stored by its name).
pub fn set_tui_key(key: &str, value: Value) -> Result<(), BirdError> {
    let mut value = value;
    if key == "leader" {
        let (name, _) = parse_leader(value.as_str().unwrap_or("")).map_err(|e| BirdError::new(code::INVALID_REQUEST, e))?;
        value = Value::String(name);
    }
    let ok = match key {
        "mouse" | "ascii" | "motion" => value.is_boolean(),
        "leader" => true,
        "attach" => matches!(value.as_str(), Some("rendered" | "passthrough")),
        "labels" => matches!(value.as_str(), Some("words" | "shapes")),
        _ => false,
    };
    if !ok {
        return Err(BirdError::new(code::INVALID_REQUEST, "tui keys: mouse|ascii|motion on|off, leader a Ctrl key (C-] default, C-b, C-a, ...), attach rendered|passthrough, labels words|shapes"));
    }
    let dir = config_dir()?;
    let current = config_file().and_then(|path| read_object(&path)).and_then(|v| v.get("tui").cloned());
    let mut object = current.and_then(|v| v.as_object().cloned()).unwrap_or_default();
    object.insert(key.to_string(), value);
    write_key(&dir, "tui", Value::Object(object))
}

/// Input guards (`guard` object), both on unless set false:
/// `block_esc` refuses the Esc key (and a lone Escape byte in `send`);
/// `refuse_mid_turn` refuses `send` and `keys` to an agent while it works.
pub fn guard_object() -> Value {
    let raw = config_file()
        .and_then(|path| read_object(&path))
        .and_then(|value| value.get("guard").cloned())
        .unwrap_or(Value::Null);
    let on = |k: &str| raw.get(k).and_then(Value::as_bool) != Some(false);
    serde_json::json!({"block_esc": on("block_esc"), "refuse_mid_turn": on("refuse_mid_turn")})
}

pub fn set_guard_key(key: &str, on: bool) -> Result<(), BirdError> {
    if !matches!(key, "block_esc" | "refuse_mid_turn") {
        return Err(BirdError::new(code::INVALID_REQUEST, "guard keys: block_esc, refuse_mid_turn (on|off)"));
    }
    let dir = config_dir()?;
    let current = config_file().and_then(|path| read_object(&path)).and_then(|v| v.get("guard").cloned());
    let mut object = current.and_then(|v| v.as_object().cloned()).unwrap_or_default();
    object.insert(key.to_string(), Value::Bool(on));
    write_key(&dir, "guard", Value::Object(object))
}

/// Every setting, as `bird config --json` and `config.get` report them.
pub fn settings_json() -> Value {
    let alerts = alerts();
    serde_json::json!({
        "enabled": is_enabled(),
        "sounds": alerts.sounds,
        "notifications": alerts.notifications,
        "sound_events": {"done": alerts.sound_done, "blocked": alerts.sound_blocked},
        "notification_events": {"done": alerts.notify_done, "blocked": alerts.notify_blocked},
        "show_last_screen": show_last_screen(),
        "notify": crate::notify::Settings::load().describe(),
        "inbox": crate::inbox::Settings::load().describe(),
        "tui": tui_object(),
        "guard": guard_object(),
        "event_switches": event_switches(),
    })
}

fn alerts_from(value: &Value) -> Alerts {
    let flag = |key: &str| value.get(key).and_then(Value::as_bool) == Some(true);
    // A per-event override is only honoured when it is a real boolean false.
    let event = |group: &str, key: &str| {
        value.get(group).and_then(|g| g.get(key)).and_then(Value::as_bool) != Some(false)
    };
    let sounds = flag("sounds");
    let notifications = flag("notifications");
    Alerts {
        sounds,
        notifications,
        sound_done: sounds && event("sound_events", "done"),
        sound_blocked: sounds && event("sound_events", "blocked"),
        notify_done: notifications && event("notification_events", "done"),
        notify_blocked: notifications && event("notification_events", "blocked"),
    }
}

fn config_dir() -> Result<PathBuf, BirdError> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            let base = runtime::absolute(Path::new(&xdg)).map_err(|_| {
                BirdError::new(code::UNAVAILABLE, "config directory is not usable")
            })?;
            return Ok(base.join("bird"));
        }
    }
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
    let Some(home) = home else {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory is not available",
        ));
    };
    let home = runtime::absolute(&PathBuf::from(home)).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "config directory is not usable")
    })?;
    Ok(home.join(".config").join("bird"))
}

fn flag_is_true(path: &Path) -> bool {
    read_object(path)
        .map(|value| value.get("enabled").and_then(Value::as_bool) == Some(true))
        .unwrap_or(false)
}

/// The config object, if the file is a small regular file holding a JSON object.
fn read_object(path: &Path) -> Option<Value> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > 4096 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<Value>(&text).ok()?;
    value.is_object().then_some(value)
}

fn write_flag(dir: &Path, enabled: bool) -> Result<(), BirdError> {
    write_key(dir, "enabled", Value::Bool(enabled))
}

/// Rewrite the config with `key` set, keeping the other keys of a valid
/// existing object. `enabled` is always written first.
fn write_key(dir: &Path, key: &str, value: Value) -> Result<(), BirdError> {
    ensure_config_dir(dir)?;
    let own = dir.join(FILE_NAME);
    let start = if fs::symlink_metadata(&own).is_ok() {
        own
    } else {
        legacy_dir(dir).join(FILE_NAME)
    };
    let mut object = read_object(&start)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    object.insert(key.to_string(), value);
    let mut ordered = serde_json::Map::new();
    ordered.insert(
        "enabled".to_string(),
        Value::Bool(object.get("enabled").and_then(Value::as_bool) == Some(true)),
    );
    for (k, v) in object {
        if k != "enabled" {
            ordered.insert(k, v);
        }
    }
    let mut body = serde_json::to_vec(&Value::Object(ordered))
        .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write the config"))?;
    body.push(b'\n');
    if body.len() > 4096 {
        return Err(BirdError::new(code::UNAVAILABLE, "config is too large"));
    }
    write_body(dir, &body)
}

fn write_body(dir: &Path, body: &[u8]) -> Result<(), BirdError> {
    write_named(dir, FILE_NAME, body)
}

/// Bird's config directory: `$XDG_CONFIG_HOME/bird`, else `~/.config/bird`.
pub fn dir() -> Result<PathBuf, BirdError> {
    config_dir()
}

/// Atomically write `file` in the config directory (mode 0700) as an
/// owner-only (0600) regular file. Used for files next to `config.json`.
pub fn write_private_file(file: &str, body: &[u8]) -> Result<(), BirdError> {
    let dir = config_dir()?;
    ensure_config_dir(&dir)?;
    write_named(&dir, file, body)
}

fn write_named(dir: &Path, file: &str, body: &[u8]) -> Result<(), BirdError> {
    let dest = dir.join(file);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{}.{nonce}.tmp", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write the config"))?;
        file.write_all(body)
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write the config"))?;
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(BirdError::new(
                code::UNAVAILABLE,
                "could not write the config",
            ));
        }
        file.sync_all()
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write the config"))?;
        drop(file);
        fs::rename(&tmp, &dest)
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write the config"))?;
        if !regular_mode(&dest, 0o600) {
            return Err(BirdError::new(
                code::UNAVAILABLE,
                "could not write the config",
            ));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn regular_mode(path: &Path, mode: u16) -> bool {
    let Ok(c) = c_path(path) else {
        return false;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    (st.st_mode & libc::S_IFMT) == libc::S_IFREG && (st.st_mode & 0o777) == mode
}

fn ensure_config_dir(path: &Path) -> Result<(), BirdError> {
    match lstat_kind(path) {
        Ok(NodeKind::Symlink) => Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: symlink",
        )),
        Ok(NodeKind::Other) => Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: not a directory",
        )),
        Ok(NodeKind::Dir) => tighten_dir(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    fs::create_dir_all(parent).map_err(|_| {
                        BirdError::new(code::UNAVAILABLE, "could not create the config directory")
                    })?;
                }
            }
            let c = c_path(path).map_err(|_| {
                BirdError::new(code::UNAVAILABLE, "could not create the config directory")
            })?;
            let rc = unsafe { libc::mkdir(c.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(BirdError::new(
                        code::UNAVAILABLE,
                        "could not create the config directory",
                    ));
                }
            }
            match lstat_kind(path) {
                Ok(NodeKind::Dir) => tighten_dir(path),
                Ok(NodeKind::Symlink) => Err(BirdError::new(
                    code::UNAVAILABLE,
                    "config directory rejected: symlink",
                )),
                _ => Err(BirdError::new(
                    code::UNAVAILABLE,
                    "config directory rejected: not a directory",
                )),
            }
        }
        Err(_) => Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: rejected",
        )),
    }
}

enum NodeKind {
    Dir,
    Symlink,
    Other,
}

fn lstat_kind(path: &Path) -> io::Result<NodeKind> {
    let c = c_path(path)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let kind = st.st_mode & libc::S_IFMT;
    if kind == libc::S_IFLNK {
        Ok(NodeKind::Symlink)
    } else if kind == libc::S_IFDIR {
        Ok(NodeKind::Dir)
    } else {
        Ok(NodeKind::Other)
    }
}

fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("path contains an interior nul"))
}

fn tighten_dir(path: &Path) -> Result<(), BirdError> {
    let c = c_path(path).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "config directory rejected: rejected")
    })?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: rejected",
        ));
    }
    let _owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: rejected",
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: not a directory",
        ));
    }
    let uid = unsafe { libc::geteuid() };
    if st.st_uid != uid {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: owner",
        ));
    }
    if (st.st_mode & 0o777) != 0o700 && unsafe { libc::fchmod(fd, 0o700) } != 0 {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: mode",
        ));
    }
    let mut st2: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st2) } != 0 || (st2.st_mode & 0o777) != 0o700 {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "config directory rejected: mode",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch() -> PathBuf {
        // A counter too: two tests can read the same nanosecond.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bird-cfg-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn only_boolean_true_enables() {
        let dir = scratch();
        let file = dir.join(FILE_NAME);
        assert!(!flag_is_true(&file));
        fs::write(&file, b"{}\n").unwrap();
        assert!(!flag_is_true(&file));
        fs::write(&file, b"{\"enabled\":false}\n").unwrap();
        assert!(!flag_is_true(&file));
        fs::write(&file, b"{\"enabled\":\"true\"}\n").unwrap();
        assert!(!flag_is_true(&file));
        fs::write(&file, b"not json").unwrap();
        assert!(!flag_is_true(&file));
        fs::write(&file, b"{\"enabled\":true,\"other\":1}\n").unwrap();
        assert!(flag_is_true(&file));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrite_is_private_and_atomic() {
        let parent = scratch();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        let dir = parent.join("bird");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        write_flag(&dir, false).unwrap();
        assert_eq!(mode_of(&dir), 0o700);
        let file = dir.join(FILE_NAME);
        assert_eq!(mode_of(&file), 0o600);
        assert_eq!(fs::read(&file).unwrap(), b"{\"enabled\":false}\n");
        assert!(!flag_is_true(&file));
        write_flag(&dir, true).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"{\"enabled\":true}\n");
        assert!(flag_is_true(&file));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn alert_flags_default_off_and_survive_enable_and_disable() {
        let parent = scratch();
        let dir = parent.join("bird");
        let file = dir.join(FILE_NAME);
        assert_eq!(alerts_from(&serde_json::json!({})), Alerts::default());
        assert!(show_last_screen_from(&serde_json::json!({})), "on by default");
        assert!(show_last_screen_from(&serde_json::json!({"show_last_screen": "no"})));
        assert!(!show_last_screen_from(&serde_json::json!({"show_last_screen": false})));
        assert_eq!(
            alerts_from(&serde_json::json!({"enabled": true})),
            Alerts::default(),
            "enable alone turned alerts on"
        );
        write_flag(&dir, true).unwrap();
        write_key(&dir, "sounds", Value::Bool(true)).unwrap();
        write_key(&dir, "notifications", Value::Bool(true)).unwrap();
        write_flag(&dir, false).unwrap();
        write_flag(&dir, true).unwrap();
        let value = read_object(&file).unwrap();
        let got = alerts_from(&value);
        assert!(got.sounds && got.notifications, "{value}");
        assert!(got.sound_done && got.sound_blocked && got.notify_done && got.notify_blocked);
        assert!(flag_is_true(&file));
        assert_eq!(mode_of(&file), 0o600);
        write_key(&dir, "sounds", Value::Bool(false)).unwrap();
        let got = alerts_from(&read_object(&file).unwrap());
        assert!(!got.sounds && !got.sound_done && got.notifications);
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn per_event_overrides_only_switch_off_with_a_real_false() {
        let value = serde_json::json!({
            "sounds": true,
            "notifications": true,
            "sound_events": {"done": false},
            "notification_events": {"done": true, "blocked": false},
        });
        let got = alerts_from(&value);
        assert!(!got.sound_done && got.sound_blocked);
        assert!(got.notify_done && !got.notify_blocked);
        let off = serde_json::json!({"sounds": "true", "sound_events": {"done": true}});
        assert_eq!(alerts_from(&off), Alerts::default());
    }

    #[test]
    fn rejects_a_symlink_directory() {
        let parent = scratch();
        let real = parent.join("real");
        fs::create_dir(&real).unwrap();
        let link = parent.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = write_flag(&link, true).unwrap_err();
        assert!(err.message.contains("symlink"), "{}", err.message);
        assert!(!real.join(FILE_NAME).exists());
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn tui_labels_take_words_or_shapes_only() {
        assert_eq!(tui_from(&Value::Null)["labels"], "words", "words by default");
        assert_eq!(tui_from(&serde_json::json!({"labels": "shapes"}))["labels"], "shapes");
        assert_eq!(tui_from(&serde_json::json!({"labels": "icons"}))["labels"], "words");
        // Refused before anything is written.
        assert!(set_tui_key("labels", serde_json::json!("icons")).is_err());
        assert!(set_tui_key("labels", serde_json::json!(true)).is_err());
    }

    /// The leader: any safe Ctrl key, written several ways, stored by its
    /// short name; keys that would break things are refused with a reason.
    #[test]
    fn leader_accepts_safe_ctrl_keys_and_refuses_the_rest() {
        for (input, name, byte) in [
            ("C-]", "C-]", 0x1du8),
            ("C-^", "C-^", 0x1e),
            ("C-_", "C-_", 0x1f),
            ("C-b", "C-b", 0x02),
            ("Ctrl-b", "C-b", 0x02),
            ("ctrl+B", "C-b", 0x02),
            ("^B", "C-b", 0x02),
            ("Control-a", "C-a", 0x01),
            (" C-x ", "C-x", 0x18),
            ("^]", "C-]", 0x1d),
        ] {
            assert_eq!(parse_leader(input), Ok((name.to_string(), byte)), "{input}");
        }
        for (input, why) in [
            ("b", "Ctrl key"),
            ("]", "Ctrl key"),
            ("Enter", "Ctrl key"),
            ("Esc", "Ctrl key"),
            ("Tab", "Ctrl key"),
            ("Space", "Ctrl key"),
            ("", "Ctrl key"),
            ("C-", "Ctrl key"),
            ("C-bb", "Ctrl key"),
            ("C-c", "interrupts"),
            ("Ctrl-C", "interrupts"),
            ("^C", "interrupts"),
            ("C-d", "ends input"),
            ("C-h", "Backspace"),
            ("C-i", "Tab"),
            ("C-j", "Enter"),
            ("C-m", "Enter"),
            ("C-[", "Esc"),
            ("C-s", "flow control"),
            ("C-q", "flow control"),
            ("C-z", "suspends"),
            ("C-\\", "quits"),
            ("C-@", "NUL"),
            ("C-1", "not a Ctrl key"),
            ("C-é", "not a Ctrl key"),
        ] {
            let err = parse_leader(input).unwrap_err();
            assert!(err.contains(why), "{input}: {err}");
            assert!(err.contains("C-]"), "the error names the default: {err}");
        }
        assert_eq!(leader_label(0x1d), "Ctrl-]");
        assert_eq!(leader_label(0x02), "Ctrl-b");
        assert_eq!(leader_label(0x01), "Ctrl-a");
        assert_eq!(leader_label(0x1f), "Ctrl-_");
        // Default C-]; a stored bad value falls back to it; a good one stays.
        assert_eq!(tui_from(&Value::Null)["leader"], "C-]");
        assert_eq!(tui_from(&serde_json::json!({"leader": "C-c"}))["leader"], "C-]");
        assert_eq!(tui_from(&serde_json::json!({"leader": "Enter"}))["leader"], "C-]");
        assert_eq!(tui_from(&serde_json::json!({"leader": "C-b"}))["leader"], "C-b");
        assert_eq!(tui_from(&serde_json::json!({"leader": "C-^"}))["leader"], "C-^");
    }
}
