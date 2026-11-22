//! Daemon log. Callers may pass pane names, pids, states, event names,
//! counts, and errno text. The logger refuses to write newlines, so a
//! payload cannot become a second log record.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use std::os::unix::fs::OpenOptionsExt;

pub struct Logger {
    file: Mutex<File>,
}

impl Logger {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        Ok(Self {
            file: Mutex::new(file),
        })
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
        if let Ok(mut file) = self.file.lock() {
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
    }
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

    #[test]
    fn scrub_breaks_log_injection() {
        assert_eq!(scrub("ok"), "ok");
        assert!(!scrub("a\nb=c").contains('\n'));
        assert!(!scrub("a\nb=c").contains('='));
        assert!(scrub(&"x".repeat(200)).chars().count() <= 80);
    }
}
