//! PTY creation and the stop ladder.
//!
//! The child path after `fork` uses only async-signal-safe calls: `setsid`,
//! `ioctl`, `dup2`, `close`, `chdir`, `execve`, `write`, `_exit`.

use crate::error::{code, BirdError};
use serde_json::{json, Value};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_COLS: u16 = 120;
pub const DEFAULT_ROWS: u16 = 40;
pub const KILL_STEP: Duration = Duration::from_millis(250);

const FALLBACK_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Exact names copied from a host terminal or multiplexer. A pane gets Bird's
/// own values for these instead.
const HOST_EXACT: &[&str] = &[
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "WT_SESSION",
    "TERMINAL_EMULATOR",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
];

/// Prefixes of host-terminal and previous-Bird variables. `BIRD_*` is included
/// so a stale socket or pane id from an outer Bird cannot leak into the child;
/// the daemon sets `BIRD_INSTANCE_ID`, `BIRD_SOCKET`, and `BIRD_PANE` itself.
const HOST_PREFIXES: &[&str] = &[
    "GHOSTTY_",
    "KITTY_",
    "ITERM_",
    "VSCODE_",
    "WEZTERM_",
    "ALACRITTY_",
    "KONSOLE_",
    "BIRD_",
];

pub struct Pty {
    pub pid: i32,
    pub master: OwnedFd,
}

