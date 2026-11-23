//! Exited panes can be removed and drop out on their own; activity comes
//! from the screen when there are no hooks.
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
    herd: PathBuf,
    base: PathBuf,
    keep_ms: Option<u64>,
}

impl Guard {
    fn new(keep_ms: Option<u64>) -> Self {
        let n = GUARD_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("herd-pn-{nanos}-{n}"));
        for sub in ["rt", "cfg", "data"] {
            fs::create_dir_all(base.join(sub)).unwrap();
        }
        let guard = Self {
            herd: PathBuf::from(env!("CARGO_BIN_EXE_herd")),
            base,
            keep_ms,
        };
        must(guard.run(&["enable"]));
        guard
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.herd);
        cmd.env("HERD_RUNTIME_DIR", self.base.join("rt"));
        cmd.env("XDG_CONFIG_HOME", self.base.join("cfg"));
        cmd.env("XDG_DATA_HOME", self.base.join("data"));
        cmd.env_remove("HERD_EXITED_KEEP_MS");
        if let Some(ms) = self.keep_ms {
            cmd.env("HERD_EXITED_KEEP_MS", ms.to_string());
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

#[test]
fn exited_panes_drop_out_of_the_list_on_their_own() {
    let guard = Guard::new(Some(600));
    must(guard.run(&["run", "gone", "--", "/bin/sh", "-c", "exit 0"]));
    must(guard.run(&["run", "stays", "--", "/bin/sleep", "60"]));
    must(guard.run(&["wait", "gone", "--until", "exited", "--timeout", "5000"]));
    wait_for("exited pane pruned", Duration::from_secs(6), || {
        let names = guard.names();
        names.contains(&"gone".to_string()).then(|| format!("{names:?}"))
    });
    assert!(guard.names().contains(&"stays".to_string()), "a live pane is never pruned");
    must(guard.run(&["stop", "stays"]));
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
