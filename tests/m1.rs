//! Milestone 1 checks against an isolated runtime directory.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static GUARD_SEQ: AtomicU64 = AtomicU64::new(0);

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
        let base = std::env::temp_dir().join(format!("herd-m1-{nanos}-{n}"));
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
    env!("CARGO_BIN_EXE_herd_m1_helper")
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

fn wait_read(guard: &Guard, name: &str, needle: &str) -> String {
    let start = Instant::now();
    let mut last = String::new();
    while start.elapsed() < Duration::from_secs(3) {
        last = read_text(guard, name);
        if last.contains(needle) {
            return last;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("read of {name} never contained {needle:?}\n{last}");
}

#[test]
fn run_list_read_send_stop_and_cli_exit_leaves_the_pane() {
    let guard = Guard::new();
    must(
        guard
            .command()
            .args(["run", "pane", "--", helper()])
            .output()
            .unwrap(),
    );

    let listed = must(guard.command().args(["list", "--json"]).output().unwrap());
    let panes = json_stdout(&listed);
    let pane = panes
        .as_array()
        .and_then(|items| items.iter().find(|p| p["name"] == "pane"))
        .expect("pane missing from list");
    let pid = pane["pid"].as_u64().expect("pid");
    assert_eq!(pane["lifecycle"], "running");
    assert_eq!(pane["activity"], "unknown");
    assert!(pid_alive(pid), "cli exit killed the pane");

    let again = must(guard.command().args(["list", "--json"]).output().unwrap());
    let again_panes = json_stdout(&again);
    let again_pid = again_panes
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "pane")
        .unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert_eq!(again_pid, pid);

    let screen = wait_read(&guard, "pane", "HERD_M1_READY");
    assert!(screen.contains("HERD_M1_READY"));

    let token = "TOKENM1SEND";
    must(
        guard
            .command()
            .args(["send", "pane", "--", &format!("{token}\n")])
            .output()
            .unwrap(),
    );
    let after = wait_read(&guard, "pane", token);
    assert!(after.contains(token));

    must(guard.command().args(["stop", "pane"]).output().unwrap());
    assert!(!pid_alive(pid), "stop left the process running");
    let stopped = must(guard.command().args(["list", "--json"]).output().unwrap());
    let stopped_panes = json_stdout(&stopped);
    let entry = stopped_panes
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "pane");
    if let Some(entry) = entry {
        assert_eq!(entry["lifecycle"], "exited");
    }
}

#[test]
fn rejects_illegal_and_taken_names() {
    let guard = Guard::new();
    for bad in ["-nope", "has space", "a/b", "", &"n".repeat(65)] {
        let output = guard
            .command()
            .args(["run", "--json", bad, "--", helper()])
            .output()
            .unwrap();
        assert!(!success(&output), "{bad} was accepted\n{}", explain(&output));
        let err = json_stdout(&output);
        assert_eq!(err["error"]["code"], "invalid_name", "{bad}: {}", explain(&output));
    }

    must(
        guard
            .command()
            .args(["run", "taken", "--", helper()])
            .output()
            .unwrap(),
    );
    let again = guard
        .command()
        .args(["run", "--json", "taken", "--", helper()])
        .output()
        .unwrap();
    assert!(!success(&again), "{}", explain(&again));
    assert_eq!(json_stdout(&again)["error"]["code"], "name_taken");
}

