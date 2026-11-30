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
//! Writers (birdd's append and trim, `bird inbox ack`, `bird inbox clear`,
//! and the cleanup below) hold an exclusive lock on `.lock`; rewrites are
//! atomic renames, so readers read the files without locking. `seq` keeps
//! the highest number ever given, so numbers keep rising after a clear.
//!
//! Cleanup: entries carry the pane `id` when they belong to a pane. When a
//! pane is removed for good (`bird remove`), its entries are deleted; a
//! plain exit, `bird stop`, or a daemon restart keeps them. On start birdd
//! deletes entries whose pane id it no longer remembers. Entries without a
//! pane id (a note for a name that is no pane) go only by trimming or
//! `bird inbox clear`.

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
const SEQ: &str = "seq";
const LOCK: &str = ".lock";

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

/// `ensure_dir` for the delivery queue next to the inbox.
pub fn ensure_dir_pub(dir: &Path) -> Result<(), BirdError> {
    ensure_dir(dir)
}

/// `write_atomic` for the delivery queue next to the inbox.
pub fn write_atomic_pub(dir: &Path, name: &str, body: &[u8]) -> Result<(), BirdError> {
    write_atomic(dir, name, body)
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
    small_number(dir, ACK)
}

/// Per-bot read cursors live in `acks/<bot>` (0600), so several bots each
/// keep their own place; the plain `ack` is the shared one.
const ACKS: &str = "acks";

pub fn acked_by(dir: &Path, bot: &str) -> u64 {
    small_number(&dir.join(ACKS), bot)
}

/// `ack N` for one bot: never backwards, never past the latest entry.
pub fn ack_by(dir: &Path, bot: &str, n: u64) -> Result<u64, BirdError> {
    if !crate::name::validate(bot) {
        return Err(BirdError::new(crate::error::code::INVALID_REQUEST, "--bot ID: [A-Za-z0-9._-], 1 to 64 characters"));
    }
    let _lock = lock(dir)?;
    let sub = dir.join(ACKS);
    ensure_dir(&sub)?;
    let now = acked_by(dir, bot).max(n.min(floor(dir)));
    write_atomic(&sub, bot, format!("{now}\n").as_bytes())?;
    Ok(now)
}

/// Every bot's cursor: `{"bot": acked}`.
pub fn bot_cursors(dir: &Path) -> Value {
    let mut out = serde_json::Map::new();
    if let Ok(list) = fs::read_dir(dir.join(ACKS)) {
        for e in list.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if crate::name::validate(&name) {
                out.insert(name.clone(), json!(acked_by(dir, &name)));
            }
        }
    }
    Value::Object(out)
}

fn entries_last(dir: &Path) -> u64 {
    read_entries(dir).last().and_then(|e| e["seq"].as_u64()).unwrap_or(0)
}

/// The highest number ever given, as far as the files know.
fn floor(dir: &Path) -> u64 {
    let last = read_entries(dir).last().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    last.max(small_number(dir, SEQ)).max(acked(dir))
}

/// An exclusive lock on the inbox, held until the guard drops.
struct Lock(std::fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn lock(dir: &Path) -> Result<Lock, BirdError> {
    ensure_dir(dir)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(LOCK))
        .map_err(|_| io_error())?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io_error());
    }
    Ok(Lock(file))
}

/// Rewrite `entries.jsonl` keeping only what `keep` accepts, and record the
/// number floor. Returns how many entries were deleted. Hold the lock.
fn rewrite(dir: &Path, keep: impl Fn(&Value) -> bool) -> Result<usize, BirdError> {
    let entries = read_entries(dir);
    let top = floor(dir);
    let mut body = String::new();
    let mut removed = 0;
    for entry in &entries {
        if keep(entry) {
            body.push_str(&entry.to_string());
            body.push('\n');
        } else {
            removed += 1;
        }
    }
    write_atomic(dir, SEQ, format!("{top}\n").as_bytes())?;
    if removed > 0 {
        write_atomic(dir, ENTRIES, body.as_bytes())?;
    }
    Ok(removed)
}

/// `bird inbox clear [<agent>]`: delete every entry, or those whose pane
/// `name` or `id` is one of `agents`. Numbers keep rising afterwards.
/// Returns (deleted, latest).
pub fn clear(dir: &Path, agents: Option<&[String]>) -> Result<(usize, u64), BirdError> {
    if !dir.exists() {
        return Ok((0, 0));
    }
    let _lock = lock(dir)?;
    let removed = rewrite(dir, |e| match agents {
        None => false,
        Some(list) => !list.iter().any(|a| e["name"].as_str() == Some(a) || e["id"].as_str() == Some(a)),
    })?;
    Ok((removed, floor(dir)))
}

/// A pane was removed for good: delete its entries (by pane id, and entries
/// without an id that carry its name).
pub fn forget_pane(dir: &Path, id: &str, name: &str) -> Result<usize, BirdError> {
    if !dir.join(ENTRIES).exists() {
        return Ok(0);
    }
    let _lock = lock(dir)?;
    rewrite(dir, |e| match e["id"].as_str() {
        Some(eid) => eid != id,
        None => e["name"].as_str() != Some(name),
    })
}

