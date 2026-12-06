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
    bird: PathBuf,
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
        let base = std::env::temp_dir().join(format!("bird-m2-{nanos}-{n}"));
        let dir = base.join("rt");
        let config_home = base.join("cfg");
        let data_home = base.join("data");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&config_home).unwrap();
        fs::create_dir_all(&data_home).unwrap();
        Self {
            bird: PathBuf::from(env!("CARGO_BIN_EXE_bird")),
            dir,
            config_home,
            data_home,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bird);
        cmd.env("BIRD_RUNTIME_DIR", &self.dir);
        cmd.env("XDG_CONFIG_HOME", &self.config_home);
        cmd.env("XDG_DATA_HOME", &self.data_home);
        // Run inside a Bird pane, the tests must not reach the live daemon.
        for key in ["BIRD_SOCKET", "BIRD_PANE", "BIRD_INSTANCE_ID"] {
            cmd.env_remove(key);
        }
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
    env!("CARGO_BIN_EXE_bird_m2_helper")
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
        if last.matches("BIRD_M2_HOOKED").count() >= count {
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
            .args(["wait", "--json", name, "--until", until, "--timeout", "10000ms"])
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
            ".config/bird",
            ".config/bird/config.json",
            ".local/share/bird",
            ".local/share/bird/state.json",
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

/// A test run inside a Bird pane inherits the live daemon's socket, pane
/// id, and instance id; every command here goes without them, so a `bird
/// hook` reaches only the test's own daemon (BIRD_RUNTIME_DIR).
#[test]
fn guard_commands_never_reach_the_live_daemon() {
    let guard = Guard::bare();
    let removed: Vec<String> = guard
        .command()
        .get_envs()
        .filter(|(_, value)| value.is_none())
        .map(|(key, _)| key.to_string_lossy().into_owned())
        .collect();
    for key in ["BIRD_SOCKET", "BIRD_PANE", "BIRD_INSTANCE_ID"] {
        assert!(removed.iter().any(|k| k == key), "{key} is passed on: {removed:?}");
    }
}

/// Grok's camelCase payloads and Codex's Interrupt, end to end: `bird
/// hook` runs in the pane and forwards the normalized event, which the
/// daemon parses again. Grok's prompt works and its permission prompt
/// waits; a subagent's Stop and the observe-only Stop at session end change
/// nothing; StopCancelled ends the turn. Codex's Interrupt ends the turn.
#[test]
fn grok_and_codex_hook_payloads_drive_the_state() {
    let guard = Guard::new();
    let bird = guard.bird.to_string_lossy().into_owned();
    for (name, kind) in [("grokker", "grok"), ("codexer", "codex")] {
        must(guard.command().args(["run", name, "--", helper(), &bird, kind]).output().unwrap());
        wait_screen(&guard, name, "BIRD_M2_READY");
    }

    let prompt = format!(r#"{{"hookEventName":"user_prompt_submit","sessionId":"grok-m2","cwd":"/tmp","prompt":"{CANARY}"}}"#);
    send_hook(&guard, "grokker", &prompt, 1);
    let working = wait_until(&guard, "grokker", "working");
    assert_eq!((working["source"].as_str(), working["session_id"].as_str()), (Some("hook"), Some("grok-m2")), "{working}");
    send_hook(&guard, "grokker", r#"{"hookEventName":"notification","sessionId":"grok-m2","notificationType":"permission_prompt"}"#, 2);
    assert_eq!(wait_until(&guard, "grokker", "blocked")["activity"], "blocked");
    send_hook(&guard, "grokker", r#"{"hookEventName":"stop","sessionId":"grok-m2","reason":"end_turn","subagentType":"explore"}"#, 3);
    send_hook(&guard, "grokker", r#"{"hook_event_name":"Stop","hookEventName":"stop","sessionId":"grok-m2","reason":"channel_closed"}"#, 4);
    assert_eq!(pane(&guard, "grokker")["activity"], "blocked", "a subagent's Stop and the session-end Stop change nothing");
    send_hook(&guard, "grokker", r#"{"hookEventName":"stop_cancelled","sessionId":"grok-m2","reason":"permission_rejected"}"#, 5);
    let ended = pane(&guard, "grokker");
    assert_eq!((ended["activity"].as_str(), ended["source"].as_str()), (Some("done"), Some("hook")), "{ended}");

    send_hook(&guard, "codexer", r#"{"hook_event_name":"UserPromptSubmit","session_id":"thr-m2","turn_id":"t1","prompt":"x"}"#, 1);
    assert_eq!(wait_until(&guard, "codexer", "working")["source"], "hook");
    send_hook(&guard, "codexer", r#"{"hook_event_name":"Interrupt","session_id":"thr-m2","turn_id":"t1"}"#, 2);
    let interrupted = pane(&guard, "codexer");
    assert_eq!((interrupted["activity"].as_str(), interrupted["source"].as_str()), (Some("done"), Some("hook")), "{interrupted}");

    let log = fs::read_to_string(guard.dir.join("birdd.log")).unwrap_or_default();
    assert!(!log.contains(CANARY), "{log}");
}

#[test]
fn hooks_drive_done_seen_and_a_restart_drops_the_process() {
    let marks = user_marks();
    let guard = Guard::new();
    let bird = guard.bird.to_string_lossy().into_owned();
    must(
        guard
            .command()
            .args(["run", "agent", "--", helper(), &bird, "claude"])
            .output()
            .unwrap(),
    );
    wait_screen(&guard, "agent", "BIRD_M2_READY");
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
    assert!(!text(&reread.stdout).contains("BIRD_M2_READY"));

    let state_path = guard.data_home.join("bird").join("state.json");
    let state = fs::read_to_string(&state_path).unwrap_or_default();
    assert!(state.contains("agent"), "{state}");
    assert!(!state.contains(CANARY), "{state}");
    assert_eq!(mode_of(&state_path), 0o600);
    assert_eq!(mode_of(state_path.parent().unwrap()), 0o700);
    let log = fs::read_to_string(guard.dir.join("birdd.log")).unwrap_or_default();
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
    assert!(!guard.dir.join("bird.sock").exists());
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
    assert!(!guard.dir.join("bird.sock").exists());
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
    assert!(dir.join("settings.json.bird-bak").is_file());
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

fn read_history(guard: &Guard, name: &str) -> String {
    let output = must(
        guard
            .command()
            .args(["read", name, "--history"])
            .output()
            .unwrap(),
    );
    text(&output.stdout)
}

fn send_hook_hist(guard: &Guard, name: &str, body: &str, hooked: usize) {
    must(
        guard
            .command()
            .args(["send", name, "--", &format!("{body}\n")])
            .output()
            .unwrap(),
    );
    let start = Instant::now();
    loop {
        let all = read_history(guard, name);
        if all.matches("BIRD_M2_HOOKED").count() >= hooked {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "hook {hooked} not seen\n{all}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn seen_id_idle_matches_done_session_end_and_a_fresh_run_starts_clean() {
    let marks = user_marks();
    let guard = Guard::new();
    let bird = guard.bird.to_string_lossy().into_owned();
    must(
        guard
            .command()
            .args(["run", "agent", "--", helper(), &bird, "claude"])
            .output()
            .unwrap(),
    );
    wait_screen(&guard, "agent", "BIRD_M2_READY");
    let first_pid = pane(&guard, "agent")["pid"].as_u64().unwrap();

    // Turn 1 completes.
    send_hook_hist(&guard, "agent", r#"{"hook_event_name":"UserPromptSubmit","session_id":"sess-a"}"#, 1);
    send_hook_hist(&guard, "agent", r#"{"hook_event_name":"Stop","session_id":"sess-a"}"#, 2);
    let done = pane(&guard, "agent");
    assert_eq!(done["activity"], "done");
    let observed = done["completion_id"].as_u64().unwrap();

    // `--until idle` is satisfied by `done`, without acknowledging it.
    let idle = wait_until(&guard, "agent", "idle");
    assert_eq!(idle["activity"], "done");
    assert_eq!(wait_until(&guard, "agent", "done")["activity"], "done");

    // Turn 2 completes after the caller observed turn 1, through prompt --wait --until idle.
    send_hook_hist(&guard, "agent", r#"{"hook_event_name":"UserPromptSubmit","session_id":"sess-a"}"#, 3);
    assert_eq!(pane(&guard, "agent")["activity"], "working");
    let prompted = must(
        guard
            .command()
            .args([
                "prompt", "--json", "agent", "--wait", "--until", "idle", "--timeout", "10000ms", "--",
                r#"{"hook_event_name":"Stop","session_id":"sess-a"}"#,
            ])
            .output()
            .unwrap(),
    );
    let prompted = json_stdout(&prompted);
    assert_eq!(prompted["activity"], "done", "{prompted}");
    let newer = prompted["completion_id"].as_u64().unwrap();
    assert!(newer > observed);

    // A late seen of the id the caller saw does not clear the newer completion.
    let late = must(
        guard
            .command()
            .args(["seen", "--json", "agent", "--id", &observed.to_string()])
            .output()
            .unwrap(),
    );
    assert_eq!(json_stdout(&late)["activity"], "done");
    assert_eq!(pane(&guard, "agent")["activity"], "done");
    let current = must(
        guard
            .command()
            .args(["seen", "agent", "--id", &newer.to_string()])
            .output()
            .unwrap(),
    );
    assert!(text(&current.stdout).contains("activity: idle"), "{}", text(&current.stdout));
    assert!(text(&current.stdout).contains(&format!("completion_id: {newer}")));

    // SessionEnd (as on /clear) leaves the process lifecycle alone.
    send_hook_hist(&guard, "agent", r#"{"hook_event_name":"SessionEnd","session_id":"sess-a"}"#, 5);
    let ended = pane(&guard, "agent");
    assert_eq!(ended["lifecycle"], "running", "{ended}");
    assert_eq!(ended["session_ended"], true, "{ended}");
    let timed = guard
        .command()
        .args(["wait", "--json", "agent", "--until", "exited", "--timeout", "300ms"])
        .output()
        .unwrap();
    assert!(!success(&timed));
    assert_eq!(json_stdout(&timed)["error"]["code"], "timeout");
    assert_eq!(wait_until(&guard, "agent", "running")["lifecycle"], "running");
    send_hook_hist(&guard, "agent", r#"{"hook_event_name":"SessionStart","session_id":"sess-b","cwd":"/tmp"}"#, 6);
    let restarted = pane(&guard, "agent");
    assert_eq!(restarted["lifecycle"], "running");
    assert_eq!(restarted["session_ended"], false);
    assert_eq!(restarted["session_id"], "sess-b");
    assert!(pid_alive(first_pid));

    // Leave a fresh unacknowledged completion behind, then stop.
    send_hook_hist(&guard, "agent", r#"{"hook_event_name":"UserPromptSubmit","session_id":"sess-b"}"#, 7);
    send_hook_hist(&guard, "agent", r#"{"hook_event_name":"Stop","session_id":"sess-b"}"#, 8);
    assert_eq!(pane(&guard, "agent")["activity"], "done");
    must(guard.command().args(["stop", "agent"]).output().unwrap());
    assert!(!pid_alive(first_pid));

    // A new process under the same name starts clean.
    must(
        guard
            .command()
            .args(["run", "agent", "--", helper(), &bird, "claude"])
            .output()
            .unwrap(),
    );
    wait_screen(&guard, "agent", "BIRD_M2_READY");
    let fresh = pane(&guard, "agent");
    assert_ne!(fresh["pid"].as_u64().unwrap(), first_pid);
    assert_eq!(fresh["activity"], "unknown", "{fresh}");
    assert_eq!(fresh["session_id"], "", "{fresh}");
    assert_eq!(fresh["completion_id"], 0, "{fresh}");
    // A hook from outside the pane naming the old session does not attach.
    let outside = hook_stdin(
        &guard,
        &["hook", "claude"],
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"sess-b"}"#,
    );
    assert!(success(&outside));
    assert_eq!(pane(&guard, "agent")["activity"], "unknown");
    must(guard.command().args(["stop", "agent"]).output().unwrap());
    assert_user_untouched(&marks);
}

#[test]
fn hook_spool_ignores_a_crafted_socket_parent() {
    let marks = user_marks();
    let guard = Guard::bare();
    let crafted = guard.dir.parent().unwrap().join("crafted");
    fs::create_dir(&crafted).unwrap();
    fs::set_permissions(&crafted, fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = guard
        .command()
        .env("BIRD_SOCKET", crafted.join("bird.sock"))
        .args(["hook", "claude"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"hook_event_name":"Stop","session_id":"s"}"#)
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(success(&output), "{}", explain(&output));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_eq!(mode_of(&crafted), 0o755, "crafted socket parent was chmod'd");
    assert!(fs::read_dir(&crafted).unwrap().next().is_none(), "wrote into the crafted dir");
    let spool = fs::read_to_string(guard.dir.join("hooks.spool")).expect("spool missing");
    assert!(spool.contains("Stop"), "{spool}");
    assert_user_untouched(&marks);
}

#[test]
fn a_remembered_name_follows_rename_across_restarts() {
    let marks = user_marks();
    let guard = Guard::new();
    let bird = guard.bird.to_string_lossy().into_owned();
    must(
        guard
            .command()
            .args(["run", "--name", "agent", "--", helper(), &bird, "claude"])
            .output()
            .unwrap(),
    );
    wait_screen(&guard, "agent", "BIRD_M2_READY");
    send_hook_hist(&guard, "agent", r#"{"hook_event_name":"SessionStart","session_id":"sess-r","cwd":"/tmp"}"#, 1);
    let live = must(guard.command().args(["rename", "--json", "agent", "worker"]).output().unwrap());
    let live = json_stdout(&live);
    assert_eq!(live["name"], "worker");
    assert_eq!(live["old_name"], "agent");
    assert_eq!(live["session_id"], "sess-r");
    // A hook from inside the renamed pane reports the new name.
    send_hook_hist(&guard, "worker", r#"{"hook_event_name":"UserPromptSubmit","session_id":"sess-r"}"#, 2);
    assert_eq!(pane(&guard, "worker")["activity"], "working");
    let state_path = guard.data_home.join("bird").join("state.json");
    let state = fs::read_to_string(&state_path).unwrap();
    assert!(state.contains("\"worker\""), "{state}");
    assert!(!state.contains("\"agent\""), "{state}");

    must(guard.command().args(["daemon", "stop"]).output().unwrap());
    must(guard.command().args(["daemon", "start"]).output().unwrap());
    let remembered = pane(&guard, "worker");
    assert_eq!(remembered["lifecycle"], "exited");
    assert_eq!(remembered["session_id"], "sess-r");

    let renamed = must(guard.command().args(["rename", "--json", "worker", "archived"]).output().unwrap());
    let renamed = json_stdout(&renamed);
    assert_eq!(renamed["name"], "archived");
    assert_eq!(renamed["lifecycle"], "exited");
    let listed = must(guard.command().args(["list", "--json"]).output().unwrap());
    let names: Vec<String> = json_stdout(&listed)
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["archived".to_string()]);
    let listed_text = must(guard.command().args(["list"]).output().unwrap());
    assert!(text(&listed_text.stdout).starts_with("archived\t0\texited/"), "{}", text(&listed_text.stdout));

    must(guard.command().args(["daemon", "stop"]).output().unwrap());
    must(guard.command().args(["daemon", "start"]).output().unwrap());
    let again = pane(&guard, "archived");
    assert_eq!(again["session_id"], "sess-r");
    assert_eq!(again["cwd"], "/tmp");
    let seen = must(guard.command().args(["seen", "archived"]).output().unwrap());
    assert!(text(&seen.stdout).contains("name: archived"), "{}", text(&seen.stdout));
    assert_user_untouched(&marks);
}

/// Normalize aliases before the disk boundary, retain no input text, and
/// keep both the stdin hook and the legacy notify-argument path silent.
#[test]
fn hook_aliases_spool_only_allowlisted_fields_and_notify_fallback_stays_quiet() {
    let guard = Guard::bare();
    let raw = format!(r#"{{"hookEventName":"stop_cancelled","sessionId":"alias-session","toolName":"run_terminal_command","notificationType":"permission_prompt","prompt":"{CANARY}","toolInput":{{"command":"{CANARY}"}}}}"#);
    let out = hook_stdin(&guard, &["hook", "grok"], &raw);
    assert!(success(&out) && out.stdout.is_empty() && out.stderr.is_empty());
    let spool = guard.dir.join("hooks.spool");
    let first = fs::read_to_string(&spool).unwrap();
    assert!(first.contains("StopCancelled") && first.contains("alias-session"));
    assert!(first.contains("run_terminal_command") && first.contains("permission_prompt"));
    assert!(!first.contains(CANARY) && !first.contains("toolInput"));
    let ignored = hook_stdin(&guard, &["hook", "grok"], r#"{"hookEventName":"stop","subagentType":"child"}"#);
    assert!(success(&ignored) && ignored.stdout.is_empty() && ignored.stderr.is_empty());
    assert_eq!(fs::read_to_string(&spool).unwrap(), first, "subagent stop is never forwarded or spooled");
    let notify = format!(r#"{{"type":"agent-turn-complete","thread-id":"notify-session","last-assistant-message":"{CANARY}"}}"#);
    let out = guard.command().args(["hook", "codex", &notify]).stdin(Stdio::null()).output().unwrap();
    assert!(success(&out) && out.stdout.is_empty() && out.stderr.is_empty());
    let body = fs::read_to_string(&spool).unwrap();
    assert!(body.contains("agent-turn-complete") && body.contains("notify-session"));
    assert!(!body.contains(CANARY) && !guard.dir.join("bird.sock").exists());
}

#[test]
fn elicitation_and_subagent_end_hooks_preserve_main_turn_state() {
    let guard = Guard::new();
    let bird = guard.bird.to_string_lossy().into_owned();
    must(guard.command().args(["run", "fixture", "--", helper(), &bird, "claude"]).output().unwrap());
    wait_screen(&guard, "fixture", "BIRD_M2_READY");
    let cases = [
        (r#"{"hook_event_name":"UserPromptSubmit"}"#, "working"),
        (r#"{"hook_event_name":"Elicitation"}"#, "blocked"),
        (r#"{"hook_event_name":"SubagentStop"}"#, "blocked"),
        (r#"{"hook_event_name":"StopFailure","agentType":"child"}"#, "blocked"),
        (r#"{"hook_event_name":"ElicitationResult"}"#, "working"),
        (r#"{"hook_event_name":"Notification","notificationType":"agent_needs_input"}"#, "blocked"),
        (r#"{"hook_event_name":"PermissionDenied"}"#, "working"),
        (r#"{"hook_event_name":"Notification","notification_type":"elicitation_url_dialog"}"#, "blocked"),
        (r#"{"hook_event_name":"StopCancelled","agent_type":"child"}"#, "blocked"),
        (r#"{"hook_event_name":"PostToolBatch"}"#, "working"),
        (r#"{"hook_event_name":"StopFailure"}"#, "idle"),
    ];
    for (i, (raw, expected)) in cases.iter().enumerate() {
        send_hook(&guard, "fixture", raw, i + 1);
        let got = pane(&guard, "fixture");
        assert_eq!(got["activity"], *expected, "event {i}: {got}");
        assert_eq!(got["completion_id"], 0, "no child completion changes the main turn");
    }
}