/// True for a variable that names the host terminal, a multiplexer, or a
/// previous Bird. Those are not copied into a pane.
pub fn host_terminal_key(key: &str) -> bool {
    HOST_EXACT.contains(&key) || HOST_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn put_pair(out: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some((_, existing)) = out.iter_mut().find(|(k, _)| k == key) {
        *existing = value.to_string();
    } else {
        out.push((key.to_string(), value.to_string()));
    }
}

/// Build a pane environment from `parent` (`KEY`, `VALUE` pairs).
///
/// Every variable is kept except host-terminal identifiers and stale `BIRD_*`
/// names. `TERM`, `COLORTERM`, and `TERM_PROGRAM` are then set to Bird's
/// values, along with `BIRD_INSTANCE_ID` and `BIRD_SOCKET`. `PATH` is filled
/// in only when the parent had none. Callers add `BIRD_PANE`.
pub fn build_child_env(
    parent: &[(&str, &str)],
    instance_id: &str,
    socket: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (key, value) in parent {
        if !valid_env_key(key) || host_terminal_key(key) || value.contains('\0') {
            continue;
        }
        put_pair(&mut out, key, value);
    }
    if !out.iter().any(|(k, _)| k == "PATH") {
        out.push(("PATH".to_string(), FALLBACK_PATH.to_string()));
    }
    put_pair(&mut out, "TERM", "xterm-256color");
    put_pair(&mut out, "COLORTERM", "truecolor");
    put_pair(&mut out, "TERM_PROGRAM", "bird");
    put_pair(&mut out, "BIRD_INSTANCE_ID", instance_id);
    put_pair(&mut out, "BIRD_SOCKET", socket);
    out
}

/// How reluctantly a forwarded variable is dropped when the socket request
/// would otherwise exceed `max_bytes`. Identity and `PATH` are kept until
/// the request is given up; API keys, proxies, and CA settings go next.
fn forward_rank(key: &str) -> u8 {
    if matches!(key, "PATH" | "HOME" | "USER" | "LOGNAME" | "SHELL") {
        2
    } else if key.ends_with("_API_KEY")
        || key.ends_with("_PROXY")
        || key.contains("CERT")
        || key.starts_with("XDG_")
        || key == "SSH_AUTH_SOCK"
    {
        1
    } else {
        0
    }
}

fn request_len(method: &str, params: &Value) -> Option<usize> {
    let request = json!({"id": 1, "method": method, "params": params});
    let bytes = serde_json::to_vec(&request).ok()?;
    Some(bytes.len() + 1)
}

fn env_object(pairs: &[(String, String)]) -> Value {
    let mut map = serde_json::Map::new();
    for (key, value) in pairs {
        map.insert(key.clone(), Value::String(value.clone()));
    }
    Value::Object(map)
}

fn drop_largest(pairs: &mut Vec<(String, String)>, rank: u8) -> bool {
    let mut best: Option<(usize, usize)> = None;
    for (index, (key, value)) in pairs.iter().enumerate() {
        if forward_rank(key) != rank {
            continue;
        }
        let len = value.len();
        if best.map(|(_, n)| len > n).unwrap_or(true) {
            best = Some((index, len));
        }
    }
    match best {
        Some((index, _)) => {
            pairs.remove(index);
            true
        }
        None => false,
    }
}

/// `params` plus an `env` object: the caller's environment with host-terminal
/// identifiers removed. The daemon applies Bird's own `TERM` and `BIRD_*`
/// values, so those are not sent.
///
/// The encoded `{"id":1,"method","params"}` line, including the newline, stays
/// within `max_bytes`. Oversized ordinary variables are dropped first. API
/// keys, proxies, CA settings, and `XDG_*` are dropped only when the request
/// still does not fit. `PATH`, `HOME`, `USER`, `LOGNAME`, and `SHELL` are not
/// dropped; if they alone cannot fit, `env` is left off so the spawn still
/// works and the daemon uses its own environment.
pub fn forward_env(
    pairs: Vec<(String, String)>,
    method: &str,
    mut params: Value,
    max_bytes: usize,
) -> Value {
    if !params.is_object() {
        return params;
    }
    let mut kept: Vec<(String, String)> = Vec::new();
    for (key, value) in pairs {
        if !valid_env_key(&key) || host_terminal_key(&key) || value.contains('\0') {
            continue;
        }
        put_pair(&mut kept, &key, &value);
    }
    let fits = |params: &Value, kept: &[(String, String)]| -> bool {
        let mut trial = params.clone();
        trial["env"] = env_object(kept);
        request_len(method, &trial).unwrap_or(usize::MAX) <= max_bytes
    };
    if !fits(&params, &kept) {
        while !fits(&params, &kept) && drop_largest(&mut kept, 0) {}
    }
    if !fits(&params, &kept) {
        while !fits(&params, &kept) && drop_largest(&mut kept, 1) {}
    }
    if fits(&params, &kept) {
        params["env"] = env_object(&kept);
    } else if let Some(obj) = params.as_object_mut() {
        obj.remove("env");
    }
    params
}

pub fn parent_env_pairs() -> Vec<(String, String)> {
    std::env::vars().collect()
}

pub fn spawn(
    argv: &[String],
    cwd: &Path,
    env_pairs: &[(String, String)],
) -> Result<Pty, BirdError> {
    if argv.is_empty() || argv.iter().any(|arg| arg.is_empty() || arg.contains('\0')) {
        return Err(BirdError::new(code::INVALID_REQUEST, "invalid argv"));
    }
    let path_env = env_pairs
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str())
        .unwrap_or("/usr/bin:/bin");
    let program = resolve_program(&argv[0], cwd, path_env).ok_or_else(|| {
        BirdError::new(code::SPAWN_FAILED, "spawn failed: program not found")
    })?;

    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let mut winsz = libc::winsize {
        ws_row: DEFAULT_ROWS,
        ws_col: DEFAULT_COLS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut winsz,
        )
    };
    if rc != 0 {
        return Err(BirdError::new(
            code::SPAWN_FAILED,
            "spawn failed: could not allocate a pty",
        ));
    }
    let master_fd = unsafe { OwnedFd::from_raw_fd(master) };
    let slave_fd = unsafe { OwnedFd::from_raw_fd(slave) };
    set_cloexec(master_fd.as_raw_fd());
    set_cloexec(slave_fd.as_raw_fd());
    if let Err(err) = configure_slave(slave_fd.as_raw_fd()) {
        return Err(BirdError::new(
            code::SPAWN_FAILED,
            format!("spawn failed: {err}"),
        ));
    }

    let prog = CString::new(program.as_os_str().as_bytes()).map_err(|_| {
        BirdError::new(code::SPAWN_FAILED, "spawn failed: program path")
    })?;
    let cwd_c = CString::new(cwd.as_os_str().as_bytes()).map_err(|_| {
        BirdError::new(code::SPAWN_FAILED, "spawn failed: cwd")
    })?;
    let argv_c = cstring_list(argv)?;
    let env_c = env_cstrings(env_pairs)?;
    let mut argv_ptrs: Vec<*const libc::c_char> =
        argv_c.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut env_ptrs: Vec<*const libc::c_char> = env_c.iter().map(|s| s.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());

    let mut pipes = [0; 2];
    if unsafe { libc::pipe(pipes.as_mut_ptr()) } != 0 {
        return Err(BirdError::new(code::SPAWN_FAILED, "spawn failed: pipe"));
    }
    set_cloexec(pipes[0]);
    set_cloexec(pipes[1]);

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe {
            libc::close(pipes[0]);
            libc::close(pipes[1]);
        }
        return Err(BirdError::new(code::SPAWN_FAILED, "spawn failed: fork"));
    }
    if pid == 0 {
        // Forked child. Do not allocate, lock, or return into Rust destructors.
        unsafe {
            child_exec(
                master_fd.as_raw_fd(),
                slave_fd.as_raw_fd(),
                pipes[0],
                pipes[1],
                &cwd_c,
                &prog,
                argv_ptrs.as_ptr(),
                env_ptrs.as_ptr(),
            );
        }
    }

    drop(slave_fd);
    unsafe { libc::close(pipes[1]) };
    let exec_errno = read_exec_status(pipes[0]);
    unsafe { libc::close(pipes[0]) };
    if let Some(errno) = exec_errno {
        let mut status = 0;
        unsafe { libc::waitpid(pid, &mut status, 0) };
        let detail = io::Error::from_raw_os_error(errno);
        return Err(BirdError::new(
            code::SPAWN_FAILED,
            format!("spawn failed: {detail}"),
        ));
    }
    Ok(Pty {
        pid,
        master: master_fd,
    })
}

