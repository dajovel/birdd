//! Stand-in for `afplay` and `osascript` in tests. Appends its arguments
//! (without argv[0]) as one JSON line to `$HERD_ALERT_LOG`, then exits.

use std::fs::OpenOptions;
use std::io::Write;

fn main() {
    let Some(path) = std::env::var_os("HERD_ALERT_LOG") else {
        return;
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut line = serde_json::to_vec(&serde_json::json!({ "args": args })).unwrap_or_default();
    line.push(b'\n');
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(&line);
    }
}
