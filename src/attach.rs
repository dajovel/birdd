//! `bird attach`: one pane's PTY over the existing local socket.
//!
//! Handshake: the client sends one normal JSON request line,
//! `{"id":1,"method":"pane.attach","params":{"name":N,"mode":"write"|"observe","cols":C,"rows":R}}`.
//! The daemon answers with one JSON line. On success the same connection
//! becomes a stream for the life of the attach:
//!
//! - daemon to client: raw terminal bytes. First a colored snapshot of the
//!   current screen, then the pane's own PTY output as it arrives.
//! - client to daemon: frames of `[kind u8][len u16 big-endian][payload]`.
//!   `INPUT` bytes go to the PTY master unchanged (never interpreted),
//!   `RESIZE` carries `cols u16, rows u16`, `DETACH` ends the attach.
//!
//! Closing the socket also detaches. The pane's process keeps running.

use crate::client;
use crate::error::{code, BirdError};
use crate::protocol::{self, MAX_REQUEST_BYTES};
use crate::runtime;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const FRAME_INPUT: u8 = 0;
pub const FRAME_RESIZE: u8 = 1;
pub const FRAME_DETACH: u8 = 2;
pub const FRAME_SCROLL: u8 = 3;
pub const MAX_FRAME: usize = u16::MAX as usize;
/// Written to the local terminal when an attach ends, so modes the pane
/// turned on (alternate screen, hidden cursor, mouse and focus reports,
/// bracketed paste, application cursor keys and keypad) do not outlive it.
pub const TERMINAL_RESET: &[u8] = b"\x1b[0m\x1b[?1049l\x1b[?25h\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b>";
const ATTACH_MOUSE: &[u8] = b"\x1b[?1000h\x1b[?1006h";
/// How long `bird attach` retries while another writable attach is closing.
const BUSY_RETRY: Duration = Duration::from_millis(1500);

pub fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len().min(MAX_FRAME);
    let mut out = Vec::with_capacity(3 + len);
    out.push(kind);
    out.extend_from_slice(&(len as u16).to_be_bytes());
    out.extend_from_slice(&payload[..len]);
    out
}

pub fn input_frames(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 3);
    for chunk in bytes.chunks(MAX_FRAME) {
        out.extend(frame(FRAME_INPUT, chunk));
    }
    out
}

pub fn resize_frame(cols: u16, rows: u16) -> Vec<u8> {
    let mut payload = cols.to_be_bytes().to_vec();
    payload.extend_from_slice(&rows.to_be_bytes());
    frame(FRAME_RESIZE, &payload)
}

pub fn parse_resize(payload: &[u8]) -> Option<(u16, u16)> {
    if payload.len() != 4 {
        return None;
    }
    let cols = u16::from_be_bytes([payload[0], payload[1]]);
    let rows = u16::from_be_bytes([payload[2], payload[3]]);
    Some((cols, rows))
}

/// Incremental frame decoder; a frame split across reads is kept.
#[derive(Default)]
pub struct FrameReader {
    buf: Vec<u8>,
}

impl FrameReader {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        if self.buf.len() < 3 {
            return None;
        }
        let len = u16::from_be_bytes([self.buf[1], self.buf[2]]) as usize;
        if self.buf.len() < 3 + len {
            return None;
        }
        let kind = self.buf[0];
        let payload = self.buf[3..3 + len].to_vec();
        self.buf.drain(..3 + len);
        Some((kind, payload))
    }
}

static WINCH: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::SeqCst);
}

extern "C" fn on_quit(_: libc::c_int) {
    QUIT.store(true, Ordering::SeqCst);
}

fn install_handler(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as usize;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(sig, &action, std::ptr::null_mut());
    }
}

/// Size of the terminal on `fd`, if it is one.
fn term_size(fd: i32) -> Option<(u16, u16)> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if rc != 0 || ws.ws_col == 0 || ws.ws_row == 0 {
        return None;
    }
    Some((ws.ws_col, ws.ws_row))
}

/// Puts stdin in raw mode and restores it on drop.
struct RawMode {
    saved: Option<libc::termios>,
}

impl RawMode {
    fn enter() -> Self {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::isatty(0) } != 1 || unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
            return Self { saved: None };
        }
        let mut raw = saved;
        unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(0, libc::TCSANOW, &raw);
        }
        Self { saved: Some(saved) }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(saved) = self.saved {
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
        }
    }
}

pub struct Options<'a> {
    pub name: &'a str,
    pub observe: bool,
    pub size: Option<(u16, u16)>,
}

