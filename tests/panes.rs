//! Pane lifecycle (stop keeps the pane, reattach, resume, restart, remove,
//! daemon restart) and activity from the screen when there are no hooks.
//!
//! Every command uses an isolated runtime, config, and data directory.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static GUARD_SEQ: AtomicU64 = AtomicU64::new(0);

struct Guard {
    bird: PathBuf,
    base: PathBuf,
    keep_ms: Option<u64>,
}

impl Guard {
    fn new(keep_ms: Option<u64>) -> Self {
        let n = GUARD_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("bird-pn-{nanos}-{n}"));
        for sub in ["rt", "cfg", "data"] {
            fs::create_dir_all(base.join(sub)).unwrap();
        }
        let guard = Self {
            bird: PathBuf::from(env!("CARGO_BIN_EXE_bird")),
            base,
            keep_ms,
        };
        must(guard.run(&["enable"]));
        guard
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bird);
        cmd.env("BIRD_RUNTIME_DIR", self.base.join("rt"));
        cmd.env("XDG_CONFIG_HOME", self.base.join("cfg"));
        cmd.env("XDG_DATA_HOME", self.base.join("data"));
        cmd.env_remove("BIRD_EXITED_KEEP_MS");
        cmd.env_remove("HERD_RUNTIME_DIR");
        for key in LIVE_DAEMON_VARS {
            cmd.env_remove(key);
        }
        // Agent records birdd reads for session ids: never the real ones.
        cmd.env("CLAUDE_CONFIG_DIR", self.base.join("claude-home"));
        cmd.env("GROK_HOME", self.base.join("grok-home"));
        cmd.env("CODEX_HOME", self.base.join("codex-home"));
        if let Some(ms) = self.keep_ms {
            cmd.env("BIRD_EXITED_KEEP_MS", ms.to_string());
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn names(&self) -> Vec<String> {
        let out = must(self.run(&["list", "--json"]));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        let panes = v.get("panes").cloned().unwrap_or(v);
        panes
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn pane(&self, name: &str) -> Value {
        let out = must(self.run(&["get", name, "--json"]));
        serde_json::from_slice(&out.stdout).unwrap()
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
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn explain(output: &Output) -> String {
    format!(
        "status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn must(output: Output) -> Output {
    assert!(output.status.success(), "{}", explain(&output));
    output
}

fn pid_alive(pid: u64) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn wait_for(what: &str, limit: Duration, mut check: impl FnMut() -> Option<String>) {
    let start = Instant::now();
    let mut last = String::new();
    while start.elapsed() < limit {
        match check() {
            None => return,
            Some(now) => last = now,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{what}: still {last}");
}

/// The variables a Bird pane gives its processes that name the live
/// daemon. A test run inside a pane inherits them; no test command may.
const LIVE_DAEMON_VARS: [&str; 3] = ["BIRD_SOCKET", "BIRD_PANE", "BIRD_INSTANCE_ID"];

/// Every command a test runs goes without the live daemon's socket, pane
/// id, and instance id, so `bird hook` and the rest reach only the test's
/// own daemon (BIRD_RUNTIME_DIR).
#[test]
fn guard_commands_never_reach_the_live_daemon() {
    let guard = Guard::new(None);
    for cmd in [guard.command(), guard.zsh_command("status")] {
        let removed: Vec<String> = cmd
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        for key in LIVE_DAEMON_VARS {
            assert!(removed.iter().any(|k| k == key), "{key} is passed on: {removed:?}");
        }
    }
}

#[test]
fn exited_panes_can_be_removed_and_a_live_one_needs_stop() {
    let guard = Guard::new(None);
    must(guard.run(&["run", "quick", "--", "/bin/sh", "-c", "exit 0"]));
    must(guard.run(&["wait", "quick", "--until", "exited", "--timeout", "5000ms"]));
    assert!(guard.names().contains(&"quick".to_string()));
    let removed = must(guard.run(&["remove", "quick", "--json"]));
    let body: Value = serde_json::from_slice(&removed.stdout).unwrap();
    assert_eq!(body["removed"], true, "{body}");
    assert!(!guard.names().contains(&"quick".to_string()), "{:?}", guard.names());
    let again = guard.run(&["remove", "quick"]);
    assert!(!again.status.success(), "{}", explain(&again));

    must(guard.run(&["run", "live", "--", "/bin/sleep", "60"]));
    let pid = guard.pane("live")["pid"].as_u64().unwrap();
    let refused = guard.run(&["rm", "live", "--json"]);
    assert!(!refused.status.success(), "{}", explain(&refused));
    assert!(String::from_utf8_lossy(&refused.stdout).contains("pane_running")
        || String::from_utf8_lossy(&refused.stderr).contains("running"), "{}", explain(&refused));
    assert!(pid_alive(pid));
    assert!(guard.names().contains(&"live".to_string()));
    must(guard.run(&["remove", "live", "--stop"]));
    assert!(!pid_alive(pid));
    assert!(!guard.names().contains(&"live".to_string()));
    // The name is free again, and a removed name is not remembered.
    must(guard.run(&["run", "live", "--", "/bin/sleep", "60"]));
    assert_ne!(guard.pane("live")["lifecycle"], "exited");
    must(guard.run(&["remove", "live", "--stop"]));
}

fn screen_text(guard: &Guard, name: &str) -> String {
    let out = must(guard.run(&["read", name, "--screen"]));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn wait_screen(guard: &Guard, name: &str, want: &str) {
    wait_for(&format!("{name} screen shows {want}"), Duration::from_secs(8), || {
        let text = screen_text(guard, name);
        (!text.contains(want)).then_some(text)
    });
}

const ENV_SECRET: &str = "bird-env-secret-7c2e9a";

const ENV_REPORT: &str = r#"printf 'xai=%s\n' "${XAI_API_KEY:+yes}"
printf 'proxy=%s\n' "$HTTPS_PROXY"
printf 'custom=%s\n' "$CUSTOM_VAR"
printf 'term_program=%s\n' "$TERM_PROGRAM"
printf 'colorterm=%s\n' "$COLORTERM"
printf 'term=%s\n' "$TERM"
printf 'ghostty=%s\n' "${GHOSTTY_RESOURCES_DIR-unset}"
printf 'kitty=%s\n' "${KITTY_WINDOW_ID-unset}"
printf 'iterm=%s\n' "${ITERM_SESSION_ID-unset}"
printf 'tmux=%s\n' "${TMUX-unset}"
printf 'sty=%s\n' "${STY-unset}"
printf 'stale=%s\n' "${BIRD_OLD-unset}"
printf 'daemon_only=%s\n' "${DAEMON_ONLY-unset}"
printf 'vscode=%s\n' "${VSCODE_PID-unset}"
printf 'wt=%s\n' "${WT_SESSION-unset}"
printf 'alacritty=%s\n' "${ALACRITTY_LOG-unset}"
printf 'konsole=%s\n' "${KONSOLE_VERSION-unset}"
printf 'lc_terminal=%s\n' "${LC_TERMINAL-unset}"
printf 'term_program_version=%s\n' "${TERM_PROGRAM_VERSION-unset}"
printf 'terminal_emulator=%s\n' "${TERMINAL_EMULATOR-unset}"
printf 'bird_pane=%s\n' "${BIRD_PANE:+set}"
printf 'bird_socket=%s\n' "${BIRD_SOCKET:+set}"
printf 'bird_instance=%s\n' "${BIRD_INSTANCE_ID:+set}"
case "$BIRD_SOCKET" in stale-*) printf 'socket_stale=yes\n' ;; *) printf 'socket_stale=no\n' ;; esac
case "$BIRD_PANE" in stale-*) printf 'pane_stale=yes\n' ;; *) printf 'pane_stale=no\n' ;; esac
case "$BIRD_INSTANCE_ID" in stale-*) printf 'instance_stale=yes\n' ;; *) printf 'instance_stale=no\n' ;; esac
printf 'restart=%s\n' "${RESTART_MARK-unset}"
"#;

fn raw_call(socket: &Path, line: &str) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(line.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    serde_json::from_str(&reply).unwrap_or_else(|err| panic!("{err}: {reply}"))
}

fn tree_has(dir: &Path, needle: &str) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            if meta.len() > 5_000_000 {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if String::from_utf8_lossy(&bytes).contains(needle) {
                return Some(path);
            }
        }
    }
    None
}

/// A pane gets the launching client's environment, not a daemon that was
/// started earlier. Host terminal names are still replaced. Nothing in the
/// runtime or data directory records the secret.
#[test]
fn panes_inherit_the_client_environment_and_do_not_record_it() {
    let guard = Guard::new(None);
    let mut daemon = guard.command();
    for key in ["XAI_API_KEY", "HTTPS_PROXY", "HTTP_PROXY", "CUSTOM_VAR", "RESTART_MARK", "NO_PROXY"] {
        daemon.env_remove(key);
    }
    daemon.env("DAEMON_ONLY", "from-daemon");
    daemon.env("GHOSTTY_RESOURCES_DIR", "ghostty-host-marker");
    must(daemon.args(["daemon", "start"]).output().unwrap());

    let socket = guard.base.join("rt").join("bird.sock");
    let legacy = json!({
        "id": 1,
        "method": "pane.spawn",
        "params": {"name": "legacy", "cwd": "/", "argv": ["/bin/sh", "-c", ENV_REPORT]}
    });
    let reply = raw_call(&socket, &serde_json::to_string(&legacy).unwrap());
    assert!(reply.get("error").is_none(), "old client spawn failed: {reply}");
    must(guard.run(&["wait", "legacy", "--until", "exited", "--timeout", "5000ms"]));
    wait_screen(&guard, "legacy", "daemon_only=from-daemon");
    let legacy_screen = screen_text(&guard, "legacy");
    assert!(
        legacy_screen.lines().any(|line| line.trim() == "xai="),
        "old client saw a client key:\n{legacy_screen}"
    );
    assert!(legacy_screen.contains("ghostty=unset"), "daemon host id was copied:\n{legacy_screen}");
    assert!(legacy_screen.contains("term_program=bird"), "{legacy_screen}");

    let bad = json!({
        "id": 2,
        "method": "pane.spawn",
        "params": {"name": "badenv", "cwd": "/", "argv": ["/bin/sh"], "env": ENV_SECRET}
    });
    let refused = raw_call(&socket, &serde_json::to_string(&bad).unwrap());
    assert_eq!(refused["error"]["code"], "invalid_request", "{refused}");
    assert!(!refused.to_string().contains(ENV_SECRET), "{refused}");

    let mut run = guard.command();
    run.env_remove("DAEMON_ONLY");
    run.env("XAI_API_KEY", ENV_SECRET);
    run.env("HTTPS_PROXY", "http://proxy.example:8443");
    run.env("CUSTOM_VAR", "kept");
    run.env("GHOSTTY_RESOURCES_DIR", "ghostty-host-marker");
    run.env("KITTY_WINDOW_ID", "kitty-host");
    run.env("ITERM_SESSION_ID", "iterm-host-marker");
    run.env("TMUX", "tmux-host");
    run.env("STY", "sty-host");
    run.env("BIRD_OLD", "stale-bird-value");
    run.env("BIRD_SOCKET", "stale-bird-socket");
    run.env("BIRD_PANE", "stale-pane");
    run.env("BIRD_INSTANCE_ID", "stale-instance");
    run.env("VSCODE_PID", "vscode-host");
    run.env("WT_SESSION", "wt-host");
    run.env("ALACRITTY_LOG", "alacritty-host");
    run.env("KONSOLE_VERSION", "konsole-host");
    run.env("LC_TERMINAL", "lc-term-host");
    run.env("LC_TERMINAL_VERSION", "lc-term-ver");
    run.env("TERMINAL_EMULATOR", "term-emu-host");
    run.env("TERM", "ghostty");
    run.env("TERM_PROGRAM", "ghostty");
    run.env("TERM_PROGRAM_VERSION", "host-ver");
    run.env("COLORTERM", "nope");
    run.env_remove("RESTART_MARK");
    must(run.args(["run", "fresh", "--", "/bin/sh", "-c", ENV_REPORT]).output().unwrap());
    must(guard.run(&["wait", "fresh", "--until", "exited", "--timeout", "5000ms"]));
    wait_screen(&guard, "fresh", "xai=yes");
    let screen = screen_text(&guard, "fresh");
    for want in [
        "xai=yes",
        "proxy=http://proxy.example:8443",
        "custom=kept",
        "term_program=bird",
        "colorterm=truecolor",
        "term=xterm-256color",
        "ghostty=unset",
        "kitty=unset",
        "iterm=unset",
        "tmux=unset",
        "sty=unset",
        "stale=unset",
        "daemon_only=unset",
        "vscode=unset",
        "wt=unset",
        "alacritty=unset",
        "konsole=unset",
        "lc_terminal=unset",
        "term_program_version=unset",
        "terminal_emulator=unset",
        "bird_pane=set",
        "bird_socket=set",
        "bird_instance=set",
        "socket_stale=no",
        "pane_stale=no",
        "instance_stale=no",
        "restart=unset",
    ] {
        assert!(screen.contains(want), "missing {want}\n{screen}");
    }

    let mut again = guard.command();
    again.env_remove("DAEMON_ONLY");
    again.env("XAI_API_KEY", ENV_SECRET);
    again.env("HTTPS_PROXY", "http://proxy.example:8443");
    again.env("CUSTOM_VAR", "kept");
    again.env("RESTART_MARK", "from-client");
    again.env("GHOSTTY_RESOURCES_DIR", "ghostty-host-marker");
    must(again.args(["restart", "fresh"]).output().unwrap());
    must(guard.run(&["wait", "fresh", "--until", "exited", "--timeout", "5000ms"]));
    wait_screen(&guard, "fresh", "restart=from-client");
    let restarted = screen_text(&guard, "fresh");
    assert!(restarted.contains("xai=yes"), "{restarted}");
    assert!(restarted.contains("daemon_only=unset"), "{restarted}");
    assert!(restarted.contains("ghostty=unset"), "{restarted}");

    for marker in [ENV_SECRET, "ghostty-host-marker", "stale-bird-value", "stale-bird-socket", "iterm-host-marker"] {
        if let Some(path) = tree_has(&guard.base, marker) {
            panic!("{marker} was written under {}", path.display());
        }
    }
}

#[test]
fn stopped_panes_stay_with_their_id_and_last_screen() {
    // The old auto-drop knob must do nothing now.
    let guard = Guard::new(Some(300));
    must(guard.run(&["run", "keep", "--", "/bin/sh", "-c", "echo FROZEN-MARK; exec sleep 60"]));
    wait_screen(&guard, "keep", "FROZEN-MARK");
    let id = guard.pane("keep")["id"].as_str().unwrap().to_string();
    assert_eq!(id.len(), 12, "{id}");
    must(guard.run(&["exit", "keep"]));
    std::thread::sleep(Duration::from_millis(1500));
    assert!(guard.names().contains(&"keep".to_string()), "a stopped pane stays listed");
    // The id finds the same pane, and the screen is still there.
    let by_id = guard.pane(&id);
    assert_eq!(by_id["name"], "keep", "{by_id}");
    assert_eq!(by_id["lifecycle"], "exited", "{by_id}");
    assert_eq!(by_id["screen_kept"], true, "{by_id}");
    let frozen = must(guard.run(&["reattach", &id]));
    let text = String::from_utf8_lossy(&frozen.stdout);
    assert!(text.contains("FROZEN-MARK"), "{text}");
    assert!(text.contains("bird resume keep"), "{text}");
    let json = must(guard.run(&["reattach", "keep", "--json"]));
    let body: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(body["live"], false, "{body}");
    assert!(body["screen"].to_string().contains("FROZEN-MARK"), "{body}");
    // Remove still works, by id.
    must(guard.run(&["remove", &id]));
    assert!(!guard.names().contains(&"keep".to_string()));
}

