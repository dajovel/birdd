//! `bird harness` and `bird new`, through the real binary. Every command
//! uses an isolated HOME, runtime, config, and data directory.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Guard {
    bird: PathBuf,
    base: PathBuf,
}

impl Guard {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("bird-hn-{nanos}-{n}"));
        for sub in ["rt", "cfg", "data", "home", "work"] {
            fs::create_dir_all(base.join(sub)).unwrap();
        }
        Self { bird: PathBuf::from(env!("CARGO_BIN_EXE_bird")), base }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(&self.bird)
            .args(args)
            .env("HOME", self.base.join("home"))
            .env("SHELL", "/bin/bash")
            .env("BIRD_RUNTIME_DIR", self.base.join("rt"))
            .env("XDG_CONFIG_HOME", self.base.join("cfg"))
            .env("XDG_DATA_HOME", self.base.join("data"))
            .env("CLAUDE_CONFIG_DIR", self.base.join("claude-home"))
            .env("GROK_HOME", self.base.join("grok-home"))
            .env_remove("HERD_RUNTIME_DIR")
            // Run inside a Bird pane, the tests must not reach the live daemon.
            .env_remove("BIRD_SOCKET")
            .env_remove("BIRD_PANE")
            .env_remove("BIRD_INSTANCE_ID")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", explain(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn err_code(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} should fail: {}", explain(&out));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["error"]["code"].as_str().unwrap().to_string()
    }

    fn names(&self, args: &[&str]) -> Vec<String> {
        self.json(args)
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["name"].as_str().unwrap().to_string())
            .collect()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = Command::new(&self.bird)
            .args(["daemon", "stop"])
            .env("BIRD_RUNTIME_DIR", self.base.join("rt"))
            .env("XDG_CONFIG_HOME", self.base.join("cfg"))
            .env("XDG_DATA_HOME", self.base.join("data"))
            .env_remove("BIRD_SOCKET")
            .env_remove("BIRD_PANE")
            .env_remove("BIRD_INSTANCE_ID")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn explain(o: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        o.status.code(),
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn list_add_edit_disable_remove() {
    let g = Guard::new();
    assert_eq!(g.names(&["harness", "list", "--json"]), ["grok", "claude", "codex"]);
    let list = g.json(&["harness", "list", "--json"]);
    assert!(list.as_array().unwrap().iter().all(|h| h["enabled"] == true));
    assert!(!g.base.join("cfg/bird/harnesses.json").exists(), "listing writes nothing");

    let added = g.json(&["harness", "add", "cursor", "--command", "agent", "--shell", "bash", "--label", "Cursor", "--json"]);
    assert_eq!(added["harness"]["shell"], "bash");
    assert_eq!(added["harness"]["argv"][0], "bash");
    assert_eq!(added["harness"]["argv"][1], "-lic");
    let file = g.base.join("cfg/bird/harnesses.json");
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(g.base.join("cfg/bird")).unwrap().permissions().mode() & 0o777, 0o700);

    g.json(&["harness", "add", "pi", "--command", "pi", "--args", "--provider", "anthropic", "--json"]);
    let pi = g.json(&["harness", "list", "--json"]).as_array().unwrap().iter().find(|h| h["name"] == "pi").cloned().unwrap();
    assert_eq!(pi["args"], serde_json::json!(["--provider", "anthropic"]));

    assert_eq!(g.err_code(&["harness", "add", "pi", "--command", "pi", "--json"]), "name_taken");
    assert_eq!(g.err_code(&["harness", "add", "bad", "--command", "a;b", "--shell", "bash", "--json"]), "invalid_request");
    assert_eq!(g.err_code(&["harness", "add", "-x", "--command", "a", "--json"]), "invalid_name");
    assert_eq!(g.err_code(&["harness", "edit", "nope", "--label", "x", "--json"]), "not_found");

    let edited = g.json(&["harness", "edit", "pi", "--label", "Pi", "--waiting", "Continue?", "--json"]);
    assert_eq!(edited["harness"]["label"], "Pi");
    assert_eq!(edited["harness"]["args"], serde_json::json!(["--provider", "anthropic"]), "edit keeps args");

    g.json(&["harness", "disable", "codex", "--json"]);
    assert_eq!(g.names(&["harness", "list", "--enabled", "--json"]), ["grok", "claude", "cursor", "pi"]);
    assert_eq!(g.names(&["harness", "list", "--json"]).len(), 5, "disabled ones are still listed without --enabled");
    g.json(&["harness", "enable", "codex", "--json"]);
    g.json(&["harness", "remove", "pi", "--json"]);
    assert_eq!(g.err_code(&["harness", "remove", "pi", "--json"]), "not_found");

    // A file open to others is refused, not used.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(g.err_code(&["harness", "list", "--json"]), "unavailable");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

    let help = g.json(&["help", "--json"]);
    let cmds = help["commands"].as_array().unwrap();
    assert!(cmds.iter().any(|c| c["name"] == "harness"));
    assert!(cmds.iter().any(|c| c["name"] == "new"));
}

