//! Throwaway pane used by Milestone 1 tests.
//!
//! Prints a known line, reads one line, echoes it, then waits until stopped.
//! `--ignore-term` ignores SIGHUP and SIGTERM so stop must reach SIGKILL.

use std::io::{self, Read, Write};

fn main() {
    let ignore = std::env::args().any(|arg| arg == "--ignore-term");
    if ignore {
        unsafe {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }
    out("HERD_M1_READY\n");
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
    let _ = io::stdout().write_all(b"HERD_M1_ECHO:");
    let _ = io::stdout().write_all(&buf);
    let _ = io::stdout().flush();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
}

fn out(text: &str) {
    let _ = io::stdout().write_all(text.as_bytes());
    let _ = io::stdout().flush();
}
