//! The host terminal: raw mode, alternate screen, restore on every exit
//! path, window size, signals, and the self-pipe that wakes the event loop.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Mutex;

static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static MOUSE: AtomicBool = AtomicBool::new(false);
static WAKE_W: AtomicI32 = AtomicI32::new(-1);
pub static WINCH: AtomicBool = AtomicBool::new(false);
pub static QUIT: AtomicBool = AtomicBool::new(false);

const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[H\x1b[2J";
const LEAVE: &str = "\x1b[0m\x1b[?2004l\x1b[?25h\x1b[?1049l";
const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";

/// stdin and stdout are terminals and we are the terminal's foreground job.
pub fn interactive() -> bool {
    unsafe {
        libc::isatty(0) == 1
            && libc::isatty(1) == 1
            && libc::tcgetpgrp(0) == libc::getpgrp()
    }
}

pub fn write_all(bytes: &[u8]) -> io::Result<()> {
    let mut rest = bytes;
    while !rest.is_empty() {
        let n = unsafe { libc::write(1, rest.as_ptr() as *const libc::c_void, rest.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                _ => return Err(err),
            }
        }
        rest = &rest[n as usize..];
    }
    Ok(())
}

pub fn size() -> (u16, u16) {
    for fd in [1, 0] {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            return (ws.ws_col, ws.ws_row);
        }
    }
    (80, 24)
}

/// Raw mode and the alternate screen. Safe to call again after `leave`.
pub fn enter(mouse: bool) -> io::Result<()> {
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
        return Err(io::Error::last_os_error());
    }
    {
        let mut slot = SAVED.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(saved);
        }
    }
    let mut raw = saved;
    unsafe {
        libc::cfmakeraw(&mut raw);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        libc::tcsetattr(0, libc::TCSANOW, &raw);
    }
    ACTIVE.store(true, Ordering::SeqCst);
    MOUSE.store(mouse, Ordering::SeqCst);
    let mut out = String::from(ENTER);
    if mouse {
        out.push_str(MOUSE_ON);
    }
    write_all(out.as_bytes())
}

/// Back to the app's screen after an attach handed the terminal over
/// (raw mode stays on).
pub fn reenter() {
    let mut out = String::from(ENTER);
    if MOUSE.load(Ordering::SeqCst) {
        out.push_str(MOUSE_ON);
    }
    let _ = write_all(out.as_bytes());
}

/// Put the terminal back as it was. Idempotent; safe from a panic hook.
pub fn leave() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = String::new();
    if MOUSE.load(Ordering::SeqCst) {
        out.push_str(MOUSE_OFF);
    }
    out.push_str(LEAVE);
    let _ = write_all(out.as_bytes());
    let saved = SAVED.lock().map(|s| *s).unwrap_or(None);
    if let Some(saved) = saved {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
    }
}

pub fn mouse_on() -> bool {
    MOUSE.load(Ordering::SeqCst)
}

pub fn set_mouse(on: bool) {
    if MOUSE.swap(on, Ordering::SeqCst) != on && ACTIVE.load(Ordering::SeqCst) {
        let _ = write_all(if on { MOUSE_ON } else { MOUSE_OFF }.as_bytes());
    }
}

/// Wake the event loop from any thread (or a signal handler).
pub fn wake() {
    let fd = WAKE_W.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = 1u8;
        unsafe { libc::write(fd, &b as *const u8 as *const libc::c_void, 1) };
    }
}

extern "C" fn on_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::SeqCst);
    wake();
}

extern "C" fn on_quit(_: libc::c_int) {
    QUIT.store(true, Ordering::SeqCst);
    wake();
}

fn install(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as usize;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(sig, &action, std::ptr::null_mut());
    }
}

/// The self-pipe's read end. Signals: WINCH redraws, INT/TERM/HUP quit.
pub fn setup() -> io::Result<i32> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in fds {
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    WAKE_W.store(fds[1], Ordering::SeqCst);
    install(libc::SIGWINCH, on_winch);
    install(libc::SIGINT, on_quit);
    install(libc::SIGTERM, on_quit);
    install(libc::SIGHUP, on_quit);
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        leave();
        previous(info);
    }));
    Ok(fds[0])
}

pub fn drain(fd: i32) {
    let mut buf = [0u8; 64];
    while unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) } > 0 {}
}

/// Ctrl-Z: give the terminal back, stop, and come back on `fg`.
pub fn suspend(mouse: bool) {
    leave();
    unsafe { libc::kill(0, libc::SIGTSTP) };
    let _ = enter(mouse);
}

/// Read what is available on fd 0 (non-blocking after poll said ready).
pub fn read_stdin(buf: &mut [u8]) -> io::Result<usize> {
    let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}
