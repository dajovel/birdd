//! The webhook delivery queue, kept on disk next to the inbox so wake-ups
//! survive a daemon restart.
//!
//! `outbox.jsonl` holds the POSTs not yet delivered, one per line, each
//! with its event id, body (no URL, no secret), attempt count, and when to
//! try next. `delivery.json` holds the delivery health shown by
//! `bird notify status`. Both are mode 0600 in the inbox directory (0700).
//!
//! Waiting events (a question) are never dropped for rate limits and keep
//! retrying (up to a day); done, exited, and notes give up after a few
//! tries, as before.

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Duration;

pub const QUEUE: &str = "outbox.jsonl";
pub const HEALTH: &str = "delivery.json";

/// Give up on a waiting event after this long.
pub const KEEP_WAITING_MS: u64 = 24 * 3600 * 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    /// Unique per delivery, kept across restarts: bots dedupe on it.
    pub eid: String,
    pub event: String,
    pub name: String,
    /// Which destination (`default`, or a route name).
    pub route: String,
    /// The JSON body to POST (has `event_id`).
    pub body: String,
    pub attempt: u32,
    pub next_ms: u64,
    pub created_ms: u64,
}

impl Item {
    fn to_json(&self) -> Value {
        json!({
            "eid": self.eid, "event": self.event, "name": self.name, "route": self.route,
            "body": self.body, "attempt": self.attempt, "next_ms": self.next_ms, "created_ms": self.created_ms,
        })
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            eid: v["eid"].as_str()?.to_string(),
            event: v["event"].as_str()?.to_string(),
            name: v["name"].as_str().unwrap_or("").to_string(),
            route: v["route"].as_str().unwrap_or("default").to_string(),
            body: v["body"].as_str()?.to_string(),
            attempt: v["attempt"].as_u64().unwrap_or(0) as u32,
            next_ms: v["next_ms"].as_u64().unwrap_or(0),
            created_ms: v["created_ms"].as_u64().unwrap_or(0),
        })
    }
}

/// Only a question must reach the bot: it is never dropped for rate limits
/// and keeps retrying.
pub fn must_deliver(event: &str) -> bool {
    event == "waiting"
}

/// The wait before try number `attempt + 1`, or None to give up.
pub fn backoff(event: &str, attempt: u32, age_ms: u64) -> Option<Duration> {
    const STEPS: [u64; 6] = [2, 8, 30, 60, 120, 300];
    if must_deliver(event) {
        if age_ms > KEEP_WAITING_MS {
            return None;
        }
        return Some(Duration::from_secs(STEPS[(attempt as usize).min(STEPS.len() - 1)]));
    }
    STEPS[..3].get(attempt as usize).map(|s| Duration::from_secs(*s))
}

fn read_small(path: &Path, max: u64) -> Option<String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() && meta.len() <= max => fs::read_to_string(path).ok(),
        _ => None,
    }
}

/// The queued deliveries (oldest first). A missing or unreadable file is
/// an empty queue; bad lines are skipped.
pub fn load(dir: &Path) -> Vec<Item> {
    read_small(&dir.join(QUEUE), 64 << 20)
        .map(|text| text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|v| Item::from_json(&v)).collect())
        .unwrap_or_default()
}

/// Write the queue (atomically). An empty queue removes the file.
pub fn save(dir: &Path, items: &[Item]) -> Result<(), crate::error::BirdError> {
    if items.is_empty() {
        let _ = fs::remove_file(dir.join(QUEUE));
        return Ok(());
    }
    crate::inbox::ensure_dir_pub(dir)?;
    let mut text = String::new();
    for item in items {
        text.push_str(&item.to_json().to_string());
        text.push('\n');
    }
    crate::inbox::write_atomic_pub(dir, QUEUE, text.as_bytes())
}

