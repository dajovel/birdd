//! The birdd app, driven in a real pty and read back through Bird's own
//! terminal emulator. Every run uses an isolated HOME, runtime, config, and
//! data directory; the user's daemon is never touched.

use bird::vt::Vt;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The theme's running (green) and stopped (red) colours.
const GREEN: bird::vt::Color = bird::vt::Color::Rgb(0x9e, 0xce, 0x6a);
const RED: bird::vt::Color = bird::vt::Color::Rgb(0xff, 0x53, 0x70);

static SEQ: AtomicU64 = AtomicU64::new(0);

pub struct Env {
    pub base: PathBuf,
}

impl Env {
    pub fn new(enabled: bool) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000;
        let base = std::env::temp_dir().join(format!("bt-{nanos}-{}-{n}", std::process::id()));
        for sub in ["rt", "cfg/bird", "data", "home", "work"] {
            fs::create_dir_all(base.join(sub)).unwrap();
        }
        let env = Self { base };
        if enabled {
            env.write_config("{\"enabled\":true}\n");
        }
        env
    }

    pub fn write_config(&self, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.base.join("cfg/bird");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let file = dir.join("config.json");
        fs::write(&file, body).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }

    pub fn pairs(&self) -> Vec<(String, String)> {
        let mut out = vec![
            ("HOME".into(), self.base.join("home").display().to_string()),
            ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
            ("TERM".into(), "xterm-256color".into()),
            ("COLORTERM".into(), "truecolor".into()),
            ("LANG".into(), "en_US.UTF-8".into()),
            ("BIRD_RUNTIME_DIR".into(), self.base.join("rt").display().to_string()),
            ("XDG_CONFIG_HOME".into(), self.base.join("cfg").display().to_string()),
            ("XDG_DATA_HOME".into(), self.base.join("data").display().to_string()),
        ];
        if let Ok(tmp) = std::env::var("TMPDIR") {
            out.push(("TMPDIR".into(), tmp));
        }
        out
    }

    pub fn bird(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bird"));
        cmd.args(args).env_clear().stdin(Stdio::null());
        for (k, v) in self.pairs() {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    pub fn socket(&self) -> PathBuf {
        self.base.join("rt/bird.sock")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.bird(&["daemon", "stop"]);
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// A program on a pty, with its screen kept by `Vt`.
pub struct Term {
    pub pty: bird::pty::Pty,
    pub vt: Vt,
    pub bytes: usize,
    pub exited: Option<i32>,
}

impl Term {
    pub fn spawn(env: &Env, argv: &[&str]) -> Self {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let pty = bird::pty::spawn(&argv, &env.base.join("work"), &env.pairs()).unwrap();
        let mut t = Self { pty, vt: Vt::new(120, 40), bytes: 0, exited: None };
        t.resize(120, 40);
        t
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        unsafe { libc::ioctl(self.pty.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        self.vt.resize(cols as usize, rows as usize);
    }

    /// Read whatever arrives for `ms` milliseconds.
    pub fn pump(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        let fd = self.pty.master.as_raw_fd();
        let mut buf = [0u8; 65536];
        loop {
            let left = end.saturating_duration_since(Instant::now()).as_millis() as i32;
            let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let rc = unsafe { libc::poll(&mut p, 1, left) };
            if rc <= 0 {
                break;
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                self.reap();
                break;
            }
            self.bytes += n as usize;
            self.vt.feed(&buf[..n as usize]);
        }
        self.reap();
    }

    fn reap(&mut self) {
        if self.exited.is_some() {
            return;
        }
        let mut status = 0;
        let rc = unsafe { libc::waitpid(self.pty.pid, &mut status, libc::WNOHANG) };
        if rc == self.pty.pid {
            self.exited = Some(if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) });
        }
    }

    pub fn screen(&self) -> String {
        self.vt.screen_lines().join("\n")
    }

    /// Wait until the screen contains `text`.
    pub fn wait_for(&mut self, text: &str, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if self.screen().contains(text) {
                return true;
            }
            self.pump(50);
        }
        self.screen().contains(text)
    }

    /// The daemon dot at the tab bar's right end (one cell from the edge).
    pub fn daemon_dot(&self) -> (char, bird::vt::Color) {
        // The split view has no header: the dot follows birdd in the
        // top-left pane's top border (`╭─ birdd ● ─`).
        let cell = if self.vt.screen_lines()[0].starts_with("╭─ birdd ") { self.vt.cell(0, 9) } else { self.vt.cell(1, self.vt.cols() as usize - 2) };
        (cell.ch, cell.fg)
    }

    /// birdd has the focus: a tight teal block in the top border.
    pub fn birdd_focused(&self) -> bool {
        let teal = bird::vt::Color::Rgb(0x73, 0xda, 0xca);
        self.vt.screen_lines()[0].starts_with("╭─ birdd ") && (3..8).all(|c| self.vt.cell(0, c).bg == teal)
    }

    pub fn wait_birdd_focused(&mut self, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if self.birdd_focused() {
                return true;
            }
            self.pump(100);
        }
        false
    }

    /// Wait until the split view shows `n` panes (and no dialog title in
    /// the count): birdd leads the top border of the top-left one.
    pub fn wait_panes(&mut self, n: usize, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            let lines = self.vt.screen_lines();
            // A pane's top-left corner starts `╭─ ` and a state shape (or
            // birdd); a dialog's title (PANE, KEYS, ...) is upper case.
            let tops = |l: &String| l.match_indices("╭─ ").filter(|(i, _)| !l[i + "╭─ ".len()..].starts_with(|c: char| c.is_ascii_uppercase())).count();
            if lines[0].starts_with("╭─ birdd ") && lines.iter().map(tops).sum::<usize>() == n {
                return true;
            }
            self.pump(100);
        }
        false
    }

    pub fn wait_pane_focused(&mut self, name: &str, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            for (r, line) in self.vt.screen_lines().iter().enumerate() {
                if !line.starts_with("╭─ ") {
                    continue;
                }
                if let Some(i) = line.find(&format!(" {name} ")) {
                    let c = line[..i].chars().count() + 1;
                    if self.vt.cell(r, c).bold {
                        return true;
                    }
                }
            }
            self.pump(50);
        }
        false
    }

    /// Wait until the daemon status has this colour (any shape).
    pub fn wait_daemon(&mut self, color: bird::vt::Color, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            if self.daemon_dot().1 == color {
                return true;
            }
            self.pump(100);
        }
        false
    }

    pub fn send(&mut self, bytes: &[u8]) {
        bird::pty::write_master(self.pty.master.as_raw_fd(), bytes).unwrap();
    }

    pub fn wait_exit(&mut self, secs: u64) -> Option<i32> {
        let end = Instant::now() + Duration::from_secs(secs);
        while self.exited.is_none() && Instant::now() < end {
            self.pump(50);
        }
        self.exited
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        if self.exited.is_none() {
            unsafe { libc::kill(self.pty.pid, libc::SIGKILL) };
            let mut status = 0;
            unsafe { libc::waitpid(self.pty.pid, &mut status, 0) };
        }
    }
}

fn wait_path(path: &Path, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    path.exists()
}

const BIRDD: &str = env!("CARGO_BIN_EXE_birdd");

