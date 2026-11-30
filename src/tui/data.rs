//! Where the app's data comes from and how its changes go out.
//!
//! Reads: a background thread asks birdd over the socket (`hello`,
//! `events.list`, `pane.list`, `pane.pending`) and reads the settings files.
//! It never starts or restarts the daemon except once at startup, through
//! the same `ensure_daemon` path as `bird`, and only while Bird is enabled.
//!
//! Changes: every change runs the `bird` binary next to this one as a child
//! (argv list, never a shell, `--json`), so each rule lives in one place.

use crate::client;
use crate::runtime;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub enum Msg {
    /// A fresh view of the daemon and the settings.
    Snapshot(Snapshot),
    /// A `bird` child finished.
    Done(Done),
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// None when birdd is not reachable.
    pub panes: Option<Vec<Value>>,
    pub pending: Vec<Value>,
    pub settings: Value,
    pub outdated: bool,
    /// `bird harness list --json` entries, with `available`.
    pub harnesses: Vec<Value>,
    /// Newest-first inbox entries, acked, latest, kept (when the inbox is on).
    pub inbox: Option<(Vec<Value>, u64, u64, usize)>,
}

/// The harness list as `bird harness list --json` shows it.
pub fn harnesses() -> Vec<Value> {
    let path = std::env::var("PATH").ok();
    let shell = std::env::var("SHELL").ok();
    crate::harness::load()
        .unwrap_or_else(|_| crate::harness::defaults())
        .iter()
        .map(|h| {
            let mut v = h.to_json();
            v["available"] = json!(h.available(path.as_deref(), shell.as_deref()));
            v
        })
        .collect()
}

fn local(settings: Value) -> Snapshot {
    let inbox = (settings.pointer("/inbox/enabled") == Some(&Value::Bool(true))).then(|| super::inboxtab::load(500));
    Snapshot { settings, harnesses: harnesses(), inbox, ..Default::default() }
}

#[derive(Clone, Debug)]
pub struct Done {
    pub tag: String,
    pub argv: Vec<String>,
    pub ok: bool,
    /// Parsed `--json` output, or null.
    pub value: Value,
    /// The error message, or the raw output when it was not JSON.
    pub text: String,
    pub code: i32,
    pub elapsed: Duration,
}

/// The runtime directory to talk to: `BIRD_RUNTIME_DIR`, else the directory
/// of `BIRD_SOCKET` when the app runs inside a Bird pane, else the default.
pub fn runtime_dir() -> Option<PathBuf> {
    if std::env::var_os("BIRD_RUNTIME_DIR").is_none() {
        if let Some(sock) = std::env::var_os("BIRD_SOCKET") {
            if let Some(dir) = PathBuf::from(sock).parent() {
                return Some(dir.to_path_buf());
            }
        }
    }
    runtime::runtime_dir().ok()
}

/// The `bird` binary next to this one.
pub fn bird_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("bird"));
    let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    dir.join("bird")
}

pub struct Fetcher {
    pub refresh: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
}

fn send(tx: &Sender<Msg>, msg: Msg) -> bool {
    let ok = tx.send(msg).is_ok();
    super::term::wake();
    ok
}

/// The settings files, plus `hooks_status`: per agent, whether Bird's
/// hooks are in its config (read from those files, never changed here).
pub fn settings() -> Value {
    let mut v = crate::config::settings_json();
    if v.is_object() {
        let mut hooks = serde_json::Map::new();
        for kind in crate::hookcfg::KINDS {
            if let Some(dir) = crate::hookcfg::default_dir(kind) {
                hooks.insert(kind.to_string(), crate::hookcfg::status(&dir, kind));
            }
        }
        v["hooks_status"] = Value::Object(hooks);
    }
    v
}

fn outdated(hello: &Value) -> bool {
    client::daemon_pid_from_hello(hello).is_some_and(crate::cli::daemon_is_outdated)
}

/// Start the reader thread. It sends a snapshot at once, then whenever
/// birdd reports an event, every 2 s, and right after `refresh` is set.
pub fn start(tx: Sender<Msg>) -> Fetcher {
    let refresh = Arc::new(AtomicBool::new(true));
    let stop = Arc::new(AtomicBool::new(false));
    let (r, s) = (refresh.clone(), stop.clone());
    std::thread::spawn(move || {
        let rt = runtime_dir();
        let mut started = false;
        let mut cursor = String::new();
        let mut last = Instant::now() - Duration::from_secs(10);
        while !s.load(Ordering::SeqCst) {
            let settings = settings();
            let enabled = settings["enabled"] == true;
            let Some(rt) = rt.clone() else {
                send(&tx, Msg::Snapshot(local(settings)));
                std::thread::sleep(Duration::from_secs(2));
                continue;
            };
            let mut hello = client::try_hello(&rt);
            if hello.is_err() && enabled && !started {
                started = true;
                let _ = client::ensure_daemon(&rt);
                hello = client::try_hello(&rt);
            }
            let Ok(hello) = hello else {
                send(&tx, Msg::Snapshot(local(settings)));
                cursor.clear();
                wait(&r, &s, 1000);
                continue;
            };
            let call = |m: &str, p: Value| client::call(&rt, m, p, Duration::from_secs(3));
            let events = call("events.list", json!({"since": cursor.clone()}));
            let changed = match &events {
                Ok(v) => {
                    let c = v["cursor"].as_str().unwrap_or("").to_string();
                    let moved = c != cursor;
                    cursor = c;
                    moved
                }
                Err(_) => true,
            };
            let due = r.swap(false, Ordering::SeqCst) || changed || last.elapsed() >= Duration::from_secs(2);
            if due {
                last = Instant::now();
                let panes = call("pane.list", json!({})).ok().and_then(|v| v["panes"].as_array().cloned());
                let pending = call("pane.pending", json!({}))
                    .ok()
                    .and_then(|v| v["pending"].as_array().cloned())
                    .unwrap_or_default();
                let mut snap = local(settings);
                snap.panes = panes;
                snap.pending = pending;
                snap.outdated = outdated(&hello);
                if !send(&tx, Msg::Snapshot(snap)) {
                    return;
                }
            }
            wait(&r, &s, 400);
        }
    });
    Fetcher { refresh, stop }
}