/// Delivery health: counters and the last success and failure.
pub fn load_health(dir: &Path) -> Value {
    read_small(&dir.join(HEALTH), 64 << 10)
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn save_health(dir: &Path, health: &Value) {
    if crate::inbox::ensure_dir_pub(dir).is_ok() {
        let _ = crate::inbox::write_atomic_pub(dir, HEALTH, health.to_string().as_bytes());
    }
}

/// Count one outcome into `health`: `sent`, `retry`, or `dropped`.
pub fn note(health: &mut Value, outcome: &str, event: &str, detail: &str, now_ms: u64) {
    if !health.is_object() {
        *health = json!({});
    }
    let n = health[outcome].as_u64().unwrap_or(0) + 1;
    health[outcome] = json!(n);
    match outcome {
        "sent" => {
            health["last_ok_ms"] = json!(now_ms);
            health["last_status"] = json!(detail);
        }
        _ => {
            health["last_error_ms"] = json!(now_ms);
            health["last_error"] = json!(format!("{event}: {detail}"));
        }
    }
}

/// `delivery` in `bird notify status`: the queue and the health counters.
/// `ok` is false while something waits to be retried or the last attempt
/// failed after the last success.
pub fn status(dir: &Path, now_ms: u64) -> Value {
    let items = load(dir);
    let health = load_health(dir);
    let oldest = items.iter().map(|i| i.created_ms).min();
    let waiting = items.iter().filter(|i| must_deliver(&i.event)).count();
    let failing = health["last_error_ms"].as_u64().unwrap_or(0) > health["last_ok_ms"].as_u64().unwrap_or(0);
    json!({
        "ok": items.is_empty() && !failing,
        "queued": items.len(),
        "queued_waiting": waiting,
        "oldest_age_s": oldest.map(|o| now_ms.saturating_sub(o) / 1000),
        "sent": health["sent"].as_u64().unwrap_or(0),
        "retried": health["retry"].as_u64().unwrap_or(0),
        "dropped": health["dropped"].as_u64().unwrap_or(0),
        "last_ok_ms": health["last_ok_ms"],
        "last_status": health["last_status"],
        "last_error_ms": health["last_error_ms"],
        "last_error": health["last_error"],
    })
}

/// A new event id: unique across restarts (time plus a counter).
pub fn new_eid(now_ms: u64, counter: &mut u64) -> String {
    *counter += 1;
    format!("{now_ms:x}-{counter}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> std::path::PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("bird-outbox-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_queue_survives_a_reload_and_empties_cleanly() {
        let dir = scratch();
        assert!(load(&dir).is_empty());
        let item = Item {
            eid: "a-1".into(),
            event: "waiting".into(),
            name: "x".into(),
            route: "default".into(),
            body: "{\"event\":\"waiting\"}".into(),
            attempt: 2,
            next_ms: 5,
            created_ms: 1,
        };
        save(&dir, std::slice::from_ref(&item)).unwrap();
        assert_eq!(load(&dir), vec![item]);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(dir.join(QUEUE)).unwrap().permissions().mode() & 0o777, 0o600);
        save(&dir, &[]).unwrap();
        assert!(!dir.join(QUEUE).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn questions_keep_retrying_and_others_give_up() {
        assert_eq!(backoff("done", 0, 0), Some(Duration::from_secs(2)));
        assert_eq!(backoff("done", 3, 0), None);
        assert_eq!(backoff("notify", 3, 0), None);
        assert_eq!(backoff("waiting", 3, 0), Some(Duration::from_secs(60)));
        assert_eq!(backoff("waiting", 40, 1000), Some(Duration::from_secs(300)));
        assert_eq!(backoff("waiting", 40, KEEP_WAITING_MS + 1), None);
        assert!(must_deliver("waiting") && !must_deliver("done") && !must_deliver("exited"));
    }

    #[test]
    fn health_counts_and_reports_failing() {
        let dir = scratch();
        let mut h = load_health(&dir);
        note(&mut h, "sent", "done", "200", 10);
        note(&mut h, "retry", "waiting", "http 503", 20);
        save_health(&dir, &h);
        let st = status(&dir, 30);
        assert_eq!(st["sent"], 1);
        assert_eq!(st["retried"], 1);
        assert_eq!(st["ok"], false, "the last attempt failed: {st}");
        assert_eq!(st["last_error"], "waiting: http 503");
        let mut c = 0;
        assert_ne!(new_eid(5, &mut c), new_eid(5, &mut c));
        let _ = fs::remove_dir_all(&dir);
    }
}
