//! A local inbox: birdd appends one entry per event it sees (an agent
//! waiting with its question, a finished turn, an exit, a `bird notify`
//! note), so a bot that was woken (or that polls) can read what happened with
//! `bird inbox --since N` and acknowledge it with `bird inbox ack N`.
//!
//! It is an on/off switch, `inbox.enabled` in the config file, and is **off
//! by default**: a missing field is off. While off nothing is recorded and
//! the entries already kept stay. It is independent of webhook notify.
//!
//! Files live in `<data dir>/inbox/` (mode 0700): `entries.jsonl`, one
//! compact JSON object per line, and `ack`, the number read up to. Both are
//! mode 0600. Numbers rise by one per entry and keep rising across daemon
//! restarts. Only the newest `inbox.max_entries` (default 1000) are kept.
//! Only birdd writes `entries.jsonl` (an append, or an atomic rewrite when
//! trimming); only `bird inbox ack` writes `ack`. Readers read the files.

use crate::error::{code, BirdError};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_ENTRIES: usize = 1000;
pub const MIN_MAX_ENTRIES: usize = 10;
pub const MAX_MAX_ENTRIES: usize = 100_000;
/// The longest `text` kept in an entry, in characters.
pub const TEXT_MAX: usize = 500;
const ENTRIES: &str = "entries.jsonl";
const ACK: &str = "ack";

/// The inbox settings from the config file's `inbox` object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub max_entries: usize,
}

impl Settings {
    pub fn load() -> Self {
        Self::from_value(&crate::config::inbox_object())
    }

    pub fn from_value(v: &Value) -> Self {
        let max_entries = v
            .get("max_entries")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(MIN_MAX_ENTRIES, MAX_MAX_ENTRIES))
            .unwrap_or(DEFAULT_MAX_ENTRIES);
        Self { enabled: v.get("enabled").and_then(Value::as_bool) == Some(true), max_entries }
    }

    pub fn describe(&self) -> Value {
        json!({"enabled": self.enabled, "max_entries": self.max_entries})
    }
}

/// `<data dir>/inbox`.
pub fn dir() -> Result<PathBuf, BirdError> {
    Ok(crate::persist::data_dir()?.join("inbox"))
}

fn io_error() -> BirdError {
    BirdError::new(code::UNAVAILABLE, "could not write the inbox")
}

/// The private inbox directory (0700, owned by this user, not a symlink).
fn ensure_dir(dir: &Path) -> Result<(), BirdError> {
    if let Some(parent) = dir.parent() {
        crate::persist::ensure_data_dir(parent)?;
    }
    crate::persist::ensure_data_dir(dir)
}

/// What is kept: every entry (oldest first), read from `entries.jsonl`. A
/// line that does not parse (a write cut short) is skipped.
pub fn read_entries(dir: &Path) -> Vec<Value> {
    let path = dir.join(ENTRIES);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Vec::new();
    };
    if !meta.file_type().is_file() {
        return Vec::new();
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v.get("seq").and_then(Value::as_u64).is_some())
        .collect()
}

/// The number read up to (0 when nothing was acknowledged).
pub fn acked(dir: &Path) -> u64 {
    let path = dir.join(ACK);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() && meta.len() < 64 => {}
        _ => return 0,
    }
    fs::read_to_string(path).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0)
}

fn write_atomic(dir: &Path, name: &str, body: &[u8]) -> Result<(), BirdError> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{name}.{}.{nonce}.tmp", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|_| io_error())?;
        file.write_all(body).map_err(|_| io_error())?;
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(io_error());
        }
        drop(file);
        fs::rename(&tmp, dir.join(name)).map_err(|_| io_error())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Mark everything up to `n` as read. Never moves backwards, and never past
/// the latest entry. Returns the number now acknowledged.
pub fn ack(dir: &Path, n: u64) -> Result<u64, BirdError> {
    let latest = read_entries(dir).last().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    let now = acked(dir).max(n.min(latest));
    ensure_dir(dir)?;
    write_atomic(dir, ACK, format!("{now}\n").as_bytes())?;
    Ok(now)
}

