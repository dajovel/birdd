//! Hook spool used when `herdd` is not listening.
//!
//! Lines are allowlisted JSON only. The file is mode 0600 and capped.

use crate::hooks::{self, Report};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const SPOOL_NAME: &str = "hooks.spool";
const MAX_BYTES: usize = 64 * 1024;

pub fn path_for(runtime: &Path) -> PathBuf {
    runtime.join(SPOOL_NAME)
}

pub fn append(runtime: &Path, report: &Report, ancestors: &[i32]) -> bool {
    let Ok(()) = crate::runtime::ensure_runtime_dir(runtime) else {
        return false;
    };
    let line = encode(report, ancestors);
    let path = path_for(runtime);
    let mut existing = fs::read(&path).unwrap_or_default();
    existing.extend_from_slice(&line);
    if existing.len() > MAX_BYTES {
        let text = String::from_utf8_lossy(&existing);
        let mut kept: Vec<&str> = text.lines().collect();
        while kept.iter().map(|line| line.len() + 1).sum::<usize>() > MAX_BYTES && kept.len() > 1 {
            kept.remove(0);
        }
        existing = kept.join("\n").into_bytes();
        if !existing.ends_with(b"\n") {
            existing.push(b'\n');
        }
    }
    write_private(&path, &existing)
}

pub fn take(runtime: &Path) -> Vec<Spooled> {
    let path = path_for(runtime);
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    let _ = fs::remove_file(&path);
    let mut out = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Some(item) = decode(line) {
            out.push(item);
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct Spooled {
    pub report: Report,
    pub ancestors: Vec<i32>,
}

fn encode(report: &Report, ancestors: &[i32]) -> Vec<u8> {
    let body = serde_json::json!({
        "kind": report.kind,
        "event": report.event,
        "session_id": report.session_id,
        "cwd": report.cwd,
        "notification_type": report.notification_type,
        "tool_name": report.tool_name,
        "ancestors": ancestors,
    });
    let mut bytes = serde_json::to_vec(&body).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

fn decode(line: &[u8]) -> Option<Spooled> {
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    let kind = value.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let mut raw = serde_json::json!({
        "hook_event_name": value.get("event").and_then(|v| v.as_str()).unwrap_or(""),
        "session_id": value.get("session_id").and_then(|v| v.as_str()).unwrap_or(""),
        "cwd": value.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
        "notification_type": value.get("notification_type").and_then(|v| v.as_str()).unwrap_or(""),
        "tool_name": value.get("tool_name").and_then(|v| v.as_str()).unwrap_or(""),
    });
    if kind == "codex" && raw["hook_event_name"] == "" {
        raw["type"] = value.get("event").cloned().unwrap_or(serde_json::Value::Null);
    }
    let bytes = serde_json::to_vec(&raw).ok()?;
    let report = hooks::parse_allowlisted(kind, &bytes)?;
    let ancestors = value
        .get("ancestors")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_i64())
                .filter(|n| *n > 0 && *n <= i32::MAX as i64)
                .map(|n| n as i32)
                .collect()
        })
        .unwrap_or_default();
    Some(Spooled { report, ancestors })
}

fn write_private(path: &Path, bytes: &[u8]) -> bool {
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("spool"),
        std::process::id()
    ));
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp);
    let Ok(mut file) = file else {
        return false;
    };
    if file.write_all(bytes).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return false;
    }
    drop(file);
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks;

    #[test]
    fn spool_drops_prompt_text_and_round_trips() {
        let dir = std::env::temp_dir().join(format!(
            "herd-spool-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let raw = br#"{"hook_event_name":"Stop","session_id":"s","prompt":"CANARYHOOKPROMPT"}"#;
        let report = hooks::parse_allowlisted("claude", raw).unwrap();
        assert!(append(&dir, &report, &[11, 22]));
        let text = fs::read_to_string(path_for(&dir)).unwrap();
        assert!(!text.contains("CANARYHOOKPROMPT"));
        assert!(!text.contains("prompt"));
        let taken = take(&dir);
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].report.event, "Stop");
        assert_eq!(taken[0].ancestors, vec![11, 22]);
        assert!(take(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
