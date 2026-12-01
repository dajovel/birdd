//! Daemon log. Callers may pass pane names, pids, states, event names,
//! counts, and errno text. The logger refuses to write newlines, so a
//! payload cannot become a second log record.
//!
//! The log is capped. When the next record would pass the cap, the current
//! file moves to `birdd.log.1` (replacing any older one) and a fresh file
//! starts, so at most two capped files exist.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Size cap for one log file.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

pub struct Logger {
    path: PathBuf,
    cap: u64,
    state: Mutex<State>,
}

struct State {
    file: File,
    size: u64,
}

impl Logger {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        Self::with_cap(path, MAX_LOG_BYTES)
    }

    pub fn with_cap(path: &Path, cap: u64) -> std::io::Result<Self> {
        let file = open_append(path)?;
        let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        let logger = Self {
            path: path.to_path_buf(),
            cap: cap.max(1),
            state: Mutex::new(State { file, size }),
        };
        Ok(logger)
    }

    pub fn event(&self, name: &str, fields: &[(&str, &str)]) {
        let mut line = format!("{} event={}", unix_ms(), scrub(name));
        for (key, value) in fields {
            line.push(' ');
            line.push_str(&scrub(key));
            line.push('=');
            line.push_str(&scrub(value));
        }
        line.push('\n');
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let len = line.len() as u64;
        if state.size.saturating_add(len) > self.cap {
            self.rotate(&mut state);
        }
        if state.size.saturating_add(len) > self.cap {
            // A single record larger than the cap is dropped, not written.
            return;
        }
        if state.file.write_all(line.as_bytes()).is_ok() {
            state.size = state.size.saturating_add(len);
        }
        let _ = state.file.flush();
    }

    fn rotate(&self, state: &mut State) {
        let rotated = rotated_path(&self.path);
        if fs::rename(&self.path, &rotated).is_ok() {
            if let Ok(file) = open_append(&self.path) {
                state.file = file;
                state.size = 0;
                return;
            }
        }
        // Could not rotate: truncate in place rather than grow.
        if state.file.set_len(0).is_ok() {
            state.size = 0;
        }
    }
}

pub fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    name.push(".1");
    path.with_file_name(name)
}

fn open_append(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn scrub(value: &str) -> String {
    let mut out = String::with_capacity(value.len().min(80));
    for ch in value.chars().take(80) {
        if ch.is_control() || ch == ' ' || ch == '=' {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn scrub_breaks_log_injection() {
        assert_eq!(scrub("ok"), "ok");
        assert!(!scrub("a\nb=c").contains('\n'));
        assert!(!scrub("a\nb=c").contains('='));
        assert!(scrub(&"x".repeat(200)).chars().count() <= 80);
    }

    #[test]
    fn log_is_capped_and_rotates_once() {
        let dir = std::env::temp_dir().join(format!(
            "bird-log-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("birdd.log");
        let cap = 512;
        let log = Logger::with_cap(&path, cap).unwrap();
        for n in 0..500 {
            log.event("pane_send", &[("name", "agent"), ("bytes", &n.to_string())]);
        }
        let size = fs::metadata(&path).unwrap().len();
        let older = fs::metadata(rotated_path(&path)).unwrap().len();
        assert!(size <= cap, "{size}");
        assert!(older <= cap, "{older}");
        assert!(size > 0);
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let tail = fs::read_to_string(&path).unwrap();
        assert!(tail.contains("bytes=499"), "{tail}");
        let _ = fs::remove_dir_all(&dir);
    }
}
