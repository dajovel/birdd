//! Sounds and notifications. `afplay` and `osascript` are replaced by a
//! recorder through `BIRD_AFPLAY` / `BIRD_OSASCRIPT`; every command uses an
//! isolated runtime, config, and data directory.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static GUARD_SEQ: AtomicU64 = AtomicU64::new(0);
const CANARY: &str = "CANARYALERTPROMPT";
const GLASS: &str = "/System/Library/Sounds/Glass.aiff";
const SOSUMI: &str = "/System/Library/Sounds/Sosumi.aiff";

struct Guard {
    bird: PathBuf,
    dir: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
    alert_log: PathBuf,
    hooked: usize,
}

impl Guard {
    fn new() -> Self {
        let n = GUARD_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("bird-alerts-{nanos}-{n}"));
        let dir = base.join("rt");
        let config_home = base.join("cfg");
        let data_home = base.join("data");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&config_home).unwrap();
        fs::create_dir_all(&data_home).unwrap();
        let guard = Self {
            bird: PathBuf::from(env!("CARGO_BIN_EXE_bird")),
            dir,
            config_home,
            data_home,
            alert_log: base.join("alerts.jsonl"),
            hooked: 0,
        };
        must(guard.command().args(["enable"]).output().unwrap());
        guard
    }

    fn command(&self) -> Command {
        let recorder = env!("CARGO_BIN_EXE_bird_alert_helper");
        let mut cmd = Command::new(&self.bird);
        cmd.env("BIRD_RUNTIME_DIR", &self.dir);
        cmd.env("XDG_CONFIG_HOME", &self.config_home);
        cmd.env("XDG_DATA_HOME", &self.data_home);
        cmd.env("BIRD_AFPLAY", recorder);
        cmd.env("BIRD_OSASCRIPT", recorder);
        cmd.env("BIRD_ALERT_LOG", &self.alert_log);
        // Run inside a Bird pane, the tests must not reach the live daemon.
        for key in ["BIRD_SOCKET", "BIRD_PANE", "BIRD_INSTANCE_ID"] {
            cmd.env_remove(key);
        }
        cmd
    }

    fn start_agent(&mut self) {
        let bird = self.bird.to_string_lossy().into_owned();
        must(
            self.command()
                .args(["run", "agent", "--", env!("CARGO_BIN_EXE_bird_m2_helper"), &bird, "claude"])
                .output()
                .unwrap(),
        );
        wait_history(self, "BIRD_M2_READY", 1);
    }

    /// Send one hook payload through the pane so ancestry attributes it.
    fn hook(&mut self, event: &str, extra: &str) {
        let body = format!(
            r#"{{"hook_event_name":"{event}","session_id":"sess","prompt":"{CANARY}"{extra}}}"#
        );
        must(
            self.command()
                .args(["send", "agent", "--", &format!("{body}\n")])
                .output()
                .unwrap(),
        );
        self.hooked += 1;
        wait_history(self, "BIRD_M2_HOOKED", self.hooked);
    }

    fn config(&self, args: &[&str]) -> Output {
        let mut all = vec!["config"];
        all.extend_from_slice(args);
        must(self.command().args(&all).output().unwrap())
    }

    fn records(&self) -> Vec<Vec<String>> {
        let text = fs::read_to_string(&self.alert_log).unwrap_or_default();
        text.lines()
            .map(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                value["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect()
            })
            .collect()
    }

    fn wait_records(&self, count: usize) -> Vec<Vec<String>> {
        let start = Instant::now();
        loop {
            let got = self.records();
            if got.len() >= count {
                // Give a stray extra alert time to show up before asserting.
                std::thread::sleep(Duration::from_millis(300));
                return self.records();
            }
            assert!(start.elapsed() < Duration::from_secs(5), "only {got:?}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn activity(&self) -> String {
        let out = must(self.command().args(["get", "--json", "agent"]).output().unwrap());
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        value["activity"].as_str().unwrap().to_string()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self
            .command()
            .args(["daemon", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(base) = self.dir.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }
}

fn must(output: Output) -> Output {
    assert!(
        output.status.success(),
        "status {:?}\n{}\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn wait_history(guard: &Guard, needle: &str, count: usize) {
    let start = Instant::now();
    loop {
        let out = must(guard.command().args(["read", "agent", "--history"]).output().unwrap());
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if text.matches(needle).count() >= count {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "{needle} x{count}\n{text}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn settle() {
    std::thread::sleep(Duration::from_millis(500));
}

#[test]
fn alerts_are_off_by_default_and_never_fire_for_working_or_idle() {
    let mut guard = Guard::new();
    let shown = String::from_utf8_lossy(&guard.config(&[]).stdout).into_owned();
    assert!(shown.contains("sounds: off"), "{shown}");
    assert!(shown.contains("notifications: off"), "{shown}");
    guard.start_agent();
    guard.hook("UserPromptSubmit", "");
    guard.hook("Stop", "");
    assert_eq!(guard.activity(), "done");
    guard.hook("UserPromptSubmit", "");
    guard.hook("PermissionRequest", "");
    assert_eq!(guard.activity(), "blocked");
    settle();
    assert!(guard.records().is_empty(), "{:?}", guard.records());

    // Even with both on, working, idle, and unknown never alert.
    guard.config(&["sounds", "on"]);
    guard.config(&["notifications", "on"]);
    guard.hook("PostToolUse", r#","tool_name":"Bash""#);
    assert_eq!(guard.activity(), "working");
    guard.hook("StopFailure", "");
    assert_eq!(guard.activity(), "idle");
    guard.hook("SessionStart", "");
    assert_eq!(guard.activity(), "idle");
    settle();
    assert!(guard.records().is_empty(), "{:?}", guard.records());
    let log = fs::read_to_string(guard.dir.join("birdd.log")).unwrap_or_default();
    assert!(!log.contains(CANARY), "{log}");
}

#[test]
fn sounds_play_the_system_sound_for_done_and_blocked() {
    let mut guard = Guard::new();
    guard.config(&["sounds", "on"]);
    guard.start_agent();
    guard.hook("UserPromptSubmit", "");
    guard.hook("Stop", "");
    let first = guard.wait_records(1);
    assert_eq!(first, vec![vec![GLASS.to_string()]]);
    guard.hook("UserPromptSubmit", "");
    guard.hook("PermissionRequest", "");
    let both = guard.wait_records(2);
    assert_eq!(both, vec![vec![GLASS.to_string()], vec![SOSUMI.to_string()]]);
    assert!(!both.iter().flatten().any(|a| a == "-e" || a == "-c"));
    let log = fs::read_to_string(guard.dir.join("birdd.log")).unwrap_or_default();
    assert!(log.contains("event=alert name=agent state=done"), "{log}");
    assert!(!log.contains(CANARY), "{log}");
}

#[test]
fn notifications_show_only_the_name_and_state() {
    let mut guard = Guard::new();
    guard.config(&["notifications", "on"]);
    guard.start_agent();
    guard.hook("UserPromptSubmit", "");
    guard.hook("PermissionRequest", "");
    guard.hook("UserPromptSubmit", "");
    guard.hook("Stop", "");
    let got = guard.wait_records(2);
    let expect = |state: &str| {
        vec![
            "-e".to_string(),
            format!("display notification \"agent: {state}\" with title \"Bird\""),
        ]
    };
    assert_eq!(got, vec![expect("blocked"), expect("done")]);
    assert!(!got.iter().flatten().any(|a| a.contains(CANARY) || a.contains("sess")));
    let log = fs::read_to_string(guard.dir.join("birdd.log")).unwrap_or_default();
    assert!(!log.contains("display notification"), "{log}");
}

#[test]
fn a_per_event_false_suppresses_only_that_event() {
    let mut guard = Guard::new();
    let file = guard.config_home.join("bird").join("config.json");
    fs::write(
        &file,
        r#"{"enabled":true,"sounds":true,"sound_events":{"done":false},"notifications":true,"notification_events":{"blocked":false}}"#,
    )
    .unwrap();
    guard.start_agent();
    guard.hook("UserPromptSubmit", "");
    guard.hook("Stop", "");
    guard.hook("UserPromptSubmit", "");
    guard.hook("PermissionRequest", "");
    let got = guard.wait_records(2);
    assert_eq!(
        got,
        vec![
            vec![
                "-e".to_string(),
                "display notification \"agent: done\" with title \"Bird\"".to_string()
            ],
            vec![SOSUMI.to_string()],
        ]
    );
}

#[test]
fn enable_and_disable_keep_the_alert_flags() {
    let guard = Guard::new();
    guard.config(&["sounds", "on"]);
    guard.config(&["notifications", "on"]);
    must(guard.command().args(["disable"]).output().unwrap());
    must(guard.command().args(["enable"]).output().unwrap());
    let out = guard.config(&["--json"]);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["enabled"], true);
    assert_eq!(value["sounds"], true);
    assert_eq!(value["notifications"], true);
    assert_eq!(value["sound_events"]["done"], true);
    guard.config(&["sounds", "off"]);
    let out = guard.config(&["--json"]);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["sounds"], false);
    assert_eq!(value["notifications"], true);
    let bad = guard.command().args(["config", "volume", "on"]).output().unwrap();
    assert!(!bad.status.success());
}
