//! Pane lifecycle (stop keeps the pane, reattach, resume, restart, remove,
//! daemon restart) and activity from the screen when there are no hooks.
//!
//! Every command uses an isolated runtime, config, and data directory.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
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
        // Agent records birdd reads for session ids: never the real ones.
        cmd.env("CLAUDE_CONFIG_DIR", self.base.join("claude-home"));
        cmd.env("GROK_HOME", self.base.join("grok-home"));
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

#[test]
fn exited_panes_can_be_removed_and_a_live_one_needs_stop() {
    let guard = Guard::new(None);
    must(guard.run(&["run", "quick", "--", "/bin/sh", "-c", "exit 0"]));
    must(guard.run(&["wait", "quick", "--until", "exited", "--timeout", "5000"]));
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
        wait_for("session id read from the agent's records", Duration::from_secs(12), || {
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
    must(guard.run(&["wait", "done1", "--until", "exited", "--timeout", "5000"]));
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

/// David's checks, as faithful Claude Code screens.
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

/// David's acceptance flow: "i need you to wait 10 seconds then ask me for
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
