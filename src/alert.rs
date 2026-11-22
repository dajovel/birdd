//! Sounds and notifications when a live pane becomes `done` or `blocked`.
//!
//! Both use tools that ship with macOS and run as argv lists, never through
//! a shell:
//!
//! - sound: `/usr/bin/afplay <system sound>`
//! - notification: `/usr/bin/osascript -e 'display notification "NAME: STATE" with title "Herd"'`
//!
//! `HERD_AFPLAY` and `HERD_OSASCRIPT` replace the binaries (tests point them
//! at a recorder). The notification carries only the pane name and the
//! state: no prompt text, screen text, or hook payload. Playback and display
//! are fire-and-forget; a missing binary or sound file is skipped quietly.

use crate::config::Alerts;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const AFPLAY: &str = "/usr/bin/afplay";
pub const OSASCRIPT: &str = "/usr/bin/osascript";
pub const DONE_SOUND: &str = "/System/Library/Sounds/Glass.aiff";
pub const BLOCKED_SOUND: &str = "/System/Library/Sounds/Sosumi.aiff";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Done,
    Blocked,
}

impl Event {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Blocked => "blocked",
        }
    }

    pub fn sound(self) -> &'static str {
        match self {
            Self::Done => DONE_SOUND,
            Self::Blocked => BLOCKED_SOUND,
        }
    }
}

/// What to run for one event, given the settings. Each entry is a full argv.
pub fn plan(alerts: &Alerts, event: Event, name: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let want_sound = match event {
        Event::Done => alerts.sound_done,
        Event::Blocked => alerts.sound_blocked,
    };
    let want_note = match event {
        Event::Done => alerts.notify_done,
        Event::Blocked => alerts.notify_blocked,
    };
    if want_sound {
        out.push(sound_argv(&tool("HERD_AFPLAY", AFPLAY), event));
    }
    if want_note {
        out.push(notification_argv(&tool("HERD_OSASCRIPT", OSASCRIPT), event, name));
    }
    out
}

pub fn sound_argv(afplay: &Path, event: Event) -> Vec<String> {
    vec![afplay.to_string_lossy().into_owned(), event.sound().to_string()]
}

pub fn notification_argv(osascript: &Path, event: Event, name: &str) -> Vec<String> {
    vec![
        osascript.to_string_lossy().into_owned(),
        "-e".to_string(),
        notification_script(event, name),
    ]
}

/// `display notification "NAME: STATE" with title "Herd"`.
pub fn notification_script(event: Event, name: &str) -> String {
    format!(
        "display notification \"{}: {}\" with title \"Herd\"",
        applescript_text(name),
        event.as_str()
    )
}

/// Make `text` safe inside an AppleScript string literal. Pane names are
/// already limited to `[A-Za-z0-9._-]`; this is a second line of defence.
/// Control characters are dropped, `\` and `"` are escaped, and the result
/// is capped so it cannot grow the script without bound.
pub fn applescript_text(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars().take(64) {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn tool(env_key: &str, default: &str) -> PathBuf {
    std::env::var_os(env_key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

/// Start each argv detached. A missing binary or sound file skips that
/// entry. A thread reaps the child so no zombie is left; the caller never
/// waits. Returns how many were started.
pub fn fire(plans: Vec<Vec<String>>) -> usize {
    let mut started = 0;
    for argv in plans {
        if !runnable(&argv) {
            continue;
        }
        let spawned = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = spawned {
            started += 1;
            let _ = std::thread::Builder::new()
                .name("alert-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
    started
}

fn runnable(argv: &[String]) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(bin) = argv.first() else {
        return false;
    };
    let executable = std::fs::metadata(bin)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    if !executable {
        return false;
    }
    // A sound argv names a file; skip when that file is missing.
    if argv.len() == 2 && argv[1].starts_with('/') && !Path::new(&argv[1]).is_file() {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_on() -> Alerts {
        Alerts {
            sounds: true,
            notifications: true,
            sound_done: true,
            sound_blocked: true,
            notify_done: true,
            notify_blocked: true,
        }
    }

    #[test]
    fn off_by_default_plans_nothing() {
        let off = Alerts::default();
        assert!(plan(&off, Event::Done, "agent").is_empty());
        assert!(plan(&off, Event::Blocked, "agent").is_empty());
    }

    #[test]
    fn sound_and_notification_argv_have_no_shell() {
        let done = sound_argv(Path::new(AFPLAY), Event::Done);
        assert_eq!(done, vec![AFPLAY.to_string(), DONE_SOUND.to_string()]);
        let blocked = sound_argv(Path::new(AFPLAY), Event::Blocked);
        assert_eq!(blocked[1], BLOCKED_SOUND);
        let note = notification_argv(Path::new(OSASCRIPT), Event::Blocked, "agent");
        assert_eq!(
            note,
            vec![
                OSASCRIPT.to_string(),
                "-e".to_string(),
                "display notification \"agent: blocked\" with title \"Herd\"".to_string(),
            ]
        );
        for argv in [done, blocked, note] {
            assert!(!argv.iter().any(|a| a == "sh" || a == "-c" || a.ends_with("/sh")));
        }
    }

    #[test]
    fn per_event_flags_select_entries() {
        let mut alerts = all_on();
        alerts.sound_done = false;
        alerts.notify_blocked = false;
        let done = plan(&alerts, Event::Done, "a");
        assert_eq!(done.len(), 1);
        assert_eq!(done[0][1], "-e");
        let blocked = plan(&alerts, Event::Blocked, "a");
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0][1], BLOCKED_SOUND);
    }

    #[test]
    fn quotes_and_backslashes_cannot_break_the_string() {
        let hostile = "x\" with title \"pwn\" & (do shell script \"id\") & \"\\";
        let script = notification_script(Event::Done, hostile);
        // Walk the script as AppleScript would: exactly two string literals.
        let mut literals = Vec::new();
        let mut current = String::new();
        let mut inside = false;
        let mut chars = script.chars();
        while let Some(ch) = chars.next() {
            match (inside, ch) {
                (false, '"') => inside = true,
                (true, '\\') => {
                    current.push(chars.next().unwrap());
                }
                (true, '"') => {
                    literals.push(std::mem::take(&mut current));
                    inside = false;
                }
                (true, c) => current.push(c),
                (false, _) => {}
            }
        }
        assert!(!inside, "unterminated string: {script}");
        assert_eq!(literals.len(), 2, "{script}");
        assert_eq!(literals[0], format!("{hostile}: done"));
        assert_eq!(literals[1], "Herd");
        assert_eq!(applescript_text("a\nb\u{7}c"), "abc");
        assert!(applescript_text(&"z".repeat(500)).len() <= 64);
    }

    #[test]
    fn missing_binary_or_sound_is_skipped() {
        let missing_bin = vec!["/nonexistent/afplay".to_string(), DONE_SOUND.to_string()];
        assert!(!runnable(&missing_bin));
        let missing_sound = vec!["/bin/echo".to_string(), "/nonexistent/sound.aiff".to_string()];
        assert!(!runnable(&missing_sound));
        assert_eq!(fire(vec![missing_bin, missing_sound]), 0);
    }
}
