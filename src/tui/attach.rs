//! Attach from the app. `passthrough` hands the whole terminal to the pane,
//! like `bird attach`: raw bytes both ways, window size followed. The app
//! only watches the keyboard for the leader (Ctrl-] by default):
//!
//! - leader `d` or `q`: detach, back to the app
//! - leader leader: one real leader byte to the pane
//! - leader `n` / `p`: the next / previous agent
//! - leader `?`: the keys, in the terminal title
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
}

/// Splits keyboard bytes into what goes to the pane and leader commands.
pub struct LeaderFilter {
    pub leader: u8,
    pending: bool,
    in_paste: bool,
    tail: Vec<u8>,
}

const PASTE_ON: &[u8] = b"\x1b[200~";
const PASTE_OFF: &[u8] = b"\x1b[201~";

impl LeaderFilter {
    pub fn new(leader: u8) -> Self {
        Self { leader, pending: false, in_paste: false, tail: Vec::new() }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Leader> {
        let mut out = Vec::new();
        let mut send = Vec::new();
        for &b in bytes {
            // Track bracketed paste from the bytes themselves.
            self.tail.push(b);
            if self.tail.len() > 6 {
                self.tail.remove(0);
            }
            if self.pending {
                self.pending = false;
                if !send.is_empty() {
                    out.push(Leader::Send(std::mem::take(&mut send)));
                }
                out.push(match b {
                    b'd' | b'q' | b'D' | b'Q' => Leader::Detach,
                    b'n' => Leader::Switch(1),
                    b'p' => Leader::Switch(-1),
                    b'?' => Leader::Help,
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
        if self.pending {
            out.push(Leader::Pending);
        }
        out
    }
}

fn leader_name(b: u8) -> String {
    match b {
        0x1d => "Ctrl-]".into(),
        0x1e => "Ctrl-^".into(),
        0x1f => "Ctrl-_".into(),
        b => format!("0x{b:02x}"),
    }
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
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, 1000) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break End::Ended;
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
                    Leader::Unknown => title(&format!("birdd · {name} · {lname} d detaches")),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leader_commands() {
        let mut f = LeaderFilter::new(0x1d);
        assert_eq!(f.feed(b"ab\x1dd"), vec![Leader::Send(b"ab".to_vec()), Leader::Detach]);
        assert_eq!(f.feed(b"\x1d\x1d"), vec![Leader::Send(vec![0x1d])]);
        assert_eq!(f.feed(b"\x1d"), vec![Leader::Pending]);
        assert_eq!(f.feed(b"n"), vec![Leader::Switch(1)]);
        assert_eq!(f.feed(b"\x1dx"), vec![Leader::Unknown]);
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
}