/// A stand-in `claude`: prints its argv, reports a session id through the
/// real hook path, then waits.
fn fake_claude(guard: &Guard) -> PathBuf {
    let dir = guard.base.join("bin");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("claude");
    let script = format!(
        "#!/bin/sh\nprintf 'ARGS[%s]\\n' \"$*\"\nprintf '%s' '{{\"hook_event_name\":\"SessionStart\",\"session_id\":\"sess-42\",\"cwd\":\"/tmp\"}}' | '{}' hook claude\nexec sleep 60\n",
        guard.bird.display()
    );
    fs::write(&path, script).unwrap();
    let _ = Command::new("/bin/chmod").args(["755"]).arg(&path).status();
    path
}

#[test]
fn restart_and_resume_keep_the_name_and_id() {
    let guard = Guard::new(None);
    let claude = fake_claude(&guard);
    let claude = claude.to_str().unwrap();
    let cwd = guard.base.to_str().unwrap().to_string();
    must(guard.run(&["run", "ag", "--cwd", &cwd, "--", claude, "--model", "opus"]));
    wait_screen(&guard, "ag", "ARGS[--model opus]");
    wait_for("session id reported", Duration::from_secs(8), || {
        let p = guard.pane("ag");
        (p["session_id"] != "sess-42").then(|| p.to_string())
    });
    let first = guard.pane("ag");
    let id = first["id"].as_str().unwrap().to_string();
    assert_eq!(first["agent"], "claude", "{first}");
    assert_eq!(first["resumable"], true, "{first}");

    // A live pane needs --stop.
    let refused = guard.run(&["resume", "ag"]);
    assert!(!refused.status.success(), "{}", explain(&refused));
    assert!(pid_alive(first["pid"].as_u64().unwrap()));

    let out = must(guard.run(&["resume", "ag", "--stop", "--json"]));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["resumed"], true, "{body}");
    assert_eq!(body["id"], id.as_str(), "{body}");
    assert!(!pid_alive(first["pid"].as_u64().unwrap()), "the old agent was stopped");
    wait_screen(&guard, "ag", "ARGS[--resume sess-42 --model opus]");
    let resumed = guard.pane("ag");
    assert_eq!(resumed["launch_cwd"], cwd.as_str(), "{resumed}");
    assert_eq!(resumed["argv"][1], "--model", "launch argv is kept: {resumed}");

    // Restart runs the launch argv, clean.
    must(guard.run(&["stop", id.as_str()]));
    let out = must(guard.run(&["restart", id.as_str(), "--json"]));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["resumed"], false, "{body}");
    assert_eq!(body["name"], "ag", "{body}");
    assert_eq!(body["id"], id.as_str(), "{body}");
    wait_screen(&guard, "ag", "ARGS[--model opus]");
    assert!(!screen_text(&guard, "ag").contains("--resume"));

    // No session id: resume falls back to a clean restart.
    must(guard.run(&["run", "plain", "--", "/bin/sh", "-c", "echo PLAIN-UP; exec sleep 60"]));
    wait_screen(&guard, "plain", "PLAIN-UP");
    must(guard.run(&["stop", "plain"]));
    let out = must(guard.run(&["resume", "plain", "--json"]));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["resumed"], false, "{body}");
    wait_screen(&guard, "plain", "PLAIN-UP");
    must(guard.run(&["stop", "plain"]));
    must(guard.run(&["stop", "ag"]));
}

/// A stand-in agent named `name` that reports no hooks. It leaves the same
/// record the real agent does: Claude's `sessions/<pid>.json`, Grok's
/// `active_sessions.json` row, Codex's open rollout transcript.
fn hookless_agent(guard: &Guard, name: &str, record: &str) -> PathBuf {
    let dir = guard.base.join("bin");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nprintf 'ARGS[%s]\\n' \"$*\"\n{record}\nexec sleep 60\n")).unwrap();
    let _ = Command::new("/bin/chmod").args(["755"]).arg(&path).status();
    path
}

#[test]
fn resume_reopens_the_conversation_without_hooks() {
    let guard = Guard::new(None);
    let claude_home = guard.base.join("claude-home");
    let grok_home = guard.base.join("grok-home");
    let codex_dir = guard.base.join("codex-home/sessions/2026/11/24");
    for d in [claude_home.join("sessions"), grok_home.clone(), codex_dir.clone()] {
        fs::create_dir_all(d).unwrap();
    }
    let claude_id = "1a4a3e0f-8c72-4814-b09e-63b12a23a87c";
    let grok_id = "01a206fb-32d8-7ef3-b337-635edac19977";
    let codex_id = "01a20c7b-ebd0-70b3-9686-e9d2491e4ede";
    let claude = hookless_agent(
        &guard,
        "claude",
        &format!(
            "printf '{{\"pid\":%s,\"sessionId\":\"{claude_id}\"}}' $$ > '{}/sessions/'$$.json",
            claude_home.display()
        ),
    );
    let grok = hookless_agent(
        &guard,
        "grok",
        &format!(
            "printf '[{{\"session_id\":\"{grok_id}\",\"pid\":%s}}]' $$ > '{}/active_sessions.json'",
            grok_home.display()
        ),
    );
    let codex = hookless_agent(
        &guard,
        "codex",
        &format!("exec 3>>'{}/rollout-2026-11-24T08-36-17-{codex_id}.jsonl'", codex_dir.display()),
    );
    let cases = [
        ("cl", claude, format!("--resume {claude_id} --model opus")),
        ("gk", grok, format!("--resume {grok_id} --model opus")),
        ("cx", codex, format!("resume {codex_id} --model opus")),
    ];
    for (name, bin, _) in &cases {
        let bin = bin.to_str().unwrap();
        // The Neovim float starts agents behind `env K=V`.
        must(guard.run(&["run", name, "--", "/usr/bin/env", "BIRD_TEST=1", bin, "--model", "opus"]));
        wait_screen(&guard, name, "ARGS[--model opus]");
    }
    for ((name, _, want), id) in cases.iter().zip([claude_id, grok_id, codex_id]) {
        wait_for("session id read from the agent's records", Duration::from_secs(20), || {
            let p = guard.pane(name);
            (p["session_id"] != id || p["resumable"] != true).then(|| p.to_string())
        });
        // Stop, then lose the record (the real agents remove theirs on exit):
        // birdd already keeps the id.
        must(guard.run(&["stop", name]));
        let _ = fs::remove_file(grok_home.join("active_sessions.json"));
        let out = must(guard.run(&["resume", name, "--json"]));
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(body["resumed"], true, "{name}: {body}");
        wait_screen(&guard, name, &format!("ARGS[{want}]"));
    }
    // A live agent: resume --stop reads the id at that moment and reopens it.
    let out = must(guard.run(&["resume", "cl", "--stop", "--json"]));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["resumed"], true, "{body}");
    for (name, _, _) in &cases {
        must(guard.run(&["stop", name]));
    }
}

#[test]
fn daemon_restart_brings_panes_back_and_resumes_agents() {
    let guard = Guard::new(None);
    let claude = fake_claude(&guard);
    let claude = claude.to_str().unwrap();
    must(guard.run(&["run", "ag", "--", claude]));
    must(guard.run(&["run", "sh1", "--", "/bin/sh", "-c", "echo SH-UP; exec sleep 60"]));
    must(guard.run(&["run", "done1", "--", "/bin/sh", "-c", "exit 3"]));
    must(guard.run(&["wait", "done1", "--until", "exited", "--timeout", "5000ms"]));
    wait_for("session id reported", Duration::from_secs(8), || {
        let p = guard.pane("ag");
        (p["session_id"] != "sess-42").then(|| p.to_string())
    });
    let ids: Vec<String> = ["ag", "sh1", "done1"]
        .iter()
        .map(|n| guard.pane(n)["id"].as_str().unwrap().to_string())
        .collect();
    let old_status: Value =
        serde_json::from_slice(&must(guard.run(&["status", "--json"])).stdout).unwrap();
    assert_eq!(old_status["daemon_outdated"], false, "{old_status}");
    let old_pid = old_status["pid"].as_u64().unwrap();
    let ag_pid = guard.pane("ag")["pid"].as_u64().unwrap();

    let out = must(guard.run(&["daemon", "restart", "--json"]));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(body["pid"].as_u64().unwrap(), old_pid, "{body}");
    assert!(!pid_alive(old_pid));
    assert!(!pid_alive(ag_pid));
    let panes = body["panes"].as_array().unwrap();
    let ag = panes.iter().find(|p| p["name"] == "ag").expect("ag came back");
    assert_eq!(ag["resumed"], true, "{body}");
    let sh = panes.iter().find(|p| p["name"] == "sh1").expect("sh1 came back");
    assert_eq!(sh["resumed"], false, "{body}");
    assert!(panes.iter().all(|p| p["name"] != "done1"), "an exited pane stays exited");

    wait_screen(&guard, "ag", "ARGS[--resume sess-42]");
    wait_screen(&guard, "sh1", "SH-UP");
    for (name, id) in ["ag", "sh1", "done1"].iter().zip(&ids) {
        assert_eq!(guard.pane(name)["id"], id.as_str(), "{name} kept its id");
    }
    assert_eq!(guard.pane("done1")["lifecycle"], "exited");
    // A later plain daemon start does not relaunch anything again.
    must(guard.run(&["stop", "ag"]));
    must(guard.run(&["stop", "sh1"]));
    must(guard.run(&["daemon", "stop"]));
    must(guard.run(&["daemon", "start"]));
    for name in ["ag", "sh1", "done1"] {
        assert_eq!(guard.pane(name)["lifecycle"], "exited", "{name}");
    }
}

/// A pane that shows the contents of `ctl` (redrawn only when it changes).
fn screen_pane(guard: &Guard) -> PathBuf {
    let ctl = guard.base.join("ctl");
    fs::write(&ctl, "READY").unwrap();
    let script = format!(
        "last=; while :; do s=$(cat '{}'); if [ \"$s\" != \"$last\" ]; then printf '\\033[2J\\033[H%s' \"$s\"; last=$s; fi; sleep 0.1; done",
        ctl.display()
    );
    must(guard.run(&["run", "agent", "--", "/bin/sh", "-c", &script]));
    ctl
}

fn wait_activity(guard: &Guard, want: &str, limit: Duration) -> Value {
    let mut got = Value::Null;
    wait_for(&format!("activity {want}"), limit, || {
        got = guard.pane("agent");
        (got["activity"] != want).then(|| got.to_string())
    });
    got
}

/// The user's checks, as faithful Claude Code screens.
/// "count to 20 with sleep 0.5": working while it counts, idle once done.
/// "count to 20 in the background": the agent is free (idle) while the
/// shell keeps counting, with `background: true`, even though the footer
/// ticks. A permission box is covered by the test below.
#[test]
fn counting_in_front_is_working_and_in_the_background_is_idle() {
    let guard = Guard::new(None);
    let ctl = screen_pane(&guard);
    wait_activity(&guard, "idle", Duration::from_secs(10));
    let mut seen = Vec::new();
    let mut output = String::new();
    for i in 1..=12 {
        output.push_str(&format!("     {i}\n"));
        let screen = format!(
            "> count to 20 with sleep 0.5\n\n\u{23fa} Bash(for i in $(seq 1 20); do echo $i; sleep 0.5; done)\n  \u{23bf}\n{output}\n\u{273b} Running\u{2026} ({}s)\n",
            i / 2
        );
        fs::write(&ctl, screen).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        seen.push(guard.pane("agent")["activity"].as_str().unwrap_or("").to_string());
    }
    let working = seen.iter().filter(|a| *a == "working").count();
    assert!(working >= seen.len() - 2, "counting should read working: {seen:?}");
    assert!(!seen.iter().any(|a| a == "idle" || a == "blocked"), "{seen:?}");
    fs::write(
        &ctl,
        "> count to 20 with sleep 0.5\n\n\u{23fa} Counted from 1 to 20.\n\n> \n  ? for shortcuts\n",
    )
    .unwrap();
    let done = wait_activity(&guard, "idle", Duration::from_secs(8));
    assert_eq!(done["background"], false, "{done}");

    // In the background: the prompt is back, a footer counts the seconds.
    let start = Instant::now();
    let mut tick = 0;
    let mut last = Value::Null;
    while start.elapsed() < Duration::from_secs(5) {
        tick += 1;
        fs::write(
            &ctl,
            format!(
                "> count to 20 in the background\n\n\u{23fa} Bash(for i in $(seq 1 20); do echo $i; sleep 0.5; done)\n  \u{23bf}  Running in the background (\u{2193} to manage)\n\n\u{23fa} The count is running in the background.\n\n> \n  1 background task \u{b7} {tick}s \u{b7} \u{2193} to manage\n"
            ),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(400));
        last = guard.pane("agent");
        assert_ne!(last["activity"], "working", "a ticking background footer read as work: {last}");
    }
    assert_eq!(last["activity"], "idle", "{last}");
    assert_eq!(last["background"], true, "{last}");
    let listed = must(guard.run(&["list", "--json"]));
    assert!(String::from_utf8_lossy(&listed.stdout).contains("\"background\":true"));

    // The background task ends: no note any more.
    fs::write(&ctl, "\u{23fa} Background count finished (1..20).\n\n> \n").unwrap();
    wait_for("background note cleared", Duration::from_secs(5), || {
        let p = guard.pane("agent");
        (p["background"] != false).then(|| p.to_string())
    });
    must(guard.run(&["stop", "agent"]));
}

/// Auto-mode Claude Code shows no "esc to interrupt": the spinner line
/// `* Shenaniganing…` is working, the finished `* Brewed for 8s · done
/// 8:33 AM` is not. A still spinner frame is still working.
#[test]
fn a_spinner_line_without_esc_to_interrupt_is_working() {
    let guard = Guard::new(None);
    let ctl = screen_pane(&guard);
    wait_activity(&guard, "idle", Duration::from_secs(10));
    let screen = |glyph: &str| {
        format!("> count to 20\n\n{glyph} Shenaniganing\u{2026}\n  Tip: Use /voice for push-to-talk dictation\n\n\u{256d}\u{2500}\u{2500}\u{256e}\n\u{2502} > \u{2502}\n\u{2570}\u{2500}\u{2500}\u{256f}\n")
    };
    for glyph in ["*", "\u{2736}", "\u{273b}", "\u{273d}"] {
        fs::write(&ctl, screen(glyph)).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    }
    let now = wait_activity(&guard, "working", Duration::from_secs(5));
    assert_eq!(now["source"], "screen", "{now}");
    // The frame stops moving: still working, never idle.
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(500));
        let p = guard.pane("agent");
        assert_eq!(p["activity"], "working", "a still spinner read as {p}");
    }
    fs::write(&ctl, "> count to 20\n\n* Brewed for 8s \u{b7} done 8:33 AM\n\n\u{2502} > \u{2502}\n").unwrap();
    wait_activity(&guard, "idle", Duration::from_secs(8));
    must(guard.run(&["stop", "agent"]));
}