fn cstring_list(values: &[String]) -> Result<Vec<CString>, BirdError> {
    values
        .iter()
        .map(|value| {
            CString::new(value.as_str())
                .map_err(|_| BirdError::new(code::INVALID_REQUEST, "invalid argv"))
        })
        .collect()
}

fn env_cstrings(pairs: &[(String, String)]) -> Result<Vec<CString>, BirdError> {
    pairs
        .iter()
        .map(|(key, value)| {
            CString::new(format!("{key}={value}"))
                .map_err(|_| BirdError::new(code::SPAWN_FAILED, "spawn failed: environment"))
        })
        .collect()
}

fn resolve_program(argv0: &str, cwd: &Path, path_env: &str) -> Option<PathBuf> {
    let path = Path::new(argv0);
    if argv0.contains('/') {
        let full = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        return Some(full);
    }
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(argv0);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}

fn configure_slave(fd: RawFd) -> io::Result<()> {
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut term) != 0 {
            return Err(io::Error::last_os_error());
        }
        term.c_iflag |= libc::ICRNL | libc::IXON;
        term.c_oflag |= libc::OPOST | libc::ONLCR;
        term.c_lflag |= libc::ICANON | libc::ECHO | libc::ECHOE | libc::ISIG;
        if libc::tcsetattr(fd, libc::TCSANOW, &term) != 0 {
            return Err(io::Error::last_os_error());
        }
        let winsz = libc::winsize {
            ws_row: DEFAULT_ROWS,
            ws_col: DEFAULT_COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if libc::ioctl(fd, libc::TIOCSWINSZ, &winsz) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// Returns `None` when `exec` succeeded (the write end closed) and `Some(errno)`
/// when the child reported a failure.
fn read_exec_status(fd: RawFd) -> Option<i32> {
    let mut buf = [0u8; 4];
    let mut got = 0usize;
    while got < buf.len() {
        let n = unsafe {
            libc::read(
                fd,
                buf[got..].as_mut_ptr() as *mut libc::c_void,
                buf.len() - got,
            )
        };
        if n == 0 {
            return if got == 0 { None } else { Some(libc::EIO) };
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Some(err.raw_os_error().unwrap_or(libc::EIO));
        }
        got += n as usize;
    }
    Some(i32::from_ne_bytes(buf))
}

unsafe fn child_exec(
    master: RawFd,
    slave: RawFd,
    err_read: RawFd,
    err_write: RawFd,
    cwd: &CString,
    prog: &CString,
    argv: *const *const libc::c_char,
    envp: *const *const libc::c_char,
) -> ! {
    libc::close(master);
    libc::close(err_read);
    if libc::setsid() < 0 {
        fail(err_write);
    }
    if libc::ioctl(slave, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
        fail(err_write);
    }
    if libc::dup2(slave, 0) < 0 || libc::dup2(slave, 1) < 0 || libc::dup2(slave, 2) < 0 {
        fail(err_write);
    }
    if slave > 2 {
        libc::close(slave);
    }
    for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGPIPE] {
        libc::signal(sig, libc::SIG_DFL);
    }
    let mut fd = 3;
    while fd < 1024 {
        if fd != err_write {
            libc::close(fd);
        }
        fd += 1;
    }
    if libc::chdir(cwd.as_ptr()) < 0 {
        fail(err_write);
    }
    libc::execve(prog.as_ptr(), argv, envp);
    fail(err_write);
}

