//! `herd hook`: read one payload, forward allowlisted fields, always exit 0.
//!
//! This path never starts `herdd` and never prints.

use crate::ancestry;
use crate::client;
use crate::hooks;
use crate::runtime;
use crate::spool;
use serde_json::json;
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::Duration;

pub fn ingest(args: &[String]) {
    let Some(kind) = args.get(1).map(String::as_str) else {
        return;
    };
    let Some(bytes) = read_payload(args) else {
        return;
    };
    let Some(report) = hooks::parse_allowlisted(kind, &bytes) else {
        return;
    };
    if hooks::effect(&report).is_none() {
        return;
    }
    let chain = ancestry::ancestors_with_start(std::process::id() as i32);
    if let Some(socket) = socket_path() {
        let params = json!({
            "kind": report.kind,
            "event": report.event,
            "session_id": report.session_id,
            "cwd": report.cwd,
            "notification_type": report.notification_type,
            "tool_name": report.tool_name,
        });
        if client::call_socket(&socket, "hook.report", params, Duration::from_millis(800)).is_ok() {
            return;
        }
    }
    // Spool only into the real runtime directory. `HERD_SOCKET` names a
    // socket to try; its parent is never created, chmod'd, or written.
    if let Ok(runtime) = runtime::runtime_dir() {
        let _ = spool::append(&runtime, &report, &chain);
    }
}

fn read_payload(args: &[String]) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut stdin = io::stdin();
    loop {
        match stdin.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > hooks::MAX_HOOK_BYTES {
                    return None;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if buf.is_empty() {
        if let Some(arg) = args.get(2) {
            if arg.as_bytes().len() <= hooks::MAX_HOOK_BYTES && arg.trim_start().starts_with('{') {
                return Some(arg.as_bytes().to_vec());
            }
        }
        return None;
    }
    Some(buf)
}

fn socket_path() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("HERD_SOCKET") {
        if !value.is_empty() {
            return Some(PathBuf::from(value));
        }
    }
    let runtime = runtime::runtime_dir().ok()?;
    Some(runtime::socket_path(&runtime))
}
