//! Milestone 2: hook activity, seen, spool, and remembered panes.
//!
//! Every command uses an isolated runtime, config, and data directory.

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static GUARD_SEQ: AtomicU64 = AtomicU64::new(0);
const CANARY: &str = "CANARYHOOKPROMPT";

struct Guard {
    herd: PathBuf,
    dir: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
}

impl Guard {
    fn new() -> Self {
        let guard = Self::bare();
        must(guard.command().args(["enable"]).output().unwrap());
        guard
    }

    fn bare() -> Self {
        let n = GUARD_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("herd-m2-{nanos}-{n}"));
        let dir = base.join("rt");
        let config_home = base.join("cfg");
        let data_home = base.join("data");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&config_home).unwrap();
        fs::create_dir_all(&data_home).unwrap();
        Self {
            herd: PathBuf::from(env!("CARGO_BIN_EXE_herd")),
            dir,
            config_home,
            data_home,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.herd);
        cmd.env("HERD_RUNTIME_DIR", &self.dir);
        cmd.env("XDG_CONFIG_HOME", &self.config_home);
        cmd.env("XDG_DATA_HOME", &self.data_home);
        cmd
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

fn helper() -> &'static str {
    env!("CARGO_BIN_EXE_herd_m2_helper")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn success(output: &Output) -> bool {
    output.status.success()
}

fn explain(output: &Output) -> String {
    format!(
        "status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr)
    )
}

fn must(output: Output) -> Output {
    assert!(success(&output), "{}", explain(&output));
    output
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!("json: {err}\n{}", explain(output));
    })
}

fn pid_alive(pid: u64) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn read_text(guard: &Guard, name: &str) -> String {
    let output = must(guard.command().args(["read", name]).output().unwrap());
    text(&output.stdout)
}