/// On daemon start: delete entries whose pane id is not among `known_ids`.
/// Entries without a pane id are kept.
pub fn prune(dir: &Path, known_ids: &std::collections::HashSet<String>) -> Result<usize, BirdError> {
    if !dir.join(ENTRIES).exists() {
        return Ok(0);
    }
    let _lock = lock(dir)?;
    rewrite(dir, |e| e["id"].as_str().is_none_or(|id| known_ids.contains(id)))
}

fn small_number(dir: &Path, name: &str) -> u64 {
    let path = dir.join(name);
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
    let _lock = lock(dir)?;
    let now = acked(dir).max(n.min(floor(dir)));
    write_atomic(dir, ACK, format!("{now}\n").as_bytes())?;
    Ok(now)
}

/// The query behind `bird inbox`: entries numbered above `since`, at most
/// `limit` of them (the oldest first), plus `latest` (the highest number
/// ever given, kept or not) and `acked`. `gap` is true when entries after
/// `since` were already trimmed or cleared away.
pub fn query(dir: &Path, since: u64, limit: usize) -> Value {
    let entries = read_entries(dir);
    let latest = floor(dir);
    let first = entries.first().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    let gap = first > since + 1;
    let picked: Vec<Value> = entries
        .into_iter()
        .filter(|e| e["seq"].as_u64().unwrap_or(0) > since)
        .take(limit)
        .collect();
    let newest = entries_last(dir);
    let more = picked.last().and_then(|e| e["seq"].as_u64()).is_some_and(|s| s < newest);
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
    let latest = floor(dir);
    let acked = acked(dir);
    let unread = entries.iter().filter(|e| e["seq"].as_u64().unwrap_or(0) > acked).count();
    json!({
        "enabled": settings.enabled,
        "max_entries": settings.max_entries,
        "kept": entries.len(),
        "latest": latest,
        "acked": acked,
        "unread": unread,
        "bots": bot_cursors(dir),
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
        // After a clear (or a hand-removed file) `seq` and `ack` may be
        // ahead of the entries: count from the highest, so a number never
        // means two entries.
        let last = floor(&dir);
        let kept = read_entries(&dir).len();
        Self { dir, last, kept }
    }

    /// Append one entry and return its number. `fields` is an object; `seq`
    /// and `ts` are added, and `text` is cut to TEXT_MAX characters.
    pub fn append(&mut self, mut fields: Value, ts_ms: u64, max_entries: usize) -> Result<u64, BirdError> {
        let _lock = lock(&self.dir)?;
        let seq = self.last.max(floor(&self.dir)) + 1;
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
            // The lock is held: trim in place, oldest first.
            let entries = read_entries(&self.dir);
            let skip = entries.len().saturating_sub(max_entries);
            let cut = entries.get(skip).and_then(|e| e["seq"].as_u64()).unwrap_or(0);
            rewrite(&self.dir, |e| e["seq"].as_u64().unwrap_or(0) >= cut)?;
            self.kept = entries.len() - skip;
        }
        Ok(seq)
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
    fn clear_forget_and_prune_keep_numbers_rising() {
        let dir = temp("clean");
        let mut w = Writer::open(dir.clone());
        w.append(json!({"kind": "done", "name": "a", "id": "id-a"}), 1, 100).unwrap();
        w.append(json!({"kind": "done", "name": "b", "id": "id-b"}), 2, 100).unwrap();
        w.append(json!({"kind": "notify", "name": "free"}), 3, 100).unwrap();
        w.append(json!({"kind": "waiting", "name": "a2", "id": "id-a"}), 4, 100).unwrap();
        w.append(json!({"kind": "notify", "name": "c"}), 5, 100).unwrap();

        // Removing pane a (renamed to a2 meanwhile): both of its entries go.
        assert_eq!(forget_pane(&dir, "id-a", "a2").unwrap(), 2);
        let names = |d: &Path| read_entries(d).iter().map(|e| e["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(&dir), ["b", "free", "c"]);
        // A pane without an id-tagged entry: its name-only entries go.
        assert_eq!(forget_pane(&dir, "id-c", "c").unwrap(), 1);

        // Prune: unknown ids go, entries without an id stay.
        let known: std::collections::HashSet<String> = ["id-x".to_string()].into_iter().collect();
        assert_eq!(prune(&dir, &known).unwrap(), 1);
        assert_eq!(names(&dir), ["free"]);

        // Clear by name, then everything; numbering continues, even after a restart.
        assert_eq!(clear(&dir, Some(&["nope".to_string()])).unwrap(), (0, 5));
        assert_eq!(clear(&dir, Some(&["free".to_string()])).unwrap(), (1, 5));
        assert_eq!(read_entries(&dir).len(), 0);
        assert_eq!(query(&dir, 0, 10)["latest"], 5, "latest never goes back");
        assert_eq!(w.append(json!({"kind": "done"}), 6, 100).unwrap(), 6);
        assert_eq!(clear(&dir, None).unwrap(), (1, 6));
        let mut w = Writer::open(dir.clone());
        assert_eq!(w.append(json!({"kind": "done"}), 7, 100).unwrap(), 7, "a new daemon keeps counting after a clear");
        assert_eq!(mode(&dir.join(SEQ)), 0o600);
        assert_eq!(mode(&dir.join(LOCK)), 0o600);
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