#[test]
fn bare_birdd_in_a_terminal_opens_the_app_and_restores_on_quit() {
    let env = Env::new(false);
    let mut t = Term::spawn(&env, &[BIRDD]);
    // Bird is off: the app opens on Config, with the banner.
    assert!(t.wait_for("SETTINGS", 5), "{}", t.screen());
    assert!(t.wait_for("Bird is off", 3), "{}", t.screen());
    assert!(t.vt.alt_screen(), "the app uses the alternate screen");
    // Under the banner, birdd leads the SETTINGS box's top border.
    let top = t.vt.screen_lines()[1].clone();
    assert!(top.starts_with("╭─ birdd ") && top.contains("SETTINGS"), "birdd leads the top border: {}", t.screen());
    // Esc goes back to the agents; Tab focuses birdd, Enter opens its menu.
    t.send(b"\x1b");
    assert!(t.wait_for("─ AGENTS", 3), "{}", t.screen());
    t.send(b"\t");
    assert!(t.wait_birdd_focused(3), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("│ Commands", 3), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("─ COMMANDS", 3), "{}", t.screen());
    t.send(b"\x1b");
    assert!(t.wait_for("─ AGENTS", 3), "{}", t.screen());
    t.send(b"\x1b[Z\rg");
    assert!(t.wait_for("SETTINGS", 3), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
    assert!(!t.vt.alt_screen(), "alternate screen left");
    assert!(t.vt.cursor_visible(), "cursor shown again");
    assert!(!t.vt.bracketed_paste(), "paste mode off");
    assert!(!env.socket().exists(), "disabled: the app does not start the daemon");
}

#[test]
fn sigterm_and_sighup_restore_the_terminal() {
    for sig in [libc::SIGTERM, libc::SIGHUP] {
        let env = Env::new(false);
        let mut t = Term::spawn(&env, &[BIRDD]);
        assert!(t.wait_for("SETTINGS", 5));
        unsafe { libc::kill(t.pty.pid, sig) };
        assert_eq!(t.wait_exit(5), Some(0), "signal {sig}");
        assert!(!t.vt.alt_screen() && t.vt.cursor_visible(), "signal {sig}");
    }
}

#[test]
fn idle_app_writes_nothing_and_redraws_on_resize() {
    let env = Env::new(false);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_for("SETTINGS", 5));
    t.pump(300);
    let before = t.bytes;
    t.pump(2500);
    assert_eq!(t.bytes, before, "an idle app writes nothing");
    t.resize(70, 20);
    assert!(t.wait_for("quit", 3));
    t.pump(200);
    let lines = t.vt.screen_lines();
    assert!(lines[19].contains("quit"), "footer on the new last row: {lines:?}");
    t.resize(40, 10);
    assert!(t.wait_for("window too small", 3), "{}", t.screen());
    t.resize(100, 30);
    assert!(t.wait_for("SETTINGS", 3));
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

#[test]
fn every_launcher_still_starts_the_daemon() {
    // No terminal (as spawn_sibling, launchd via bird daemon start, and the
    // tests start it): the daemon, exactly as before.
    let env = Env::new(true);
    let out = env.bird(&["daemon", "start", "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(wait_path(&env.socket(), 5));
    let out = env.bird(&["daemon", "stop"]);
    assert!(out.status.success());

    let env = Env::new(true);
    let mut cmd = Command::new(BIRDD);
    cmd.env_clear().stdin(Stdio::null());
    for (k, v) in env.pairs() {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(wait_path(&env.socket(), 5), "bare birdd without a terminal is the daemon");

    // --daemon in a terminal: the daemon.
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD, "--daemon"]);
    let started = wait_path(&env.socket(), 5);
    if !started {
        t.pump(100);
        let ps = Command::new("/bin/ps").args(["-axo", "pid,ppid,command"]).output().unwrap();
        let processes = String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter(|line| line.contains("birdd"))
            .collect::<Vec<_>>()
            .join("\n");
        let process_detail = processes
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter_map(|pid| Command::new("/usr/sbin/lsof").args(["-nP", "-p", pid]).output().ok())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        panic!(
            "daemon error: {}; lock: {:?}; path: {}; child exit: {:?}; processes: {}; open files: {}; screen: {}",
            fs::read_to_string(env.base.join("rt/birdd.err")).unwrap_or_default(),
            fs::read_to_string(env.base.join("rt/birdd.lock")).unwrap_or_default(),
            env.socket().display(),
            t.exited,
            processes,
            process_detail,
            t.screen()
        );
    }
    t.pump(100);
    assert!(!t.screen().contains("Agents"));

    // Started in the background of a job-control shell (`birdd &`): the
    // daemon, not the app.
    let env = Env::new(true);
    let script = format!("set -m; {BIRDD} & wait");
    let mut t = Term::spawn(&env, &["/bin/sh", "-c", &script]);
    assert!(wait_path(&env.socket(), 5), "{}", t.screen());
    t.pump(100);
    assert!(!t.screen().contains("Agents"));
}

#[test]
fn birdd_flags() {
    let env = Env::new(false);
    let run = |args: &[&str]| {
        let mut cmd = Command::new(BIRDD);
        cmd.args(args).env_clear().stdin(Stdio::null());
        for (k, v) in env.pairs() {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };
    let help = run(&["--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--daemon"));
    let bad = run(&["--frobnicate"]);
    assert_eq!(bad.status.code(), Some(2));
    let tui = run(&["--tui"]);
    assert_eq!(tui.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&tui.stderr).contains("needs a terminal"));
    let disabled = run(&[]);
    assert!(!disabled.status.success());
    assert!(String::from_utf8_lossy(&disabled.stderr).contains("disabled"));
}

#[test]
fn bird_tui_opens_the_same_app() {
    let env = Env::new(false);
    let mut t = Term::spawn(&env, &[env!("CARGO_BIN_EXE_bird"), "tui"]);
    assert!(t.wait_for("SETTINGS", 5), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
    let help = env.bird(&["help", "ui", "--json"]);
    assert!(String::from_utf8_lossy(&help.stdout).contains("\"name\":\"tui\""));
}

fn ok(out: &Output) -> &Output {
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    out
}

const ASKS: &str = "printf 'Do you want to proceed?\\n\\xe2\\x9d\\xaf 1. Yes\\n  2. No\\n'; read x; echo got-$x; sleep 600";

#[test]
fn agents_tab_lists_answers_stops_renames_and_removes() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    assert!(t.wait_for("no agents yet", 5), "{}", t.screen());
    ok(&env.bird(&["run", "w1", "--", "/bin/sh", "-c", ASKS]));
    assert!(t.wait_for("◆ w1", 10), "{}", t.screen());
    assert!(t.wait_for("Do you want to proceed?", 5), "{}", t.screen());
    let head: String = t.vt.screen_lines()[0].chars().take_while(|c| *c != '╮').collect();
    assert!(head.starts_with("╭─ birdd ") && !head.contains('◆'), "no waiting count by birdd: {head}");

    // Answer through the dialog.
    t.send(b"a");
    assert!(t.wait_for("ANSWER W1", 3) || t.wait_for("ANSWER w1", 1), "{}", t.screen());
    assert!(t.screen().contains("runs: bird answer w1 1"), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("done: bird answer w1 1", 8), "{}", t.screen());
    let read = env.bird(&["read", "w1"]);
    assert!(String::from_utf8_lossy(&read.stdout).contains('1'));

    // Stop: Enter on the default button (Cancel) does nothing.
    t.send(b"s");
    assert!(t.wait_for("runs: bird stop w1", 3), "{}", t.screen());
    t.send(b"\r");
    t.pump(500);
    assert!(!t.screen().contains("runs: bird stop w1"));
    let get = env.bird(&["get", "w1", "--json"]);
    assert!(String::from_utf8_lossy(&get.stdout).contains("\"lifecycle\":\"running\""));
    t.send(b"s");
    assert!(t.wait_for("runs: bird stop w1", 3));
    t.send(b"\x1b[D");
    t.pump(100);
    t.send(b"\r");
    assert!(t.wait_for("exited", 8), "{}", t.screen());

    // New agent: the harness picker comes from bird harness list.
    t.send(b"n");
    assert!(t.wait_for("NEW AGENT", 3), "{}", t.screen());
    assert!(t.screen().contains("not on PATH"), "{}", t.screen());
    t.send(b"\x1b");
    t.pump(200);
    assert!(!t.screen().contains("NEW AGENT"));

    // Rename.
    t.send(b"e");
    assert!(t.wait_for("RENAME W1", 3) || t.screen().contains("Rename"), "{}", t.screen());
    t.send(b"\x15w2\r");
    assert!(t.wait_for("✕ w2", 8), "{}", t.screen());

    // Remove (exited: one confirm).
    t.send(b"x");
    assert!(t.wait_for("runs: bird remove w2", 3), "{}", t.screen());
    t.send(b"\x1b[D\r");
    assert!(t.wait_for("no agents yet", 8), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
    // The daemon keeps running after the app quits.
    assert!(env.socket().exists());
}

#[test]
fn preview_attach_detach_observe_and_leader() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    ok(&env.bird(&["run", "w1", "--", "/bin/sh", "-c", "printf 'PREVIEW-MARK\\n'; stty raw -echo; cat -v"]));
    assert!(t.wait_for("PREVIEW-MARK", 10), "the preview shows the pane: {}", t.screen());

    // Attach, type, and an Escape the person types does not detach.
    t.send(b"\r");
    let end = Instant::now() + Duration::from_secs(5);
    while t.screen().contains("─ AGENTS") && Instant::now() < end {
        t.pump(50);
    }
    assert!(!t.screen().contains("─ AGENTS"), "attached: {}", t.screen());
    t.send(b"hi");
    t.send(b"\x1b");
    t.send(b"\x1d\x1d");
    t.pump(600);
    assert!(!t.screen().contains("─ AGENTS"), "Escape and a doubled leader stay attached");
    let read = String::from_utf8_lossy(&env.bird(&["read", "w1"]).stdout).to_string();
    assert!(read.contains("hi^[^]"), "keys, Escape, and one real Ctrl-] reached the pane: {read}");
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS", 5), "detached: {}", t.screen());
    assert!(t.vt.alt_screen());
    let get = String::from_utf8_lossy(&env.bird(&["get", "w1", "--json"]).stdout).to_string();
    assert!(get.contains("\"lifecycle\":\"running\""), "the pane keeps running");

    // Observe: input is ignored.
    t.send(b"o");
    let end = Instant::now() + Duration::from_secs(5);
    while t.screen().contains("─ AGENTS") && Instant::now() < end {
        t.pump(50);
    }
    t.send(b"zzz");
    t.pump(400);
    t.send(b"\x1dq");
    assert!(t.wait_for("─ AGENTS", 5));
    let read = String::from_utf8_lossy(&env.bird(&["read", "w1"]).stdout).to_string();
    assert!(!read.contains("zzz"), "observe ignores input: {read}");

    // A writable attach elsewhere: Enter says so instead of fighting it.
    let mut other = Term::spawn(&env, &[env!("CARGO_BIN_EXE_bird"), "attach", "w1"]);
    other.pump(800);
    t.send(b"\r");
    assert!(t.wait_for("already has a writable attach", 5), "{}", t.screen());
    other.send(b"\x04");
    drop(other);
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

#[test]
fn commands_tab_searches_runs_and_asks_first() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    t.send(b"\t\rc");
    assert!(t.wait_for("─ COMMANDS", 3), "{}", t.screen());
    let count = env.bird(&["help", "--json"]);
    let n = serde_json::from_slice::<serde_json::Value>(&count.stdout).unwrap()["commands"].as_array().unwrap().len();
    assert!(t.wait_for(&format!("{n} of {n} commands"), 3), "{}", t.screen());
    t.send(b"/stat");
    t.pump(200);
    t.send(b"\r");
    assert!(t.wait_for("bird status [--json]", 3), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("RUN STATUS", 3), "{}", t.screen());
    assert!(t.screen().contains("runs: bird status --json"), "{}", t.screen());
    t.send(b"\r\r");
    assert!(t.wait_for("exit 0", 8), "{}", t.screen());
    assert!(t.wait_for("\"enabled\": true", 3), "{}", t.screen());

    // An ask-first command needs an explicit second confirm.
    t.send(b"/");
    t.send(b"\x15disable\r");
    t.pump(200);
    t.send(b"\r");
    assert!(t.wait_for("RUN DISABLE", 3), "{}", t.screen());
    t.send(b"\r\r");
    assert!(t.wait_for("changes or ends something", 3), "{}", t.screen());
    t.send(b"\r");
    t.pump(500);
    let st = String::from_utf8_lossy(&env.bird(&["status", "--json"]).stdout).to_string();
    assert!(st.contains("\"enabled\":true"), "Cancel ran nothing: {st}");
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

/// Press `j` until the screen shows `text` (the Config detail of a row).
fn seek(t: &mut Term, text: &str) -> bool {
    for _ in 0..60 {
        if t.screen().contains(text) {
            return true;
        }
        t.send(b"j");
        t.pump(60);
    }
    t.screen().contains(text)
}

fn config(env: &Env) -> serde_json::Value {
    serde_json::from_slice(&env.bird(&["config", "--json"]).stdout).unwrap()
}

#[test]
fn config_tab_flips_every_kind_of_setting() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    t.send(b"\t\rg");
    assert!(t.wait_for("SETTINGS", 3), "{}", t.screen());
    assert!(t.screen().contains("[■ on ]") && t.screen().contains("[ off□]"), "{}", t.screen());

    assert!(seek(&mut t, "runs: bird config sounds on"), "{}", t.screen());
    t.send(b" ");
    t.pump(1500);
    assert_eq!(config(&env)["sounds"], true);
    assert!(t.wait_for("runs: bird config sounds off", 3), "the row shows what the file says: {}", t.screen());

    assert!(seek(&mut t, "runs: bird config sound_events.done off"), "{}", t.screen());
    t.send(b" ");
    t.pump(1500);
    assert_eq!(config(&env)["event_switches"]["sound_events"]["done"], false);

    assert!(seek(&mut t, "runs: bird inbox on"), "{}", t.screen());
    t.send(b" ");
    assert!(t.wait_for("Inbox", 3));
    t.pump(1500);
    assert_eq!(config(&env)["inbox"]["enabled"], true);
    // The birdd menu lists Inbox now (it was hidden while off).
    t.send(b"\t\r");
    assert!(t.wait_for("│ Inbox", 3), "{}", t.screen());
    t.send(b"g");
    assert!(t.wait_for("SETTINGS", 3), "{}", t.screen());

    assert!(seek(&mut t, "runs: bird harness disable codex"), "{}", t.screen());
    t.send(b" ");
    t.pump(1500);
    let list = String::from_utf8_lossy(&env.bird(&["harness", "list", "--json"]).stdout).to_string();
    assert!(list.contains("\"name\":\"codex\"") && list.contains("\"enabled\":false"), "{list}");

    assert!(seek(&mut t, "bird config tui.leader VALUE"), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("SET ATTACH LEADER", 3), "{}", t.screen());
    t.send(b"\x15C-^\r");
    t.pump(1500);
    assert_eq!(config(&env)["tui"]["leader"], "C-^");

    // Bird enabled asks first; Cancel leaves it on.
    t.send(b"g");
    t.pump(100);
    t.send(b" ");
    assert!(t.wait_for("DISABLE BIRD", 3), "{}", t.screen());
    t.send(b"\r");
    t.pump(300);
    assert_eq!(config(&env)["enabled"], true);
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

#[test]
fn inbox_tab_shows_acks_answers_and_clears() {
    let env = Env::new(true);
    ok(&env.bird(&["inbox", "on"]));
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    ok(&env.bird(&["run", "w1", "--", "/bin/sh", "-c", ASKS]));
    assert!(t.wait_for("◆ w1", 10), "{}", t.screen());
    t.send(b"\t\ri");
    assert!(t.wait_for("─ INBOX", 3), "{}", t.screen());
    assert!(t.wait_for("1 unread", 8), "{}", t.screen());
    assert!(t.screen().contains("waiting"), "{}", t.screen());
    t.send(b"a");
    assert!(t.wait_for("runs: bird answer w1 1", 3), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("done: bird answer w1 1", 8), "{}", t.screen());
    t.send(b"K");
    assert!(t.wait_for("0 unread", 5), "{}", t.screen());
    t.send(b"C");
    assert!(t.wait_for("runs: bird inbox clear", 3), "{}", t.screen());
    t.send(b"\x1b[D\r");
    assert!(t.wait_for("nothing yet", 5), "{}", t.screen());
    // Enter on an entry jumps to the agent: make one more by stopping w1.
    ok(&env.bird(&["stop", "w1"]));
    assert!(t.wait_for("exited", 8), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("─ AGENTS", 3), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

#[test]
fn an_agent_renames_its_own_pane_and_only_its_own() {
    let env = Env::new(true);
    ok(&env.bird(&["daemon", "start"]));
    let bird = env!("CARGO_BIN_EXE_bird");
    let script = format!(
        "printf 'pane=%s\\n' \"$BIRD_PANE\"; {bird} rename --self claude-task --json; echo; \
         BIRD_PANE=000000000000 {bird} rename --self other-name --json; echo; sleep 600"
    );
    let out: serde_json::Value = serde_json::from_slice(&ok(&env.bird(&["run", "w1", "--json", "--", "/bin/sh", "-c", &script])).stdout).unwrap();
    let id = out["id"].as_str().unwrap().to_string();
    let end = Instant::now() + Duration::from_secs(8);
    let mut screen = String::new();
    while Instant::now() < end {
        screen = String::from_utf8_lossy(&env.bird(&["read", "claude-task"]).stdout).to_string();
        if screen.contains("not_in_pane") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(screen.contains(&format!("pane={id}")), "BIRD_PANE is the pane id: {screen}");
    assert!(screen.contains("\"old_name\":\"w1\""), "{screen}");
    assert!(screen.contains("not_in_pane"), "a BIRD_PANE naming another pane is refused: {screen}");
    let get: serde_json::Value = serde_json::from_slice(&ok(&env.bird(&["get", "claude-task", "--json"])).stdout).unwrap();
    assert_eq!(get["id"], id.as_str(), "same pane, new name");
    // Outside any pane.
    let out = env.bird(&["rename", "--self", "x", "--json"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("not_in_pane"));
    // The app shows the new name.
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_for("claude-task", 8), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

#[test]
fn rendered_attach_draws_under_a_top_bar_and_follows_the_panes_modes() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    ok(&env.bird(&["run", "w1", "--", "/bin/sh", "-c", "printf 'MARK-中文\\n\\033[?1h'; stty raw -echo; cat -v"]));
    assert!(t.wait_for("MARK-中文", 10), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("ATTACHED", 5), "{}", t.screen());
    let lines = t.vt.screen_lines();
    assert!(lines[0].contains("ATTACHED") && lines[0].contains("w1") && lines[0].contains("Ctrl-] d detach"), "{}", lines[0]);
    assert!(lines[1].starts_with("MARK-中文"), "the pane starts under the bar: {lines:?}");
    // The pane is resized to the area under the bar.
    let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", "w1", "--json"]).stdout).unwrap();
    assert_eq!(get["cols"], 120);
    assert_eq!(get["rows"], 39);
    // Cursor keys follow the pane's application cursor mode.
    t.send(b"\x1b[A");
    assert!(t.wait_for("^[OA", 5), "{}", t.screen());
    // The leader shows LEADER in the bar; d leaves.
    t.send(b"\x1d");
    assert!(t.wait_for("LEADER", 3), "{}", t.screen());
    t.send(b"d");
    assert!(t.wait_for("─ AGENTS", 5), "{}", t.screen());

    // Passthrough, from the setting: no top bar, the terminal goes to the pane.
    ok(&env.bird(&["config", "tui.attach", "passthrough"]));
    // The app rereads settings every 2 s; give it room under a loaded suite.
    t.pump(4500);
    t.send(b"\r");
    let end = Instant::now() + Duration::from_secs(5);
    while t.screen().contains("─ AGENTS") && Instant::now() < end {
        t.pump(50);
    }
    assert!(!t.screen().contains("ATTACHED"), "{}", t.screen());
    assert!(t.screen().contains("MARK-中文"), "{}", t.screen());
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS", 5), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

#[test]
fn rendered_attach_wheel_scrolls_its_own_primary_and_alternate_history() {
    for alternate in [false, true] {
        let env = Env::new(true);
        let mut t = Term::spawn(&env, &[BIRDD]);
        assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
        let prefix = if alternate { "printf '\\033[?1049h'; " } else { "" };
        let command = format!("{prefix}i=0; while [ \"$i\" -lt 80 ]; do printf 'LINE%02d\\r\\n' \"$i\"; i=$((i+1)); done; stty raw -echo; exec cat -v");
        ok(&env.bird(&["run", "w1", "--", "/bin/sh", "-c", &command]));
        assert!(t.wait_for("LINE79", 10), "pane history did not arrive: {}", t.screen());
        t.send(b"\r");
        assert!(t.wait_for("ATTACHED", 5), "{}", t.screen());
        assert!(t.vt.mode(1000) && t.vt.mode(1006), "embedded attach enables mouse reporting with tui.mouse off");
        let before = t.vt.screen_lines();
        let live_line = before[1].clone();
        assert!(before[0].contains("ATTACHED"), "top bar remains at row one: {before:?}");
        t.send(b"\x1b[<64;4;5M");
        t.pump(250);
        let scrolled = t.vt.screen_lines();
        assert!(scrolled[0].contains("ATTACHED"), "scrolling does not move the bar: {scrolled:?}");
        assert!(scrolled[1].contains("LINE"), "pane row one is not blank: {scrolled:?}");
        assert_ne!(scrolled[1], live_line, "wheel changes the embedded pane viewport");
        let line_number = |line: &str| line.find("LINE").and_then(|i| line.get(i + 4..i + 6)).and_then(|s| s.parse::<u32>().ok());
        let live_number = line_number(&live_line);
        let scroll_number = line_number(&scrolled[1]);
        assert!(matches!((live_number, scroll_number), (Some(live), Some(old)) if old < live), "wheel shows earlier pane output: {live_line:?} -> {:?}", scrolled[1]);
        t.send(b"\x1b[<65;4;5M");
        t.pump(250);
        assert_eq!(t.vt.screen_lines()[1], live_line, "wheel down returns to the live view");
        t.send(b"\x1dd");
        assert!(t.wait_for("─ AGENTS", 5), "{}", t.screen());
        assert!(!t.vt.mode(1000) && !t.vt.mode(1006), "detach restores the prior mouse mode");
        t.send(b"q");
        assert_eq!(t.wait_exit(5), Some(0));
    }
}

#[test]
fn rendered_attach_sends_wheel_to_fullscreen_chat_without_local_history() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    let helper = env!("CARGO_BIN_EXE_bird_tui_scroll_helper");
    ok(&env.bird(&["run", "w1", "--", helper]));
    assert!(t.wait_for("w1", 8), "{}", t.screen());

    t.send(b"\r");
    assert!(t.wait_for("ATTACHED", 5), "{}", t.screen());
    assert!(t.wait_for("LIVE AGENT CHAT", 5), "{}", t.screen());
    assert!(t.vt.mode(1000) && t.vt.mode(1006));
    assert!(t.screen().contains("LIVE AGENT CHAT"), "{}", t.screen());

    // The helper keeps a static alternate-screen page and has no retained
    // terminal rows; it changes its own chat page only when PageUp/Down lands.
    t.send(b"\x1b[<64;4;5M");
    assert!(t.wait_for("EARLIER AGENT CHAT", 3), "wheel did not reach the pane's chat: {}", t.screen());
    let earlier = t.vt.screen_lines();
    assert!(earlier[0].contains("ATTACHED"), "bar remains pinned: {earlier:?}");
    assert!(earlier[1].contains("OLDER"), "pane row one is not blank: {}", t.screen());
    assert!(earlier.iter().skip(1).any(|line| line.contains("EARLIER AGENT CHAT")), "{}", t.screen());

    t.send(b"\x1b[<65;4;5M");
    assert!(t.wait_for("LIVE AGENT CHAT", 3), "wheel down did not return the pane to its live page: {}", t.screen());
    assert!(t.vt.screen_lines()[0].contains("ATTACHED"), "{}", t.screen());
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS", 5), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

#[test]
fn split_wheel_scrolls_the_pane_under_pointer_with_mouse_setting_off() {
    let env = Env::new(true);
    let helper = env!("CARGO_BIN_EXE_bird_tui_scroll_helper");
    let history = "i=0; while [ \"$i\" -lt 80 ]; do printf 'HIST%02d\\r\\n' \"$i\"; i=$((i+1)); done; stty raw -echo; exec cat -v";
    ok(&env.bird(&["run", "a", "--", "/bin/sh", "-c", history]));
    ok(&env.bird(&["run", "b", "--", helper]));
    let layout = r#"{"version":1,"open":true,"focus":"b","zoom":false,"root":{"split":"right","ratio":0.5,"a":{"pane":"a"},"b":{"pane":"b"}}}"#;
    fs::write(env.base.join("cfg/bird/tui-layout.json"), layout).unwrap();
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_panes(2, 8), "{}", t.screen());
    assert!(t.wait_for("LIVE AGENT CHAT", 5), "{}", t.screen());
    assert!(t.vt.mode(1000) && t.vt.mode(1006), "split enables mouse with tui.mouse off");
    let top = t.vt.screen_lines()[0].clone();

    // The second pane has no retained terminal history and does not request
    // mouse reporting. A wheel over it must become PageUp for that pane.
    t.send(b"\x1b[<64;90;10M");
    assert!(t.wait_for("EARLIER AGENT CHAT", 3), "wheel did not reach the pane under the pointer: {}", t.screen());
    let screen = t.vt.screen_lines();
    assert_eq!(screen[0], top, "both pane frames remain in place: {screen:?}");
    assert!(screen.iter().any(|line| line.find("EARLIER AGENT CHAT").is_some_and(|x| x > 60)), "scroll targeted the pane under the pointer: {screen:?}");
    assert!(t.screen().contains("HIST"), "the other pane remains in place: {}", t.screen());

    t.send(b"\x1b[<65;90;10M");
    let end = Instant::now() + Duration::from_secs(3);
    while t.screen().contains("EARLIER AGENT CHAT") && Instant::now() < end {
        t.pump(50);
    }
    assert!(!t.screen().contains("EARLIER AGENT CHAT"), "wheel down returns that pane to live: {}", t.screen());

    let number = |line: &str| line.find("HIST").and_then(|i| line.get(i + 4..i + 6)).and_then(|s| s.parse::<u32>().ok());
    let live_a = number(&t.vt.screen_lines()[1]).expect("left pane starts with retained history");
    t.send(b"\x1b[<64;30;10M");
    let end = Instant::now() + Duration::from_secs(3);
    let mut old_a = None;
    while Instant::now() < end {
        old_a = number(&t.vt.screen_lines()[1]);
        if old_a.is_some_and(|n| n < live_a) { break; }
        t.pump(50);
    }
    assert!(old_a.is_some_and(|n| n < live_a), "wheel scrolls retained history in the pane under the pointer: {}", t.screen());
    t.send(b"\x1b[<65;30;10M");
    let end = Instant::now() + Duration::from_secs(3);
    while number(&t.vt.screen_lines()[1]) != Some(live_a) && Instant::now() < end {
        t.pump(50);
    }
    assert_eq!(number(&t.vt.screen_lines()[1]), Some(live_a), "wheel down returns retained history to live");
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS", 5), "{}", t.screen());
    assert!(!t.vt.mode(1000) && !t.vt.mode(1006), "split restores mouse reporting on exit");
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

#[test]
fn mouse_is_off_by_default_and_clicks_tabs_when_on() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    assert!(!t.vt.mode(1000) && !t.vt.mode(1006), "mouse reporting is off by default");
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));

    ok(&env.bird(&["config", "tui.mouse", "on"]));
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    assert!(t.vt.mode(1000) && t.vt.mode(1006), "mouse reporting on");
    // A click on birdd opens its menu; a click on Commands opens it.
    let top = t.vt.screen_lines()[0].clone();
    let x = top.find("birdd").map(|b| top[..b].chars().count()).unwrap() + 1;
    t.send(format!("\x1b[<0;{x};1M\x1b[<0;{x};1m").as_bytes());
    assert!(t.wait_for("│ Commands", 3), "{}", t.screen());
    t.send(b"\x1b[<0;5;3M\x1b[<0;5;3m");
    assert!(t.wait_for("─ COMMANDS", 3), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
    assert!(!t.vt.mode(1000) && !t.vt.mode(1006), "mouse reporting off after quit");
}

/// The previewed agent is sized to the preview: when it opens, after a
/// window resize, and again after an attach used the full window.
#[test]
fn preview_sizes_the_agent_to_fill_it() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    ok(&env.bird(&["run", "w1", "--", "/bin/sh", "-c", "printf 'FIT-MARK\\n'; stty raw -echo; cat -v"]));
    assert!(t.wait_for("FIT-MARK", 10), "{}", t.screen());
    let size = |env: &Env| {
        let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", "w1", "--json"]).stdout).unwrap();
        (get["cols"].as_u64().unwrap_or(0), get["rows"].as_u64().unwrap_or(0))
    };
    let until = |t: &mut Term, env: &Env, want: (u64, u64)| {
        let end = Instant::now() + Duration::from_secs(5);
        while size(env) != want && Instant::now() < end {
            t.pump(100);
        }
        size(env)
    };
    // 120x40: the preview is 77 wide (inner 75) and the full 40 high
    // (inner 38): no header row, no footer row.
    assert_eq!(until(&mut t, &env, (75, 38)), (75, 38));
    t.resize(100, 30);
    assert_eq!(until(&mut t, &env, (62, 28)), (62, 28));
    // An attach takes the full window; back in the app, the preview fits again.
    t.send(b"\r");
    assert!(t.wait_for("ATTACHED", 5), "{}", t.screen());
    assert_eq!(until(&mut t, &env, (100, 29)), (100, 29));
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS", 5), "{}", t.screen());
    assert_eq!(until(&mut t, &env, (62, 28)), (62, 28));
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

/// A window resized while attached: back in the app, the whole UI is drawn
/// at the new size (not the old one in the corner), and the agent gets the
/// new preview size.
#[test]
fn resize_while_attached_redraws_the_app_at_the_new_size() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    ok(&env.bird(&["run", "w1", "--", "/bin/sh", "-c", "printf 'RS-MARK\\n'; stty raw -echo; cat -v"]));
    assert!(t.wait_for("RS-MARK", 10), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("ATTACHED", 5), "{}", t.screen());
    t.resize(150, 45);
    t.pump(400);
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS", 5), "{}", t.screen());
    t.pump(400);
    let lines = t.vt.screen_lines();
    assert!(lines[0].starts_with("╭─ birdd ● ─ AGENTS") && lines[0].trim_end().ends_with('╮'), "the top border reaches the right edge: {:?}", lines[0]);
    assert!(lines[44].ends_with("q quit ─╯"), "hints on the new last row: {lines:?}");
    // 150x45: the preview is 150-44 = 106 wide (inner 104), 45 high (inner 43).
    let end = Instant::now() + Duration::from_secs(5);
    let size = |env: &Env| {
        let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", "w1", "--json"]).stdout).unwrap();
        (get["cols"].as_u64().unwrap_or(0), get["rows"].as_u64().unwrap_or(0))
    };
    while size(&env) != (104, 43) && Instant::now() < end {
        t.pump(100);
    }
    assert_eq!(size(&env), (104, 43));
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

// Split panes -----------------------------------------------------------------

/// A fake agent: prints a mark, then echoes what it gets (`cat -v`).
fn fake_agent(env: &Env, prog: &str) -> String {
    let dir = env.base.join("fakebin");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(prog);
    fs::write(&path, "#!/bin/sh\nprintf 'MARK-%s\\n' \"$BIRD_MARK\"\nstty raw -echo\nexec cat -v\n").unwrap();
    let _ = Command::new("/bin/chmod").args(["755"]).arg(&path).status();
    path.display().to_string()
}

fn run_marked(env: &Env, name: &str, argv: &[&str]) {
    let mark = format!("BIRD_MARK={name}");
    let work = env.base.join("work").display().to_string();
    let mut full = vec!["run", "--name", name, "--cwd", work.as_str(), "--", "/usr/bin/env", mark.as_str()];
    full.extend_from_slice(argv);
    ok(&env.bird(&full));
}

fn pane_size(env: &Env, name: &str) -> (u64, u64) {
    let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", name, "--json"]).stdout).unwrap_or_default();
    (get["cols"].as_u64().unwrap_or(0), get["rows"].as_u64().unwrap_or(0))
}

fn wait_size(t: &mut Term, env: &Env, name: &str, want: (u64, u64)) -> (u64, u64) {
    let end = Instant::now() + Duration::from_secs(6);
    while pane_size(env, name) != want && Instant::now() < end {
        t.pump(100);
    }
    pane_size(env, name)
}

fn read_of(env: &Env, name: &str) -> String {
    String::from_utf8_lossy(&env.bird(&["read", name]).stdout).to_string()
}

fn layout_file(env: &Env) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(env.base.join("cfg/bird/tui-layout.json")).unwrap_or_default()).unwrap_or_default()
}

/// The 2x2 grid on screen: rounded borders in adjacent columns and rows,
/// titles in the top borders. No blank row or column anywhere.
/// The bottom-right border in its steady state: only the key list's key.
fn steady_keys(line: &str) -> bool {
    line.ends_with(" Ctrl-] ? keys ─╯") && !line.contains("Ctrl-] then") && !line.contains("waiting") && line.matches("Ctrl-]").count() == 1
}

fn grid_gutter(t: &Term, w: usize, h: usize) {
    let ch = |r: usize, c: usize| t.vt.cell(r, c).ch;
    // No header and no footer: the panes cover every row.
    let top = 0;
    let mid = (top..h).find(|&r| ch(r, 0) == '╰').expect("a bottom line");
    assert!(mid < h - 2, "the top row of panes ends before the last: {}", t.screen());
    let split = (1..w).find(|&c| ch(top, c) == '╮').expect("a top-right corner") + 1;
    for (r, want) in [(top, "╭╮╭╮"), (mid, "╰╯╰╯"), (mid + 1, "╭╮╭╮"), (h - 1, "╰╯╰╯")] {
        let got: String = [ch(r, 0), ch(r, split - 1), ch(r, split), ch(r, w - 1)].iter().collect();
        assert_eq!(got, want, "row {r}: {}", t.screen());
    }
    // No half blocks anywhere in the frames or title bars.
    for r in 0..h {
        for c in 0..w {
            assert!(!('\u{2580}'..='\u{259f}').contains(&ch(r, c)), "half block at row {r} col {c}");
        }
    }
    for r in (top + 1..mid).chain(mid + 2..h - 1) {
        let got: String = [ch(r, 0), ch(r, split - 1), ch(r, split), ch(r, w - 1)].iter().collect();
        assert_eq!(got, "││││", "row {r}: {}", t.screen());
    }
    assert_eq!(t.vt.cell(0, 9).ch, '●', "the daemon dot, after birdd in the top border");
    assert!(t.vt.screen_lines()[0].starts_with("╭─ birdd ● ─ "), "{}", t.screen());
    assert!(!t.vt.screen_lines()[0].contains("running"), "no words, only the dot");
    assert!(t.vt.screen_lines()[h - 1].ends_with(" Ctrl-] ? keys ─╯"), "the keys end the bottom-right border: {}", t.screen());
}

/// The split view, end to end: open, split right and down to a 2x2 grid
/// with the picker, greyed splits at 4, focus by arrows, typing to the
/// focused agent, zoom, close (the agent keeps running), each agent sized
/// to its pane through a window resize, and back to the app.
#[test]
fn split_view_layouts_menu_picker_zoom_close_and_sizes() {
    let env = Env::new(true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    let sh = ["/bin/sh", "-c", "printf 'MARK-%s\\n' \"$BIRD_MARK\"; stty raw -echo; exec cat -v"];
    for n in ["a1", "a2", "a3", "a4", "a5"] {
        run_marked(&env, n, &sh);
    }
    assert!(t.wait_for("a5", 10), "{}", t.screen());
    // The list shows a1 first; v opens the split view on it.
    t.send(b"v");
    assert!(t.wait_panes(1, 5), "{}", t.screen());
    let lines = t.vt.screen_lines();
    assert!(lines[0].starts_with("╭─ birdd ● ─ ") && lines[0].contains(" a1 ─"), "birdd, then the title, in the top border: {}", lines[0]);
    assert!(lines[0].trim_end().ends_with('╮'), "{}", lines[0]);
    assert!(!t.screen().contains("split 1/4"), "no split N/N: {}", t.screen());
    // First run: the bottom border lists every split key (once per install).
    assert!(lines[39].contains("Ctrl-] then s split · ←↑↓→ focus · z zoom · x close · a next waiting · d back · ? all keys"), "{}", lines[39]);
    assert!(env.base.join("cfg/bird/tui-split-hint").exists(), "the flag is saved");
    // Ctrl-] a with nothing waiting: the focus stays, a note says so.
    t.send(b"\x1da");
    assert!(t.wait_for("no pane is waiting", 3), "{}", t.screen());
    let lines = t.vt.screen_lines();
    assert!(lines[39].contains("no pane is waiting") && !lines[39].contains("Ctrl-] then"), "a key ends the hint: {}", lines[39]);
    // Ctrl-] ? opens the key list (square box), with every binding; ? closes it.
    t.send(b"\x1d?");
    assert!(t.wait_for("KEYS  split panes", 3), "{}", t.screen());
    for k in ["Ctrl-] s", "Ctrl-] z", "Ctrl-] x", "Ctrl-] w", "Ctrl-] m", "Ctrl-] d"] {
        assert!(t.screen().contains(k), "{k}: {}", t.screen());
    }
    let top = t.vt.screen_lines().iter().position(|l| l.contains("KEYS  split panes")).unwrap();
    assert!(t.vt.screen_lines()[top].contains("╭─ KEYS  split panes"), "{}", t.screen());
    assert!(t.screen().contains("Ctrl-] a") && t.screen().contains("jump to the next waiting pane"), "{}", t.screen());
    t.send(b"?");
    t.pump(300);
    assert!(!t.screen().contains("KEYS  split panes"), "{}", t.screen());
    let end = Instant::now() + Duration::from_secs(6);
    while !steady_keys(&t.vt.screen_lines()[39]) && Instant::now() < end {
        t.pump(200);
    }
    assert!(steady_keys(&t.vt.screen_lines()[39]), "the bottom border has only the key list's key: {}", t.screen());
    // One pane at 120x40: the agent fills it, every row but the border (118 x 38).
    assert_eq!(wait_size(&mut t, &env, "a1", (118, 38)), (118, 38));
    assert!(t.wait_for("MARK-a1", 5), "{}", t.screen());

    // Ctrl-] s: the menu; Enter on Split right: the picker; Enter: a2.
    t.send(b"\x1ds");
    assert!(t.wait_for("PANE", 3) && t.wait_for("Split right", 1), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("NEW PANE  split right", 3), "{}", t.screen());
    assert!(t.screen().contains("Or start a new one") && t.screen().contains("Folder"), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_panes(2, 5), "{}", t.screen());
    assert_eq!(wait_size(&mut t, &env, "a1", (58, 38)), (58, 38));
    assert_eq!(wait_size(&mut t, &env, "a2", (58, 38)), (58, 38));
    // Typing goes to the focused (new) pane.
    t.send(b"to-a2");
    let end = Instant::now() + Duration::from_secs(5);
    while !read_of(&env, "a2").contains("to-a2") && Instant::now() < end {
        t.pump(100);
    }
    assert!(read_of(&env, "a2").contains("to-a2"));
    assert!(!read_of(&env, "a1").contains("to-a2"));

    // Split down (a3 under a2), then focus a1 and split down (a4): 2x2.
    t.send(b"\x1ds");
    assert!(t.wait_for("Split down", 3), "{}", t.screen());
    t.send(b"\x1b[B");
    t.pump(150);
    t.send(b"\r");
    assert!(t.wait_for("NEW PANE  split down", 3), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_panes(3, 5), "{}", t.screen());
    t.send(b"\x1d\x1b[D");
    t.pump(200);
    t.send(b"\x1ds");
    assert!(t.wait_for("Split down", 3), "{}", t.screen());
    t.send(b"\x1b[B");
    t.pump(150);
    t.send(b"\r\r");
    assert!(t.wait_panes(4, 5), "{}", t.screen());
    for n in ["a1", "a2", "a3", "a4"] {
        assert_eq!(wait_size(&mut t, &env, n, (58, 18)), (58, 18), "{n} in a 2x2 grid");
    }
    grid_gutter(&t, 120, 40);
    // At four, the splits are greyed with "4 max".
    t.send(b"\x1ds");
    assert!(t.wait_for("4 max", 3), "{}", t.screen());
    assert!(t.screen().contains("4 panes: close one to split"), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("SWAP AGENT", 3), "Enter starts on Swap, the first usable row: {}", t.screen());
    assert!(t.screen().contains("a5"), "{}", t.screen());
    t.send(b"\x1b");
    t.pump(300);
    assert!(!t.screen().contains("SWAP AGENT"), "{}", t.screen());

    // Zoom: the focused agent (a4) takes the whole area, then back.
    t.send(b"\x1dz");
    assert!(t.wait_panes(1, 3), "zoom: one pane: {}", t.screen());
    assert_eq!(wait_size(&mut t, &env, "a4", (118, 38)), (118, 38));
    t.send(b"\x1dz");
    assert_eq!(wait_size(&mut t, &env, "a4", (58, 18)), (58, 18));
    // Focus up (a1), type there.
    t.send(b"\x1d\x1b[A");
    t.pump(200);
    t.send(b"to-a1");
    let end = Instant::now() + Duration::from_secs(5);
    while !read_of(&env, "a1").contains("to-a1") && Instant::now() < end {
        t.pump(100);
    }
    assert!(read_of(&env, "a1").contains("to-a1"), "{}", t.screen());

    // Close a1's pane: three left, a1 keeps running.
    t.send(b"\x1dx");
    assert!(t.wait_panes(3, 3), "{}", t.screen());
    assert!(t.screen().contains("a1 keeps running"), "{}", t.screen());
    let get = String::from_utf8_lossy(&env.bird(&["get", "a1", "--json"]).stdout).to_string();
    assert!(get.contains("\"lifecycle\":\"running\""), "{get}");
    // The window grows: every agent follows its pane.
    t.resize(150, 45);
    // 3 panes at 150x45: a4 left (75 wide, full height 45), a2 / a3 right.
    assert_eq!(wait_size(&mut t, &env, "a4", (73, 43)), (73, 43));
    assert_eq!(wait_size(&mut t, &env, "a2", (73, 21)), (73, 21));
    // All that splitting and resizing: no agent ever read as working.
    let events = String::from_utf8_lossy(&env.bird(&["events", "--since", "0", "--json"]).stdout).to_string();
    assert!(!events.contains("\"to\":\"working\""), "resizes are not work: {events}");
    // The layout is saved as it changes.
    let saved = layout_file(&env);
    assert_eq!(saved["open"], true, "{saved}");
    // Ctrl-] d: back to the app, layout kept (closed).
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS ", 5), "{}", t.screen());
    assert_eq!(layout_file(&env)["open"], false);
    // v on an agent in the saved layout (a2, under a1) brings it back.
    t.send(b"\x1b[B");
    t.pump(200);
    t.send(b"v");
    assert!(t.wait_panes(3, 5), "{}", t.screen());
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS ", 5), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

/// The new-pane form starts an agent (tool, model, folder, auto name); a
/// right-click opens the pane menu (tui.mouse on); Change model asks, then
/// restarts the agent with the new model; and the split view that was open
/// at quit comes back on the next start.
#[test]
fn split_view_new_agent_right_click_model_and_restore() {
    let env = Env::new(true);
    ok(&env.bird(&["config", "tui.mouse", "on"]));
    let claude = fake_agent(&env, "claude");
    ok(&env.bird(&["harness", "add", "fake", "--command", &claude, "--label", "Fake"]));
    ok(&env.bird(&["harness", "disable", "grok"]));
    ok(&env.bird(&["harness", "disable", "claude"]));
    ok(&env.bird(&["harness", "disable", "codex"]));
    run_marked(&env, "c1", &[&claude, "--model", "opus"]);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_for("c1", 8), "{}", t.screen());
    t.send(b"v");
    assert!(t.wait_panes(1, 5), "{}", t.screen());
    // The title bar: the state dot and the name only (no harness, model, or state word).
    assert!(t.wait_for(" c1 ─", 5), "{}", t.screen());
    assert!(t.vt.screen_lines()[0].starts_with("╭─ birdd ● ─ "), "{}", t.screen());
    let title = t.vt.screen_lines()[0].clone();
    assert!(!title.contains("opus") && !title.contains("claude") && title.matches('·').count() <= 1, "{title:?}");

    // Right-click in the pane: the menu at the pointer.
    t.send(b"\x1b[<2;30;10M\x1b[<2;30;10m");
    assert!(t.wait_for("Split right", 3), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("NEW PANE", 3), "{}", t.screen());
    // No other agent: the form has the focus. Model, then Open.
    assert!(t.screen().contains("fake-work"), "the auto name is <tool>-<folder>: {}", t.screen());
    t.send(b"\t");
    t.send(b"sonnet");
    t.send(b"\t\t\t");
    t.send(b"\r");
    assert!(t.wait_panes(2, 8), "{}", t.screen());
    let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", "fake-work", "--json"]).stdout).unwrap();
    assert_eq!(get["model_requested"], "sonnet", "{get}");
    assert_eq!(get["harness"], "fake", "{get}");

    // Change model on c1: asks, then restarts it with --model haiku.
    t.send(b"\x1d\x1b[D");
    t.pump(200);
    t.send(b"\x1dm");
    assert!(t.wait_for("CHANGE MODEL  c1", 3), "{}", t.screen());
    let pid0 = serde_json::from_slice::<serde_json::Value>(&env.bird(&["get", "c1", "--json"]).stdout).unwrap()["pid"].clone();
    // opus (current) / sonnet / haiku: pick haiku.
    for _ in 0..6 {
        if t.screen().contains("●  haiku") {
            break;
        }
        t.send(b"\x1b[B");
        t.pump(200);
    }
    assert!(t.screen().contains("●  haiku"), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("Restart with model", 3), "{}", t.screen());
    assert!(t.screen().contains("This restarts c1 with --model haiku"), "{}", t.screen());
    let still: serde_json::Value = serde_json::from_slice(&env.bird(&["get", "c1", "--json"]).stdout).unwrap();
    assert_eq!(still["pid"], pid0, "nothing changes before the confirm");
    t.send(b"\r");
    assert!(t.wait_for("restarted with --model haiku", 8), "{}", t.screen());
    let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", "c1", "--json"]).stdout).unwrap();
    assert_eq!(get["model_requested"], "haiku", "{get}");
    assert_ne!(get["pid"], pid0);
    assert!(t.wait_for("MARK-c1", 8), "the pane reconnects to the new process: {}", t.screen());

    // Quit while the split view is open (SIGTERM): the next start brings
    // it back with both panes.
    unsafe { libc::kill(t.pty.pid, libc::SIGTERM) };
    t.wait_exit(5);
    assert_eq!(layout_file(&env)["open"], true);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_panes(2, 8), "{}", t.screen());
    assert!(t.screen().contains("c1") && t.screen().contains("fake-work"), "{}", t.screen());
    t.pump(500);
    assert!(!t.screen().contains("Ctrl-] then"), "the first-run hint shows once, then never: {}", t.screen());
    assert!(steady_keys(&t.vt.screen_lines()[39]), "{}", t.screen());
    t.send(b"\x1dd");
    assert!(t.wait_for("─ AGENTS ", 5), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

/// The daemon's status is a dot only: green while it runs, red once it
/// stops. A new agent from the picker with the Model field left empty
/// starts on the agent's own default: no --model in its argv.
#[test]
fn daemon_dot_and_a_new_agent_without_a_model() {
    let env = Env::new(true);
    let fake = fake_agent(&env, "claude");
    ok(&env.bird(&["harness", "add", "fake", "--command", &fake, "--label", "Fake"]));
    for h in ["grok", "claude", "codex"] {
        ok(&env.bird(&["harness", "disable", h]));
    }
    run_marked(&env, "c1", &[&fake]);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_daemon(GREEN, 8), "{}", t.screen());
    assert_eq!(t.daemon_dot().0, '●', "running is a dot");
    let top = t.vt.screen_lines()[1].clone();
    assert!(!top.contains("daemon") && !top.contains("running"), "{top:?}");
    assert!(t.wait_for("c1", 8), "{}", t.screen());
    t.send(b"v");
    assert!(t.wait_panes(1, 5), "{}", t.screen());
    t.send(b"\x1ds");
    assert!(t.wait_for("Split right", 3), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("NEW PANE", 3), "{}", t.screen());
    assert!(t.screen().contains("empty: the agent's default"), "{}", t.screen());
    // Model left empty: Tab past it to Open.
    t.send(b"\t\t\t\t");
    t.send(b"\r");
    assert!(t.wait_panes(2, 8), "{}", t.screen());
    let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", "fake-work", "--json"]).stdout).unwrap();
    assert!(get["model_requested"].is_null(), "{get}");
    let argv: Vec<String> = get["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect();
    assert!(!argv.iter().any(|a| a == "--model"), "{argv:?}");
    // bird new without --model: the same.
    let out: serde_json::Value = serde_json::from_slice(&ok(&env.bird(&["new", "fake", "--name", "plain", "--json"])).stdout).unwrap();
    assert!(out["model_requested"].is_null() && !out["argv"].to_string().contains("--model"), "{out}");
    // Two side by side: one column apart, title bars on the top row.
    let l1 = t.vt.screen_lines()[0].clone();
    assert!(l1.contains("╮╭") && l1.contains(" fake-work ─"), "adjacent borders, titles in them: {l1:?}");
    // Stop the daemon: the dot turns red. (The app starts a stopped daemon
    // once on its own while Bird is enabled, so stop it again after that.)
    let mut red = false;
    for _ in 0..3 {
        ok(&env.bird(&["daemon", "stop"]));
        if t.wait_daemon(RED, 4) {
            red = true;
            break;
        }
    }
    assert!(red, "{:?} {}", t.daemon_dot(), t.screen());
    assert_eq!(t.daemon_dot().0, '✕', "stopped is a cross, not only red");
    t.send(b"\x1dd");
    t.pump(300);
    t.send(b"q");
    t.wait_exit(5);
}

/// Waiting panes: a diamond and an amber border (amber even when focused;
/// focus shows as the bold name), no waiting hint in the bottom border,
/// and Ctrl-] a cycles the focus through them.
#[test]
fn waiting_panes_are_amber_and_ctrl_bracket_a_cycles_through_them() {
    let env = Env::new(true);
    let ask = ["/bin/sh", "-c", "printf 'MARK-%s\\nBash command\\n  cargo test\\nDo you want to proceed?\\n> 1. Yes\\n  2. No\\n' \"$BIRD_MARK\"; stty raw -echo; exec cat >/dev/null"];
    let idle = ["/bin/sh", "-c", "printf 'MARK-%s\\n' \"$BIRD_MARK\"; stty raw -echo; exec cat >/dev/null"];
    run_marked(&env, "i1", &idle);
    run_marked(&env, "q1", &ask);
    run_marked(&env, "q2", &ask);
    for q in ["q1", "q2"] {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", q, "--json"]).stdout).unwrap_or_default();
            if get["activity"] == "blocked" || Instant::now() > end {
                assert_eq!(get["activity"], "blocked", "{q} waits: {get}");
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    // i1 left, q1 over q2 right; focus on i1. Saved as open: the app opens on it.
    let layout = r#"{"version":1,"open":true,"focus":"i1","zoom":false,"root":{"split":"right","ratio":0.5,"a":{"pane":"i1"},"b":{"split":"down","ratio":0.5,"a":{"pane":"q1"},"b":{"pane":"q2"}}}}"#;
    fs::write(env.base.join("cfg/bird/tui-layout.json"), layout).unwrap();
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_panes(3, 8), "{}", t.screen());
    // Wait until both waiting panes show their diamond.
    let end = Instant::now() + Duration::from_secs(12);
    while !(t.screen().contains("◆ q1 ") && t.screen().contains("◆ q2 ")) && Instant::now() < end {
        t.pump(200);
    }
    assert!(t.screen().contains("◆ q1 ") && t.screen().contains("◆ q2 "), "{}", t.screen());
    // The title row of each pane, and its first cell's colour.
    let title = |t: &Term, name: &str| -> (usize, usize) {
        for r in 0..40 {
            let line = t.vt.screen_lines()[r].clone();
            if let Some(i) = line.find(&format!(" {name} ")) {
                return (r, line[..i].chars().count() + 1);
            }
        }
        panic!("no title for {name}: {}", t.screen());
    };
    let amber = bird::vt::Color::Rgb(0xe0, 0xaf, 0x68);
    let teal = bird::vt::Color::Rgb(0x73, 0xda, 0xca);
    let check = |t: &Term, focus: &str| {
        for n in ["i1", "q1", "q2"] {
            let (r, c) = title(t, n);
            let glyph = t.vt.cell(r, c - 2).ch;
            let corner = (0..c).rev().find(|&x| t.vt.cell(r, x).ch == '╭').unwrap();
            let border = t.vt.cell(r, corner).fg;
            if n == "i1" {
                assert_ne!(glyph, '◆', "{}", t.screen());
                assert_eq!(border == teal, focus == "i1", "{n}: teal only when focused: {}", t.screen());
            } else {
                assert_eq!(glyph, '◆', "{n} waits: a diamond: {}", t.screen());
                assert_eq!(border, amber, "{n}: amber, even when focused: {}", t.screen());
            }
            assert_eq!(t.vt.cell(r, c).bold, n == focus, "{n}: bold only when focused: {}", t.screen());
        }
    };
    // Two panes wait: no waiting hint anywhere, only the amber borders;
    // the bottom-right border has only the key list's key.
    check(&t, "i1");
    let no_hint = |t: &Term| {
        assert!(!t.screen().contains("is waiting") && !t.screen().contains("jump"), "{}", t.screen());
        assert!(steady_keys(&t.vt.screen_lines()[39]), "{}", t.screen());
    };
    // Ctrl-] a still cycles through the waiting panes (q1, q2, q1).
    t.send(b"\x1da");
    t.pump(600);
    check(&t, "q1");
    no_hint(&t);
    t.send(b"\x1da");
    t.pump(600);
    check(&t, "q2");
    no_hint(&t);
    t.send(b"\x1da");
    t.pump(600);
    check(&t, "q1");
    t.send(b"\x1dd");
    t.pump(300);
    t.send(b"q");
    t.wait_exit(5);
}

/// The Agents tab in the split style: the active tab boxed in teal with no
/// fill, plain box titles, the preview titled shape + name and amber while
/// its agent waits, the waiting detail (the real question, the command
/// dimmed, one option per row, the others), `w` to the next waiting agent,
/// no half blocks, and `tui.labels shapes`.
#[test]
fn agents_tab_matches_the_split_style() {
    let env = Env::new(true);
    let ask = ["/bin/sh", "-c", "printf 'MARK-%s\\nBash command\\n  cargo test\\nDo you want to proceed?\\n> 1. Yes\\n  2. No\\n' \"$BIRD_MARK\"; stty raw -echo; exec cat >/dev/null"];
    let idle = ["/bin/sh", "-c", "printf 'MARK-%s\\n' \"$BIRD_MARK\"; stty raw -echo; exec cat >/dev/null"];
    run_marked(&env, "q1", &ask);
    run_marked(&env, "q2", &ask);
    run_marked(&env, "i1", &idle);
    for q in ["q1", "q2"] {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            let get: serde_json::Value = serde_json::from_slice(&env.bird(&["get", q, "--json"]).stdout).unwrap_or_default();
            if get["activity"] == "blocked" {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_for("─ AGENTS", 10), "{}", t.screen());
    assert!(t.wait_for("◆ 1 more", 10), "{}", t.screen());
    let teal = bird::vt::Color::Rgb(0x73, 0xda, 0xca);
    let amber = bird::vt::Color::Rgb(0xe0, 0xaf, 0x68);
    let surface = bird::vt::Color::Rgb(0x17, 0x17, 0x17);
    let lines = t.vt.screen_lines();
    // No header: birdd and the dot lead the AGENTS border; no tabs and no
    // waiting count; nothing filled.
    let head: String = lines[0].chars().take_while(|c| *c != '╮').collect();
    assert!(head.starts_with("╭─ birdd ● ─ AGENTS ─"), "{head}");
    assert!(!head.contains('◆'), "{head}");
    assert_eq!(t.vt.cell(0, 3).fg, teal);
    for c in 0..120 {
        assert_eq!(t.vt.cell(0, c).bg, surface, "no fill in the top border at {c}");
    }
    // Box titles: plain text in the border.
    assert_eq!(t.vt.cell(0, 15).bg, surface, "no filled title");
    // The preview: shape + name; amber (q1 waits, first in the list).
    assert!(t.wait_for("─ ◆ q1 ─", 5), "{}", t.screen());
    let pcol = lines[0].char_indices().filter(|(_, c)| *c == '╭').nth(1).map(|(b, _)| lines[0][..b].chars().count()).unwrap();
    assert_eq!(t.vt.cell(0, pcol).fg, amber, "amber preview border: {}", t.screen());
    // The hints end the preview's bottom border; no footer row.
    assert!(lines[39].starts_with('╰') && lines[39].ends_with("Tab birdd menu  ? keys  q quit ─╯"), "{}", lines[39]);
    // The detail: the question, the command dimmed under it, one option per row, the others.
    assert!(t.wait_for("q2", 3));
    let screen = t.screen();
    let rows: Vec<&str> = screen.lines().collect();
    let q = rows.iter().position(|r| r.contains("│ Do you want to proceed?")).unwrap_or_else(|| panic!("{screen}"));
    assert!(rows[q + 1].contains("cargo test"), "{screen}");
    assert!(rows[q + 2].contains("1 Yes") && !rows[q + 2].contains("2 No"), "{screen}");
    assert!(rows[q + 3].contains("2 No"), "{screen}");
    assert!(screen.contains("◆ 1 more: q2"), "{screen}");
    assert!(!screen.contains('▌') && !screen.contains('▐'), "no half blocks: {screen}");
    // w: the next waiting agent.
    t.send(b"w");
    assert!(t.wait_for("─ ◆ q2 ─", 3), "{}", t.screen());
    assert!(t.screen().contains("◆ 1 more: q1"), "{}", t.screen());
    // The ? panel lists w.
    t.send(b"?");
    assert!(t.wait_for("next waiting agent", 3), "{}", t.screen());
    t.send(b"?");
    t.pump(300);
    // Shapes only: the words leave the list.
    let word_rows = |t: &Term| t.vt.screen_lines().iter().filter(|l| l.contains("◆ q") && l.contains("waiting")).count();
    assert!(word_rows(&t) >= 2, "{}", t.screen());
    ok(&env.bird(&["config", "tui.labels", "shapes"]));
    let end = Instant::now() + Duration::from_secs(8);
    while word_rows(&t) > 0 && Instant::now() < end {
        t.pump(200);
    }
    assert_eq!(word_rows(&t), 0, "{}", t.screen());
    assert!(t.screen().contains("◆ q1") && t.screen().contains("○ i1"), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

/// A custom leader: `bird config tui.leader` refuses keys that would break
/// things (and keeps the old one); with Ctrl-b set, the split view shows
/// Ctrl-b in every hint, every leader action works with it, and Ctrl-] is
/// then an ordinary key that reaches the agent.
#[test]
fn custom_leader_drives_the_split_view_and_shows_in_every_hint() {
    let env = Env::new(true);
    let leader = |env: &Env| -> String {
        let v: serde_json::Value = serde_json::from_slice(&ok(&env.bird(&["config", "--json"])).stdout).unwrap();
        v["tui"]["leader"].as_str().unwrap_or_default().to_string()
    };
    assert_eq!(leader(&env), "C-]", "the default");
    for (bad, why) in [("b", "Ctrl key"), ("Enter", "Ctrl key"), ("Esc", "Ctrl key"), ("Tab", "Ctrl key"), ("C-c", "interrupts"), ("Ctrl-m", "Enter"), ("C-[", "Esc"), ("C-z", "suspends")] {
        let out = env.bird(&["config", "tui.leader", bad]);
        assert!(!out.status.success(), "{bad} is refused");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(text.contains(why), "{bad}: {text}");
        assert_eq!(leader(&env), "C-]", "{bad} changed nothing");
    }
    ok(&env.bird(&["config", "tui.leader", "Ctrl-b"]));
    assert_eq!(leader(&env), "C-b", "stored by its short name");

    let sh = ["/bin/sh", "-c", "printf 'MARK-%s\\n' \"$BIRD_MARK\"; stty raw -echo; exec cat -v"];
    for n in ["a1", "a2"] {
        run_marked(&env, n, &sh);
    }
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_for("a2", 10), "{}", t.screen());
    t.send(b"v");
    assert!(t.wait_panes(1, 5), "{}", t.screen());
    // The first-run hint, with Ctrl-b.
    assert!(t.wait_for("Ctrl-b then s split", 3), "{}", t.screen());
    // Ctrl-b ?: the key list, every binding with Ctrl-b.
    t.send(b"\x02?");
    assert!(t.wait_for("KEYS  split panes", 3), "{}", t.screen());
    for k in ["Ctrl-b s", "Ctrl-b z", "Ctrl-b x", "Ctrl-b a", "Ctrl-b d", "Ctrl-b Ctrl-b"] {
        assert!(t.screen().contains(k), "{k}: {}", t.screen());
    }
    assert!(!t.screen().contains("Ctrl-]"), "{}", t.screen());
    t.send(b"?");
    let end = Instant::now() + Duration::from_secs(6);
    while !t.vt.screen_lines()[39].ends_with(" Ctrl-b ? keys ─╯") && Instant::now() < end {
        t.pump(200);
    }
    assert!(t.vt.screen_lines()[39].ends_with(" Ctrl-b ? keys ─╯"), "{}", t.screen());
    // Ctrl-b s: the pane menu, its hint with Ctrl-b; split right with a2.
    t.send(b"\x02s");
    assert!(t.wait_for("right-click a pane, or Ctrl-b s", 3), "{}", t.screen());
    assert!(!t.screen().contains("Change model"), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_for("NEW PANE  split right", 3), "{}", t.screen());
    t.send(b"\r");
    assert!(t.wait_panes(2, 5), "{}", t.screen());
    // Ctrl-b z: zoom, marked after birdd; again: back.
    t.send(b"\x02z");
    assert!(t.wait_panes(1, 3), "{}", t.screen());
    assert!(t.vt.screen_lines()[0].starts_with("╭─ birdd ● zoom ─ "), "{}", t.screen());
    t.send(b"\x02z");
    assert!(t.wait_panes(2, 3), "{}", t.screen());
    assert!(!t.vt.screen_lines()[0].contains("zoom"), "{}", t.screen());
    // Ctrl-b ←: focus a1. Ctrl-] is an ordinary key there now; Ctrl-b Ctrl-b sends one Ctrl-b.
    t.send(b"\x02\x1b[D");
    assert!(t.wait_pane_focused("a1", 3), "{}", t.screen());
    t.send(b"\x1dX\x02\x02Y");
    let end = Instant::now() + Duration::from_secs(5);
    while !read_of(&env, "a1").contains("^]X^BY") && Instant::now() < end {
        t.pump(100);
    }
    assert!(read_of(&env, "a1").contains("^]X^BY"), "{}", read_of(&env, "a1"));
    assert!(!read_of(&env, "a2").contains("^]X"));
    // Ctrl-b k: not a command; the note names Ctrl-b.
    t.send(b"\x02k");
    assert!(t.wait_for("Ctrl-b ? shows the split keys", 3), "{}", t.screen());
    // Ctrl-b x closes a1's pane; Ctrl-b d goes back to the app.
    t.send(b"\x02x");
    assert!(t.wait_panes(1, 3), "{}", t.screen());
    t.send(b"\x02d");
    assert!(t.wait_for("─ AGENTS ", 5), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}

/// tui.leader changed while the split view is open: the hints and the keys
/// both switch to the new leader; the old one goes to the agent.
#[test]
fn a_leader_change_while_split_is_open_takes_effect() {
    let env = Env::new(true);
    let sh = ["/bin/sh", "-c", "printf 'MARK-%s\\n' \"$BIRD_MARK\"; stty raw -echo; exec cat -v"];
    run_marked(&env, "a1", &sh);
    let mut t = Term::spawn(&env, &[BIRDD]);
    assert!(t.wait_for("a1", 10), "{}", t.screen());
    t.send(b"v");
    assert!(t.wait_panes(1, 5), "{}", t.screen());
    t.send(b"\x1d?");
    assert!(t.wait_for("KEYS  split panes", 3), "{}", t.screen());
    t.send(b"?");
    ok(&env.bird(&["config", "tui.leader", "C-b"]));
    let end = Instant::now() + Duration::from_secs(8);
    while !t.vt.screen_lines()[39].ends_with(" Ctrl-b ? keys ─╯") && Instant::now() < end {
        t.pump(200);
    }
    assert!(t.vt.screen_lines()[39].ends_with(" Ctrl-b ? keys ─╯"), "the hint follows: {}", t.screen());
    // The new leader drives the view: Ctrl-b z zooms (marked after birdd).
    t.send(b"\x02z");
    let end = Instant::now() + Duration::from_secs(3);
    while !t.vt.screen_lines()[0].contains("birdd ● zoom") && Instant::now() < end {
        t.pump(100);
    }
    assert!(t.vt.screen_lines()[0].contains("birdd ● zoom"), "Ctrl-b works: {}", t.screen());
    // The old leader is an ordinary key for the agent now.
    t.send(b"\x1dQ");
    let end = Instant::now() + Duration::from_secs(5);
    while !read_of(&env, "a1").contains("^]Q") && Instant::now() < end {
        t.pump(100);
    }
    assert!(read_of(&env, "a1").contains("^]Q"), "{}", read_of(&env, "a1"));
    t.send(b"\x02d");
    assert!(t.wait_for("─ AGENTS ", 5), "{}", t.screen());
    t.send(b"q");
    assert_eq!(t.wait_exit(5), Some(0));
}