unsafe fn fail(fd: RawFd) -> ! {
    let err = *libc::__error();
    let bytes = err.to_ne_bytes();
    libc::write(
        fd,
        bytes.as_ptr() as *const libc::c_void,
        bytes.len(),
    );
    libc::_exit(127);
}

/// SIGHUP, 250 ms, SIGTERM, 250 ms, SIGKILL, then reap.
/// `pid` must be the positive process-group leader created by `setsid`.
pub fn kill_ladder(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    let _ = signal_group(pid, libc::SIGHUP);
    if let Some(code) = wait_for(pid, KILL_STEP) {
        return Some(code);
    }
    let _ = signal_group(pid, libc::SIGTERM);
    if let Some(code) = wait_for(pid, KILL_STEP) {
        return Some(code);
    }
    let _ = signal_group(pid, libc::SIGKILL);
    wait_for(pid, Duration::from_secs(2))
}

/// The same SIGHUP, SIGTERM, SIGKILL ladder, but every signal goes through
/// `send`, which decides (under the caller's own lock) whether the process
/// is still the one it started, and `reaped` is the only reaper. When `send`
/// refuses, no signal is sent and the ladder stops. Returns whether the
/// process has been reaped.
pub fn stop_ladder(mut send: impl FnMut(i32) -> bool, mut reaped: impl FnMut() -> bool) -> bool {
    let steps = [
        (libc::SIGHUP, KILL_STEP),
        (libc::SIGTERM, KILL_STEP),
        (libc::SIGKILL, Duration::from_secs(2)),
    ];
    for (sig, budget) in steps {
        if reaped() {
            return true;
        }
        if !send(sig) {
            return reaped();
        }
        let start = Instant::now();
        loop {
            if reaped() {
                return true;
            }
            if start.elapsed() >= budget {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    reaped()
}

pub fn signal_group(pid: i32, sig: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::other("refusing to signal an unspecified process"));
    }
    let rc = unsafe { libc::killpg(pid, sig) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

fn wait_for(pid: i32, budget: Duration) -> Option<i32> {
    let start = Instant::now();
    loop {
        let mut status = 0;
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == pid {
            return Some(status_code(status));
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ECHILD) {
                return Some(0);
            }
            return None;
        }
        if start.elapsed() >= budget {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn status_code(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        -1
    }
}

pub fn write_master(fd: RawFd, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::EAGAIN) {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::other("short pty write"));
        }
        buf = &buf[n as usize..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn child_env_keeps_user_variables_and_strips_host_terminals() {
        let parent = [
            ("HOME", "/tmp/home"),
            ("PATH", "/bin"),
            ("USER", "tester"),
            ("XAI_API_KEY", "bird-env-secret-7c2e9a"),
            ("GROK_API_KEY", "grok-test-key"),
            ("ANTHROPIC_API_KEY", "anthropic-test-key"),
            ("OPENAI_API_KEY", "openai-test-key"),
            ("HTTPS_PROXY", "http://proxy.example:8443"),
            ("HTTP_PROXY", "http://proxy.example:8443"),
            ("NO_PROXY", "localhost"),
            ("NODE_EXTRA_CA_CERTS", "/tmp/ca.pem"),
            ("SSL_CERT_FILE", "/tmp/ca.pem"),
            ("SSH_AUTH_SOCK", "/tmp/ssh.sock"),
            ("XDG_CONFIG_HOME", "/tmp/xdg"),
            ("CUSTOM_VAR", "kept"),
            ("ITERM_SESSION_ID", "secret-session"),
            ("WEZTERM_PANE", "1"),
            ("TMUX", "on"),
            ("TMUX_PANE", "%1"),
            ("STY", "screen-session"),
            ("TERM", "ghostty"),
            ("TERM_PROGRAM", "ghostty"),
            ("TERM_PROGRAM_VERSION", "host-ver"),
            ("COLORTERM", "nope"),
            ("GHOSTTY_RESOURCES_DIR", "ghostty-host-marker"),
            ("KITTY_WINDOW_ID", "kitty-host"),
            ("VSCODE_PID", "vscode-host"),
            ("WT_SESSION", "wt-host"),
            ("ALACRITTY_LOG", "alacritty-host"),
            ("KONSOLE_VERSION", "konsole-host"),
            ("TERMINAL_EMULATOR", "term-emu-host"),
            ("LC_TERMINAL", "lc-term-host"),
            ("LC_TERMINAL_VERSION", "lc-term-ver"),
            ("BIRD_OLD", "stale-bird-value"),
            ("BIRD_SOCKET", "stale-bird-socket"),
            ("BIRD_PANE", "stale-pane"),
            ("BIRD_INSTANCE_ID", "stale-instance"),
            ("bad key", "nope"),
            ("1START", "nope"),
        ];
        let env = build_child_env(&parent, "abc", "/tmp/bird.sock");
        assert_eq!(value(&env, "HOME"), Some("/tmp/home"));
        assert_eq!(value(&env, "PATH"), Some("/bin"));
        assert_eq!(value(&env, "USER"), Some("tester"));
        assert_eq!(value(&env, "XAI_API_KEY"), Some("bird-env-secret-7c2e9a"));
        assert_eq!(value(&env, "GROK_API_KEY"), Some("grok-test-key"));
        assert_eq!(value(&env, "ANTHROPIC_API_KEY"), Some("anthropic-test-key"));
        assert_eq!(value(&env, "OPENAI_API_KEY"), Some("openai-test-key"));
        assert_eq!(value(&env, "HTTPS_PROXY"), Some("http://proxy.example:8443"));
        assert_eq!(value(&env, "HTTP_PROXY"), Some("http://proxy.example:8443"));
        assert_eq!(value(&env, "NO_PROXY"), Some("localhost"));
        assert_eq!(value(&env, "NODE_EXTRA_CA_CERTS"), Some("/tmp/ca.pem"));
        assert_eq!(value(&env, "SSL_CERT_FILE"), Some("/tmp/ca.pem"));
        assert_eq!(value(&env, "SSH_AUTH_SOCK"), Some("/tmp/ssh.sock"));
        assert_eq!(value(&env, "XDG_CONFIG_HOME"), Some("/tmp/xdg"));
        assert_eq!(value(&env, "CUSTOM_VAR"), Some("kept"));
        assert_eq!(value(&env, "TERM"), Some("xterm-256color"));
        assert_eq!(value(&env, "COLORTERM"), Some("truecolor"));
        assert_eq!(value(&env, "TERM_PROGRAM"), Some("bird"));
        assert_eq!(value(&env, "BIRD_INSTANCE_ID"), Some("abc"));
        assert_eq!(value(&env, "BIRD_SOCKET"), Some("/tmp/bird.sock"));
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        for banned in [
            "ITERM_SESSION_ID",
            "WEZTERM_PANE",
            "TMUX",
            "TMUX_PANE",
            "STY",
            "TERM_PROGRAM_VERSION",
            "GHOSTTY_RESOURCES_DIR",
            "KITTY_WINDOW_ID",
            "VSCODE_PID",
            "WT_SESSION",
            "ALACRITTY_LOG",
            "KONSOLE_VERSION",
            "TERMINAL_EMULATOR",
            "LC_TERMINAL",
            "LC_TERMINAL_VERSION",
            "BIRD_OLD",
            "BIRD_PANE",
            "bad key",
            "1START",
        ] {
            assert!(!keys.contains(&banned), "{banned} was copied");
        }
        for marker in [
            "secret-session",
            "ghostty-host-marker",
            "stale-bird-value",
            "stale-bird-socket",
            "stale-pane",
            "stale-instance",
            "kitty-host",
            "vscode-host",
        ] {
            assert!(!env.iter().any(|(_, v)| v.contains(marker)), "{marker} survived");
        }
    }

    #[test]
    fn child_env_fills_path_when_the_parent_has_none() {
        let env = build_child_env(&[], "abc", "/tmp/bird.sock");
        assert_eq!(value(&env, "PATH"), Some("/usr/bin:/bin:/usr/sbin:/sbin"));
        assert_eq!(value(&env, "TERM_PROGRAM"), Some("bird"));
    }

    #[test]
    fn forward_env_keeps_api_keys_drops_host_ids_and_fits_the_socket() {
        let pairs = vec![
            ("PATH".into(), "/bin".into()),
            ("HOME".into(), "/tmp/home".into()),
            ("XAI_API_KEY".into(), "bird-env-secret-7c2e9a".into()),
            ("HTTPS_PROXY".into(), "http://proxy.example:8443".into()),
            ("CUSTOM_VAR".into(), "kept".into()),
            ("GHOSTTY_RESOURCES_DIR".into(), "ghostty-host-marker".into()),
            ("BIRD_OLD".into(), "stale-bird-value".into()),
            ("TERM_PROGRAM".into(), "ghostty".into()),
            ("HUGE".into(), "h".repeat(80_000)),
        ];
        let params = json!({"name": "n", "cwd": "/", "argv": ["/bin/sh"]});
        let out = forward_env(pairs, "pane.spawn", params, 64 * 1024);
        let env = out["env"].as_object().expect("env object");
        assert_eq!(env["XAI_API_KEY"], "bird-env-secret-7c2e9a");
        assert_eq!(env["HTTPS_PROXY"], "http://proxy.example:8443");
        assert_eq!(env["CUSTOM_VAR"], "kept");
        assert_eq!(env["PATH"], "/bin");
        assert!(env.get("HUGE").is_none(), "oversized value was forwarded");
        assert!(env.get("GHOSTTY_RESOURCES_DIR").is_none());
        assert!(env.get("BIRD_OLD").is_none());
        assert!(env.get("TERM_PROGRAM").is_none());
        let len = request_len("pane.spawn", &out).unwrap();
        assert!(len <= 64 * 1024, "request is {len} bytes");
        let rendered = serde_json::to_string(&out).unwrap();
        assert!(!rendered.contains("ghostty-host-marker"));
        assert!(!rendered.contains("stale-bird-value"));
    }

    #[test]
    fn forward_env_omits_env_when_identity_variables_cannot_fit() {
        let pairs = vec![
            ("PATH".into(), "p".repeat(80_000)),
            ("HOME".into(), "/tmp/home".into()),
        ];
        let params = json!({"name": "n", "cwd": "/", "argv": ["/bin/sh"]});
        let out = forward_env(pairs, "pane.spawn", params, 1024);
        assert!(out.get("env").is_none(), "an unusable env was still attached: {out}");
    }

    #[test]
    fn kill_step_is_a_quarter_second() {
        assert_eq!(KILL_STEP, Duration::from_millis(250));
    }

    #[test]
    fn stop_ladder_sends_nothing_when_refused() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut asked = 0;
        let reaped = stop_ladder(
            |_| {
                asked += 1;
                false
            },
            || false,
        );
        assert!(!reaped);
        assert_eq!(asked, 1, "ladder kept going after a refusal");
        assert!(child.try_wait().unwrap().is_none(), "refused ladder still signalled");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn kill_ladder_refuses_non_positive_pid() {
        assert_eq!(kill_ladder(0), None);
        assert_eq!(kill_ladder(-1), None);
    }
}