fn wait(refresh: &AtomicBool, stop: &AtomicBool, ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        if refresh.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The child's environment: ours, plus the runtime directory we talk to.
fn command(argv: &[String]) -> Command {
    let mut cmd = Command::new(bird_path());
    cmd.args(argv).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(rt) = runtime_dir() {
        cmd.env("BIRD_RUNTIME_DIR", rt);
    }
    cmd
}

/// Run `bird ARGV --json` and wait (for quick reads like `harness list`).
pub fn run_now(argv: &[String]) -> Done {
    let start = Instant::now();
    let mut full = argv.to_vec();
    add_json(&mut full);
    let out = command(&full).output();
    finish(String::new(), argv.to_vec(), out, start)
}

/// `--json` goes before a `--`, never after it.
fn add_json(argv: &mut Vec<String>) {
    if argv.iter().any(|a| a == "--json") {
        return;
    }
    match argv.iter().position(|a| a == "--") {
        Some(i) => argv.insert(i, "--json".into()),
        None => argv.push("--json".into()),
    }
}

fn finish(tag: String, argv: Vec<String>, out: std::io::Result<std::process::Output>, start: Instant) -> Done {
    let elapsed = start.elapsed();
    match out {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let value: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
            let ok = out.status.success();
            let text = if let Some(msg) = value.pointer("/error/message").and_then(Value::as_str) {
                msg.to_string()
            } else if !ok && !stderr.is_empty() {
                stderr.trim_start_matches("bird: ").to_string()
            } else if value.is_null() {
                if stdout.is_empty() { stderr } else { stdout }
            } else {
                String::new()
            };
            Done { tag, argv, ok, value, text, code: out.status.code().unwrap_or(-1), elapsed }
        }
        Err(err) => Done { tag, argv, ok: false, value: Value::Null, text: format!("could not run bird: {err}"), code: -1, elapsed },
    }
}

/// Run `bird ARGV --json` in the background; a `Msg::Done` arrives later.
/// Returns the child's pid so a long run can be cancelled.
pub fn run_bg(tx: Sender<Msg>, tag: &str, argv: Vec<String>, json: bool, timeout: Duration) -> Option<u32> {
    let mut full = argv.clone();
    if json {
        add_json(&mut full);
    }
    let start = Instant::now();
    let child = command(&full).spawn();
    let tag = tag.to_string();
    let mut child = match child {
        Ok(c) => c,
        Err(err) => {
            send(&tx, Msg::Done(finish(tag, argv, Err(err), start)));
            return None;
        }
    };
    let pid = child.id();
    std::thread::spawn(move || {
        // Kill the child at the timeout; output is collected either way.
        let killer = {
            let done = Arc::new(AtomicBool::new(false));
            let d = done.clone();
            std::thread::spawn(move || {
                let end = Instant::now() + timeout;
                while Instant::now() < end {
                    if d.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            });
            done
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        use std::io::Read;
        if let Some(mut s) = child.stderr.take() {
            let h = std::thread::spawn(move || {
                let mut v = Vec::new();
                let _ = s.read_to_end(&mut v);
                v
            });
            if let Some(mut o) = child.stdout.take() {
                let _ = o.read_to_end(&mut stdout);
            }
            stderr = h.join().unwrap_or_default();
        }
        let status = child.wait();
        killer.store(true, Ordering::SeqCst);
        let out = status.map(|status| std::process::Output { status, stdout, stderr });
        send(&tx, Msg::Done(finish(tag, argv, out, start)));
    });
    Some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_flag_goes_before_double_dash() {
        let mut a: Vec<String> = ["prompt", "x", "--", "hi --json"].iter().map(|s| s.to_string()).collect();
        add_json(&mut a);
        assert_eq!(a, ["prompt", "x", "--json", "--", "hi --json"]);
        let mut b: Vec<String> = vec!["list".into()];
        add_json(&mut b);
        assert_eq!(b, ["list", "--json"]);
    }
}
