//! PTY creation and the stop ladder.
//!
//! The child path after `fork` uses only async-signal-safe calls: `setsid`,
//! `ioctl`, `dup2`, `close`, `chdir`, `execve`, `write`, `_exit`.

use crate::error::{code, BirdError};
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

const ALLOWED_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TMPDIR",
    "TZ",
];

pub struct Pty {
    pub pid: i32,
    pub master: OwnedFd,
}

/// Build a cleaned environment for a pane. Host terminal identifiers are not
/// copied. `parent` is a list of `KEY=VALUE` pairs the daemon itself inherited.
pub fn build_child_env(
    parent: &[(&str, &str)],
    instance_id: &str,
    socket: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for key in ALLOWED_ENV {
        if let Some((_, value)) = parent.iter().find(|(k, _)| *k == *key) {
            out.push(((*key).to_string(), (*value).to_string()));
        }
    }
    if !out.iter().any(|(k, _)| k == "PATH") {
        out.push((
            "PATH".to_string(),
            "/usr/bin:/bin:/usr/sbin:/sbin".to_string(),
        ));
    }
    out.push(("TERM".to_string(), "xterm-256color".to_string()));
    out.push(("COLORTERM".to_string(), "truecolor".to_string()));
    out.push(("TERM_PROGRAM".to_string(), "bird".to_string()));
    out.push(("BIRD_INSTANCE_ID".to_string(), instance_id.to_string()));
    out.push(("BIRD_SOCKET".to_string(), socket.to_string()));
    out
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

    #[test]
    fn child_env_strips_host_terminal_ids() {
        let parent = [
            ("HOME", "/tmp/home"),
            ("PATH", "/bin"),
            ("ITERM_SESSION_ID", "secret-session"),
            ("WEZTERM_PANE", "1"),
            ("TMUX", "on"),
            ("TMUX_PANE", "%1"),
            ("STY", "1"),
            ("TERM", "ghostty"),
            ("TERM_PROGRAM", "ghostty"),
            ("COLORTERM", "nope"),
            ("GHOSTTY_RESOURCES_DIR", "/tmp/g"),
            ("KITTY_WINDOW_ID", "9"),
        ];
        let env = build_child_env(&parent, "abc", "/tmp/bird.sock");
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"HOME"));
        assert!(keys.contains(&"PATH"));
        assert!(!keys.iter().any(|k| k.contains("ITERM") || k.contains("WEZ") || k.contains("TMUX")));
        assert_eq!(
            env.iter().find(|(k, _)| k == "TERM").map(|(_, v)| v.as_str()),
            Some("xterm-256color")
        );
        assert_eq!(
            env.iter().find(|(k, _)| k == "TERM_PROGRAM").map(|(_, v)| v.as_str()),
            Some("bird")
        );
        assert_eq!(
            env.iter().find(|(k, _)| k == "COLORTERM").map(|(_, v)| v.as_str()),
            Some("truecolor")
        );
        assert!(env.iter().any(|(k, v)| k == "BIRD_INSTANCE_ID" && v == "abc"));
        assert!(env.iter().any(|(k, v)| k == "BIRD_SOCKET" && v == "/tmp/bird.sock"));
        assert!(!env.iter().any(|(_, v)| v.contains("secret-session")));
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