/// Run an attach on this process's stdin/stdout until detach. Returns the
/// process exit code.
pub fn run(runtime_dir: &Path, opts: &Options) -> Result<i32, BirdError> {
    install_handler(libc::SIGWINCH, on_winch);
    install_handler(libc::SIGTERM, on_quit);
    install_handler(libc::SIGHUP, on_quit);
    install_handler(libc::SIGINT, on_quit);
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let tty_in = unsafe { libc::isatty(0) } == 1;
    let size = opts.size.or_else(|| term_size(1)).or_else(|| term_size(0));
    let (mut stream, leftover) = handshake_with_retry(runtime_dir, opts, size)?;
    let raw = RawMode::enter();
    let mut out = std::io::stdout().lock();
    let _ = write_out(&mut out, ATTACH_MOUSE);
    if !leftover.is_empty() && write_out(&mut out, &leftover).is_err() {
        return Ok(0);
    }
    let mut last_size = size;
    let mut stdin_open = true;
    let mut ended_by_daemon = false;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if QUIT.load(Ordering::SeqCst) {
            break;
        }
        if WINCH.swap(false, Ordering::SeqCst) {
            let now = term_size(1).or_else(|| term_size(0));
            if let Some((cols, rows)) = now {
                if now != last_size {
                    last_size = now;
                    if stream.write_all(&resize_frame(cols, rows)).is_err() {
                        ended_by_daemon = true;
                        break;
                    }
                }
            }
        }
        let mut fds = [
            libc::pollfd {
                fd: if stdin_open { 0 } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 100) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }
        if fds[1].revents != 0 {
            match stream.read(&mut buf) {
                Ok(0) => {
                    ended_by_daemon = true;
                    break;
                }
                Ok(n) => {
                    if write_out(&mut out, &buf[..n]).is_err() || write_out(&mut out, ATTACH_MOUSE).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => {
                    ended_by_daemon = true;
                    break;
                }
            }
        }
        if stdin_open && fds[0].revents != 0 {
            let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                let (scroll, forwarded) = extract_wheel(&buf[..n as usize]);
                if scroll != 0 && stream.write_all(&frame(FRAME_SCROLL, &scroll.to_be_bytes())).is_err() {
                    ended_by_daemon = true;
                    break;
                }
                if !forwarded.is_empty() && stream.write_all(&input_frames(&forwarded)).is_err() {
                    ended_by_daemon = true;
                    break;
                }
            } else if n == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                // A terminal that hangs up ends the attach. A pipe that
                // reaches EOF only stops input; output keeps streaming.
                if tty_in {
                    break;
                }
                stdin_open = false;
            }
        }
    }
    let _ = stream.write_all(&frame(FRAME_DETACH, &[]));
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = write_out(&mut out, TERMINAL_RESET);
    drop(raw);
    if ended_by_daemon {
        let note = end_note(runtime_dir, opts.name);
        let _ = write_out(&mut out, note.as_bytes());
    }
    Ok(0)
}

