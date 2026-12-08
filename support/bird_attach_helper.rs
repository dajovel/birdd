//! Pane for the attach tests: prints colored text, answers each input line
//! with `PONG <line>`, reports its window size on `size` and on SIGWINCH,
//! and prints about 2 MB on `flood`.
//! No network.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::SeqCst);
}

fn out(text: &str) {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn size() -> String {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    unsafe { libc::ioctl(0, libc::TIOCGWINSZ, &mut ws) };
    format!("{}x{}", ws.ws_row, ws.ws_col)
}

fn main() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_winch as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut());
    }
    out("\x1b[1;31mBIRD_RED\x1b[0m \x1b[32mBIRD_READY\x1b[0m\r\n");
    let mut line = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        if WINCH.swap(false, Ordering::SeqCst) {
            out(&format!("WINCH {}\r\n", size()));
        }
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        for &b in &buf[..n as usize] {
            if b != b'\n' {
                line.push(b);
                continue;
            }
            let text = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
            line.clear();
            if text == "flood" {
                // Enough output to fill a socket nobody reads.
                let row = format!("{}\r\n", "F".repeat(100));
                for _ in 0..20_000 {
                    out(&row);
                }
                out("FLOOD_DONE\r\n");
            } else if text == "alt-scrollback" {
                out("\x1b[?1049h\x1b[?1000;1006h");
                for index in 0..60 {
                    out(&format!("EARLIER_{index:03}\r\n"));
                }
                out("LIVE_MARKER\r\n");
            } else if text == "size" {
                out(&format!("SIZE {}\r\n", size()));
            } else {
                out(&format!("\x1b[33mPONG {text}\x1b[0m\r\n"));
            }
        }
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
}