fn wait_screen(guard: &Guard, name: &str, needle: &str) -> String {
    let start = Instant::now();
    let mut last = String::new();
    while start.elapsed() < Duration::from_secs(5) {
        last = read_text(guard, name);
        if last.contains(needle) {
            return last;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("read of {name} never contained {needle:?}\n{last}");
}

fn wait_hooked(guard: &Guard, name: &str, count: usize) -> String {
    let start = Instant::now();
    let mut last = String::new();
    while start.elapsed() < Duration::from_secs(5) {
        last = read_text(guard, name);
        if last.matches("HERD_M2_HOOKED").count() >= count {
            return last;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("hook count {count} not reached\n{last}");
}

fn pane(guard: &Guard, name: &str) -> Value {
    let listed = must(guard.command().args(["list", "--json"]).output().unwrap());
    json_stdout(&listed)
        .as_array()
        .and_then(|items| items.iter().find(|item| item["name"] == name).cloned())
        .unwrap_or_else(|| panic!("pane {name} missing\n{}", text(&listed.stdout)))
}

fn hook_stdin(guard: &Guard, args: &[&str], payload: &str) -> Output {
    let mut child = guard
        .command()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn send_hook(guard: &Guard, name: &str, body: &str, hooked: usize) {
    must(
        guard
            .command()
            .args(["send", name, "--", &format!("{body}\n")])
            .output()
            .unwrap(),
    );
    wait_hooked(guard, name, hooked);
}

fn wait_until(guard: &Guard, name: &str, until: &str) -> Value {
    let output = must(
        guard
            .command()
            .args(["wait", "--json", name, "--until", until, "--timeout", "10000"])
            .output()
            .unwrap(),
    );
    json_stdout(&output)
}

fn user_marks() -> Vec<(PathBuf, bool, Option<SystemTime>)> {
    let mut paths = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        for rel in [
            ".config/herd",
            ".config/herd/config.json",
            ".local/share/herd",
            ".local/share/herd/state.json",
        ] {
            paths.push(home.join(rel));
        }
    }
    paths
        .into_iter()
        .map(|path| {
            let meta = fs::symlink_metadata(&path).ok();
            let mtime = meta.as_ref().and_then(|meta| meta.modified().ok());
            (path, meta.is_some(), mtime)
        })
        .collect()
}

fn assert_user_untouched(before: &[(PathBuf, bool, Option<SystemTime>)]) {
    for (path, existed, mtime) in before {
        let meta = fs::symlink_metadata(path).ok();
        assert_eq!(meta.is_some(), *existed, "{}", path.display());
        let now = meta.as_ref().and_then(|meta| meta.modified().ok());
        assert_eq!(&now, mtime, "{}", path.display());
    }
}

#[test]
fn hooks_drive_done_seen_and_a_restart_drops_the_process() {
    let marks = user_marks();
    let guard = Guard::new();
    let herd = guard.herd.to_string_lossy().into_owned();
    must(
        guard
            .command()
            .args(["run", "agent", "--", helper(), &herd, "claude"])
            .output()
            .unwrap(),
    );
    wait_screen(&guard, "agent", "HERD_M2_READY");
    let before = pane(&guard, "agent");
    assert_eq!(before["lifecycle"], "running");
    assert_eq!(before["activity"], "unknown");
    assert_eq!(before["source"], "unknown");
    assert_eq!(before["confidence"], "unknown");
    let pid = before["pid"].as_u64().unwrap();
    assert!(pid_alive(pid));

    let forged = format!(
        r#"{{"hook_event_name":"UserPromptSubmit","session_id":"forged","prompt":"{CANARY}","pid":{pid}}}"#
    );
    let ignored = hook_stdin(&guard, &["hook", "claude"], &forged);
    assert!(success(&ignored), "{}", explain(&ignored));
    assert!(ignored.stdout.is_empty(), "{}", explain(&ignored));
    assert!(ignored.stderr.is_empty(), "{}", explain(&ignored));
    let still = pane(&guard, "agent");
    assert_eq!(still["activity"], "unknown");
    assert_eq!(still["pid"], pid);

    send_hook(
        &guard,
        "agent",
        &format!(
            r#"{{"hook_event_name":"UserPromptSubmit","session_id":"sess-m2","cwd":"/tmp","prompt":"{CANARY}","tool_input":{{"x":"{CANARY}"}}}}"#
        ),
        1,
    );
    let working = wait_until(&guard, "agent", "working");
    assert_eq!(working["activity"], "working");
    assert_eq!(working["source"], "hook");
    assert_eq!(working["confidence"], "high");
    assert_eq!(working["session_id"], "sess-m2");
    assert_eq!(pane(&guard, "agent")["cwd"], "/tmp");

    send_hook(
        &guard,
        "agent",
        r#"{"hook_event_name":"PermissionRequest","session_id":"sess-m2","notification_type":"permission_prompt"}"#,
        2,
    );
    let blocked = wait_until(&guard, "agent", "blocked");
    assert_eq!(blocked["activity"], "blocked");
    assert_eq!(blocked["source"], "hook");

    send_hook(
        &guard,
        "agent",
        r#"{"hook_event_name":"Stop","session_id":"sess-m2","prompt":"CANARYHOOKPROMPT"}"#,
        3,
    );
    let done = pane(&guard, "agent");
    assert_eq!(done["activity"], "done");
    assert_eq!(done["source"], "hook");
    assert_eq!(done["confidence"], "high");
    assert_eq!(done["lifecycle"], "running");
    assert!(done["completion_id"].as_u64().unwrap() >= 1);
    assert_eq!(pane(&guard, "agent")["activity"], "done", "list acknowledged done");
    let waited = wait_until(&guard, "agent", "done");
    assert_eq!(waited["activity"], "done");

    let seen = must(guard.command().args(["seen", "agent"]).output().unwrap());
    assert!(text(&seen.stdout).contains("activity: idle"), "{}", text(&seen.stdout));
    let idle = pane(&guard, "agent");
    assert_eq!(idle["activity"], "idle");
    assert_eq!(idle["source"], "hook");
    assert!(idle["acked_id"].as_u64().unwrap() >= idle["completion_id"].as_u64().unwrap());
    assert_eq!(wait_until(&guard, "agent", "idle")["activity"], "idle");

    must(guard.command().args(["daemon", "stop"]).output().unwrap());
    let start = Instant::now();
    while pid_alive(pid) && start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(!pid_alive(pid), "restart left the old process alive");
    must(guard.command().args(["daemon", "start"]).output().unwrap());
    let restored = pane(&guard, "agent");
    assert_eq!(restored["lifecycle"], "exited");
    assert_eq!(restored["pid"], 0);
    assert_eq!(restored["session_id"], "sess-m2");
    assert_eq!(restored["cwd"], "/tmp");
    assert_ne!(restored["activity"], "done");
    let reread = guard.command().args(["read", "agent"]).output().unwrap();
    assert!(!success(&reread), "screen came back\n{}", explain(&reread));
    assert!(!text(&reread.stdout).contains("HERD_M2_READY"));

    let state_path = guard.data_home.join("herd").join("state.json");
    let state = fs::read_to_string(&state_path).unwrap_or_default();
    assert!(state.contains("agent"), "{state}");
    assert!(!state.contains(CANARY), "{state}");
    assert_eq!(mode_of(&state_path), 0o600);
    assert_eq!(mode_of(state_path.parent().unwrap()), 0o700);
    let log = fs::read_to_string(guard.dir.join("herdd.log")).unwrap_or_default();
    assert!(!log.contains(CANARY), "{log}");
    let spool = guard.dir.join("hooks.spool");
    if spool.exists() {
        let body = fs::read_to_string(&spool).unwrap_or_default();
        assert!(!body.contains(CANARY), "{body}");
    }
    assert_user_untouched(&marks);
}

#[test]
fn hook_spools_when_the_daemon_is_down_and_stays_quiet() {
    let marks = user_marks();
    let guard = Guard::bare();
    let payload = format!(
        r#"{{"hook_event_name":"UserPromptSubmit","prompt":"{CANARY}","tool_input":"{CANARY}"}}"#
    );
    let output = hook_stdin(&guard, &["hook", "claude"], &payload);
    assert!(success(&output), "{}", explain(&output));
    assert!(output.stdout.is_empty(), "{}", explain(&output));
    assert!(output.stderr.is_empty(), "{}", explain(&output));
    assert!(!guard.dir.join("herd.sock").exists());
    let spool = guard.dir.join("hooks.spool");
    let body = fs::read_to_string(&spool).expect("spool missing");
    assert!(body.contains("UserPromptSubmit"), "{body}");
    assert!(!body.contains(CANARY), "{body}");
    assert!(!body.contains("prompt"), "{body}");
    assert_eq!(mode_of(&spool), 0o600);
    let status = must(guard.command().args(["status"]).output().unwrap());
    let status_text = text(&status.stdout);
    assert!(status_text.contains("enabled: false"), "{status_text}");
    assert!(status_text.contains("daemon: stopped"), "{status_text}");
    assert!(!guard.dir.join("herd.sock").exists());
    assert_user_untouched(&marks);
}

#[test]
fn hooks_install_is_opt_in_and_uses_only_the_fixture() {
    let marks = user_marks();
    let guard = Guard::bare();
    let refused = guard
        .command()
        .args(["hooks", "install", "claude"])
        .output()
        .unwrap();
    assert!(!success(&refused), "{}", explain(&refused));
    let dir = guard.dir.parent().unwrap().join("agentcfg");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("settings.json"), "{\"keep\":true}\n").unwrap();
    let printed = must(
        guard
            .command()
            .args(["hooks", "print", "claude"])
            .output()
            .unwrap(),
    );
    let snippet = text(&printed.stdout);
    assert!(snippet.contains("hook claude"), "{snippet}");
    assert!(!snippet.contains("sh -c"), "{snippet}");
    assert_eq!(
        fs::read_to_string(dir.join("settings.json")).unwrap(),
        "{\"keep\":true}\n"
    );
    let codex = must(
        guard
            .command()
            .args(["hooks", "print", "codex"])
            .output()
            .unwrap(),
    );
    assert!(text(&codex.stdout).contains("notify"), "{}", text(&codex.stdout));

    let dir_arg = dir.to_string_lossy().into_owned();
    let first = must(
        guard
            .command()
            .args(["hooks", "install", "claude", "--dir", &dir_arg])
            .output()
            .unwrap(),
    );
    let shown = text(&first.stdout);
    assert!(shown.contains("hook claude"), "{shown}");
    assert!(!shown.contains("sh -c"), "{shown}");
    assert!(dir.join("settings.json.herd-bak").is_file());
    let installed = fs::read_to_string(dir.join("settings.json")).unwrap();
    assert!(installed.contains("hook claude"), "{installed}");
    assert!(installed.contains("\"keep\""), "{installed}");
    let second = must(
        guard
            .command()
            .args(["hooks", "install", "claude", "--dir", &dir_arg])
            .output()
            .unwrap(),
    );
    assert!(text(&second.stdout).contains("unchanged"), "{}", text(&second.stdout));
    let removed = must(
        guard
            .command()
            .args(["hooks", "uninstall", "claude", "--dir", &dir_arg])
            .output()
            .unwrap(),
    );
    assert!(text(&removed.stdout).contains("backup"), "{}", text(&removed.stdout));
    let after = fs::read_to_string(dir.join("settings.json")).unwrap();
    assert!(!after.contains("hook claude"), "{after}");
    assert!(after.contains("\"keep\""), "{after}");
    assert_user_untouched(&marks);
}