/// The query behind `bird inbox`: entries numbered above `since`, at most
/// `limit` of them (the oldest first), plus `latest` and `acked`. `gap` is
/// true when entries after `since` were already trimmed away.
pub fn query(dir: &Path, since: u64, limit: usize) -> Value {
    let entries = read_entries(dir);
    let latest = entries.last().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    let first = entries.first().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    let gap = first > since + 1;
    let picked: Vec<Value> = entries
        .into_iter()
        .filter(|e| e["seq"].as_u64().unwrap_or(0) > since)
        .take(limit)
        .collect();
    let more = picked.last().and_then(|e| e["seq"].as_u64()).is_some_and(|s| s < latest);
    json!({
        "latest": latest,
        "acked": acked(dir),
        "entries": picked,
        "gap": gap,
        "more": more,
    })
}

/// `bird inbox status`: the switch, the size limit, and the counters.
pub fn status(dir: &Path, settings: &Settings) -> Value {
    let entries = read_entries(dir);
    let latest = entries.last().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    let acked = acked(dir);
    let unread = entries.iter().filter(|e| e["seq"].as_u64().unwrap_or(0) > acked).count();
    json!({
        "enabled": settings.enabled,
        "max_entries": settings.max_entries,
        "kept": entries.len(),
        "latest": latest,
        "acked": acked,
        "unread": unread,
    })
}

/// The writer birdd keeps (only one thread appends).
pub struct Writer {
    dir: PathBuf,
    last: u64,
    kept: usize,
}

impl Writer {
    /// Picks up the numbering from what is on disk.
    pub fn open(dir: PathBuf) -> Self {
        let entries = read_entries(&dir);
        let last = entries.last().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
        // The ack may be ahead when the entries file was removed by hand:
        // keep counting from there so a number never means two entries.
        let last = last.max(acked(&dir));
        Self { dir, last, kept: entries.len() }
    }

