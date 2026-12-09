//! Test-only alternate-screen chat pane for the embedded attach scroll test.

use std::io::Write;

fn draw(older: bool) {
    let mut out = std::io::stdout();
    let heading = if older { "EARLIER AGENT CHAT" } else { "LIVE AGENT CHAT" };
    let _ = out.write_all(b"\x1b[?1049h\x1b[H\x1b[2J");
    for row in 1..=39 {
        let text = if row == 2 { heading.to_string() } else { format!("{} MESSAGE {row:02}", if older { "OLDER" } else { "CURRENT" }) };
        let _ = write!(out, "\x1b[{row};1H{text}");
    }
    let _ = out.flush();
}

fn main() {
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(0, &mut term) } == 0 {
        unsafe {
            libc::cfmakeraw(&mut term);
            libc::tcsetattr(0, libc::TCSANOW, &term);
        }
    }
    draw(false);
    let mut input = Vec::new();
    let mut buf = [0u8; 128];
    loop {
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        input.extend_from_slice(&buf[..n as usize]);
        if input.windows(4).any(|w| w == b"\x1b[5~") {
            input.clear();
            draw(true);
        } else if input.windows(4).any(|w| w == b"\x1b[6~") {
            input.clear();
            draw(false);
        } else if input.len() > 16 {
            input.clear();
        }
    }
}