/// The user's acceptance flow: "i need you to wait 10 seconds then ask me for
/// permissions for something". Working while the background sleep runs
/// (spinner, "1 shell" footer), waiting at the permission question, idle
/// (with the background note) once Claude is done but a shell still runs.
#[test]
fn wait_then_ask_for_permission_flow() {
    let guard = Guard::new(None);
    let ctl = screen_pane(&guard);
    wait_activity(&guard, "idle", Duration::from_secs(10));
    let head = "> i need you to wait 10 seconds then ask me for permissions for something\n\n\u{23fa} Bash(sleep 10)\n  \u{23bf}  Running in the background (\u{2193} to manage)\n  \u{23bf}  Allowed by auto mode\n\n";
    for (i, glyph) in ["*", "\u{2736}", "\u{273b}", "\u{273d}", "*", "\u{2736}"].iter().enumerate() {
        fs::write(&ctl, format!("{head}{glyph} Pondering\u{2026}\n\n\u{2502} > \u{2502}\n  1 shell\n")).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        if i >= 3 {
            let p = guard.pane("agent");
            assert_eq!(p["activity"], "working", "during the sleep: {p}");
        }
    }
    fs::write(
        &ctl,
        format!("{head}\u{23fa} Background command \"Wait 10 seconds\" completed (exit code 0)\n\u{2500}\u{2500}\u{2500}\n \u{2610} Permission\n\n\u{2502} The 10-second wait is over. Can I create an empty file in the scratchpad?\n\n\u{276f} 1. Allow\n     Go ahead.\n  2. Deny\n     Don't do anything.\n  3. Type something.\n\u{2500}\u{2500}\u{2500}\n  4. Chat about this\n\nEnter to select \u{b7} \u{2191}/\u{2193} to navigate \u{b7} Esc to cancel\n"),
    )
    .unwrap();
    wait_activity(&guard, "blocked", Duration::from_secs(5));
    fs::write(
        &ctl,
        format!("{head}\u{23fa} Created the file.\n\n* Churned for 7s \u{b7} done 8:35 AM \u{b7} 1 shell still running\n\n\u{2502} > \u{2502}\n"),
    )
    .unwrap();
    let idle = wait_activity(&guard, "idle", Duration::from_secs(8));
    assert_eq!(idle["background"], true, "{idle}");
    must(guard.run(&["stop", "agent"]));
}

#[test]
fn grok_question_and_permission_cards_are_waiting() {
    let guard = Guard::new(None);
    let ctl = screen_pane(&guard);
    wait_activity(&guard, "idle", Duration::from_secs(10));
    let question = "\u{25c6} Waiting for answers: 3 questions\u{2026}   [stop]\n\u{2502} Which parts of this pane do you want to try?\n\u{2502} 1 [ ] Waiting detection\n\u{2502} 2 [ ] Lifecycle keys\n\u{2502} z [ ] Type your answer here\n\u{2502} [3/3] \u{2191}/\u{2193} navigate \u{b7} \u{2190}/\u{2192} question \u{b7} y copy   Enter:submit\n Tab:next answer | Esc:scrollback | Shift+x:dismiss\n";
    // A line above the card keeps changing; the card still reads waiting.
    let start = Instant::now();
    let mut tick = 0;
    let mut last = Value::Null;
    while start.elapsed() < Duration::from_secs(3) {
        tick += 1;
        fs::write(&ctl, format!("tick {tick}\n{question}")).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        last = guard.pane("agent");
        assert_ne!(last["activity"], "working", "question card read as working: {last}");
    }
    assert_eq!(last["activity"], "blocked", "{last}");

    fs::write(&ctl, " \u{2502} \u{276f} \u{2502}\n Ctrl+x:shortcuts\n").unwrap();
    wait_activity(&guard, "idle", Duration::from_secs(8));

    let permission = "\u{25c6} Bash sed -n '1,40p' init.lua\n\u{2502} \u{276f} 1 Yes, allow once\n\u{2502}   2 No, reject (type to add feedback)\n\u{2502}     Yes, and don't ask again for anything (always-approve mode)\n";
    fs::write(&ctl, format!("\u{2736} Pondering\u{2026}\n{permission}")).unwrap();
    wait_activity(&guard, "blocked", Duration::from_secs(5));
    must(guard.run(&["stop", "agent"]));
}

#[test]
fn the_screen_tells_working_waiting_and_idle() {
    let guard = Guard::new(None);
    let ctl = screen_pane(&guard);
    // A still screen settles to idle.
    let idle = wait_activity(&guard, "idle", Duration::from_secs(10));
    assert_eq!(idle["source"], "screen", "{idle}");
    assert_eq!(idle["confidence"], "medium", "{idle}");

    fs::write(&ctl, "> fix it\n\n* Thinking... (12s - esc to interrupt)").unwrap();
    wait_activity(&guard, "working", Duration::from_secs(5));

    fs::write(&ctl, "Bash command\n  cargo test\nDo you want to proceed?\n> 1. Yes\n  2. No").unwrap();
    wait_activity(&guard, "blocked", Duration::from_secs(5));

    fs::write(&ctl, "> ").unwrap();
    wait_activity(&guard, "idle", Duration::from_secs(8));

    // The Claude Code permission box is waiting, even while a line above
    // it keeps changing and its footer says "Esc to cancel".
    let permission = "\u{256d}\u{2500}\u{2500}\u{256e}\n\u{2502} \u{25a1} Permission\n\u{2502} Test prompt: may I run `sudo launchctl kickstart -k system/x`?\n\u{2502} \u{276f} 1. Allow\n\u{2502}   2. Deny\n\u{2502}   3. Ask again later\n\u{2502}   4. Type something.\n\u{2502}   5. Chat about this\n\u{2570}\u{2500}\u{2500}\u{256f}\n  Enter to select \u{b7} \u{2191}/\u{2193} to navigate \u{b7} Esc to cancel";
    let start = Instant::now();
    let mut tick = 0;
    let mut last = Value::Null;
    while start.elapsed() < Duration::from_secs(4) {
        tick += 1;
        fs::write(&ctl, format!("tick {tick}\n{permission}")).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        last = guard.pane("agent");
        assert_ne!(last["activity"], "working", "permission box read as working: {last}");
    }
    assert_eq!(last["activity"], "blocked", "{last}");

    // A screen the agent keeps changing, with no marker, is working.
    let start = Instant::now();
    let mut seen_working = false;
    let mut tick = 0;
    while start.elapsed() < Duration::from_secs(5) && !seen_working {
        tick += 1;
        fs::write(&ctl, format!("streaming output {tick}")).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        seen_working = guard.pane("agent")["activity"] == "working";
    }
    assert!(seen_working, "a moving screen never showed working");
    fs::write(&ctl, "> ").unwrap();
    wait_activity(&guard, "idle", Duration::from_secs(8));

    // Typing echo is not work.
    for word in ["a", "b", "c", "d"] {
        must(guard.run(&["send", "agent", "--", word]));
        std::thread::sleep(Duration::from_millis(300));
        let now = guard.pane("agent");
        assert_ne!(now["activity"], "working", "typing echo counted as work: {now}");
    }
    must(guard.run(&["stop", "agent"]));
}

/// Bird was called Herd: the old on/off flag is read (never written) until
/// Bird has its own, and a pre-rename daemon's agents move to birdd.
#[test]
fn the_old_herd_config_is_read_and_its_agents_move_over() {
    let guard = Guard::new(None);
    // The flag: drop Bird's own config, leave only an old Herd one.
    let cfg = guard.base.join("cfg");
    fs::remove_dir_all(cfg.join("bird")).unwrap();
    fs::create_dir_all(cfg.join("herd")).unwrap();
    fs::write(cfg.join("herd/config.json"), "{\"enabled\":true}\n").unwrap();
    let status: Value = serde_json::from_slice(&must(guard.run(&["status", "--json"])).stdout).unwrap();
    assert_eq!(status["enabled"], true, "{status}");
    must(guard.run(&["config", "sounds", "off"]));
    assert!(cfg.join("bird/config.json").exists(), "the first write goes to bird/");
    let own = fs::read_to_string(cfg.join("bird/config.json")).unwrap();
    assert!(own.contains("\"enabled\":true"), "it starts from the old keys: {own}");
    assert_eq!(fs::read_to_string(cfg.join("herd/config.json")).unwrap(), "{\"enabled\":true}\n");

    // A daemon that answers on an old `herd.sock`.
    let old_rt = guard.base.join("old-rt");
    fs::create_dir_all(&old_rt).unwrap();
    let old = |args: &[&str]| {
        let mut cmd = guard.command();
        cmd.env("BIRD_RUNTIME_DIR", &old_rt);
        must(cmd.args(args).output().unwrap())
    };
    old(&["run", "mig", "--", "/bin/sh", "-c", "echo MIG-UP; exec sleep 60"]);
    let old_pid: Value = serde_json::from_slice(&old(&["status", "--json"]).stdout).unwrap();
    let old_pid = old_pid["pid"].as_u64().unwrap();
    std::os::unix::fs::symlink(old_rt.join("bird.sock"), old_rt.join("herd.sock")).unwrap();
    let mut cmd = guard.command();
    cmd.env("HERD_RUNTIME_DIR", &old_rt);
    let status = must(cmd.args(["status"]).output().unwrap());
    assert!(String::from_utf8_lossy(&status.stdout).contains("before the rename"), "{}", explain(&status));
    let mut cmd = guard.command();
    cmd.env("HERD_RUNTIME_DIR", &old_rt);
    let out = must(cmd.args(["daemon", "restart", "--json"]).output().unwrap());
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!pid_alive(old_pid), "the old daemon stopped");
    assert!(body["panes"].to_string().contains("\"mig\""), "{body}");
    wait_screen(&guard, "mig", "MIG-UP");
    must(guard.run(&["stop", "mig"]));
}