/// A harness whose command is a shell function from ~/.bashrc starts in a
/// pane, with arguments passed as data; a disabled one is refused by
/// `bird new`, and a running agent of it keeps running.
#[test]
fn shell_function_harness_starts_and_disable_refuses_new() {
    let g = Guard::new();
    assert!(g.run(&["enable"]).status.success());
    fs::write(g.base.join("home/.bash_profile"), "").unwrap();
    fs::write(
        g.base.join("home/.bashrc"),
        "fakeagent() { echo \"FAKEAGENT-UP [$1] [$2]\"; echo 'Allow fake? (1/2)'; sleep 30; }\n",
    )
    .unwrap();
    g.json(&[
        "harness", "add", "fake", "--command", "fakeagent", "--shell", "bash",
        "--permission", "Allow fake?", "--json", "--args", "a b; echo PWNED", "$(echo NO)",
    ]);
    let work = g.base.join("work");
    let started = g.json(&["new", "fake", "--cwd", work.to_str().unwrap(), "--json"]);
    assert_eq!(started["harness"], "fake");
    assert_eq!(started["name"], "fake-work");
    let start = Instant::now();
    let mut screen = String::new();
    while start.elapsed() < Duration::from_secs(10) {
        let out = g.run(&["read", "fake-work"]);
        screen = String::from_utf8_lossy(&out.stdout).into_owned();
        if screen.contains("FAKEAGENT-UP") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(screen.contains("FAKEAGENT-UP [a b; echo PWNED] [$(echo NO)]"), "screen:\n{screen}");
    assert!(!screen.lines().any(|l| l.trim() == "PWNED" || l.trim() == "NO"), "screen:\n{screen}");
    let pane = g.json(&["get", "fake-work", "--json"]);
    assert_eq!(pane["harness"], "fake");
    // The harness's permission hint marks the pane as waiting (blocked).
    let start = Instant::now();
    let mut activity = Value::Null;
    while start.elapsed() < Duration::from_secs(10) {
        activity = g.json(&["get", "fake-work", "--json"])["activity"].clone();
        if activity == "blocked" {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(activity, "blocked");

    // A second one gets the next free name.
    let second = g.json(&["new", "fake", "--cwd", work.to_str().unwrap(), "--json"]);
    assert_eq!(second["name"], "fake-work-2");

    g.json(&["harness", "disable", "fake", "--json"]);
    assert_eq!(g.err_code(&["new", "fake", "--json"]), "harness_disabled");
    assert_eq!(g.err_code(&["new", "nope", "--json"]), "not_found");
    let pane = g.json(&["get", "fake-work", "--json"]);
    assert_eq!(pane["lifecycle"], "running", "disabling keeps running agents");
}
