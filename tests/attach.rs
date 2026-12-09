//! `bird attach`: snapshot, live stream, input, resize, detach, writer rule.
//!
//! Every command uses an isolated runtime, config, and data directory. No
//! test sends Escape to a pane.

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static GUARD_SEQ: AtomicU64 = AtomicU64::new(0);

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
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("bird-at-{nanos}-{n}"));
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

    fn socket(&self) -> PathBuf {
        self.dir.join("bird.sock")
    }

    fn start_pane(&self, name: &str) {
        must(self.command().args(["run", name, "--", helper()]).output().unwrap());
        wait_read(self, name, "BIRD_READY");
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
    env!("CARGO_BIN_EXE_bird_attach_helper")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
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
    assert!(output.status.success(), "{}", explain(&output));
    output
}

fn read_text(guard: &Guard, name: &str) -> String {
    text(&must(guard.command().args(["read", name]).output().unwrap()).stdout)
}

fn wait_read(guard: &Guard, name: &str, needle: &str) -> String {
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

fn get_json(guard: &Guard, name: &str) -> Value {
    let out = must(guard.command().args(["get", name, "--json"]).output().unwrap());
    serde_json::from_slice(&out.stdout).unwrap()
}

fn pid_alive(pid: u64) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Collects everything a reader produces on a background thread.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Sink {
    fn spawn(mut reader: impl Read + Send + 'static) -> Self {
        let sink = Sink::default();
        let inner = Arc::clone(&sink.0);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => inner.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
        sink
    }

    fn text(&self) -> String {
        text(&self.0.lock().unwrap())
    }

    fn wait(&self, needle: &str) -> String {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            let now = self.text();
            if now.contains(needle) {
                return now;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("attach output never contained {needle:?}\n{:?}", self.text());
    }
}

struct Attach {
    child: Child,
    out: Sink,
    err: Sink,
}

impl Attach {
    fn start(guard: &Guard, args: &[&str]) -> Self {
        let mut child = guard
            .command()
            .arg("attach")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let out = Sink::spawn(child.stdout.take().unwrap());
        let err = Sink::spawn(child.stderr.take().unwrap());
        Self { child, out, err }
    }

    fn send(&mut self, bytes: &[u8]) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(bytes).unwrap();
        stdin.flush().unwrap();
    }

    /// Detach the way Neovim's jobstop does: a signal, nothing typed.
    fn detach(mut self) -> i32 {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        self.wait_exit()
    }

    fn wait_exit(&mut self) -> i32 {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        panic!("bird attach did not exit\nstdout: {:?}\nstderr: {}", self.out.text(), self.err.text());
    }
}

impl Drop for Attach {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn raw_call(guard: &Guard, line: &str) -> Value {
    let mut stream = UnixStream::connect(guard.socket()).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(line.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    serde_json::from_str(&reply).unwrap_or_else(|err| panic!("{err}: {reply:?}"))
}

#[test]
fn attach_is_refused_while_disabled() {
    let off = Guard::bare();
    let out = off.command().args(["attach", "agent"]).output().unwrap();
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("disabled") || text(&out.stderr).contains("off"), "{}", explain(&out));
    assert!(!off.socket().exists(), "attach while off bound a socket");

    let guard = Guard::new();
    guard.start_pane("agent");
    let mut live = Attach::start(&guard, &["agent"]);
    live.out.wait("BIRD_RED");
    must(guard.command().args(["disable"]).output().unwrap());
    // A live attach ends once Bird is off; the pane keeps running.
    assert_eq!(live.wait_exit(), 0);
    let reply = raw_call(&guard, r#"{"id":1,"method":"pane.attach","params":{"name":"agent"}}"#);
    assert_eq!(reply["error"]["code"], "disabled", "{reply}");
    let out = guard.command().args(["attach", "agent", "--json"]).output().unwrap();
    assert!(!out.status.success());
    assert!(text(&out.stdout).contains("\"disabled\""), "{}", explain(&out));
    assert_eq!(get_json(&guard, "agent")["lifecycle"], "running");
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}

#[test]
fn attach_shows_colored_snapshot_then_live_output_and_forwards_input() {
    let guard = Guard::new();
    guard.start_pane("agent");
    let mut attach = Attach::start(&guard, &["agent"]);
    // The snapshot is rebuilt from the grid with SGR, not plain text.
    let snap = attach.out.wait("BIRD_RED");
    assert!(snap.contains("\x1b[0;1;31mBIRD_RED"), "{snap:?}");
    assert!(snap.contains("\x1b[0;32mBIRD_READY"), "{snap:?}");
    attach.send(b"hello attach\r");
    // Live output is the pane's own bytes.
    let live = attach.out.wait("\x1b[33mPONG hello attach\x1b[0m");
    assert!(live.contains("PONG hello attach"));
    assert!(wait_read(&guard, "agent", "PONG hello attach").contains("PONG hello attach"));
    assert_eq!(attach.detach(), 0);
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}

#[test]
fn wheel_scrolls_earlier_rows_in_primary_and_alternate_panes() {
    for command in ["fill", "altfill"] {
        let guard = Guard::new();
        guard.start_pane("agent");
        let mut attach = Attach::start(&guard, &["agent", "--rows", "10", "--cols", "40"]);
        attach.out.wait("BIRD_READY");
        attach.send(format!("{command}\r").as_bytes());
        attach.out.wait("FILL_DONE");
        attach.send(b"\x1b[<64;4;5M");
        let start = Instant::now();
        loop {
            let screen = attach.out.text();
            let redraw = screen.rfind("\x1b[1;1H").map(|i| &screen[i..]).unwrap_or("");
            if redraw.starts_with("\x1b[1;1HLINE") { break; }
            assert!(start.elapsed() < Duration::from_secs(5), "scroll redraw missing earlier row: {screen:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        let text = attach.out.text();
        let row_one = text.rfind("\x1b[1;1H").map(|i| &text[i..]).unwrap_or("");
        assert!(row_one.starts_with("\x1b[1;1HLINE"), "row one is blank: {row_one:?}");
        assert!(!row_one.starts_with("\x1b[1;1HLINE49"), "wheel did not move off the live tail: {row_one:?}");
        attach.send(b"\x1b[<65;4;5M");
        let start = Instant::now();
        loop {
            let screen = attach.out.text();
            let redraw = screen.rfind("\x1b[1;1H").map(|i| &screen[i..]).unwrap_or("");
            if redraw.starts_with("\x1b[1;1HLINE42") { break; }
            assert!(start.elapsed() < Duration::from_secs(5), "live view was not restored: {screen:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(attach.detach(), 0);
        must(guard.command().args(["stop", "agent"]).output().unwrap());
    }
}

#[test]
fn detach_keeps_the_process_and_a_second_attach_sees_the_screen() {
    let guard = Guard::new();
    guard.start_pane("agent");
    let pid = get_json(&guard, "agent")["pid"].as_u64().unwrap();
    let mut first = Attach::start(&guard, &["agent"]);
    first.out.wait("BIRD_READY");
    first.send(b"before detach\r");
    first.out.wait("PONG before detach");
    let out = first.out.clone();
    assert_eq!(first.detach(), 0);
    // The local terminal is put back: main screen, cursor shown, mouse,
    // paste, cursor-key and keypad modes off.
    let tail = out.text();
    assert!(
        tail.ends_with("\x1b[0m\x1b[?1049l\x1b[?25h\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b>"),
        "{tail:?}"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(pid_alive(pid), "detach killed the pane");
    assert_eq!(get_json(&guard, "agent")["lifecycle"], "running");
    // The writer slot is free again and the snapshot carries earlier output.
    let mut second = Attach::start(&guard, &["agent"]);
    let snap = second.out.wait("PONG before detach");
    assert!(snap.contains("BIRD_RED"), "{snap:?}");
    second.send(b"after\r");
    second.out.wait("PONG after");
    assert_eq!(second.detach(), 0);
    assert!(pid_alive(pid));
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}

#[test]
fn one_writer_at_a_time_and_observers_cannot_type() {
    let guard = Guard::new();
    guard.start_pane("agent");
    let mut writer = Attach::start(&guard, &["agent"]);
    writer.out.wait("BIRD_READY");

    let second = guard.command().args(["attach", "agent"]).stdin(Stdio::null()).output().unwrap();
    assert!(!second.status.success(), "{}", explain(&second));
    assert!(text(&second.stderr).contains("writable attach"), "{}", explain(&second));
    let reply = raw_call(&guard, r#"{"id":1,"method":"pane.attach","params":{"name":"agent"}}"#);
    assert_eq!(reply["error"]["code"], "attach_busy", "{reply}");

    let mut observer = Attach::start(&guard, &["agent", "--observe"]);
    observer.out.wait("BIRD_READY");
    writer.send(b"from writer\r");
    observer.out.wait("PONG from writer");
    observer.send(b"from observer\r");
    writer.send(b"marker\r");
    wait_read(&guard, "agent", "PONG marker");
    assert!(!read_text(&guard, "agent").contains("PONG from observer"), "observer input reached the pane");
    assert_eq!(observer.detach(), 0);
    assert_eq!(writer.detach(), 0);
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}

#[test]
fn attach_size_and_resize_frames_reach_the_pane() {
    let guard = Guard::new();
    guard.start_pane("agent");
    let mut attach = Attach::start(&guard, &["agent", "--cols", "100", "--rows", "30"]);
    attach.out.wait("WINCH 30x100");
    let got = get_json(&guard, "agent");
    assert_eq!((got["cols"].as_u64(), got["rows"].as_u64()), (Some(100), Some(30)), "{got}");
    attach.send(b"size\r");
    attach.out.wait("SIZE 30x100");
    // An observer does not resize while a writer is attached.
    let observer = Attach::start(&guard, &["agent", "--observe", "--cols", "50", "--rows", "10"]);
    observer.out.wait("SIZE 30x100");
    assert_eq!(get_json(&guard, "agent")["cols"].as_u64(), Some(100));
    assert_eq!(observer.detach(), 0);
    assert_eq!(attach.detach(), 0);

    // Protocol level: a resize frame after the handshake.
    let mut stream = UnixStream::connect(guard.socket()).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream
        .write_all(b"{\"id\":7,\"method\":\"pane.attach\",\"params\":{\"name\":\"agent\"}}\n")
        .unwrap();
    let mut frame = vec![1u8, 0, 4];
    frame.extend_from_slice(&81u16.to_be_bytes());
    frame.extend_from_slice(&22u16.to_be_bytes());
    stream.write_all(&frame).unwrap();
    let sink = Sink::spawn(stream.try_clone().unwrap());
    let seen = sink.wait("WINCH 22x81");
    assert!(seen.starts_with("{\"id\":7,\"result\":"), "{seen:?}");
    stream.write_all(&[2u8, 0, 0]).unwrap();
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}

/// Run `bird attach` on a real terminal: raw mode, SIGWINCH, hang-up.
#[test]
fn attach_on_a_terminal_forwards_keys_and_follows_window_changes() {
    let guard = Guard::new();
    guard.start_pane("agent");
    let pid = get_json(&guard, "agent")["pid"].as_u64().unwrap();
    let mut ws = libc::winsize { ws_row: 20, ws_col: 70, ws_xpixel: 0, ws_ypixel: 0 };
    let (mut m, mut s) = (-1, -1);
    assert_eq!(
        unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), &mut ws) },
        0
    );
    let master = unsafe { OwnedFd::from_raw_fd(m) };
    let slave = unsafe { OwnedFd::from_raw_fd(s) };
    let slave_raw = slave.as_raw_fd();
    let mut cmd = guard.command();
    cmd.arg("attach").arg("agent");
    cmd.stdin(Stdio::from(slave.try_clone().unwrap()));
    cmd.stdout(Stdio::from(slave.try_clone().unwrap()));
    cmd.stderr(Stdio::from(slave.try_clone().unwrap()));
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    drop(slave);
    let reader = fs::File::from(master.try_clone().unwrap());
    let out = Sink::spawn(reader);
    out.wait("WINCH 20x70");
    // Raw mode: CR goes through as typed and the pane answers.
    let mut writer = fs::File::from(master.try_clone().unwrap());
    writer.write_all(b"typed on tty\r").unwrap();
    out.wait("PONG typed on tty");
    ws.ws_row = 25;
    ws.ws_col = 90;
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    out.wait("WINCH 25x90");
    // Closing the terminal detaches; the pane keeps running.
    drop(writer);
    drop(master);
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if start.elapsed() > Duration::from_secs(5) {
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.wait();
    assert!(pid_alive(pid));
    assert_eq!(get_json(&guard, "agent")["lifecycle"], "running");
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}

#[test]
fn missing_invalid_and_malformed_attach_requests_fail_cleanly() {
    let guard = Guard::new();
    let out = guard.command().args(["attach", "nope", "--json"]).output().unwrap();
    assert!(!out.status.success());
    assert!(text(&out.stdout).contains("\"not_found\""), "{}", explain(&out));
    let out = guard.command().args(["attach", "bad name"]).output().unwrap();
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("invalid pane name"), "{}", explain(&out));
    let out = guard.command().args(["attach", "x", "--cols", "10"]).output().unwrap();
    assert!(!out.status.success(), "{}", explain(&out));

    guard.start_pane("agent");
    for (line, want) in [
        (r#"{"id":1,"method":"pane.attach","params":{"name":"agent","mode":"steal"}}"#, "invalid_request"),
        (r#"{"id":2,"method":"pane.attach","params":{"name":"agent","cols":10}}"#, "invalid_request"),
        (r#"{"id":3,"method":"pane.attach","params":{"name":"agent","cols":0,"rows":5}}"#, "invalid_request"),
        (r#"{"id":4,"method":"pane.attach","params":{}}"#, "invalid_request"),
        (r#"{"id":5,"method":"pane.attach","params":{"name":"ghost"}}"#, "not_found"),
    ] {
        let reply = raw_call(&guard, line);
        assert_eq!(reply["error"]["code"], want, "{line}: {reply}");
    }
    // Ordinary newline-JSON methods still work beside attach.
    let hello = raw_call(&guard, r#"{"id":9,"method":"hello","params":{}}"#);
    assert_eq!(hello["result"]["protocol"], 1, "{hello}");
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}

#[test]
fn stopping_the_pane_ends_the_attach_with_a_note() {
    let guard = Guard::new();
    guard.start_pane("agent");
    let mut attach = Attach::start(&guard, &["agent"]);
    attach.out.wait("BIRD_READY");
    must(guard.command().args(["stop", "agent"]).output().unwrap());
    assert_eq!(attach.wait_exit(), 0);
    let shown = attach.out.text();
    assert!(shown.contains("[bird: agent exited"), "{shown:?}");
    let reset = shown.find("\x1b[?1049l\x1b[?25h").expect("terminal reset");
    assert!(reset < shown.find("[bird: agent exited").unwrap(), "{shown:?}");
    let out = guard.command().args(["attach", "agent", "--json"]).output().unwrap();
    assert!(!out.status.success());
    assert!(text(&out.stdout).contains("exited"), "{}", explain(&out));
}

/// A disable ends the attach within about a second, input side included,
/// even while the daemon is blocked writing to a client that does not read.
#[test]
fn disable_ends_input_promptly_while_output_is_blocked() {
    let guard = Guard::new();
    guard.start_pane("agent");
    let mut stream = UnixStream::connect(guard.socket()).unwrap();
    stream
        .write_all(b"{\"id\":1,\"method\":\"pane.attach\",\"params\":{\"name\":\"agent\"}}\n")
        .unwrap();
    let input = |stream: &mut UnixStream, text: &[u8]| {
        let mut frame = vec![0u8];
        frame.extend_from_slice(&(text.len() as u16).to_be_bytes());
        frame.extend_from_slice(text);
        stream.write_all(&frame)
    };
    // Fill the socket: the client never reads, so the daemon's writer blocks.
    input(&mut stream, b"flood\r").unwrap();
    wait_read(&guard, "agent", "FLOOD_DONE");
    must(guard.command().args(["disable"]).output().unwrap());
    let off = Instant::now();
    std::thread::sleep(Duration::from_millis(900));
    let _ = input(&mut stream, b"late input\r");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!read_text(&guard, "agent").contains("PONG late input"), "input reached the pane after disable");
    // The daemon closed the attach: reading drains to EOF promptly.
    // macOS refuses socket options once the peer has shut the socket down.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut sink = Vec::new();
    let ended = stream.read_to_end(&mut sink).is_ok();
    assert!(ended && off.elapsed() < Duration::from_secs(5), "attach still open {:?}", off.elapsed());
    assert_eq!(get_json(&guard, "agent")["lifecycle"], "running");
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}

/// A client that keeps sending (resize frames here) while its output is
/// blocked still loses the attach soon after a disable, not at the 10 s
/// write timeout.
#[test]
fn disable_ends_attach_while_the_client_keeps_sending() {
    let guard = Guard::new();
    guard.start_pane("agent");
    let mut stream = UnixStream::connect(guard.socket()).unwrap();
    stream
        .write_all(b"{\"id\":1,\"method\":\"pane.attach\",\"params\":{\"name\":\"agent\",\"cols\":80,\"rows\":24}}\n")
        .unwrap();
    stream.write_all(&[0u8, 0, 6]).unwrap();
    stream.write_all(b"flood\r").unwrap();
    wait_read(&guard, "agent", "FLOOD_DONE");
    let mut resize = vec![1u8, 0, 4];
    resize.extend_from_slice(&80u16.to_be_bytes());
    resize.extend_from_slice(&24u16.to_be_bytes());
    must(guard.command().args(["disable"]).output().unwrap());
    let off = Instant::now();
    // Never read; send a frame every 100 ms until the daemon closes the socket.
    let mut closed = false;
    while off.elapsed() < Duration::from_secs(8) {
        if stream.write_all(&resize).is_err() {
            closed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(closed, "attach stayed open while frames kept arriving");
    assert!(off.elapsed() < Duration::from_secs(3), "closed only after {:?}", off.elapsed());
    assert_eq!(get_json(&guard, "agent")["lifecycle"], "running");
    must(guard.command().args(["stop", "agent"]).output().unwrap());
}