#[test]
fn show_last_screen_is_a_setting_for_the_cli_and_the_socket() {
    use std::io::{BufRead, BufReader, Write};
    let guard = Guard::new(None);
    let get = |guard: &Guard| -> Value {
        let out = must(guard.run(&["config", "--json"]));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(get(&guard)["show_last_screen"], true, "on by default");
    let text = must(guard.run(&["config"]));
    assert!(String::from_utf8_lossy(&text.stdout).contains("show_last_screen: on"));

    let off = must(guard.run(&["config", "show_last_screen", "off", "--json"]));
    let body: Value = serde_json::from_slice(&off.stdout).unwrap();
    assert_eq!(body["show_last_screen"], false, "{body}");
    assert_eq!(body["enabled"], true, "other keys are kept: {body}");
    let file = fs::read_to_string(guard.base.join("cfg/bird/config.json")).unwrap();
    assert!(file.contains("\"show_last_screen\":false"), "{file}");
    assert!(!guard.run(&["config", "show_last_screen", "maybe"]).status.success());
    assert!(!guard.run(&["config", "bogus", "on"]).status.success());

    // The JSON API: config.get and config.set.
    must(guard.run(&["daemon", "start"]));
    let out = must(guard.run(&["socket-path"]));
    let socket = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let call = |line: &str| -> Value {
        let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream.write_all(line.as_bytes()).unwrap();
        stream.write_all(b"\n").unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    };
    let got = call(r#"{"id":1,"method":"config.get","params":{}}"#);
    assert_eq!(got["result"]["show_last_screen"], false, "{got}");
    let set = call(r#"{"id":2,"method":"config.set","params":{"key":"show_last_screen","value":true}}"#);
    assert_eq!(set["result"]["show_last_screen"], true, "{set}");
    assert_eq!(get(&guard)["show_last_screen"], true);
    let bad = call(r#"{"id":3,"method":"config.set","params":{"key":"enabled","value":false}}"#);
    assert!(bad.get("error").is_some(), "enabled is not set this way: {bad}");
    let bad = call(r#"{"id":4,"method":"config.set","params":{"key":"show_last_screen","value":"no"}}"#);
    assert!(bad.get("error").is_some(), "{bad}");
    must(guard.run(&["daemon", "stop"]));
}

// Bots reach this machine through one-shot, non-interactive shell calls:
// `zsh -c '...'`, no TTY, no stdin. These tests run the bot commands exactly
// that way.

impl Guard {
    /// Run `bird ARGS` as a bot does: through zsh, stdin closed, no TTY.
    fn zsh(&self, args: &str) -> Output {
        self.zsh_command(args).output().unwrap()
    }

    fn zsh_command(&self, args: &str) -> Command {
        let mut cmd = Command::new("/bin/zsh");
        cmd.arg("-c")
            .arg(format!("'{}' {args}", self.bird.display()))
            .stdin(Stdio::null())
            .env("BIRD_RUNTIME_DIR", self.base.join("rt"))
            .env("XDG_CONFIG_HOME", self.base.join("cfg"))
            .env("XDG_DATA_HOME", self.base.join("data"))
            .env("CLAUDE_CONFIG_DIR", self.base.join("claude-home"))
            .env("GROK_HOME", self.base.join("grok-home"))
            .env("CODEX_HOME", self.base.join("codex-home"))
            .env_remove("BIRD_EXITED_KEEP_MS")
            .env_remove("HERD_RUNTIME_DIR");
        for key in LIVE_DAEMON_VARS {
            cmd.env_remove(key);
        }
        cmd
    }

    fn zsh_json(&self, args: &str) -> Value {
        let out = self.zsh(args);
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {args}: {}", explain(&out)))
    }
}

/// A stand-in `claude` that draws whatever the test writes to `ctl` and
/// logs every line it receives to `inbox`.
fn scripted_claude(guard: &Guard, name: &str) -> (PathBuf, PathBuf) {
    let dir = guard.base.join("bin");
    fs::create_dir_all(&dir).unwrap();
    let ctl = guard.base.join(format!("{name}.ctl"));
    let inbox = guard.base.join(format!("{name}.inbox"));
    fs::write(&ctl, CLAUDE_IDLE).unwrap();
    fs::write(&inbox, "").unwrap();
    let path = dir.join("claude");
    let script = format!(
        "#!/bin/sh\nstty -echo\n( last=; while :; do s=$(cat '{ctl}'); if [ \"$s\" != \"$last\" ]; then printf '\\033[2J\\033[H%s' \"$s\"; last=$s; fi; sleep 0.1; done ) &\nwhile IFS= read -r line; do printf '%s\\n' \"$line\" >> '{inbox}'; done\n",
        ctl = ctl.display(),
        inbox = inbox.display()
    );
    fs::write(&path, script).unwrap();
    let _ = Command::new("/bin/chmod").args(["755"]).arg(&path).status();
    must(guard.run(&["run", name, "--", path.to_str().unwrap()]));
    (ctl, inbox)
}

const CLAUDE_IDLE: &str = " ▐▛███▜▌   Claude Code v2.1.331\n\n────────────────────────────────────────\n❯ \n────────────────────────────────────────\n  ? for shortcuts";

fn wait_inbox(inbox: &PathBuf, want: &str) {
    wait_for(&format!("agent got {want:?}"), Duration::from_secs(10), || {
        let got = fs::read_to_string(inbox).unwrap_or_default();
        (!got.lines().any(|l| l == want)).then_some(got)
    });
}

#[test]
fn a_bot_drives_claude_from_working_to_waiting_to_answered_to_idle() {
    let guard = Guard::new(None);
    let (ctl, inbox) = scripted_claude(&guard, "cl");
    wait_for("idle", Duration::from_secs(10), || {
        let s = guard.zsh_json("state cl --json");
        (s["state"] != "idle").then(|| s.to_string())
    });
    let agents = guard.zsh_json("agents --json");
    assert_eq!(agents[0]["name"], "cl", "{agents}");
    assert_eq!(agents[0]["agent"], "claude", "{agents}");
    assert_eq!(agents[0]["state"], "idle", "{agents}");
    let events0 = guard.zsh_json("events --json");
    let cursor0 = events0["cursor"].as_str().unwrap().to_string();

    // The prompt: working, then a permission question. `--until idle` comes
    // back early when the agent asks.
    let bot = {
        let bird = guard.bird.clone();
        let base = guard.base.clone();
        std::thread::spawn(move || {
            let g = Guard { bird, base, keep_ms: None };
            let out = g.zsh("prompt cl 'count to 3' --wait --until idle --timeout 20s --json");
            std::mem::forget(g);
            out
        })
    };
    wait_inbox(&inbox, "count to 3");
    // Mid-turn: a second prompt is refused, never typed into the agent.
    let busy = guard.zsh("prompt cl 'and again' --json");
    assert!(!busy.status.success());
    let err: Value = serde_json::from_slice(&busy.stdout).unwrap();
    assert_eq!(err["error"]["code"], "busy", "{err}");
    for glyph in ["✶", "✻", "✽", "✶"] {
        fs::write(&ctl, format!("❯ count to 3\n\n{glyph} Pondering…\n\n────────\n❯ \n────────")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
    fs::write(
        &ctl,
        "❯ count to 3\n\n⏺ Bash(seq 1 3)\n╭────────────────────────────────────╮\n│ Bash command                       │\n│   seq 1 3                          │\n│ Do you want to proceed?            │\n│ ❯ 1. Yes                           │\n│   2. No, and tell Claude what to do │\n╰────────────────────────────────────╯\n  Enter to select · ↑/↓ to navigate · Esc to cancel",
    )
    .unwrap();
    let out = bot.join().unwrap();
    let waited: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", explain(&out)));
    assert_eq!(waited["state"], "waiting", "{waited}");
    assert!(waited.get("timed_out").is_none(), "{waited}");
    assert_eq!(waited["question"]["options"][0], json_pair(1, "Yes"), "{waited}");
    assert_eq!(waited["question"]["text"], "Bash command\nseq 1 3\nDo you want to proceed?", "{waited}");
    assert!(!inbox_has(&inbox, "and again"), "the refused prompt never reached the agent");

    // While waiting: a prompt is refused, pending lists the question.
    let refused = guard.zsh("prompt cl 'hello' --json");
    let err: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(err["error"]["code"], "waiting", "{err}");
    let pending = guard.zsh_json("pending --json");
    assert_eq!(pending[0]["name"], "cl", "{pending}");
    assert_eq!(pending[0]["question"]["options"][1], json_pair(2, "No, and tell Claude what to do"), "{pending}");
    let bad = guard.zsh("answer cl maybe --json");
    assert!(!bad.status.success(), "no option is guessed");

    // The answer: the menu wants Enter after the number, so Enter follows.
    let bot = {
        let bird = guard.bird.clone();
        let base = guard.base.clone();
        std::thread::spawn(move || {
            let g = Guard { bird, base, keep_ms: None };
            let out = g.zsh("answer cl yes --wait --until idle --timeout 20s --json");
            std::mem::forget(g);
            out
        })
    };
    let start = Instant::now();
    while !inbox_has(&inbox, "1") {
        if start.elapsed() > Duration::from_secs(10) || bot.is_finished() {
            let out = bot.join().unwrap();
            panic!("the answer never reached the agent: {}", explain(&out));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    fs::write(
        &ctl,
        "❯ count to 3\n\n⏺ Bash(seq 1 3)\n  ⎿  1\n     2\n     3\n\n⏺ 1, 2, 3\n\n✻ Brewed for 2s · done 8:33 AM\n\n────────────────────────────────────────\n❯ \n────────────────────────────────────────\n  ? for shortcuts",
    )
    .unwrap();
    let out = bot.join().unwrap();
    let done: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", explain(&out)));
    assert_eq!(done["state"], "idle", "{done}");
    assert_eq!(done["chose"], 1, "{done}");
    assert_eq!(done["reply"], "Bash(seq 1 3)\n  ⎿  1\n     2\n     3\n\n1, 2, 3", "{done}");
    let reply = guard.zsh_json("reply cl --json");
    assert_eq!(reply["reply"], done["reply"], "{reply}");
    let not_waiting = guard.zsh("answer cl 1 --json");
    let err: Value = serde_json::from_slice(&not_waiting.stdout).unwrap();
    assert_eq!(err["error"]["code"], "not_waiting", "{err}");

    // Events since the first cursor: idle -> working -> waiting -> working -> idle.
    let events = guard.zsh_json(&format!("events --since {cursor0} --json"));
    let seen: Vec<&str> = events["events"].as_array().unwrap().iter().map(|e| e["to"].as_str().unwrap()).collect();
    assert_eq!(seen, ["working", "waiting", "working", "idle"], "{events}");
    let none = guard.zsh_json(&format!("events --since {} --json", events["cursor"].as_str().unwrap()));
    assert_eq!(none["events"], json_empty(), "{none}");
    let other = guard.zsh_json("events --since 0.0 --json");
    assert_eq!(other["reset"], true, "a cursor from another daemon run starts over: {other}");

    // Cursors: a read gives what is new since the cursor and a cursor that
    // stops where the bottom chrome (input box, footer) starts.
    let state = guard.zsh_json("state cl --json");
    let cursor = state["cursor"].as_u64().unwrap();
    let all = guard.zsh_json("read cl --since 0 --json");
    assert_eq!(all["cursor"].as_u64().unwrap(), cursor, "{all}");
    assert!(all["lines"].as_array().unwrap().iter().any(|l| l == "⏺ 1, 2, 3"), "{all}");
    let footer = ["❯", "  ? for shortcuts", "────────────────────────────────────────"];
    assert!(!all["lines"].as_array().unwrap().iter().any(|l| footer.contains(&l.as_str().unwrap())), "no input box or footer: {all}");
    let again = guard.zsh_json(&format!("read cl --since {cursor} --json"));
    assert_eq!(again["cursor"].as_u64().unwrap(), cursor, "nothing new: the cursor stays: {again}");
    assert_eq!(again["lines"], json_empty(), "nothing new, nothing repeated: {again}");
    fs::write(
        &ctl,
        "❯ count to 3\n\n⏺ Bash(seq 1 3)\n  ⎿  1\n     2\n     3\n\n⏺ 1, 2, 3\n\n⏺ A late note.\n\n────────────────────────────────────────\n❯ \n────────────────────────────────────────\n  ? for shortcuts",
    )
    .unwrap();
    wait_for("the late note", Duration::from_secs(5), || {
        let next = guard.zsh_json(&format!("read cl --since {cursor} --json"));
        let lines = next["lines"].as_array().unwrap();
        let fresh = lines.iter().any(|l| l == "⏺ A late note.")
            && !lines.iter().any(|l| l == "⏺ 1, 2, 3" || l == "  ? for shortcuts" || l == "❯");
        (!fresh).then(|| next.to_string())
    });
    must(guard.run(&["stop", "cl"]));
}

fn json_pair(n: u64, label: &str) -> Value {
    serde_json::json!([n, label])
}

fn json_empty() -> Value {
    serde_json::json!([])
}

fn inbox_has(inbox: &PathBuf, want: &str) -> bool {
    fs::read_to_string(inbox).unwrap_or_default().lines().any(|l| l == want)
}

/// Another client (a bot polling, the Neovim float) may start birdd again
/// while `bird daemon restart` waits for the old one to stop. The restart
/// still succeeds and says so; the agents come back.
#[test]
fn daemon_restart_succeeds_while_other_clients_start_birdd() {
    let guard = Guard::new(None);
    must(guard.run(&["run", "busy", "--", "/bin/sh", "-c", "echo UP; exec sleep 60"]));
    wait_screen(&guard, "busy", "UP");
    let old_pid = guard.zsh_json("status --json")["pid"].as_u64().unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let poller = {
        let stop = stop.clone();
        let bird = guard.bird.clone();
        let base = guard.base.clone();
        std::thread::spawn(move || {
            let g = Guard { bird, base, keep_ms: None };
            while !stop.load(Ordering::Relaxed) {
                let _ = g.run(&["daemon", "start"]);
                std::thread::sleep(Duration::from_millis(20));
            }
            std::mem::forget(g);
        })
    };
    let out = guard.run(&["daemon", "restart", "--json"]);
    stop.store(true, Ordering::Relaxed);
    poller.join().unwrap();
    assert!(out.status.success(), "{}", explain(&out));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["status"], "running", "{body}");
    assert_ne!(body["pid"].as_u64().unwrap(), old_pid, "{body}");
    assert!(!pid_alive(old_pid), "the old birdd is gone");
    wait_screen(&guard, "busy", "UP");
    must(guard.run(&["stop", "busy"]));
}

// Webhook notifications, against a local mock server. -----------------------

#[derive(Clone, Debug)]
struct Hit {
    headers: Vec<String>,
    body: Value,
    at: Instant,
}

/// A tiny HTTP server on 127.0.0.1: records each request, answers with the
/// next status from `statuses` (200 once they run out).
struct Mock {
    port: u16,
    hits: std::sync::Arc<std::sync::Mutex<Vec<Hit>>>,
    statuses: std::sync::Arc<std::sync::Mutex<Vec<u16>>>,
}

impl Mock {
    fn start() -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let statuses = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (h, st) = (hits.clone(), statuses.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut headers = Vec::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let line = line.trim_end().to_string();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                    headers.push(line);
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let code = {
                    let mut s = st.lock().unwrap();
                    if s.is_empty() { 200 } else { s.remove(0) }
                };
                h.lock().unwrap().push(Hit {
                    headers,
                    body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                    at: Instant::now(),
                });
                let mut out = stream;
                let _ = write!(out, "HTTP/1.1 {code} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        Self { port, hits, statuses }
    }

    fn hits(&self) -> Vec<Hit> {
        self.hits.lock().unwrap().clone()
    }

    fn events(&self, event: &str) -> Vec<Hit> {
        self.hits().into_iter().filter(|h| h.body["event"] == event).collect()
    }

    fn wait_event(&self, event: &str, count: usize, limit: Duration) -> Vec<Hit> {
        wait_for(&format!("{count} {event} POST(s)"), limit, || {
            let got = self.events(event);
            (got.len() < count).then(|| format!("{:?}", self.hits().iter().map(|h| h.body.clone()).collect::<Vec<_>>()))
        });
        self.events(event)
    }
}

const SECRET: &str = "tok-SECRET-4f2a";

fn webhook_setup(guard: &Guard, mock: &Mock) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let secret = guard.base.join("webhook-secret");
    fs::write(&secret, format!("{SECRET}\n")).unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    let url = format!("http://127.0.0.1:{}/hook", mock.port);
    must(guard.run(&["config", "notify.url", &url]));
    must(guard.run(&["config", "notify.secret_file", secret.to_str().unwrap()]));
    must(guard.run(&["notify", "on"]));
    secret
}

#[test]
fn webhook_notify_is_a_switch_that_starts_off() {
    use std::os::unix::fs::PermissionsExt;
    let guard = Guard::new(None);
    let mock = Mock::start();
    let secret = guard.base.join("webhook-secret");
    must(guard.run(&["config", "notify.secret_file", secret.to_str().unwrap()]));
    let off = guard.zsh_json("notify status --json");
    assert_eq!(
        (off["enabled"].clone(), off["url"].clone(), off["secret"].clone()),
        (Value::Bool(false), "unset".into(), "missing".into()),
        "{off}"
    );
    assert_eq!(off["delivery"]["queued"], 0, "{off}");

    // Refused without a url, then without a usable secret; it stays off.
    let refused = guard.zsh("notify on");
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("notify.url"), "{refused:?}");
    let url = format!("http://127.0.0.1:{}/hook", mock.port);
    must(guard.run(&["config", "notify.url", &url]));
    let refused = guard.zsh("notify on");
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("missing"), "{refused:?}");
    fs::write(&secret, format!("{SECRET}\n")).unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!guard.zsh("notify on").status.success());
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();

    // Off, with everything ready: status never shows the url or the secret,
    // a test is still sent (and says notify is off), a note is refused.
    let shown = guard.zsh("notify status");
    let text = String::from_utf8_lossy(&shown.stdout).to_string();
    assert!(text.contains("notify: off") && text.contains("url: set") && text.contains("secret: ok"), "{text}");
    assert!(!text.contains("127.0.0.1") && !text.contains(SECRET), "{text}");
    let status = String::from_utf8_lossy(&guard.zsh("status").stdout).to_string();
    assert!(status.contains("notify: off"), "{status}");
    let test = guard.zsh_json("notify test --json");
    assert_eq!((test["sent"].clone(), test["enabled"].clone()), (Value::Bool(true), Value::Bool(false)), "{test}");
    let human = String::from_utf8_lossy(&guard.zsh("notify test").stdout).to_string();
    assert!(human.contains("notify is off"), "{human}");
    assert_eq!(mock.events("test").len(), 2);
    let note = guard.zsh("notify 'not while off' --agent a --json");
    assert!(!note.status.success());
    assert!(String::from_utf8_lossy(&[note.stdout.clone(), note.stderr.clone()].concat()).contains("notify is off"), "{note:?}");

    // On, then a note goes out; off again keeps the url and the secret file.
    let on = guard.zsh_json("notify on --json");
    assert_eq!(on["enabled"], true, "{on}");
    assert!(String::from_utf8_lossy(&guard.zsh("status").stdout).contains("notify: on"));
    guard.zsh_json("notify 'now on' --agent a --json");
    mock.wait_event("notify", 1, Duration::from_secs(5));
    let off = guard.zsh_json("notify off --json");
    assert_eq!(
        (off["enabled"].clone(), off["url"].clone(), off["secret"].clone()),
        (Value::Bool(false), "set".into(), "ok".into()),
        "{off}"
    );
    assert_eq!(off["delivery"]["sent"], 1, "delivery health: {off}");
    assert!(secret.exists());
    let cfg: Value = serde_json::from_slice(&guard.zsh("config --json").stdout).unwrap();
    assert_eq!(cfg["notify"]["url"], url.as_str(), "{cfg}");
    assert_eq!(cfg["notify"]["enabled"], false, "{cfg}");
}

#[test]
fn webhooks_wake_a_bot_on_waiting_done_and_notes() {
    use std::os::unix::fs::PermissionsExt;
    let guard = Guard::new(None);
    let mock = Mock::start();
    let secret = webhook_setup(&guard, &mock);
    must(guard.run(&["config", "notify.hold_s", "0.5"]));
    must(guard.run(&["config", "notify.agent_gap_s", "0"]));
    must(guard.run(&["inbox", "on"]));

    // The test event: bearer secret, JSON, and the secret shown nowhere.
    let test = guard.zsh_json("notify test --json");
    assert_eq!(test["sent"], true, "{test}");
    let hit = &mock.events("test")[0];
    assert!(hit.headers.iter().any(|h| h == &format!("Authorization: Bearer {SECRET}")), "{:?}", hit.headers);
    assert!(hit.headers.iter().any(|h| h.eq_ignore_ascii_case("content-type: application/json")), "{:?}", hit.headers);
    let shown = guard.zsh("config --json");
    let cfg: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(cfg["notify"]["secret"], "ok", "{cfg}");
    assert!(!String::from_utf8_lossy(&shown.stdout).contains(SECRET));

    // A secret file others can read: refused, with a warning, nothing sent.
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
    let refused = guard.zsh("notify test --json");
    assert!(!refused.status.success());
    let text = String::from_utf8_lossy(&refused.stdout).to_string();
    assert!(text.contains("0600") && !text.contains(SECRET), "{text}");
    assert_eq!(mock.events("test").len(), 1);
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();

    // A Claude pane asks a question: one `waiting` POST with the question.
    let (ctl, _inbox) = scripted_claude(&guard, "cl");
    wait_for("idle", Duration::from_secs(10), || {
        let s = guard.zsh_json("state cl --json");
        (s["state"] != "idle").then(|| s.to_string())
    });
    // The person's prompt starts the turn its `done` ends.
    guard.zsh_json("prompt cl 'deploy it' --json");
    let menu = "❯ deploy it\n\n⏺ Bash(make deploy)\n╭──────────────────────────╮\n│ Do you want to proceed?  │\n│ ❯ 1. Yes                 │\n│   2. No                  │\n╰──────────────────────────╯\n  Enter to select · ↑/↓ to navigate";
    fs::write(&ctl, menu).unwrap();
    let waiting = mock.wait_event("waiting", 1, Duration::from_secs(10));
    let body = &waiting[0].body;
    assert_eq!(body["name"], "cl", "{body}");
    assert_eq!(body["agent"], "claude", "{body}");
    assert_eq!(body["to"], "waiting", "{body}");
    assert_eq!(body["question"]["options"], serde_json::json!([[1, "Yes"], [2, "No"]]), "{body}");
    // The reply to the prompt, cut before the question's box.
    assert_eq!(body["reply_tail"], "Bash(make deploy)", "no box edge left over: {body}");
    assert!(body["ts"].as_u64().is_some() && body["cursor"].as_u64().is_some(), "{body}");
    // The inbox has the same event, question included; the body names it.
    let seq = body["inbox"].as_u64().expect("an inbox number");
    let entry = guard.zsh_json(&format!("inbox --since {} --json", seq - 1))["entries"][0].clone();
    assert_eq!((entry["kind"].clone(), entry["name"].clone()), ("waiting".into(), "cl".into()), "{entry}");
    assert_eq!(entry["question"]["options"], body["question"]["options"], "{entry}");
    assert_eq!(entry["agent"], "claude", "{entry}");

    // Flapping: waiting for less than the hold sends nothing.
    must(guard.run(&["config", "notify.hold_s", "5"]));
    for screen in ["spin", "menu", "spin"] {
        let start = Instant::now();
        let mut tick = 0;
        while start.elapsed() < Duration::from_millis(1500) {
            tick += 1;
            let text = if screen == "menu" { menu.to_string() } else { format!("❯ deploy it\n\n✶ Deploying… {tick}") };
            fs::write(&ctl, text).unwrap();
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    // Done: working -> idle, held 5 s, with the reply tail.
    fs::write(&ctl, "❯ deploy it\n\n⏺ Deployed to staging.\n\n✻ Baked for 9s · done\n\n────────\n❯ \n────────\n  ? for shortcuts").unwrap();
    let done = mock.wait_event("done", 1, Duration::from_secs(15));
    assert_eq!(mock.events("waiting").len(), 1, "a short waiting is not sent");
    assert_eq!(done[0].body["from"], "working", "{}", done[0].body);
    assert!(done[0].body["reply_tail"].as_str().unwrap().contains("Deployed to staging."), "{}", done[0].body);
    assert!(done[0].body["question"].is_null());

    // A note from (or for) an agent.
    must(guard.run(&["config", "notify.hold_s", "0.5"]));
    let note = guard.zsh_json("notify 'build finished: 3 warnings' --agent cl --json");
    assert_eq!(note["queued"], true, "{note}");
    let notes = mock.wait_event("notify", 1, Duration::from_secs(5));
    assert_eq!(notes[0].body["text"], "build finished: 3 warnings");
    assert_eq!(notes[0].body["name"], "cl");

    // From inside a pane, with no --agent: the note is named after that pane.
    // Exactly as an agent in a pane runs it: no env added. The pane's
    // BIRD_SOCKET points bird notify at this daemon.
    let script = format!("'{}' notify 'hello from inside'; exec sleep 30", guard.bird.display());
    must(guard.run(&["run", "inner", "--", "/bin/sh", "-c", &script]));
    let notes = mock.wait_event("notify", 2, Duration::from_secs(8));
    assert_eq!(notes[1].body["text"], "hello from inside", "{}", screen_text(&guard, "inner"));
    assert_eq!(notes[1].body["name"], "inner", "{}", notes[1].body);
    // birdd samples states every 500 ms: let it see the pane alive first,
    // or its exit is its first state and there is no transition to send.
    wait_for("birdd to see inner", Duration::from_secs(5), || {
        let ev = guard.zsh_json("events --since 0 --json");
        (!ev["events"].as_array().unwrap().iter().any(|e| e["name"] == "inner")).then(|| ev.to_string())
    });
    must(guard.run(&["stop", "inner"]));

    // Exited.
    must(guard.run(&["stop", "cl"]));
    let exited = mock.wait_event("exited", 2, Duration::from_secs(8));
    assert!(exited.iter().any(|h| h.body["name"] == "cl"), "{:?}", exited.iter().map(|h| h.body.clone()).collect::<Vec<_>>());

    let log = fs::read_to_string(guard.base.join("rt/birdd.log")).unwrap_or_default();
    assert!(log.contains("notify_sent") && !log.contains(SECRET), "{log}");
}

#[test]
fn webhooks_retry_network_errors_and_respect_rate_limits() {
    let guard = Guard::new(None);
    let mock = Mock::start();
    webhook_setup(&guard, &mock);
    must(guard.run(&["config", "notify.agent_gap_s", "3"]));
    must(guard.run(&["config", "notify.max_per_hour", "2"]));
    must(guard.run(&["daemon", "start"]));

    // A 500 is retried (after about 2 s); the same body arrives again.
    mock.statuses.lock().unwrap().push(500);
    guard.zsh_json("notify first --agent a --json");
    let first = mock.wait_event("notify", 2, Duration::from_secs(8));
    assert_eq!(first[0].body, first[1].body);
    assert!(first[1].at.duration_since(first[0].at) >= Duration::from_millis(1500));

    // Per agent: one POST per 3 s; the next waits its turn.
    guard.zsh_json("notify second --agent a --json");
    let both = mock.wait_event("notify", 3, Duration::from_secs(8));
    assert!(both[2].at.duration_since(first[0].at) >= Duration::from_millis(2500), "the gap is kept");

    // Per hour: 2 sent already (the retry was one send); a third is dropped.
    guard.zsh_json("notify third --agent b --json");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(mock.events("notify").len(), 3, "over the hourly limit nothing more is sent");
    let log = fs::read_to_string(guard.base.join("rt/birdd.log")).unwrap_or_default();
    assert!(log.contains("notify_retry") && log.contains("why=rate"), "{log}");
}

// The inbox (see inbox.rs). ---------------------------------------------------

#[test]
fn inbox_is_a_switch_that_starts_off_and_keeps_numbered_entries() {
    use std::os::unix::fs::PermissionsExt;
    let guard = Guard::new(None);
    let inbox = |args: &str| guard.zsh_json(&format!("inbox {args} --json"));
    let wait_latest = |n: u64| {
        wait_for(&format!("inbox entry {n}"), Duration::from_secs(5), || {
            let q = guard.zsh_json("inbox --since 0 --json");
            (q["latest"].as_u64() != Some(n)).then(|| q.to_string())
        })
    };

    // Off by default: nothing kept, status and config say off, a note is refused.
    let st = inbox("status");
    assert_eq!(st["enabled"], false, "{st}");
    assert_eq!((st["latest"].clone(), st["unread"].clone()), (Value::from(0), Value::from(0)), "{st}");
    assert!(String::from_utf8_lossy(&guard.zsh("status").stdout).contains("inbox: off"));
    assert_eq!(guard.zsh_json("status --json")["inbox"], false);
    let cfg = guard.zsh_json("config --json");
    assert_eq!(cfg["inbox"], serde_json::json!({"enabled": false, "max_entries": 1000}), "{cfg}");
    assert!(!guard.zsh("notify 'nobody hears this' --agent a --json").status.success());

    // On (notify stays off): a note is recorded in the inbox only.
    assert_eq!(inbox("on")["enabled"], true);
    assert!(String::from_utf8_lossy(&guard.zsh("status").stdout).contains("inbox: on"));
    let note = guard.zsh_json("notify 'build is green' --agent a --json");
    assert_eq!((note["inbox"].clone(), note["notify"].clone()), (Value::Bool(true), Value::Bool(false)), "{note}");
    wait_latest(1);
    let q = inbox("--since 0");
    let e = &q["entries"][0];
    assert_eq!((e["seq"].clone(), e["kind"].clone(), e["name"].clone()), (Value::from(1), "notify".into(), "a".into()), "{q}");
    assert_eq!(e["text"], "build is green");
    assert!(e["ts"].as_u64().is_some(), "{e}");
    let dir = guard.base.join("data/bird/inbox");
    let mode = |p: &std::path::Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&dir), mode(&dir.join("entries.jsonl"))), (0o700, 0o600));

    // Unread, ack, and the human view.
    assert_eq!(inbox("--unread")["entries"].as_array().unwrap().len(), 1);
    assert_eq!(inbox("ack 1")["acked"], 1);
    assert_eq!(mode(&dir.join("ack")), 0o600);
    assert_eq!(inbox("--unread")["entries"], serde_json::json!([]));
    assert_eq!(inbox("status")["unread"], 0);
    let text = String::from_utf8_lossy(&guard.zsh("inbox").stdout).to_string();
    assert!(text.contains("#1 ") && text.contains("a notify: build is green"), "{text}");

    // Numbers keep rising across a daemon restart.
    must(guard.run(&["daemon", "stop"]));
    must(guard.run(&["daemon", "start"]));
    guard.zsh_json("notify again --agent a --json");
    wait_latest(2);
    assert_eq!(inbox("--since 1")["entries"][0]["text"], "again");

    // Off: nothing more is recorded, entries are kept.
    assert_eq!(inbox("off")["enabled"], false);
    assert!(!guard.zsh("notify 'not recorded' --agent a --json").status.success());
    std::thread::sleep(Duration::from_millis(500));
    let q = inbox("--since 0");
    assert_eq!((q["latest"].clone(), q["enabled"].clone()), (Value::from(2), Value::Bool(false)), "{q}");

    // Size: a bounded setting.
    must(guard.run(&["config", "inbox.max_entries", "50"]));
    assert_eq!(inbox("status")["max_entries"], 50);
    assert!(!guard.zsh("config inbox.max_entries 3").status.success());

    // With notify on too: the webhook body carries the inbox number.
    let mock = Mock::start();
    webhook_setup(&guard, &mock);
    inbox("on");
    guard.zsh_json("notify 'for the bot' --agent a --json");
    let hits = mock.wait_event("notify", 1, Duration::from_secs(5));
    assert_eq!(hits[0].body["inbox"], 3, "{}", hits[0].body);
    assert_eq!(inbox("--since 2")["entries"][0]["text"], "for the bot");
}

#[test]
fn help_json_describes_every_command() {
    let guard = Guard::new(None);
    let help = guard.zsh_json("help --json");
    let names: Vec<&str> = help["commands"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    for want in ["inbox", "answer", "prompt", "notify", "agents", "help"] {
        assert!(names.contains(&want), "{want}: {names:?}");
    }
    let one = guard.zsh_json("help inbox --json");
    assert_eq!(one["name"], "inbox");
    assert!(one["example"].as_str().unwrap().starts_with("bird inbox"), "{one}");
    let text = String::from_utf8_lossy(&guard.zsh("help answer").stdout).to_string();
    assert!(text.starts_with("bird answer <name>"), "{text}");
    let human = String::from_utf8_lossy(&guard.zsh("help").stdout).to_string();
    assert!(human.starts_with("bird — headless agent panes"), "{human}");
    assert!(!guard.zsh("help nosuch").status.success());
}

#[test]
fn inbox_entries_go_with_a_removed_agent_and_stay_through_exit_and_restart() {
    let guard = Guard::new(None);
    let entries = || guard.zsh_json("inbox --since 0 --limit 1000 --json")["entries"].as_array().unwrap().clone();
    let of = |name: &str| entries().into_iter().filter(|e| e["name"] == name).count();
    let wait_count = |name: &str, n: usize| {
        wait_for(&format!("{n} entries for {name}"), Duration::from_secs(8), || {
            let got = of(name);
            (got != n).then(|| format!("{got}: {:?}", entries()))
        })
    };
    must(guard.run(&["inbox", "on"]));
    for name in ["keep", "gone"] {
        must(guard.run(&["run", name, "--", "/bin/sh", "-c", "exec sleep 60"]));
    }
    guard.zsh_json("notify 'for keep' --agent keep --json");
    guard.zsh_json("notify 'for gone' --agent gone --json");
    guard.zsh_json("notify 'no pane' --agent free --json");
    wait_count("keep", 1);
    wait_count("gone", 1);
    wait_count("free", 1);
    let id = guard.pane("keep")["id"].as_str().unwrap().to_string();
    assert!(entries().iter().any(|e| e["name"] == "keep" && e["id"] == id.as_str()), "{:?}", entries());
    assert!(entries().iter().any(|e| e["name"] == "free" && e["id"].is_null()), "{:?}", entries());

    // A plain stop (exit) keeps the entries.
    must(guard.run(&["stop", "keep"]));
    must(guard.run(&["stop", "gone"]));
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!((of("keep"), of("gone")), (1, 1));

    // Remove is for good: that agent's entries are deleted, nobody else's.
    let removed = guard.zsh_json("remove gone --json");
    assert_eq!(removed["inbox_deleted"], 1, "{removed}");
    assert_eq!((of("gone"), of("keep"), of("free")), (0, 1, 1));

    // A daemon restart keeps them; entries of a pane it no longer
    // remembers are pruned on start, entries without a pane id stay.
    let latest = guard.zsh_json("inbox status --json")["latest"].as_u64().unwrap();
    must(guard.run(&["daemon", "stop"]));
    let file = guard.base.join("data/bird/inbox/entries.jsonl");
    let mut text = fs::read_to_string(&file).unwrap();
    text.push_str(&format!("{{\"seq\":{},\"ts\":1,\"id\":\"no-such-pane\",\"name\":\"ghost\",\"kind\":\"done\"}}\n", latest + 1));
    fs::write(&file, text).unwrap();
    assert_eq!(of("ghost"), 1);
    must(guard.run(&["daemon", "start"]));
    wait_count("ghost", 0);
    assert_eq!((of("keep"), of("free")), (1, 1));
    // The plain view counts kept entries, even though the pruned ghost
    // left `latest` above every kept number.
    let newest = guard.zsh_json("inbox --limit 1 --json");
    assert_eq!(newest["entries"].as_array().map(Vec::len), Some(1), "{newest}");
    let log = fs::read_to_string(guard.base.join("rt/birdd.log")).unwrap_or_default();
    assert!(log.contains("inbox_prune") && log.contains("inbox_forget"), "{log}");

    // Clear by hand: by the pane's new name after a rename (its id
    // matches), then everything. Numbers keep rising.
    must(guard.run(&["rename", "keep", "kept"]));
    let cleared = guard.zsh_json("inbox clear kept --json");
    assert_eq!(cleared["cleared"], 1, "{cleared}");
    assert_eq!((of("keep"), of("free")), (0, 1));
    let cleared = guard.zsh_json("inbox clear --json");
    assert_eq!(cleared["cleared"], 1, "{cleared}");
    assert_eq!(cleared["latest"], latest + 1, "latest never goes back: {cleared}");
    assert!(entries().is_empty());
    guard.zsh_json("notify after --agent free --json");
    wait_count("free", 1);
    assert_eq!(entries()[0]["seq"], latest + 2, "{:?}", entries());
    let text = String::from_utf8_lossy(&guard.zsh("inbox clear free").stdout).to_string();
    assert_eq!(text.trim(), "cleared: 1");
}

/// A scripted agent named `program` (so Bird treats it as that agent): it
/// draws the text in `<name>.ctl` and appends each line it reads to
/// `<name>.inbox`.
fn scripted_agent(guard: &Guard, name: &str, program: &str, first: &str) -> (PathBuf, PathBuf) {
    let dir = guard.base.join(format!("bin-{name}"));
    fs::create_dir_all(&dir).unwrap();
    let ctl = guard.base.join(format!("{name}.ctl"));
    let inbox = guard.base.join(format!("{name}.inbox"));
    fs::write(&ctl, first).unwrap();
    fs::write(&inbox, "").unwrap();
    let path = dir.join(program);
    let script = format!(
        "#!/bin/sh\nstty -echo\n( last=; while :; do s=$(cat '{ctl}'); if [ \"$s\" != \"$last\" ]; then printf '\\033[2J\\033[H%s' \"$s\"; last=$s; fi; sleep 0.1; done ) &\nwhile IFS= read -r line; do printf '%s\\n' \"$line\" >> '{inbox}'; done\n",
        ctl = ctl.display(),
        inbox = inbox.display()
    );
    fs::write(&path, script).unwrap();
    let _ = Command::new("/bin/chmod").args(["755"]).arg(&path).status();
    must(guard.run(&["run", name, "--", path.to_str().unwrap()]));
    (ctl, inbox)
}

const GROK_IDLE: &str = " ╭──────────────────────────────────────╮\n │ ❯                                    │\n ╰──────────────── Grok 4.7 (high) ─────╯\n Ctrl+x:shortcuts";
const GROK_QUESTION: &str = include_str!("fixtures/grok-question.txt");

fn wait_state(guard: &Guard, name: &str, want: &str) -> Value {
    let mut last = Value::Null;
    wait_for(want, Duration::from_secs(10), || {
        last = guard.zsh_json(&format!("state {name} --json"));
        (last["state"] != want).then(|| last.to_string())
    });
    last
}

/// Grok's radio question, from a real screen: the question is read with its
/// id, options, and free-text field; stale, ambiguous, and wrong-kind
/// answers are refused; an option and a free-text answer reach the agent,
/// and the reply says the question moved on.
#[test]
fn grok_question_by_number_and_by_free_text() {
    let guard = Guard::new(None);
    let (ctl, inbox) = scripted_agent(&guard, "gq", "grok", GROK_IDLE);
    wait_state(&guard, "gq", "idle");
    fs::write(&ctl, GROK_QUESTION).unwrap();
    let st = wait_state(&guard, "gq", "waiting");
    let q = &st["question"];
    assert_eq!(q["text"], "Did you hear the birdd sound?", "{st}");
    assert_eq!(q["options"], serde_json::json!([[1, "Yes"], [2, "No"]]), "{st}");
    assert_eq!(q["free_text"]["key"], "z", "{st}");
    assert_eq!(q["multi"], false, "{st}");
    assert_eq!(q["choices"][0]["about"], "Yes, I heard the birdd sound.", "{st}");
    let id = q["id"].as_str().unwrap().to_string();
    let pending = guard.zsh_json("pending --json");
    assert_eq!(pending[0]["question"]["id"], id.as_str(), "{pending}");

    let err = |cmd: &str| -> String {
        let out = guard.zsh(cmd);
        assert!(!out.status.success(), "{cmd}: {}", explain(&out));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["error"]["code"].as_str().unwrap_or("").to_string()
    };
    assert_eq!(err("answer gq 1 --question 000000000000 --json"), "stale_question");
    assert_eq!(err("answer gq 1,2 --json"), "invalid_request");
    assert_eq!(err("answer gq z --json"), "invalid_request");
    assert_eq!(err("answer gq maybe --json"), "invalid_request");
    assert_eq!(fs::read_to_string(&inbox).unwrap(), "", "nothing reached the agent");

    // By label: 1 goes out; the radio fills; Enter follows; the card goes.
    let bot = {
        let (bird, base) = (guard.bird.clone(), guard.base.clone());
        let cmd = format!("answer gq yes --question {id} --json");
        std::thread::spawn(move || {
            let g = Guard { bird, base, keep_ms: None };
            let out = g.zsh(&cmd);
            std::mem::forget(g);
            out
        })
    };
    std::thread::sleep(Duration::from_millis(250));
    fs::write(&ctl, GROK_QUESTION.replace("1 (○) Yes", "1 (●) Yes")).unwrap();
    wait_inbox(&inbox, "1");
    fs::write(&ctl, GROK_IDLE).unwrap();
    let out = bot.join().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", explain(&out)));
    assert_eq!(v["chose"], 1, "{v}");
    assert_eq!(v["label"], "Yes", "{v}");
    assert_eq!(v["enter"], true, "{v}");
    assert_eq!(v["advanced"], true, "{v}");
    assert_eq!(v["question"], id.as_str(), "{v}");

    // Free text: z opens the field, the text is typed, Enter submits.
    wait_state(&guard, "gq", "idle");
    fs::write(&ctl, GROK_QUESTION).unwrap();
    wait_state(&guard, "gq", "waiting");
    let bot = {
        let (bird, base) = (guard.bird.clone(), guard.base.clone());
        std::thread::spawn(move || {
            let g = Guard { bird, base, keep_ms: None };
            let out = g.zsh("answer gq --text 'only a little' --json");
            std::mem::forget(g);
            out
        })
    };
    wait_inbox(&inbox, "zonly a little");
    fs::write(&ctl, GROK_IDLE).unwrap();
    let out = bot.join().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", explain(&out)));
    assert_eq!(v["chose"], "z", "{v}");
    assert_eq!(v["text"], true, "{v}");
    assert_eq!(v["advanced"], true, "{v}");
}

/// Named keys: letters, digits, and navigation keys reach the pane; an
/// unknown name sends nothing at all.
#[test]
fn named_keys_cover_letters_digits_and_navigation() {
    let guard = Guard::new(None);
    must(guard.run(&["run", "k", "--", "/bin/sh", "-c", "stty raw -echo; od -An -c"]));
    std::thread::sleep(Duration::from_millis(300));
    let bad = guard.zsh("keys k a Nope --json");
    assert!(!bad.status.success());
    let ok = guard.zsh_json("keys k a 7 Space PageUp S-Tab C-l --json");
    assert_eq!(ok["bytes"], 1 + 1 + 1 + 4 + 3 + 1, "{ok}");
}

/// Turns: a prompt returns a turn id; state, wait --turn, reply, and the
/// done inbox entry all name it, and a screen-judged end says `screen`.
#[test]
fn a_prompt_returns_a_turn_that_wait_reply_and_done_reference() {
    let guard = Guard::new(None);
    must(guard.run(&["inbox", "on"]));
    let (ctl, inbox) = scripted_claude(&guard, "tc");
    wait_state(&guard, "tc", "idle");
    let sent = guard.zsh_json("prompt tc 'count to 2' --json");
    assert_eq!(sent["turn"], 1, "{sent}");
    wait_inbox(&inbox, "count to 2");
    let st = guard.zsh_json("state tc --json");
    assert_eq!(st["turn"]["id"], 1, "{st}");
    assert_eq!(st["turn"]["done"], false, "{st}");
    let waiter = {
        let (bird, base) = (guard.bird.clone(), guard.base.clone());
        std::thread::spawn(move || {
            let g = Guard { bird, base, keep_ms: None };
            let out = g.zsh("wait tc --turn 1 --timeout 20s --json");
            std::mem::forget(g);
            out
        })
    };
    for glyph in ["✶", "✻", "✽", "✶"] {
        fs::write(&ctl, format!("❯ count to 2\n\n{glyph} Pondering…\n\n────────\n❯ \n────────")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
    fs::write(&ctl, "❯ count to 2\n\n⏺ 1, 2\n\n✻ Brewed for 2s · done 8:33 AM\n\n────────────────────────────────────────\n❯ \n────────────────────────────────────────\n  ? for shortcuts").unwrap();
    let out = waiter.join().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", explain(&out)));
    assert_eq!(v["state"], "idle", "{v}");
    assert!(v.get("timed_out").is_none(), "{v}");
    assert_eq!(v["turn"]["id"], 1, "{v}");
    assert_eq!(v["turn"]["done"], true, "{v}");
    assert_eq!(v["turn"]["done_by"], "screen", "no hook: a guess from the screen");
    assert_eq!(v["reply"], "1, 2", "{v}");
    let reply = guard.zsh_json("reply tc --json");
    assert_eq!(reply["turn"]["id"], 1, "{reply}");
    // The done inbox entry names the turn and how its end was known.
    wait_for("done entry", Duration::from_secs(10), || {
        let got = guard.zsh_json("inbox --since 0 --json");
        let done = got["entries"].as_array().and_then(|e| e.iter().find(|x| x["kind"] == "done").cloned());
        match done {
            Some(d) if d["turn"] == 1 && d["done_by"] == "screen" => None,
            other => Some(format!("{other:?}")),
        }
    });
    let next = guard.zsh_json("prompt tc 'again' --json");
    assert_eq!(next["turn"], 2, "{next}");
}

/// Hooks are off by default and switch per agent; off removes only Bird's
/// entries; status reports health from the last hook the daemon heard.
#[test]
fn hooks_switch_per_agent_and_report_health() {
    let guard = Guard::new(None);
    must(guard.run(&["run", "h", "--", "/bin/sh", "-c", "sleep 30"]));
    let st = guard.zsh_json("hooks status --json");
    assert_eq!(st.as_array().unwrap().len(), 3, "{st}");
    for item in st.as_array().unwrap() {
        assert_eq!(item["on"], false, "off by default: {item}");
        assert_eq!(item["health"], "off", "{item}");
    }
    // Someone else's settings survive on and off.
    let claude = guard.base.join("claude-home");
    fs::create_dir_all(&claude).unwrap();
    fs::write(claude.join("settings.json"), r#"{"model":"keep-me","hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}]}}"#).unwrap();
    let on = guard.zsh_json("hooks on claude --json");
    assert_eq!(on["on"], true, "{on}");
    assert_eq!(on["changed"], true, "{on}");
    assert!(on["backup"].is_string(), "{on}");
    let on_grok = guard.zsh_json("hooks on grok --json");
    assert_eq!(on_grok["on"], true, "{on_grok}");
    assert!(guard.base.join("grok-home/hooks/bird.json").is_file());
    let st = guard.zsh_json("hooks status claude --json");
    assert_eq!(st[0]["health"], "no_events_yet", "{st}");
    // A grok hook arrives (from outside any pane): health says so.
    let mut hook = guard.command();
    hook.args(["hook", "grok"]).stdin(Stdio::piped()).stdout(Stdio::null());
    let mut child = hook.spawn().unwrap();
    use std::io::Write as _;
    child.stdin.take().unwrap().write_all(br#"{"hook_event_name":"SessionStart","session_id":"s1","cwd":"/tmp"}"#).unwrap();
    child.wait().unwrap();
    let st = guard.zsh_json("hooks status grok --json");
    assert_eq!(st[0]["last_event"], "SessionStart", "{st}");
    assert_eq!(st[0]["health"], "no_pane_matched", "{st}");
    // Off: only Bird's entries go; grok's own file is removed.
    let off = guard.zsh_json("hooks off claude --json");
    assert_eq!(off["on"], false, "{off}");
    let after: Value = serde_json::from_str(&fs::read_to_string(claude.join("settings.json")).unwrap()).unwrap();
    assert_eq!(after["model"], "keep-me");
    assert_eq!(after["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
    assert_eq!(after["hooks"].as_object().unwrap().len(), 1, "{after}");
    guard.zsh_json("hooks off grok --json");
    assert!(!guard.base.join("grok-home/hooks/bird.json").exists());
    let again = guard.zsh_json("hooks off grok --json");
    assert_eq!(again["changed"], false, "{again}");
    assert!(!guard.base.join("codex-home/hooks.json").exists(), "codex untouched");
}

/// Wake-ups survive a daemon restart: a question whose POST failed is kept
/// on disk and sent by the next daemon with the same event id. A question
/// is never dropped for the hourly limit. Delivery health shows in notify
/// status; replay sends inbox entries again; inbox --wait long-polls.
#[test]
fn questions_are_queued_on_disk_and_survive_a_restart() {
    let guard = Guard::new(None);
    let mock = Mock::start();
    webhook_setup(&guard, &mock);
    must(guard.run(&["inbox", "on"]));
    must(guard.run(&["config", "notify.max_per_hour", "1"]));
    must(guard.run(&["config", "notify.hold_s", "0.5"]));
    must(guard.run(&["daemon", "start"]));
    // The hour's one POST goes to a note.
    guard.zsh_json("notify 'uses the budget' --agent a --json");
    mock.wait_event("notify", 1, Duration::from_secs(8));
    // A question, over the hourly limit, and its first POST fails.
    mock.statuses.lock().unwrap().push(503);
    let (ctl, _inbox) = scripted_agent(&guard, "gq", "grok", GROK_IDLE);
    wait_state(&guard, "gq", "idle");
    fs::write(&ctl, GROK_QUESTION).unwrap();
    let first = mock.wait_event("waiting", 1, Duration::from_secs(10));
    let eid = first[0].body["event_id"].as_str().unwrap().to_string();
    assert_eq!(first[0].body["question"]["text"], "Did you hear the birdd sound?", "{:?}", first[0].body);
    let queue = guard.base.join("data/bird/inbox/outbox.jsonl");
    wait_for("the failed question queued on disk", Duration::from_secs(5), || {
        let text = fs::read_to_string(&queue).unwrap_or_default();
        (!text.contains(&eid)).then_some(text)
    });
    assert!(!fs::read_to_string(&queue).unwrap().contains(SECRET), "no secret on disk");
    let st = guard.zsh_json("notify status --json");
    assert_eq!(st["delivery"]["queued_waiting"], 1, "{st}");
    assert_eq!(st["delivery"]["ok"], false, "{st}");
    // Restart before the retry: the next daemon sends it, same event id.
    must(guard.run(&["daemon", "stop"]));
    must(guard.run(&["daemon", "start"]));
    let again = mock.wait_event("waiting", 2, Duration::from_secs(15));
    assert_eq!(again[1].body["event_id"], eid.as_str(), "the same delivery");
    wait_for("queue empty", Duration::from_secs(5), || queue.exists().then(|| "still queued".to_string()));
    let st = guard.zsh_json("notify status --json");
    assert_eq!(st["delivery"]["queued"], 0, "{st}");
    assert_eq!(st["delivery"]["ok"], true, "{st}");
    assert!(st["delivery"]["sent"].as_u64().unwrap() >= 2, "{st}");
    assert_eq!(st["delivery"]["dropped"], 0, "{st}");
    let human = String::from_utf8_lossy(&guard.zsh("notify status").stdout).to_string();
    assert!(human.contains("delivery: ok") && !human.contains("127.0.0.1"), "{human}");
    let log = fs::read_to_string(guard.base.join("rt/birdd.log")).unwrap_or_default();
    assert!(log.contains("notify_over_rate") && log.contains("notify_requeued"), "{log}");

    // Replay: inbox entries are POSTed again, marked replay, new ids.
    let before = mock.hits().len();
    let r = guard.zsh_json("notify replay --since 0 --json");
    assert!(r["queued"].as_u64().unwrap() >= 2, "{r}");
    wait_for("replayed", Duration::from_secs(8), || (mock.hits().len() < before + 2).then(|| format!("{}", mock.hits().len())));
    let replayed: Vec<Hit> = mock.hits().into_iter().filter(|h| h.body["replay"] == true).collect();
    assert!(replayed.iter().any(|h| h.body["event"] == "waiting" && h.body["event_id"] != eid.as_str()), "replay has new ids");

    // inbox --wait: nothing new comes back empty after the wait.
    let latest = guard.zsh_json("inbox status --json")["latest"].as_u64().unwrap();
    let waited = guard.zsh_json(&format!("inbox --since {latest} --wait 600ms --json"));
    assert_eq!(waited["timed_out"], true, "{waited}");
    assert_eq!(waited["entries"], serde_json::json!([]));
}

/// `done` is one per finished turn: a screen that moves and goes still
/// after a start, a resume, a redraw, or a daemon restart is no turn, and
/// panes Bird stops to relaunch them do not report `exited`.
#[test]
fn done_only_ends_a_real_turn_once_and_restarts_stay_quiet() {
    let guard = Guard::new(None);
    let mock = Mock::start();
    webhook_setup(&guard, &mock);
    must(guard.run(&["inbox", "on"]));
    must(guard.run(&["config", "notify.hold_s", "0.3"]));
    must(guard.run(&["config", "notify.agent_gap_s", "0"]));
    let (ctl, inbox) = scripted_claude(&guard, "cl");
    wait_state(&guard, "cl", "idle");
    let spin = |n: usize| {
        for tick in 0..n {
            fs::write(&ctl, format!("❯ old task\n\n✶ Redrawing… {tick}")).unwrap();
            std::thread::sleep(Duration::from_millis(150));
        }
        fs::write(&ctl, CLAUDE_IDLE).unwrap();
    };
    let still = |guard: &Guard| {
        wait_state(guard, "cl", "idle");
        std::thread::sleep(Duration::from_millis(1500));
    };
    // A redraw with no prompt: working, then idle, but no `done`.
    spin(12);
    still(&guard);
    // An attach (the app opening its preview) resizes the pane, and the
    // agent redraws for the new size: no `working`, no `done`.
    let cursor = guard.zsh_json("events --json")["cursor"].as_str().unwrap().to_string();
    for (cols, rows) in [("100", "30"), ("140", "40")] {
        let mut child = guard
            .command()
            .args(["attach", "cl", "--observe", "--cols", cols, "--rows", rows])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        fs::write(&ctl, format!("{CLAUDE_IDLE}\n redrawn for {cols}x{rows}")).unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        let _ = child.kill();
        let _ = child.wait();
    }
    still(&guard);
    let after = guard.zsh_json(&format!("events --since {cursor} --json"));
    assert!(!after["events"].as_array().unwrap().iter().any(|e| e["to"] == "working"), "a resize redraw is not work: {after}");
    let events = guard.zsh_json("events --since 0 --json");
    assert!(events["events"].as_array().unwrap().iter().any(|e| e["to"] == "working"), "the redraw looked like work: {events}");
    assert!(mock.events("done").is_empty(), "no turn, no done: {:?}", mock.hits().iter().map(|h| h.body.clone()).collect::<Vec<_>>());

    // A prompt: exactly one `done`, for its turn.
    let turn = guard.zsh_json("prompt cl 'count to ten' --json")["turn"].as_u64().unwrap();
    wait_inbox(&inbox, "count to ten");
    spin(8);
    let done = mock.wait_event("done", 1, Duration::from_secs(10));
    assert_eq!(done[0].body["turn"]["id"], turn, "{}", done[0].body);
    // The same turn, redrawn later (an hour later in the field): not again.
    spin(12);
    still(&guard);
    assert_eq!(mock.events("done").len(), 1, "one done per turn");

    // Enter typed by a person counts as a turn too.
    guard.zsh_json("send cl --json -- 'by hand'");
    guard.zsh_json("keys cl Enter --json");
    wait_inbox(&inbox, "by hand");
    spin(8);
    mock.wait_event("done", 2, Duration::from_secs(10));

    // restart --stop: the old process's exit is not an event, the new one
    // starting up is not a done.
    must(guard.run(&["restart", "cl", "--stop"]));
    wait_state(&guard, "cl", "idle");
    spin(8);
    still(&guard);
    // A daemon restart: the same.
    must(guard.run(&["daemon", "restart"]));
    wait_state(&guard, "cl", "idle");
    spin(8);
    still(&guard);
    assert!(mock.events("exited").is_empty(), "{:?}", mock.events("exited").iter().map(|h| h.body.clone()).collect::<Vec<_>>());
    assert_eq!(mock.events("done").len(), 2, "{:?}", mock.events("done").iter().map(|h| h.body.clone()).collect::<Vec<_>>());
    let kinds: Vec<Value> = guard.zsh_json("inbox --since 0 --json")["entries"].as_array().unwrap().iter().map(|e| e["kind"].clone()).collect();
    assert_eq!(kinds, vec![Value::from("done"), Value::from("done")], "the inbox too");

    // A stop the person asked for still reports exited.
    must(guard.run(&["stop", "cl"]));
    mock.wait_event("exited", 1, Duration::from_secs(8));
}

/// The field case: Claude ends a turn while a background shell still runs
/// ("done 10:52 PM · 1 shell still running"). When the shell ends, Claude
/// wakes up on its own, works, and goes idle again. That second
/// working-to-idle change is a turn of its own (kind `self`) and sends
/// exactly one `done`, to the webhook and the inbox alike.
#[test]
fn an_agent_waking_itself_after_a_background_shell_sends_one_done_for_that_turn() {
    let guard = Guard::new(None);
    let mock = Mock::start();
    webhook_setup(&guard, &mock);
    must(guard.run(&["inbox", "on"]));
    must(guard.run(&["config", "notify.hold_s", "0.3"]));
    must(guard.run(&["config", "notify.agent_gap_s", "0"]));
    let (ctl, inbox) = scripted_claude(&guard, "bg");
    wait_state(&guard, "bg", "idle");
    let bodies = |mock: &Mock| mock.events("done").iter().map(|h| h.body.clone()).collect::<Vec<_>>();

    // The prompt's turn starts the suite in the background and ends with
    // the shell still running: one done, for that turn.
    let turn = guard.zsh_json("prompt bg 'run the suite' --json")["turn"].as_u64().unwrap();
    wait_inbox(&inbox, "run the suite");
    let head = "❯ run the suite\n\n⏺ Bash(cargo test)\n  ⎿  Running in the background (↓ to manage)\n\n";
    for glyph in ["✶", "✻", "✽", "✶"] {
        fs::write(&ctl, format!("{head}{glyph} Pondering…\n\n────────\n❯ \n────────\n  1 shell")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
    fs::write(
        &ctl,
        format!("{head}⏺ The suite runs in the background.\n\n✻ Worked for 3s · done 10:52 PM · 1 shell still running\n\n────────\n❯ \n────────\n  1 shell"),
    )
    .unwrap();
    let done = mock.wait_event("done", 1, Duration::from_secs(10));
    assert_eq!((done[0].body["turn"]["id"].as_u64(), done[0].body["turn"]["kind"].as_str()), (Some(turn), Some("prompt")), "{}", done[0].body);
    // Idle while the shell runs: nothing more.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(mock.events("done").len(), 1, "{:?}", bodies(&mock));

    // The shell ends; Claude wakes up by itself, works, and goes idle.
    let woke = format!("{head}⏺ The suite runs in the background.\n\n⏺ Background command \"cargo test\" completed (exit code 0)\n\n");
    for glyph in ["✶", "✻", "✽", "✶", "✻"] {
        fs::write(&ctl, format!("{woke}{glyph} Reading…\n\n────────\n❯ \n────────")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
    fs::write(
        &ctl,
        format!("{woke}⏺ All 412 tests passed.\n\n✻ Worked for 5s · done 10:57 PM\n\n────────\n❯ \n────────\n  ? for shortcuts"),
    )
    .unwrap();
    let done = mock.wait_event("done", 2, Duration::from_secs(15));
    let body = &done[1].body;
    assert_eq!((body["name"].as_str(), body["agent"].as_str()), (Some("bg"), Some("claude")), "{body}");
    assert_eq!((body["from"].as_str(), body["to"].as_str()), (Some("working"), Some("idle")), "{body}");
    assert_eq!(body["turn"]["id"].as_u64(), Some(turn + 1), "a turn of its own: {body}");
    assert_eq!(body["turn"]["kind"], "self", "{body}");
    assert_eq!((body["turn"]["done"].as_bool(), body["done_by"].as_str()), (Some(true), Some("screen")), "{body}");
    assert!(body["reply_tail"].as_str().unwrap_or("").contains("All 412 tests passed."), "{body}");
    assert!(body["inbox"].as_u64().is_some() && body["event_id"].as_str().is_some(), "{body}");

    // Exactly one per idle change: the still screen sends nothing more.
    std::thread::sleep(Duration::from_millis(2000));
    assert_eq!(mock.events("done").len(), 2, "{:?}", bodies(&mock));
    let st = guard.zsh_json("state bg --json");
    assert_eq!((st["state"].as_str(), st["turn"]["kind"].as_str(), st["turn"]["done"].as_bool()), (Some("idle"), Some("self"), Some(true)), "{st}");
    let entries = guard.zsh_json("inbox --since 0 --json")["entries"].clone();
    let got: Vec<(Value, Value)> = entries.as_array().unwrap().iter().map(|e| (e["kind"].clone(), e["turn"].clone())).collect();
    assert_eq!(got, vec![(Value::from("done"), Value::from(turn)), (Value::from("done"), Value::from(turn + 1))], "the inbox too: {entries}");
    must(guard.run(&["stop", "bg"]));
}

/// The `done` events sent so far: (webhook POSTs, inbox entries).
fn dones(guard: &Guard, mock: &Mock) -> (usize, usize) {
    let entries = guard.zsh_json("inbox --since 0 --json");
    let recorded = entries["entries"].as_array().unwrap().iter().filter(|e| e["kind"] == "done").count();
    (mock.events("done").len(), recorded)
}

/// Background notes never make a turn out of a spinner, and a turn is not
/// over while its output still comes with its spinner gone. With old
/// background output on screen and a footer that still counts a shell, a
/// spinner and then output streaming with no spinner is no turn: no done,
/// even once it stops. When the shell ends ("1 shell" leaves the footer as
/// Claude wakes up), that turn sends one done, only after its output stops.
#[test]
fn background_notes_fake_no_turn_and_a_self_turn_ends_once_its_output_stops() {
    let guard = Guard::new(None);
    let mock = Mock::start();
    webhook_setup(&guard, &mock);
    must(guard.run(&["inbox", "on"]));
    must(guard.run(&["config", "notify.hold_s", "0.3"]));
    must(guard.run(&["config", "notify.agent_gap_s", "0"]));
    let (ctl, _) = scripted_claude(&guard, "review");
    wait_state(&guard, "review", "idle");
    let old = "Old output: Running in the background\n\n";

    // The shell still runs: a spinner, then output streaming with no spinner.
    fs::write(&ctl, format!("{old}❯ \n  1 shell")).unwrap();
    wait_state(&guard, "review", "idle");
    std::thread::sleep(Duration::from_secs(1));
    fs::write(&ctl, format!("{old}✶ Reading…\n\n❯ \n  1 shell")).unwrap();
    wait_state(&guard, "review", "working");
    for n in 0..12 {
        fs::write(&ctl, format!("{old}Streaming result {n}\n\n❯ \n  1 shell")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
    assert_eq!(dones(&guard, &mock), (0, 0), "no completion while output still streams");
    wait_state(&guard, "review", "idle");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(dones(&guard, &mock), (0, 0), "nothing ended (the footer still counts the shell): no turn");

    // The shell ends: "1 shell" leaves the footer in the frame Claude's
    // spinner appears. Its turn goes on while output streams with no
    // spinner, and sends one done once that output stops.
    let head = format!("{old}⏺ Background command \"cargo test\" completed (exit code 0)\n\n");
    fs::write(&ctl, format!("{head}✶ Reading…\n\n❯ ")).unwrap();
    wait_for("a self turn", Duration::from_secs(5), || {
        let st = guard.zsh_json("state review --json");
        (st["turn"]["kind"] != "self").then(|| st.to_string())
    });
    for n in 0..12 {
        fs::write(&ctl, format!("{head}Streaming result {n}\n\n❯ ")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
    assert_eq!(dones(&guard, &mock), (0, 0), "the turn goes on while its output comes");
    let done = mock.wait_event("done", 1, Duration::from_secs(10));
    let body = &done[0].body;
    assert_eq!((body["turn"]["kind"].as_str(), body["done_by"].as_str()), (Some("self"), Some("screen")), "{body}");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(dones(&guard, &mock), (1, 1), "one done for the turn");
    must(guard.run(&["stop", "review"]));
}

/// A turn is not over when only its spinner is gone for a moment (a partial
/// redraw) with old background text on screen, even after a working phase
/// long enough that no recent output protects the gap: the background note
/// does not skip the grace after the turn's last sign of work. Output then
/// resumes, and the turn sends one done once it stops.
#[test]
fn a_spinner_gone_for_a_moment_does_not_end_a_turn_next_to_background_text() {
    let guard = Guard::new(None);
    let mock = Mock::start();
    webhook_setup(&guard, &mock);
    must(guard.run(&["inbox", "on"]));
    must(guard.run(&["config", "notify.hold_s", "0.3"]));
    must(guard.run(&["config", "notify.agent_gap_s", "0"]));
    let (ctl, _) = scripted_claude(&guard, "review");
    wait_state(&guard, "review", "idle");
    let old = "Old output: Running in the background\n\n";
    fs::write(&ctl, format!("{old}❯ \n  1 shell")).unwrap();
    wait_state(&guard, "review", "idle");
    std::thread::sleep(Duration::from_secs(1));
    // The shell ends as Claude wakes up: a self turn, its spinner on screen
    // for 3.5 s with no new output.
    fs::write(&ctl, format!("{old}✶ Reading…\n\n❯ ")).unwrap();
    wait_state(&guard, "review", "working");
    std::thread::sleep(Duration::from_millis(3500));
    // A partial redraw drops only the spinner for 0.9 s; then output resumes.
    fs::write(&ctl, format!("{old}❯ ")).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    for n in 0..12 {
        fs::write(&ctl, format!("{old}Streaming result {n}\n\n❯ \n  1 shell")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
    assert_eq!(dones(&guard, &mock), (0, 0), "no done while the turn goes on");
    let done = mock.wait_event("done", 1, Duration::from_secs(10));
    assert_eq!(done[0].body["turn"]["kind"], "self", "{}", done[0].body);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(dones(&guard, &mock), (1, 1), "one done for the turn");
    must(guard.run(&["stop", "review"]));
}

/// A stand-in agent that, like Codex, redraws for seconds (3.5 s, in
/// frames) whenever its terminal size changes, and otherwise draws `ctl`.
fn slow_redraw_agent(guard: &Guard, name: &str, program: &str, idle: &str) -> PathBuf {
    let dir = guard.base.join(format!("bin-{name}"));
    fs::create_dir_all(&dir).unwrap();
    let ctl = guard.base.join(format!("{name}.ctl"));
    fs::write(&ctl, idle).unwrap();
    let path = dir.join(program);
    let script = format!(
        "#!/bin/sh\nstty -echo\n( last=; size=$(stty size </dev/tty); while :; do now=$(stty size </dev/tty); if [ \"$now\" != \"$size\" ]; then size=$now; i=0; while [ $i -lt 14 ]; do printf '\\033[2J\\033[H~ reflow %s frame %s\\n%s' \"$size\" $i \"$(cat '{ctl}')\"; i=$((i+1)); sleep 0.25; done; last=; fi; s=$(cat '{ctl}'); if [ \"$s\" != \"$last\" ]; then printf '\\033[2J\\033[H%s' \"$s\"; last=$s; fi; sleep 0.1; done ) &\nwhile IFS= read -r line; do :; done\n",
        ctl = ctl.display()
    );
    fs::write(&path, script).unwrap();
    let _ = Command::new("/bin/chmod").args(["755"]).arg(&path).status();
    must(guard.run(&["run", name, "--", path.to_str().unwrap()]));
    ctl
}

const CODEX_IDLE: &str = "╭───────────────────────────────────────╮\n│ >_ OpenAI Codex (v0.130.0)            │\n╰───────────────────────────────────────╯\n\n› Ask Codex to do anything\n\n  gpt-5.5 high · 80% left · ~/herd";

/// Scrolling the app's agent list previews each agent: its pane is resized
/// and the agent redraws for the new size, for seconds with Codex. That is
/// never `working`, for claude, codex, and grok alike; a real spinner
/// afterwards still is.
#[test]
fn previewing_agents_never_shows_working_for_any_harness() {
    let guard = Guard::new(None);
    let agents = [("pc", "claude", CLAUDE_IDLE), ("px", "codex", CODEX_IDLE), ("pg", "grok", GROK_IDLE)];
    let ctls: Vec<PathBuf> = agents.iter().map(|(n, p, idle)| slow_redraw_agent(&guard, n, p, idle)).collect();
    for (n, p, _) in &agents {
        let st = wait_state(&guard, n, "idle");
        assert_eq!(st["agent"], *p, "{st}");
    }
    std::thread::sleep(Duration::from_secs(4));
    let cursor = guard.zsh_json("events --json")["cursor"].as_str().unwrap().to_string();
    // Scroll the list twice: each agent previewed in turn, at a new size.
    let mut reflowed = std::collections::HashSet::new();
    for (cols, rows) in [("100", "30"), ("132", "41")] {
        for (n, _, _) in &agents {
            let mut child = guard
                .command()
                .args(["attach", n, "--observe", "--cols", cols, "--rows", rows])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            std::thread::sleep(Duration::from_millis(500));
            if guard.zsh_json(&format!("read {n} --json")).to_string().contains("~ reflow") {
                reflowed.insert(n.to_string());
            }
            std::thread::sleep(Duration::from_millis(300));
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    // Long enough for every redraw to finish and settle.
    std::thread::sleep(Duration::from_secs(7));
    let after = guard.zsh_json(&format!("events --since {cursor} --json"));
    let busy: Vec<&Value> = after["events"].as_array().unwrap().iter().filter(|e| e["to"] != "idle").collect();
    assert!(busy.is_empty(), "a preview redraw is not work: {after}");
    assert_eq!(reflowed.len(), 3, "every agent redrew for its preview: {reflowed:?}");
    // Real work still shows: each agent's own spinner line.
    let spin = ["✻ Thinking… (3s · esc to interrupt)", "• Working (3s • esc to interrupt)", "⠋ Thinking… esc to interrupt"];
    for (((n, _, idle), ctl), line) in agents.iter().zip(&ctls).zip(spin) {
        fs::write(ctl, format!("{line}\n{idle}")).unwrap();
        wait_state(&guard, n, "working");
    }
}

/// Several bots: routes by pane name (the url as fallback), a read cursor
/// per bot, claims that refuse other bots' input, and the input guards.
#[test]
fn several_bots_routes_cursors_claims_and_guards() {
    use std::os::unix::fs::PermissionsExt;
    let guard = Guard::new(None);
    let main = Mock::start();
    let ops = Mock::start();
    webhook_setup(&guard, &main);
    must(guard.run(&["inbox", "on"]));
    let ops_secret = guard.base.join("ops-secret");
    fs::write(&ops_secret, "ops-SECRET\n").unwrap();
    fs::set_permissions(&ops_secret, fs::Permissions::from_mode(0o600)).unwrap();
    let ops_url = format!("http://127.0.0.1:{}/ops", ops.port);
    let added = guard.zsh_json(&format!("notify route add ops --match 'claude-*' --url {ops_url} --secret-file '{}' --json", ops_secret.display()));
    assert_eq!(added[0]["url"], "set", "{added}");
    let listed = String::from_utf8_lossy(&guard.zsh("notify route list").stdout).to_string();
    assert!(listed.contains("ops: claude-*") && !listed.contains("127.0.0.1"), "{listed}");
    assert!(!guard.zsh("config --json").stdout.windows(5).any(|w| w == b"/ops\""), "route urls never shown");
    must(guard.run(&["daemon", "start"]));
    guard.zsh_json("notify 'for ops' --agent claude-x --json");
    guard.zsh_json("notify 'for everyone' --agent grok-y --json");
    let got = ops.wait_event("notify", 1, Duration::from_secs(8));
    assert_eq!(got[0].body["text"], "for ops");
    assert_eq!(got[0].body["route"], "ops");
    assert!(got[0].headers.iter().any(|h| h.to_lowercase() == "authorization: bearer ops-secret"), "the route's own secret");
    let got = main.wait_event("notify", 1, Duration::from_secs(8));
    assert_eq!(got[0].body["text"], "for everyone");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(main.events("notify").len(), 1, "claude-x went to its route only");

    // A read cursor per bot.
    wait_for("two entries", Duration::from_secs(5), || {
        let q = guard.zsh_json("inbox --since 0 --json");
        (q["entries"].as_array().map(Vec::len) != Some(2)).then(|| q.to_string())
    });
    assert_eq!(guard.zsh_json("inbox ack 1 --bot alpha --json")["acked"], 1);
    assert_eq!(guard.zsh_json("inbox --unread --bot alpha --json")["entries"].as_array().unwrap().len(), 1);
    assert_eq!(guard.zsh_json("inbox --unread --bot beta --json")["entries"].as_array().unwrap().len(), 2);
    assert_eq!(guard.zsh_json("inbox --unread --json")["entries"].as_array().unwrap().len(), 2, "the shared cursor is separate");
    assert_eq!(guard.zsh_json("inbox status --json")["bots"]["alpha"], 1);

    // Claims.
    must(guard.run(&["run", "p", "--", "/bin/sh", "-c", "stty raw -echo; cat -v"]));
    let c = guard.zsh_json("claim p --bot alpha --ttl 5m --json");
    assert_eq!(c["claim"]["bot"], "alpha", "{c}");
    let code = |cmd: &str| -> String {
        let out = guard.zsh(cmd);
        if out.status.success() {
            return "ok".into();
        }
        let v: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        v["error"]["code"].as_str().unwrap_or("?").to_string()
    };
    assert_eq!(code("send p --bot beta --json -- hi"), "claimed");
    assert_eq!(code("send p --json -- hi"), "claimed", "no bot id is not the owner");
    assert_eq!(code("claim p --bot beta --json"), "claimed");
    assert_eq!(code("send p --bot alpha --json -- hi"), "ok");
    assert_eq!(guard.zsh_json("get p --json")["claim"]["bot"], "alpha");
    assert_eq!(code("claim p --release --force --json"), "ok");
    assert_eq!(code("send p --bot beta --json -- hi"), "ok");

    // Guards: Esc is blocked by default (arrows are not); off allows it.
    assert_eq!(code("keys p Esc --json"), "blocked");
    assert_eq!(code("send p --json -- $'a\\x1bb'"), "blocked");
    assert_eq!(code("keys p Up Down --json"), "ok");
    must(guard.run(&["config", "guard.block_esc", "off"]));
    assert_eq!(code("keys p Esc --json"), "ok");
    assert_eq!(guard.zsh_json("config --json")["guard"], serde_json::json!({"block_esc": false, "refuse_mid_turn": true}));

    // Mid-turn: raw input to a working agent is refused.
    let (ctl, _inbox) = scripted_claude(&guard, "cw");
    wait_state(&guard, "cw", "idle");
    for glyph in ["✶", "✻", "✽", "✶", "✻"] {
        fs::write(&ctl, format!("❯ x\n\n{glyph} Pondering…\n\n────────\n❯ \n────────")).unwrap();
        std::thread::sleep(Duration::from_millis(300));
    }
    wait_state(&guard, "cw", "working");
    assert_eq!(code("keys cw Enter --json"), "busy");
    assert_eq!(code("send cw --json -- typed"), "busy");
    must(guard.run(&["config", "guard.refuse_mid_turn", "off"]));
    assert_eq!(code("send cw --json -- typed"), "ok");
}

/// bird new --model M -- ARGS: the launch argv carries them; list, state,
/// and agents show the requested model, the model and context left seen on
/// the agent's footer; restart and resume say what they did.
#[test]
fn new_with_a_model_shows_model_and_context_and_clear_relaunches() {
    let guard = Guard::new(None);
    let dir = guard.base.join("bin-codex");
    fs::create_dir_all(&dir).unwrap();
    let script = dir.join("codex");
    fs::write(&script, "#!/bin/sh\nprintf 'ARGS: %s\\n\\n› Implement {feature}\\n\\n  gpt-5.5 high · 80%% left · ~/src\\n' \"$*\"\nexec sleep 60\n").unwrap();
    let _ = Command::new("/bin/chmod").args(["755"]).arg(&script).status();
    let added = guard.zsh(&format!("harness add fakecodex --command '{}' --json", script.display()));
    assert!(added.status.success(), "{}", explain(&added));
    let made = guard.zsh_json("new fakecodex --name nc --model gpt-5.5 --json -- --sandbox read-only");
    let argv: Vec<String> = made["argv"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert!(argv.ends_with(&["--model".into(), "gpt-5.5".into(), "--sandbox".into(), "read-only".into()]), "{argv:?}");
    assert_eq!(made["harness"], "fakecodex", "{made}");
    assert_eq!(made["launch"]["mode"], "fresh", "{made}");
    let bad = guard.zsh("new fakecodex --name nd --model '-x' --json");
    assert!(!bad.status.success(), "a model is one plain word");
    wait_for("footer read", Duration::from_secs(10), || {
        let st = guard.zsh_json("state nc --json");
        (st["context_left"] != 80).then(|| st.to_string())
    });
    let st = guard.zsh_json("state nc --json");
    assert_eq!(st["model"], "gpt-5.5 high", "seen beats requested: {st}");
    assert_eq!(st["model_requested"], "gpt-5.5", "{st}");
    assert_eq!(st["model_seen"], "gpt-5.5 high", "{st}");
    assert!(st["telemetry_ms"].as_u64().is_some(), "{st}");
    let list = guard.zsh_json("list --json");
    let p = list.as_array().unwrap().iter().find(|p| p["name"] == "nc").unwrap().clone();
    assert_eq!((p["model"].clone(), p["context_left"].clone()), ("gpt-5.5 high".into(), Value::from(80)), "{p}");
    assert_eq!(p["harness"], "fakecodex", "a harness launch with more arguments still matches");
    let agents = guard.zsh_json("agents --json");
    assert_eq!(agents[0]["context_left"], 80, "{agents}");

    // Restart and resume say what happened.
    must(guard.run(&["stop", "nc"]));
    let r = guard.zsh_json("restart nc --json");
    assert_eq!(r["launch"]["mode"], "restarted", "{r}");
    let text = String::from_utf8_lossy(&guard.zsh("resume nc --stop").stdout).to_string();
    assert!(text.contains("launch: started clean: no session id known"), "{text}");
    let g = guard.zsh_json("get nc --json");
    assert_eq!(g["launch"]["mode"], "clean", "{g}");
    assert!(g["launch"]["why"].as_str().unwrap().contains("no session id"), "{g}");
}

/// A running birdd this process cannot reach is not "stopped".
#[test]
fn status_says_unreachable_not_stopped_when_the_socket_refuses() {
    use std::os::unix::fs::PermissionsExt;
    let guard = Guard::new(None);
    must(guard.run(&["daemon", "start"]));
    assert_eq!(guard.zsh_json("status --json")["daemon"], "running");
    let sock = guard.base.join("rt/bird.sock");
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o000)).unwrap();
    let st = guard.zsh_json("status --json");
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(st["daemon"], "unreachable", "{st}");
    assert!(st["pid"].as_u64().unwrap_or(0) > 0, "{st}");
    assert!(st["daemon_note"].as_str().unwrap().contains("may not connect"), "{st}");
    assert_eq!(guard.zsh_json("status --json")["daemon"], "running");
    must(guard.run(&["daemon", "stop"]));
    assert_eq!(guard.zsh_json("status --json")["daemon"], "stopped");
}
