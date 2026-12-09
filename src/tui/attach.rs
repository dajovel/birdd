//! Attach from the app. `passthrough` hands the whole terminal to the pane,
//! like `bird attach`: raw bytes both ways, window size followed. The app
//! only watches the keyboard for the leader (Ctrl-] by default):
//!
//! - leader `d` or `q`: detach, back to the app
//! - leader leader: one real leader byte to the pane
//! - leader `n` / `p`: the next / previous agent
//! - leader `?`: the keys, in the terminal title
//! - leader `s`: the split menu (rendered attach and the split view); in
//!   the split view also arrows (focus), `z` (zoom), `x` (close pane),
//!   `w` (swap agent), `m` (change model)
//! - leader anything else: nothing is sent
//!
//! Pasted text (inside bracketed-paste markers) never triggers the leader.
//! The app itself never sends Escape; an Escape the person types goes
//! through like any other key.

use super::term;
use crate::attach::{frame, input_frames, resize_frame, FRAME_DETACH, TERMINAL_RESET};
use serde_json::json;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::Ordering;

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Detached,
    /// Switch to the next (1) or previous (-1) agent.
    Switch(isize),
    /// The pane exited or the daemon ended the stream.
    Ended,
    Quit,
    /// Leader `s`: open the split view on this agent, with its menu.
    Split,
}