#[test]
fn runtime_dir_and_socket_are_private() {
    let guard = Guard::new();
    let output = must(
        guard
            .command()
            .args(["daemon", "start", "--json"])
            .output()
            .unwrap(),
    );
    let status = json_stdout(&output);
    assert_eq!(status["status"], "running");
    assert!(status["pid"].as_u64().unwrap() > 1);
    let socket = status["socket"].as_str().unwrap();
    assert!(socket.ends_with("herd.sock"));
    assert_eq!(mode_of(Path::new(socket)), 0o600);
    assert_eq!(mode_of(&guard.dir), 0o700);

    let path = must(guard.command().args(["socket-path"]).output().unwrap());
    assert_eq!(text(&path.stdout).trim(), socket);

    let reported = must(
        guard
            .command()
            .args(["daemon", "status", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(json_stdout(&reported)["pid"], status["pid"]);
}

#[test]
fn symlink_runtime_dir_is_rejected() {
    let base = std::env::temp_dir().join(format!(
        "herd-m1-link-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&base).unwrap();
    let real = base.join("real");
    fs::create_dir(&real).unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let config = base.join("cfg");
    let data = base.join("data");
    fs::create_dir(&config).unwrap();
    fs::create_dir(&data).unwrap();
    let herd = PathBuf::from(env!("CARGO_BIN_EXE_herd"));
    let enable = Command::new(&herd)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", &data)
        .env("HERD_RUNTIME_DIR", &real)
        .args(["enable"])
        .output()
        .unwrap();
    assert!(success(&enable), "{}", explain(&enable));
    let output = Command::new(&herd)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", &data)
        .env("HERD_RUNTIME_DIR", &link)
        .args(["daemon", "start"])
        .output()
        .unwrap();
    let _ = Command::new(&herd)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", &data)
        .env("HERD_RUNTIME_DIR", &real)
        .args(["daemon", "stop"])
        .output();
    let _ = fs::remove_dir_all(&base);
    assert!(!success(&output), "{}", explain(&output));
    let combined = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(combined.contains("symlink"), "{combined}");
}

#[test]
fn logs_omit_send_text_and_argv() {
    let guard = Guard::new();
    let arg = "ARGVCANARYTOKEN";
    let token = "CANARYSECRETTOKEN";
    must(
        guard
            .command()
            .args(["run", "logpane", "--", helper(), arg])
            .output()
            .unwrap(),
    );
    must(
        guard
            .command()
            .args(["send", "logpane", "--", &format!("{token}\n")])
            .output()
            .unwrap(),
    );
    let _ = wait_read(&guard, "logpane", token);
    let log = fs::read_to_string(guard.dir.join("herdd.log")).expect("log missing");
    assert!(log.contains("event=pane_spawn"), "{log}");
    assert!(log.contains("event=pane_send"), "{log}");
    assert!(!log.contains(token), "send text leaked into the log:\n{log}");
    assert!(!log.contains(arg), "argv leaked into the log:\n{log}");
    assert!(!log.contains("HERD_M1_READY"), "screen text leaked into the log:\n{log}");
}

#[test]
fn stop_kills_a_pane_that_ignores_term_and_hup() {
    let guard = Guard::new();
    must(
        guard
            .command()
            .args(["run", "stubborn", "--", helper(), "--ignore-term"])
            .output()
            .unwrap(),
    );
    let listed = must(guard.command().args(["list", "--json"]).output().unwrap());
    let pid = json_stdout(&listed)
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "stubborn")
        .unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert!(pid_alive(pid));
    must(guard.command().args(["stop", "stubborn"]).output().unwrap());
    assert!(!pid_alive(pid));
}

#[test]
fn prompt_keys_and_wait_cover_the_milestone_subset() {
    let guard = Guard::new();
    must(
        guard
            .command()
            .args(["run", "p", "--", helper()])
            .output()
            .unwrap(),
    );
    let _ = wait_read(&guard, "p", "HERD_M1_READY");
    let quiet = must(
        guard
            .command()
            .args(["wait", "p", "--until", "quiet", "--timeout", "2000"])
            .output()
            .unwrap(),
    );
    assert!(text(&quiet.stdout).contains("lifecycle:"));

    must(
        guard
            .command()
            .args(["prompt", "p", "PROMPTOKEN"])
            .output()
            .unwrap(),
    );
    let screen = wait_read(&guard, "p", "PROMPTOKEN");
    assert!(screen.contains("PROMPTOKEN"));

    let bad = guard
        .command()
        .args(["keys", "p", "NotAKey"])
        .output()
        .unwrap();
    assert!(!success(&bad), "{}", explain(&bad));

    let timed = guard
        .command()
        .args(["wait", "--json", "p", "--until", "exited", "--timeout", "200"])
        .output()
        .unwrap();
    assert!(!success(&timed), "{}", explain(&timed));
    assert_eq!(json_stdout(&timed)["error"]["code"], "timeout");
}

fn assert_disabled(output: &Output) {
    assert!(!success(output), "{}", explain(output));
    assert_eq!(
        json_stdout(output)["error"]["code"],
        "disabled",
        "{}",
        explain(output)
    );
}

#[test]
fn fresh_install_stays_off_and_does_not_bind_a_socket() {
    let guard = Guard::bare();
    let socket = guard.dir.join("herd.sock");
    let status = must(guard.command().args(["status"]).output().unwrap());
    let status_text = text(&status.stdout);
    assert!(status_text.contains("enabled: false"), "{status_text}");
    assert!(status_text.contains("daemon: stopped"), "{status_text}");
    assert!(status_text.contains("socket:"), "{status_text}");
    assert!(!socket.exists());

    assert_disabled(
        &guard
            .command()
            .args(["daemon", "start", "--json"])
            .output()
            .unwrap(),
    );
    assert_disabled(
        &guard
            .command()
            .args(["run", "--json", "nope", "--", helper()])
            .output()
            .unwrap(),
    );
    assert_disabled(
        &guard
            .command()
            .args(["send", "--json", "nope", "--", "x"])
            .output()
            .unwrap(),
    );
    assert_disabled(
        &guard
            .command()
            .args(["prompt", "--json", "nope", "--", "x"])
            .output()
            .unwrap(),
    );
    assert_disabled(
        &guard
            .command()
            .args(["keys", "--json", "nope", "Enter"])
            .output()
            .unwrap(),
    );
    assert!(!socket.exists(), "disabled start created a socket");

    let herdd = PathBuf::from(env!("CARGO_BIN_EXE_herdd"));
    let direct = Command::new(&herdd)
        .env("HERD_RUNTIME_DIR", &guard.dir)
        .env("XDG_CONFIG_HOME", &guard.config_home)
        .env("XDG_DATA_HOME", &guard.data_home)
        .output()
        .unwrap();
    assert!(!success(&direct), "{}", explain(&direct));
    assert!(
        text(&direct.stderr).contains("disabled"),
        "{}",
        explain(&direct)
    );
    assert!(!socket.exists());

    let cfg = guard.config_home.join("herd");
    fs::create_dir_all(&cfg).unwrap();
    for body in [b"{}\n".as_slice(), b"{\"enabled\":false}\n".as_slice()] {
        fs::write(cfg.join("config.json"), body).unwrap();
        assert_disabled(
            &guard
                .command()
                .args(["daemon", "start", "--json"])
                .output()
                .unwrap(),
        );
        assert!(!socket.exists());
    }
}

#[test]
fn enable_disable_round_trip_keeps_a_live_pane() {
    let guard = Guard::bare();
    let turned_on = must(guard.command().args(["enable"]).output().unwrap());
    assert_eq!(text(&turned_on.stdout).trim(), "enabled: true");
    let cfg_dir = guard.config_home.join("herd");
    let cfg_file = cfg_dir.join("config.json");
    assert_eq!(mode_of(&cfg_dir), 0o700);
    assert_eq!(mode_of(&cfg_file), 0o600);
    assert_eq!(fs::read(&cfg_file).unwrap(), b"{\"enabled\":true}\n");

    must(
        guard
            .command()
            .args(["run", "live", "--", helper()])
            .output()
            .unwrap(),
    );
    let listed = must(guard.command().args(["list", "--json"]).output().unwrap());
    let pid = json_stdout(&listed)
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["name"] == "live")
        .unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert!(pid_alive(pid));

    let off = must(guard.command().args(["disable"]).output().unwrap());
    let off_text = text(&off.stdout);
    assert!(off_text.contains("enabled: false"), "{off_text}");
    assert!(off_text.contains("daemon: running"), "{off_text}");
    assert!(
        off_text.contains("Neovim will use herdr again"),
        "{off_text}"
    );
    assert!(pid_alive(pid), "disable killed the live pane");

    let still = must(guard.command().args(["list", "--json"]).output().unwrap());
    let still_pid = json_stdout(&still)
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["name"] == "live")
        .unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert_eq!(still_pid, pid);
    let _ = wait_read(&guard, "live", "HERD_M1_READY");

    assert_disabled(
        &guard
            .command()
            .args(["run", "--json", "other", "--", helper()])
            .output()
            .unwrap(),
    );
    assert_disabled(
        &guard
            .command()
            .args(["daemon", "start", "--json"])
            .output()
            .unwrap(),
    );
    assert!(pid_alive(pid));

    must(guard.command().args(["stop", "live"]).output().unwrap());
    assert!(!pid_alive(pid));

    must(guard.command().args(["enable"]).output().unwrap());
    must(
        guard
            .command()
            .args(["run", "again", "--", helper()])
            .output()
            .unwrap(),
    );
    let restored = must(guard.command().args(["list", "--json"]).output().unwrap());
    assert!(json_stdout(&restored)
        .as_array()
        .unwrap()
        .iter()
        .any(|pane| pane["name"] == "again" && pane["lifecycle"] == "running"));
    must(guard.command().args(["stop", "again"]).output().unwrap());

    let status = must(guard.command().args(["status", "--json"]).output().unwrap());
    let body = json_stdout(&status);
    assert_eq!(body["enabled"], true);
    assert_eq!(body["daemon"], "running");
    assert!(body["socket"].as_str().unwrap().ends_with("herd.sock"));
    assert!(body["pid"].as_u64().unwrap() > 1);
}

#[test]
fn help_agent_prints_the_guide() {
    let guard = Guard::bare();
    let output = must(guard.command().args(["help", "--agent"]).output().unwrap());
    let printed = text(&output.stdout);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guide = fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert_eq!(printed, guide);
    let pointer = fs::read_to_string(root.join("docs/agent-guide.md")).unwrap();
    assert!(pointer.contains("AGENTS.md"), "{pointer}");
    for phrase in [
        "off by default",
        "herd enable",
        "herd status",
        "herd socket-path",
        "herd list --json",
        "herd read",
        "--history",
        "--lines 200",
        "herd send",
        "herd prompt",
        "--until quiet",
        "herd keys",
        "Enter",
        "herd wait",
        "--until exited",
        "herd stop",
        "herd run",
        "sh -c",
        "Escape",
        "same user",
        "Neovim",
        "disabled",
        "attach-free",
    ] {
        assert!(printed.contains(phrase), "guide missing {phrase}");
    }
}

#[test]
fn sources_and_lockfile_stay_local_and_small() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let forbidden: Vec<String> = ["Tcp", "Udp"]
        .into_iter()
        .flat_map(|prefix| ["Listener", "Socket", "Stream"].into_iter().map(move |suffix| format!("{prefix}{suffix}")))
        .chain(["reqwest", "hyper", "tokio"].into_iter().map(str::to_string))
        .collect();
    for dir in ["src", "support"] {
        for entry in walk(&root.join(dir)) {
            let text = fs::read_to_string(&entry).unwrap_or_default();
            for needle in &forbidden {
                assert!(
                    !text.contains(needle),
                    "{} contains {needle}",
                    entry.display()
                );
            }
        }
    }

    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let deps = manifest
        .split("[dependencies]")
        .nth(1)
        .unwrap()
        .split('[')
        .next()
        .unwrap();
    for line in deps.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let name = line.split('=').next().unwrap().trim();
        assert!(
            ["libc", "serde", "serde_json"].contains(&name),
            "unexpected direct dependency {name}"
        );
    }

    let lock = fs::read_to_string(root.join("Cargo.lock")).expect("Cargo.lock");
    let mut names = Vec::new();
    for line in lock.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("name = \"") {
            if let Some(name) = rest.strip_suffix('"') {
                names.push(name.to_string());
            }
        }
    }
    let allowed = [
        "herd",
        "itoa",
        "libc",
        "memchr",
        "proc-macro2",
        "quote",
        "serde",
        "serde_core",
        "serde_derive",
        "serde_json",
        "syn",
        "unicode-ident",
        "zmij",
    ];
    for name in &names {
        assert!(
            allowed.contains(&name.as_str()),
            "unexpected crate {name} in Cargo.lock"
        );
        for needle in &forbidden {
            assert!(!name.contains(needle.as_str()), "{name}");
        }
    }
    let lock_lower = lock.to_ascii_lowercase();
    for needle in ["reqwest", "hyper", "tokio"] {
        assert!(!lock_lower.contains(needle), "Cargo.lock mentions {needle}");
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let entries = fs::read_dir(dir).unwrap();
    for entry in entries {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    out
}
