//! Unix-socket client used by the `bird` CLI.
//!
//! The client starts the sibling `birdd` when the socket is not live. It never
//! searches `PATH` for a daemon.

use crate::error::{code, BirdError};
use crate::protocol::{self, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, VERSION};
use crate::runtime;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

pub fn ensure_daemon(runtime_dir: &Path) -> Result<(), BirdError> {
    if try_hello(runtime_dir).is_ok() {
        return Ok(());
    }
    let mut child = runtime::spawn_sibling(runtime_dir)?;
    let start = Instant::now();
    loop {
        if try_hello(runtime_dir).is_ok() {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                let mut err_text = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = err.read_to_string(&mut err_text);
                }
                return Err(startup_failure(runtime_dir, &err_text));
            }
        }
        if start.elapsed() > Duration::from_secs(3) {
            return Err(startup_failure(runtime_dir, ""));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn startup_failure(runtime_dir: &Path, stderr_text: &str) -> BirdError {
    let file_text = std::fs::read_to_string(runtime_dir.join(runtime::ERR_NAME)).unwrap_or_default();
    let msg = first_reason(stderr_text, &file_text);
    BirdError::new(code::UNAVAILABLE, msg)
}

fn first_reason(stderr_text: &str, file_text: &str) -> String {
    for source in [stderr_text, file_text] {
        let line = source.lines().find(|line| !line.trim().is_empty());
        if let Some(line) = line {
            return line.trim().chars().take(200).collect();
        }
    }
    "birdd did not become ready; a stopped daemon does not keep panes".to_string()
}

pub fn try_hello(runtime_dir: &Path) -> Result<Value, BirdError> {
    call(runtime_dir, "hello", json!({}), Duration::from_millis(300))
}

pub fn call(
    runtime_dir: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, BirdError> {
    call_socket(&runtime::socket_path(runtime_dir), method, params, timeout)
}

pub fn call_socket(
    path: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, BirdError> {
    let mut stream = std::os::unix::net::UnixStream::connect(path).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "birdd is not running")
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let self_uid = unsafe { libc::geteuid() };
    let cred = peer_uid(stream.as_raw_fd());
    if !protocol::authorize_peer(cred.is_some(), cred.unwrap_or(0), self_uid) {
        return Err(BirdError::new(
            code::PEER_REJECTED,
            "daemon peer uid rejected",
        ));
    }
    let request = json!({
        "id": 1,
        "method": method,
        "params": params,
    });
    let mut bytes = serde_json::to_vec(&request).map_err(|_| {
        BirdError::new(code::INVALID_REQUEST, "could not encode the request")
    })?;
    bytes.push(b'\n');
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(BirdError::new(
            code::TOO_LARGE,
            "request exceeds 65536 bytes",
        ));
    }
    stream.write_all(&bytes).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "could not write to birdd")
    })?;
    let line = read_response(&mut stream)?;
    let parsed: Value = serde_json::from_slice(&line).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "malformed response")
    })?;
    if let Some(err) = parsed.get("error") {
        let code_name = err.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let message = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("request failed");
        return Err(BirdError::new(static_code(code_name), message));
    }
    parsed
        .get("result")
        .cloned()
        .ok_or_else(|| BirdError::new(code::UNAVAILABLE, "malformed response"))
}

fn read_response(stream: &mut std::os::unix::net::UnixStream) -> Result<Vec<u8>, BirdError> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(index) = buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = buf.drain(..=index).collect();
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            return Ok(line);
        }
        if buf.len() > MAX_RESPONSE_BYTES {
            return Err(BirdError::new(code::TOO_LARGE, "response is too large"));
        }
        match stream.read(&mut tmp) {
            Ok(0) => {
                return Err(BirdError::new(code::UNAVAILABLE, "birdd closed the socket"))
            }
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
                || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(BirdError::new(code::TIMEOUT, "timed out"))
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(BirdError::new(code::UNAVAILABLE, "could not read from birdd")),
        }
    }
}

fn peer_uid(fd: i32) -> Option<u32> {
    let mut uid = 0u32;
    let mut gid = 0u32;
    let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    if rc != 0 {
        None
    } else {
        Some(uid)
    }
}

pub fn static_code(code_name: &str) -> &'static str {
    match code_name {
        "invalid_name" => code::INVALID_NAME,
        "not_found" => code::NOT_FOUND,
        "name_taken" => code::NAME_TAKEN,
        "invalid_request" => code::INVALID_REQUEST,
        "unavailable" => code::UNAVAILABLE,
        "timeout" => code::TIMEOUT,
        "spawn_failed" => code::SPAWN_FAILED,
        "peer_rejected" => code::PEER_REJECTED,
        "too_large" => code::TOO_LARGE,
        "disabled" => code::DISABLED,
        "attach_busy" => code::ATTACH_BUSY,
        "pane_running" => code::PANE_RUNNING,
        "busy" => code::BUSY,
        "waiting" => code::WAITING,
        "not_waiting" => code::NOT_WAITING,
        "not_in_pane" => code::NOT_IN_PANE,
        "stale_question" => code::STALE_QUESTION,
        "ambiguous" => code::AMBIGUOUS,
        "claimed" => code::CLAIMED,
        "blocked" => code::BLOCKED,
        _ => code::INVALID_REQUEST,
    }
}

pub fn daemon_pid_from_hello(hello: &Value) -> Option<u32> {
    hello.get("pid").and_then(|v| v.as_u64()).map(|v| v as u32)
}

pub fn protocol_ok(hello: &Value) -> bool {
    hello.get("protocol").and_then(|v| v.as_u64()) == Some(VERSION as u64)
}