/// Consume SGR wheel reports locally; Shift-modified mouse reports pass
/// through so terminal text selection remains available.
fn extract_wheel(bytes: &[u8]) -> (i16, Vec<u8>) {
    let mut out = Vec::new();
    let mut scroll = 0i16;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\x1b[<") {
            if let Some(end) = bytes[i..].iter().position(|b| *b == b'M' || *b == b'm') {
                let stop = i + end;
                let report = &bytes[i + 3..stop];
                let fields: Vec<&[u8]> = report.split(|b| *b == b';').collect();
                if fields.len() == 3 {
                    if let Ok(code) = std::str::from_utf8(fields[0]).unwrap_or("").parse::<u16>() {
                        if code & 64 != 0 && code & 4 == 0 {
                            scroll = scroll.saturating_add(if code & 1 == 0 { 3 } else { -3 });
                            i = stop + 1;
                            continue;
                        }
                    }
                }
                out.extend_from_slice(&bytes[i..=stop]);
                i = stop + 1;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    (scroll, out)
}

fn write_out(out: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    out.write_all(bytes)?;
    out.flush()
}

fn end_note(runtime_dir: &Path, name: &str) -> String {
    let state = client::call(runtime_dir, "pane.get", json!({"name": name}), Duration::from_secs(2));
    match state {
        Ok(value) if value.get("lifecycle").and_then(|v| v.as_str()) == Some("exited") => {
            let code = value
                .get("exit_code")
                .and_then(|v| v.as_i64())
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".into());
            format!("\r\n[bird: {name} exited, code {code}]\r\n")
        }
        _ => "\r\n[bird: attach ended]\r\n".to_string(),
    }
}

fn handshake_with_retry(
    runtime_dir: &Path,
    opts: &Options,
    size: Option<(u16, u16)>,
) -> Result<(UnixStream, Vec<u8>), BirdError> {
    let start = Instant::now();
    loop {
        match handshake(runtime_dir, opts, size) {
            Err(err) if err.code == code::ATTACH_BUSY && start.elapsed() < BUSY_RETRY => {
                std::thread::sleep(Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// Send the attach request and read the one-line reply. Bytes that arrived
/// after the reply line are the start of the stream and are returned.
fn handshake(
    runtime_dir: &Path,
    opts: &Options,
    size: Option<(u16, u16)>,
) -> Result<(UnixStream, Vec<u8>), BirdError> {
    let path = runtime::socket_path(runtime_dir);
    let mut stream = UnixStream::connect(&path)
        .map_err(|_| BirdError::new(code::UNAVAILABLE, "birdd is not running"))?;
    let self_uid = unsafe { libc::geteuid() };
    let mut uid = 0u32;
    let mut gid = 0u32;
    let cred = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0;
    if !protocol::authorize_peer(cred, uid, self_uid) {
        return Err(BirdError::new(code::PEER_REJECTED, "daemon peer uid rejected"));
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut params = json!({
        "name": opts.name,
        "mode": if opts.observe { "observe" } else { "write" },
    });
    if let Some((cols, rows)) = size {
        params["cols"] = json!(cols);
        params["rows"] = json!(rows);
    }
    let mut line = serde_json::to_vec(&json!({"id": 1, "method": "pane.attach", "params": params}))
        .map_err(|_| BirdError::new(code::INVALID_REQUEST, "could not encode the request"))?;
    line.push(b'\n');
    if line.len() > MAX_REQUEST_BYTES {
        return Err(BirdError::new(code::TOO_LARGE, "request is too large"));
    }
    stream
        .write_all(&line)
        .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write to birdd"))?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let index = loop {
        if let Some(index) = buf.iter().position(|b| *b == b'\n') {
            break index;
        }
        if buf.len() > MAX_REQUEST_BYTES {
            return Err(BirdError::new(code::TOO_LARGE, "reply is too large"));
        }
        match stream.read(&mut tmp) {
            Ok(0) => return Err(BirdError::new(code::UNAVAILABLE, "birdd closed the socket")),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err(BirdError::new(code::TIMEOUT, "timed out")),
        }
    };
    let leftover = buf.split_off(index + 1);
    let reply: Value = serde_json::from_slice(&buf)
        .map_err(|_| BirdError::new(code::UNAVAILABLE, "malformed response"))?;
    if let Some(err) = reply.get("error") {
        let name = err.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let message = err.get("message").and_then(|v| v.as_str()).unwrap_or("attach failed");
        return Err(BirdError::new(client::static_code(name), message));
    }
    let _ = stream.set_read_timeout(None);
    Ok((stream, leftover))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_split_reads_wait() {
        let mut wire = input_frames(b"\x1b[A hi");
        wire.extend(resize_frame(100, 30));
        wire.extend(frame(FRAME_DETACH, &[]));
        let mut reader = FrameReader::default();
        reader.push(&wire[..2]);
        assert!(reader.next_frame().is_none());
        reader.push(&wire[2..]);
        assert_eq!(reader.next_frame(), Some((FRAME_INPUT, b"\x1b[A hi".to_vec())));
        let (kind, payload) = reader.next_frame().unwrap();
        assert_eq!(kind, FRAME_RESIZE);
        assert_eq!(parse_resize(&payload), Some((100, 30)));
        assert_eq!(reader.next_frame(), Some((FRAME_DETACH, vec![])));
        assert!(reader.next_frame().is_none());
        assert_eq!(parse_resize(&[1, 2, 3]), None);
    }

    #[test]
    fn large_input_is_split_into_max_frames() {
        let big = vec![b'x'; MAX_FRAME + 10];
        let wire = input_frames(&big);
        let mut reader = FrameReader::default();
        reader.push(&wire);
        assert_eq!(reader.next_frame().unwrap().1.len(), MAX_FRAME);
        assert_eq!(reader.next_frame().unwrap().1.len(), 10);
    }

    #[test]
    fn wheel_is_local_but_shift_mouse_is_forwarded() {
        let (delta, rest) = extract_wheel(b"\x1b[<64;4;5Mkey\x1b[<68;4;5M");
        assert_eq!(delta, 3);
        assert_eq!(rest, b"key\x1b[<68;4;5M");
        assert_eq!(extract_wheel(b"\x1b[<65;4;5M").0, -3);
    }
}
