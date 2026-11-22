//! Throwaway pane used by Milestone 1 tests.
//!
//! Prints a known line, reads one line, echoes it, then waits until stopped.
//! `--ignore-term` ignores SIGHUP and SIGTERM so stop must reach SIGKILL.
//! `--quiet-echo` turns terminal echo off and answers 300 ms after a line,
//! so the only output after a prompt is that late answer.
//! `--detach-tty` closes its terminal fds after the ready line and keeps
//! running, so the PTY reaches EOF while the process is still alive.
//! `--paste` turns on bracketed paste in raw mode and reports the bytes it
//! received up to the first CR outside a paste.
//! `--flood N` prints N long lines before the ready line.
//! `--silent` prints nothing at all and waits.

use std::io::{self, Read, Write};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    if has("--ignore-term") {
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }
    if has("--silent") {
        park();
    }
    if has("--paste") {
        paste_mode();
    }
    if let Some(n) = args
        .iter()
        .position(|arg| arg == "--flood")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<usize>().ok())
    {
        let line = format!("{}\n", "\u{20ac}".repeat(119));
        let mut out = io::stdout().lock();
        for _ in 0..n {
            let _ = out.write_all(line.as_bytes());
        }
        let _ = out.flush();
    }
    let quiet = has("--quiet-echo");
    if quiet {
        set_echo(false);
    }
    out("HERD_M1_READY\n");
    if has("--detach-tty") {
        std::thread::sleep(Duration::from_millis(100));
        unsafe {
            libc::close(0);
            libc::close(1);
            libc::close(2);
        }
        park();
    }
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match io::stdin().read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if quiet {
        std::thread::sleep(Duration::from_millis(300));
    }
    let _ = io::stdout().write_all(b"HERD_M1_ECHO:");
    let _ = io::stdout().write_all(&buf);
    let _ = io::stdout().flush();
    park();
}

fn park() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(30));
    }
}

fn set_echo(on: bool) {
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut term) == 0 {
            if on {
                term.c_lflag |= libc::ECHO;
            } else {
                term.c_lflag &= !libc::ECHO;
            }
            libc::tcsetattr(0, libc::TCSANOW, &term);
        }
    }
}

fn paste_mode() -> ! {
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut term) == 0 {
            libc::cfmakeraw(&mut term);
            libc::tcsetattr(0, libc::TCSANOW, &term);
        }
    }
    out("\x1b[?2004hHERD_M1_READY\r\n");
    let mut got = Vec::new();
    let mut inside = false;
    let mut byte = [0u8; 1];
    loop {
        match io::stdin().read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                got.push(byte[0]);
                if got.ends_with(b"\x1b[200~") {
                    inside = true;
                } else if got.ends_with(b"\x1b[201~") {
                    inside = false;
                } else if byte[0] == b'\r' && !inside {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let mut shown = String::from("HERD_M1_PASTE:");
    for b in got {
        match b {
            0x1b => shown.push_str("<ESC>"),
            b'\r' => shown.push_str("<CR>"),
            b'\n' => shown.push_str("<LF>"),
            other => shown.push(other as char),
        }
    }
    shown.push_str("\r\n");
    out(&shown);
    park();
}

fn out(text: &str) {
    let _ = io::stdout().write_all(text.as_bytes());
    let _ = io::stdout().flush();
}