    /// Append one entry and return its number. `fields` is an object; `seq`
    /// and `ts` are added, and `text` is cut to TEXT_MAX characters.
    pub fn append(&mut self, mut fields: Value, ts_ms: u64, max_entries: usize) -> Result<u64, BirdError> {
        ensure_dir(&self.dir)?;
        let seq = self.last + 1;
        if let Some(text) = fields.get("text").and_then(Value::as_str) {
            let cut = crate::notify::tail(text, TEXT_MAX);
            fields["text"] = json!(cut);
        }
        let mut entry = json!({"seq": seq, "ts": ts_ms});
        if let (Some(out), Some(add)) = (entry.as_object_mut(), fields.as_object()) {
            for (k, v) in add {
                if k != "seq" && k != "ts" {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        let mut line = entry.to_string();
        line.push('\n');
        let path = self.dir.join(ENTRIES);
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|_| io_error())?;
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(io_error());
        }
        file.write_all(line.as_bytes()).map_err(|_| io_error())?;
        drop(file);
        self.last = seq;
        self.kept += 1;
        // Trim with a little slack so a full inbox is not rewritten per entry.
        let max_entries = max_entries.max(1);
        if self.kept > max_entries + (max_entries / 10).max(1) {
            self.trim(max_entries)?;
        }
        Ok(seq)
    }

    fn trim(&mut self, max_entries: usize) -> Result<(), BirdError> {
        let entries = read_entries(&self.dir);
        let skip = entries.len().saturating_sub(max_entries);
        let mut body = String::new();
        for entry in &entries[skip..] {
            body.push_str(&entry.to_string());
            body.push('\n');
        }
        write_atomic(&self.dir, ENTRIES, body.as_bytes())?;
        self.kept = entries.len() - skip;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("bird-inbox-{tag}-{}-{nonce}", std::process::id()));
        base.join("inbox")
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn settings_default_off_and_parse() {
        let s = Settings::from_value(&Value::Null);
        assert_eq!(s, Settings { enabled: false, max_entries: DEFAULT_MAX_ENTRIES });
        assert!(!Settings::from_value(&json!({"enabled": "yes"})).enabled);
        assert!(Settings::from_value(&json!({"enabled": true})).enabled);
        assert_eq!(Settings::from_value(&json!({"max_entries": 3})).max_entries, MIN_MAX_ENTRIES);
        assert_eq!(Settings::from_value(&json!({"max_entries": 50})).max_entries, 50);
        assert_eq!(Settings::from_value(&json!({"max_entries": 10_000_000})).max_entries, MAX_MAX_ENTRIES);
    }

    #[test]
    fn appends_numbers_and_keeps_private_files() {
        let dir = temp("append");
        let mut w = Writer::open(dir.clone());
        let a = w.append(json!({"name": "a", "kind": "done", "text": "hi"}), 1, 100).unwrap();
        let b = w.append(json!({"name": "a", "kind": "waiting", "seq": 99}), 2, 100).unwrap();
        assert_eq!((a, b), (1, 2));
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(ENTRIES)), 0o600);
        let all = read_entries(&dir);
        assert_eq!(all.len(), 2);
        assert_eq!(all[1]["seq"], 2, "a caller cannot set seq");
        assert_eq!(all[0]["text"], "hi");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn numbering_survives_a_restart_and_trimming() {
        let dir = temp("trim");
        let mut w = Writer::open(dir.clone());
        for i in 0..30 {
            w.append(json!({"kind": "notify", "text": format!("n{i}")}), i, 10).unwrap();
        }
        let kept = read_entries(&dir);
        assert!(kept.len() <= 11, "bounded: {}", kept.len());
        assert_eq!(kept.last().unwrap()["seq"], 30);
        let mut w = Writer::open(dir.clone());
        assert_eq!(w.append(json!({"kind": "done"}), 99, 10).unwrap(), 31, "a new daemon keeps counting");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn query_since_gap_limit_and_ack() {
        let dir = temp("query");
        let mut w = Writer::open(dir.clone());
        for i in 0..25 {
            w.append(json!({"kind": "notify", "text": format!("n{i}")}), i, 10).unwrap();
        }
        let first = read_entries(&dir)[0]["seq"].as_u64().unwrap();
        let q = query(&dir, 0, 100);
        assert_eq!(q["latest"], 25);
        assert_eq!(q["gap"], true, "entries 1..{first} were trimmed");
        let q = query(&dir, 23, 100);
        assert_eq!(q["entries"].as_array().unwrap().len(), 2);
        assert_eq!(q["gap"], false);
        assert_eq!(q["more"], false);
        let q = query(&dir, 20, 2);
        assert_eq!(q["entries"][0]["seq"], 21);
        assert_eq!(q["more"], true);
        assert_eq!(acked(&dir), 0);
        assert_eq!(ack(&dir, 22).unwrap(), 22);
        assert_eq!(mode(&dir.join(ACK)), 0o600);
        assert_eq!(ack(&dir, 5).unwrap(), 22, "never moves backwards");
        assert_eq!(ack(&dir, 1000).unwrap(), 25, "never past the latest");
        let st = status(&dir, &Settings { enabled: false, max_entries: 10 });
        assert_eq!(st["unread"], 0);
        assert_eq!(st["latest"], 25);
        w.append(json!({"kind": "done"}), 100, 10).unwrap();
        assert_eq!(status(&dir, &Settings::from_value(&Value::Null))["unread"], 1);
        assert_eq!(query(&dir, acked(&dir), 100)["entries"][0]["seq"], 26);
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_torn_line_is_skipped_and_text_is_cut() {
        let dir = temp("torn");
        let mut w = Writer::open(dir.clone());
        w.append(json!({"kind": "notify", "text": "x".repeat(TEXT_MAX + 50)}), 1, 100).unwrap();
        let mut f = OpenOptions::new().append(true).open(dir.join(ENTRIES)).unwrap();
        f.write_all(b"{\"seq\":2,\"ts\"").unwrap();
        drop(f);
        let all = read_entries(&dir);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0]["text"].as_str().unwrap().chars().count(), TEXT_MAX);
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn an_empty_inbox_reads_as_zero() {
        let dir = temp("empty");
        let q = query(&dir, 0, 10);
        assert_eq!(q["latest"], 0);
        assert_eq!(q["entries"], json!([]));
        assert_eq!(q["gap"], false);
        assert_eq!(acked(&dir), 0);
    }
}
