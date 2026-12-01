//! Pane that runs `bird hook` as its child so the daemon can attribute
//! the report from the process ancestry.

use std::io::{self, Read, Write};
use std::process::{Command, Stdio};

fn main() {
    let mut args = std::env::args().skip(1);
    let bird = args.next().unwrap_or_default();
    let kind = args.next().unwrap_or_else(|| "claude".into());
    out("BIRD_M2_READY\n");
    let mut stdin = io::stdin();
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stdin.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                buf.push(byte[0]);
                if byte[0] != b'\n' {
                    continue;
                }
                relay(&bird, &kind, &buf);
                buf.clear();
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
}

fn relay(bird: &str, kind: &str, payload: &[u8]) {
    if bird.is_empty() {
        out("BIRD_M2_HOOKED\n");
        return;
    }
    let mut child = match Command::new(bird)
        .arg("hook")
        .arg(kind)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            out("BIRD_M2_HOOKED\n");
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload);
    }
    let _ = child.wait();
    out("BIRD_M2_HOOKED\n");
}

fn out(text: &str) {
    let _ = io::stdout().write_all(text.as_bytes());
    let _ = io::stdout().flush();
}