/// A split-view command after the leader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Menu,
    /// Focus the pane above, below, left, or right: `A` `B` `D` `C`.
    Focus(Arrow),
    Zoom,
    Close,
    Swap,
    Model,
    /// Focus the next pane whose agent waits for an answer.
    NextWaiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrow {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Leader {
    /// Bytes to send to the pane.
    Send(Vec<u8>),
    Detach,
    Switch(isize),
    Help,
    /// The leader was pressed and waits for its second key.
    Pending,
    Unknown,
    /// A split-view command (`s`, arrows, `z`, `x`, `w`, `m`).
    Cmd(Cmd),
}

/// Splits keyboard bytes into what goes to the pane and leader commands.
pub struct LeaderFilter {
    pub leader: u8,
    pending: bool,
    in_paste: bool,
    tail: Vec<u8>,
    /// An escape sequence after the leader, still incomplete (`ESC`, or
    /// `ESC [`): the read may split it, so it waits for the next read.
    esc: Vec<u8>,
}

const PASTE_ON: &[u8] = b"\x1b[200~";
const PASTE_OFF: &[u8] = b"\x1b[201~";

impl LeaderFilter {
    pub fn new(leader: u8) -> Self {
        Self { leader, pending: false, in_paste: false, tail: Vec::new(), esc: Vec::new() }
    }

    /// An escape sequence after the leader is still incomplete.
    pub fn partial(&self) -> bool {
        !self.esc.is_empty()
    }

    /// Nothing followed an Escape after the leader (the caller waited a
    /// moment): a lone Escape, which does nothing.
    pub fn flush(&mut self) -> Vec<Leader> {
        if self.esc.is_empty() {
            return Vec::new();
        }
        self.esc.clear();
        vec![Leader::Unknown]
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Leader> {
        let mut out = Vec::new();
        let mut send = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            i += 1;
            // Track bracketed paste from the bytes themselves.
            self.tail.push(b);
            if self.tail.len() > 6 {
                self.tail.remove(0);
            }
            // After leader ESC (or ESC [ / ESC O), maybe from an earlier read.
            if !self.esc.is_empty() {
                if self.esc.len() == 1 && (b == b'[' || b == b'O') {
                    self.esc.push(b);
                    continue;
                }
                let lone = self.esc.len() == 1;
                self.esc.clear();
                if !send.is_empty() {
                    out.push(Leader::Send(std::mem::take(&mut send)));
                }
                if !lone {
                    let arrow = match b {
                        b'A' => Some(Arrow::Up),
                        b'B' => Some(Arrow::Down),
                        b'C' => Some(Arrow::Right),
                        b'D' => Some(Arrow::Left),
                        _ => None,
                    };
                    out.push(arrow.map(|a| Leader::Cmd(Cmd::Focus(a))).unwrap_or(Leader::Unknown));
                    continue;
                }
                // A lone Escape after the leader sends nothing; this byte is
                // read as usual.
                out.push(Leader::Unknown);
            }
            if self.pending {
                self.pending = false;
                if !send.is_empty() {
                    out.push(Leader::Send(std::mem::take(&mut send)));
                }
                // An arrow after the leader: `ESC [ X` or `ESC O X`, read
                // whole even when a read splits it.
                if b == 0x1b {
                    self.esc.push(b);
                    continue;
                }
                out.push(match b {
                    b'd' | b'q' | b'D' | b'Q' => Leader::Detach,
                    b'n' => Leader::Switch(1),
                    b'p' => Leader::Switch(-1),
                    b'?' => Leader::Help,
                    b's' => Leader::Cmd(Cmd::Menu),
                    b'z' => Leader::Cmd(Cmd::Zoom),
                    b'x' => Leader::Cmd(Cmd::Close),
                    b'w' => Leader::Cmd(Cmd::Swap),
                    b'm' => Leader::Cmd(Cmd::Model),
                    b'a' => Leader::Cmd(Cmd::NextWaiting),
                    x if x == self.leader => Leader::Send(vec![self.leader]),
                    _ => Leader::Unknown,
                });
                continue;
            }
            if b == self.leader && !self.in_paste {
                self.pending = true;
                continue;
            }
            send.push(b);
            if self.tail.ends_with(PASTE_ON) {
                self.in_paste = true;
            } else if self.tail.ends_with(PASTE_OFF) {
                self.in_paste = false;
            }
        }
        if !send.is_empty() {
            out.push(Leader::Send(send));
        }
        if self.pending || !self.esc.is_empty() {
            out.push(Leader::Pending);
        }
        out
    }
}

pub fn leader_name(b: u8) -> String {
    crate::config::leader_label(b)
}

fn title(text: &str) {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    let _ = term::write_all(format!("\x1b]2;{clean}\x07").as_bytes());
}

/// Attach to `name` full-screen until detach. The caller re-enters the app
/// screen afterwards.
pub fn passthrough(rt: &Path, name: &str, observe: bool, leader: u8, wake: i32) -> Result<End, String> {
    let (cols, rows) = term::size();
    let mode = if observe { "observe" } else { "write" };
    let mut params = json!({"name": name, "mode": mode});
    if !observe {
        params["cols"] = json!(cols);
        params["rows"] = json!(rows);
    }
    let (mut stream, rest, _) = super::preview::handshake(rt, params)?;
    let lname = leader_name(leader);
    // Save the title, clear the app screen, and give the pane a plain terminal.
    let _ = term::write_all(b"\x1b[22;0t\x1b[0m\x1b[?2004l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[H\x1b[2J\x1b[?25h");
    title(&format!("birdd · {name}{} · {lname} d detach", if observe { " (observe)" } else { "" }));
    let _ = term::write_all(&rest);
    let _ = stream.set_read_timeout(None);
    let mut filter = LeaderFilter::new(leader);
    let mut last_size = (cols, rows);
    let mut buf = vec![0u8; 32 * 1024];
    let end = loop {
        if term::QUIT.load(Ordering::SeqCst) {
            break End::Quit;
        }
        if term::WINCH.swap(false, Ordering::SeqCst) {
            let now = term::size();
            if now != last_size && !observe {
                last_size = now;
                if stream.write_all(&resize_frame(now.0, now.1)).is_err() {
                    break End::Ended;
                }
            }
        }
        let mut fds = [
            libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, if filter.partial() { 25 } else { 1000 }) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break End::Ended;
        }
        if rc == 0 && !filter.flush().is_empty() {
            title(&format!("birdd · {name} · {lname} d detaches"));
        }
        if fds[2].revents != 0 {
            term::drain(wake);
        }
        if fds[1].revents != 0 {
            match stream.read(&mut buf) {
                Ok(0) => break End::Ended,
                Ok(n) => {
                    if term::write_all(&buf[..n]).is_err() {
                        break End::Ended;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break End::Ended,
            }
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let n = match term::read_stdin(&mut buf) {
                Ok(0) => break End::Quit,
                Ok(n) => n,
                Err(_) => continue,
            };
            let mut result = None;
            for item in filter.feed(&buf[..n]) {
                match item {
                    Leader::Send(bytes) => {
                        if observe {
                            title(&format!("birdd · {name} (observe) · input is ignored · {lname} d detach"));
                        } else if stream.write_all(&input_frames(&bytes)).is_err() {
                            result = Some(End::Ended);
                        }
                    }
                    Leader::Detach => result = Some(End::Detached),
                    Leader::Switch(d) => result = Some(End::Switch(d)),
                    Leader::Pending => title(&format!("birdd · {name} · LEADER: d detach · n/p next/prev · {lname} sends {lname}")),
                    Leader::Help => title(&format!("birdd · {lname} d detach · {lname} n/p next/prev · {lname} {lname} sends {lname}")),
                    Leader::Unknown | Leader::Cmd(_) => title(&format!("birdd · {name} · {lname} d detaches")),
                }
                if result.is_some() {
                    break;
                }
            }
            if let Some(r) = result {
                break r;
            }
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            break End::Quit;
        }
    };
    let _ = stream.write_all(&frame(FRAME_DETACH, &[]));
    let _ = stream.shutdown(std::net::Shutdown::Both);
    // Undo whatever modes the pane turned on, then restore the title.
    let _ = term::write_all(TERMINAL_RESET);
    let _ = term::write_all(b"\x1b[23;0t");
    Ok(end)
}

/// Bytes for the pane, adjusted to the modes it asked for: the host
/// terminal stays in its normal modes during a rendered attach, so cursor
/// keys become SS3 when the pane wants application cursor keys, and paste
/// markers are dropped when the pane has not turned bracketed paste on.
pub fn translate(bytes: &[u8], app_cursor: bool, paste: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        if !paste && (rest.starts_with(PASTE_ON) || rest.starts_with(PASTE_OFF)) {
            i += PASTE_ON.len();
            continue;
        }
        if app_cursor && rest.len() >= 3 && rest[0] == 0x1b && rest[1] == b'[' && b"ABCDHF".contains(&rest[2]) {
            out.extend_from_slice(&[0x1b, b'O', rest[2]]);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Attach drawn by the app: the pane fills the window under a one-line top
/// bar that names it and says how to leave. The pane is resized to that
/// area (write mode). The host terminal's own modes never change.
pub fn rendered(rt: &Path, name: &str, observe: bool, leader: u8, wake: i32, mode: super::render::ColorMode, ascii: bool) -> Result<End, String> {
    use super::render::{Buffer, Rect, Renderer, Style};
    use super::theme;
    let (mut w, mut h) = term::size();
    let area_rows = h.saturating_sub(1).max(1);
    let mode_word = if observe { "observe" } else { "write" };
    let mut params = json!({"name": name, "mode": mode_word});
    if !observe {
        params["cols"] = json!(w);
        params["rows"] = json!(area_rows);
    }
    let (mut stream, rest, reply) = super::preview::handshake(rt, params)?;
    let cols = reply["cols"].as_u64().unwrap_or(w as u64) as usize;
    let rows = reply["rows"].as_u64().unwrap_or(area_rows as u64) as usize;
    let mut vt = crate::vt::Vt::new(cols.max(1), rows.max(1));
    vt.feed(&rest);
    let _ = stream.set_nonblocking(true);
    let mouse_was = term::mouse_on();
    term::set_mouse(true);
    let lname = leader_name(leader);
    let mut renderer = Renderer::new(mode);
    let mut cursor_was = None;
    let mut filter = LeaderFilter::new(leader);
    let mut note: Option<String> = None;
    let mut scroll_back = 0usize;
    let mut mouse_pending = Vec::new();
    let mut pending = false;
    let mut dirty = true;
    let mut last = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let mut buf = vec![0u8; 32 * 1024];
    let end = loop {
        if term::QUIT.load(Ordering::SeqCst) {
            break End::Quit;
        }
        if term::WINCH.swap(false, Ordering::SeqCst) {
            let (nw, nh) = term::size();
            if (nw, nh) != (w, h) {
                w = nw;
                h = nh;
                renderer.invalidate();
                if !observe {
                    let r = nh.saturating_sub(1).max(1);
                    if stream.write_all(&resize_frame(nw, r)).is_err() {
                        break End::Ended;
                    }
                    vt.resize(nw as usize, r as usize);
                }
                dirty = true;
            }
        }
        let since = last.elapsed();
        if dirty && since >= std::time::Duration::from_millis(33) {
            let mut frame = Buffer::new(w, h, theme::base());
            frame.fill(Rect::new(0, 0, w, 1), theme::bar());
            let mut x = 0;
            let tag = if observe { " OBSERVING " } else { " ATTACHED " };
            x += frame.put(x, 0, tag, theme::focus_block(), w);
            let text = if pending {
                format!(" LEADER: d detach · n/p next/prev agent · s split · {lname} sends {lname} · ? keys")
            } else if let Some(n) = &note {
                format!(" {name} · {n}")
            } else if observe {
                format!(" {name} · input is ignored · {lname} d detach")
            } else {
                format!(" {name} · {lname} d detach · {lname} ? keys")
            };
            let st = if pending { Style::new(theme::WAITING, theme::BAR).bold() } else { theme::bar() };
            frame.put(x, 0, &text, st, w - x);
            let area = Rect::new(0, 1, w, h.saturating_sub(1));
            if scroll_back == 0 {
                super::preview::draw_vt(&vt, &mut frame, area, ascii, false);
            } else {
                for (i, line) in vt.history_view_lines(scroll_back).iter().enumerate() {
                    if i >= area.h as usize { break; }
                    frame.put(area.x, area.y + i as u16, line, theme::base(), area.w);
                }
            }
            let cursor = if scroll_back == 0 && vt.cursor_visible() && !pending {
                let (r, c) = vt.cursor();
                (c < w && r + 1 < h).then_some((c, r + 1))
            } else {
                None
            };
            let bytes = renderer.frame(&frame, cursor, &mut cursor_was);
            if !bytes.is_empty() && term::write_all(&bytes).is_err() {
                break End::Ended;
            }
            dirty = false;
            last = std::time::Instant::now();
        }
        let timeout = if dirty { (33u128.saturating_sub(since.as_millis())) as i32 + 1 } else { 1000 };
        let mut fds = [
            libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, if filter.partial() { timeout.min(25) } else { timeout }) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break End::Ended;
        }
        // Leader then a lone Escape: nothing followed it, so it does nothing.
        if rc == 0 && !filter.flush().is_empty() {
            pending = false;
            note = Some(format!("{lname} d detaches · {lname} s splits"));
            dirty = true;
        }
        if fds[2].revents != 0 {
            term::drain(wake);
        }
        if fds[1].revents != 0 {
            let mut ended = false;
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => {
                        ended = true;
                        break;
                    }
                    Ok(n) => {
                        vt.feed(&buf[..n]);
                        dirty = true;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        ended = true;
                        break;
                    }
                }
            }
            if ended {
                break End::Ended;
            }
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let n = match term::read_stdin(&mut buf) {
                Ok(0) => break End::Quit,
                Ok(n) => n,
                Err(_) => continue,
            };
            let mut result = None;
            pending = false;
            let (keys, events) = take_mouse(&buf[..n], &mut mouse_pending);
            for event in events {
                let pane_mouse = vt.mode(9) || vt.mode(1000) || vt.mode(1002) || vt.mode(1003);
                if let Some(wheel) = event.wheel {
                    if vt.has_scrollback() {
                        if wheel > 0 {
                            scroll_back = scroll_back.saturating_add(wheel as usize).min(2_000);
                        } else {
                            scroll_back = scroll_back.saturating_sub((-wheel) as usize);
                        }
                    } else if !observe {
                        let keys = if pane_mouse {
                            event.bytes
                        } else if wheel > 0 {
                            b"\x1b[5~".to_vec()
                        } else {
                            b"\x1b[6~".to_vec()
                        };
                        if stream.write_all(&input_frames(&keys)).is_err() {
                            result = Some(End::Ended);
                        }
                    }
                } else if pane_mouse && !observe && stream.write_all(&input_frames(&event.bytes)).is_err() {
                    result = Some(End::Ended);
                }
            }
            for item in filter.feed(&keys) {
                match item {
                    Leader::Send(bytes) => {
                        note = None;
                        if observe {
                            note = Some("input is ignored while observing".into());
                        } else {
                            let out = translate(&bytes, vt.mode(1), vt.mode(2004));
                            if !out.is_empty() && write_blocking(&mut stream, &input_frames(&out)).is_err() {
                                result = Some(End::Ended);
                            }
                        }
                    }
                    Leader::Detach => result = Some(End::Detached),
                    Leader::Switch(d) => result = Some(End::Switch(d)),
                    Leader::Pending => pending = true,
                    Leader::Help => note = Some(format!("{lname} d detach · {lname} n / p next / previous agent · {lname} s split · {lname} {lname} sends {lname}")),
                    Leader::Cmd(Cmd::Menu) => result = Some(End::Split),
                    Leader::Unknown | Leader::Cmd(_) => note = Some(format!("{lname} d detaches · {lname} s splits")),
                }
                if result.is_some() {
                    break;
                }
            }
            dirty = true;
            if let Some(r) = result {
                break r;
            }
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            break End::Quit;
        }
    };
    let _ = write_blocking(&mut stream, &frame(FRAME_DETACH, &[]));
    let _ = stream.shutdown(std::net::Shutdown::Both);
    term::set_mouse(mouse_was);
    Ok(end)
}

struct MouseEvent {
    wheel: Option<i16>,
    bytes: Vec<u8>,
}

/// Remove SGR mouse reports from keyboard bytes so they cannot be typed into
/// an agent. The caller routes wheel reports to local history, a requested
/// pane mouse mode, or the pane's PageUp/PageDown chat controls.
fn take_mouse(bytes: &[u8], pending: &mut Vec<u8>) -> (Vec<u8>, Vec<MouseEvent>) {
    let mut input = std::mem::take(pending);
    input.extend_from_slice(bytes);
    let mut rest = Vec::new();
    let mut events = Vec::new();
    let mut i = 0;
    while i < input.len() {
        if b"\x1b[<".starts_with(&input[i..]) {
            pending.extend_from_slice(&input[i..]);
            break;
        }
        if input[i..].starts_with(b"\x1b[<") {
            if let Some(end) = input[i + 3..].iter().position(|b| *b == b'M' || *b == b'm') {
                let stop = i + 3 + end;
                let report = String::from_utf8_lossy(&input[i + 3..stop]);
                let fields: Vec<u16> = report.split(';').filter_map(|field| field.parse().ok()).collect();
                if fields.len() == 3 {
                    let bytes = input[i..=stop].to_vec();
                    let wheel = (fields[0] & 64 != 0).then_some(if fields[0] & 1 == 0 { 3 } else { -3 });
                    events.push(MouseEvent { wheel, bytes });
                    i = stop + 1;
                    continue;
                }
                rest.extend_from_slice(&input[i..=stop]);
                i = stop + 1;
                continue;
            } else {
                pending.extend_from_slice(&input[i..]);
                break;
            }
        }
        rest.push(input[i]);
        i += 1;
    }
    (rest, events)
}

/// Write on a non-blocking stream, waiting while it is full.
pub fn write_blocking(stream: &mut std::os::unix::net::UnixStream, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        match stream.write(bytes) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(2)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_reports_are_separated_from_keyboard_and_split_reads() {
        let mut pending = Vec::new();
        let (rest, events) = take_mouse(b"x\x1b[<64;2;3My\x1b[<36;2;3M", &mut pending);
        assert_eq!(rest, b"xy");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].wheel, Some(3));
        assert_eq!(events[1].wheel, None, "shift drag remains a mouse event, not keyboard text");
        assert_eq!(events[1].bytes, b"\x1b[<36;2;3M");
        let (rest, events) = take_mouse(b"\x1b[<64;2;", &mut pending);
        assert!(rest.is_empty() && events.is_empty());
        let (rest, events) = take_mouse(b"3M", &mut pending);
        assert!(rest.is_empty());
        assert_eq!(events[0].wheel, Some(3));
    }

    #[test]
    fn translate_follows_the_panes_modes() {
        assert_eq!(translate(b"\x1b[Ax\x1b[D", true, true), b"\x1bOAx\x1bOD".to_vec());
        assert_eq!(translate(b"\x1b[A", false, true), b"\x1b[A".to_vec());
        assert_eq!(translate(b"\x1b[1;5A", true, true), b"\x1b[1;5A".to_vec(), "modified keys stay CSI");
        assert_eq!(translate(b"\x1b[200~hi\x1b[201~", false, false), b"hi".to_vec());
        assert_eq!(translate(b"\x1b[200~hi\x1b[201~", false, true), b"\x1b[200~hi\x1b[201~".to_vec());
        assert_eq!(translate(b"\x1b\t\x1b[Z", true, false), b"\x1b\t\x1b[Z".to_vec(), "Escape, Tab, Shift-Tab unchanged");
    }

    #[test]
    fn leader_commands() {
        let mut f = LeaderFilter::new(0x1d);
        assert_eq!(f.feed(b"ab\x1dd"), vec![Leader::Send(b"ab".to_vec()), Leader::Detach]);
        assert_eq!(f.feed(b"\x1d\x1d"), vec![Leader::Send(vec![0x1d])]);
        assert_eq!(f.feed(b"\x1d"), vec![Leader::Pending]);
        assert_eq!(f.feed(b"n"), vec![Leader::Switch(1)]);
        assert_eq!(f.feed(b"\x1dk"), vec![Leader::Unknown]);
        assert_eq!(f.feed(b"\x1dx"), vec![Leader::Cmd(Cmd::Close)]);
        assert_eq!(f.feed(b"\x1ds"), vec![Leader::Cmd(Cmd::Menu)]);
        assert_eq!(f.feed(b"\x1d\x1b[Ca"), vec![Leader::Cmd(Cmd::Focus(Arrow::Right)), Leader::Send(b"a".to_vec())]);
        assert_eq!(f.feed(b"\x1d\x1bOA"), vec![Leader::Cmd(Cmd::Focus(Arrow::Up))]);
        assert_eq!(f.feed(b"\x1d\x1b"), vec![Leader::Pending], "a lone Escape may start an arrow: wait");
        assert_eq!(f.flush(), vec![Leader::Unknown], "nothing came: a lone Escape sends nothing");
        assert_eq!(f.feed(b"\x1d\x1bx"), vec![Leader::Unknown, Leader::Send(b"x".to_vec())], "Escape then a key: the key is sent");
        assert_eq!(f.feed(b"\x1dz\x1dw\x1dm"), vec![Leader::Cmd(Cmd::Zoom), Leader::Cmd(Cmd::Swap), Leader::Cmd(Cmd::Model)]);
        assert_eq!(f.feed(b"\x1da"), vec![Leader::Cmd(Cmd::NextWaiting)]);
        assert_eq!(f.feed(b"\x1d?"), vec![Leader::Help]);
    }

    #[test]
    fn escape_tab_and_shift_tab_go_through_unchanged() {
        let mut f = LeaderFilter::new(0x1d);
        assert_eq!(f.feed(b"\x1b\t\x1b[Z\x03"), vec![Leader::Send(b"\x1b\t\x1b[Z\x03".to_vec())]);
    }

    #[test]
    fn a_paste_containing_the_leader_is_forwarded_whole() {
        let mut f = LeaderFilter::new(0x1d);
        let paste = b"\x1b[200~a\x1db\x1b[201~";
        assert_eq!(f.feed(paste), vec![Leader::Send(paste.to_vec())]);
        // Split across reads too.
        let mut f = LeaderFilter::new(0x1d);
        let mut got = f.feed(b"\x1b[20");
        got.extend(f.feed(b"0~x\x1dy\x1b[201~\x1dd"));
        let sent: Vec<u8> = got.iter().filter_map(|l| if let Leader::Send(b) = l { Some(b.clone()) } else { None }).flatten().collect();
        assert_eq!(sent, b"\x1b[200~x\x1dy\x1b[201~".to_vec());
        assert_eq!(got.last(), Some(&Leader::Detach));
    }

    /// Any configured leader works for every leader action; Ctrl-] is then
    /// an ordinary key that goes to the pane.
    #[test]
    fn a_custom_leader_does_every_action() {
        for leader in [0x02u8, 0x01, 0x1e, 0x1f, 0x18] {
            let l = leader;
            let mut f = LeaderFilter::new(l);
            let two = |c: u8| vec![l, c];
            assert_eq!(f.feed(&two(b'd')), vec![Leader::Detach], "{l:#x}");
            assert_eq!(f.feed(&two(b'q')), vec![Leader::Detach]);
            assert_eq!(f.feed(&two(l)), vec![Leader::Send(vec![l])], "leader twice sends one");
            assert_eq!(f.feed(&two(b'n')), vec![Leader::Switch(1)]);
            assert_eq!(f.feed(&two(b'p')), vec![Leader::Switch(-1)]);
            assert_eq!(f.feed(&two(b'?')), vec![Leader::Help]);
            for (c, cmd) in [(b's', Cmd::Menu), (b'z', Cmd::Zoom), (b'x', Cmd::Close), (b'w', Cmd::Swap), (b'm', Cmd::Model), (b'a', Cmd::NextWaiting)] {
                assert_eq!(f.feed(&two(c)), vec![Leader::Cmd(cmd)], "{l:#x} {}", c as char);
            }
            let mut arrow = vec![l];
            arrow.extend_from_slice(b"\x1b[D");
            assert_eq!(f.feed(&arrow), vec![Leader::Cmd(Cmd::Focus(Arrow::Left))]);
            assert_eq!(f.feed(&[l]), vec![Leader::Pending]);
            assert_eq!(f.feed(b"k"), vec![Leader::Unknown]);
            // The old default is now a plain key for the agent.
            if l != 0x1d {
                assert_eq!(f.feed(b"\x1dd"), vec![Leader::Send(b"\x1dd".to_vec())]);
            }
        }
    }

    /// Leader then an arrow, split across reads at every point: one focus
    /// command, nothing sent to the agent (`[D` never leaks).
    #[test]
    fn a_leader_arrow_split_across_reads_never_leaks() {
        for leader in [0x1du8, 0x02] {
            for seq in [&b"\x1b[D"[..], b"\x1bOD"] {
                let mut whole = vec![leader];
                whole.extend_from_slice(seq);
                whole.push(b'k');
                // Every way to cut the bytes into two or three reads.
                for a in 1..whole.len() {
                    for b in a..whole.len() {
                        let mut f = LeaderFilter::new(leader);
                        let mut got = f.feed(&whole[..a]);
                        got.extend(f.feed(&whole[a..b]));
                        got.extend(f.feed(&whole[b..]));
                        got.retain(|l| *l != Leader::Pending);
                        assert_eq!(got, vec![Leader::Cmd(Cmd::Focus(Arrow::Left)), Leader::Send(b"k".to_vec())], "{leader:#x} cut at {a},{b}");
                        assert!(!f.partial());
                    }
                }
            }
        }
        // Byte by byte, with text before it.
        let mut f = LeaderFilter::new(0x1d);
        let mut got = Vec::new();
        for b in b"ab\x1d\x1b[Acd" {
            got.extend(f.feed(&[*b]));
        }
        got.retain(|l| *l != Leader::Pending);
        assert_eq!(got, vec![Leader::Send(b"a".to_vec()), Leader::Send(b"b".to_vec()), Leader::Cmd(Cmd::Focus(Arrow::Up)), Leader::Send(b"c".to_vec()), Leader::Send(b"d".to_vec())]);
        // A lone Escape waits, then does nothing; the next key is ordinary.
        let mut f = LeaderFilter::new(0x1d);
        assert_eq!(f.feed(b"\x1d\x1b"), vec![Leader::Pending]);
        assert!(f.partial());
        assert_eq!(f.flush(), vec![Leader::Unknown]);
        assert!(!f.partial() && f.flush().is_empty());
        assert_eq!(f.feed(b"x"), vec![Leader::Send(b"x".to_vec())]);
        // ESC [ then a non-arrow: nothing (as before).
        assert_eq!(f.feed(b"\x1d\x1b["), vec![Leader::Pending]);
        assert_eq!(f.feed(b"Hy"), vec![Leader::Unknown, Leader::Send(b"y".to_vec())]);
    }
}
