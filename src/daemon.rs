//! `herdd`: one process per user, owner of the PTYs, no network and no UI.

use crate::activity::{self, Activity, Source, Status};
use crate::ancestry;
use crate::error::{code, HerdError};
use crate::hooks::{self, Report};
use crate::keys::{key_bytes, sanitize_prompt};
use crate::logbuf::Logger;
use crate::name;
use crate::persist::{self, Record};
use crate::protocol::{self, MAX_REQUEST_BYTES, VERSION};
use crate::pty::{self, Pty};
use crate::runtime;
use crate::spool;
use crate::vt::{self, Vt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const READ_CHUNK: usize = 8 * 1024;
const QUIET_SETTLE: Duration = Duration::from_millis(150);
const MAX_WAIT_MS: u64 = 120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lifecycle {
    #[allow(dead_code)]
    Starting,
    Running,
    Exited,
}

impl Lifecycle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Exited => "exited",
        }
    }
}

struct Meta {
    cwd: String,
    argv: Vec<String>,
    lifecycle: Lifecycle,
    started_ms: u64,
    last_change_ms: u64,
    last_output: Instant,
    exit_code: Option<i32>,
    status: Status,
    start_sec: u64,
    cpu_ns: u64,
    cpu_ready: bool,
    title_seen: String,
    title_flips: u8,
    title_flip_at: Instant,
}

struct Pane {
    name: String,
    id: String,
    pid: i32,
    writer: Mutex<OwnedFd>,
    vt: Mutex<Vt>,
    meta: Mutex<Meta>,
}

struct Server {
    pid: u32,
    instance: String,
    socket: PathBuf,
    runtime: PathBuf,
    data_dir: Option<PathBuf>,
    log: Arc<Logger>,
    panes: Mutex<HashMap<String, Arc<Pane>>>,
    memory: Mutex<BTreeMap<String, Record>>,
    shutdown: AtomicBool,
}

pub fn run() -> Result<(), HerdError> {
    if !crate::config::is_enabled() {
        return Err(crate::config::disabled_error());
    }
    let runtime_dir = runtime::runtime_dir()?;
    runtime::ensure_runtime_dir(&runtime_dir)?;
    let socket = runtime::socket_path(&runtime_dir);
    if socket.as_os_str().len() >= 100 {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "socket path is too long",
        ));
    }
    let mut lock = match runtime::try_lock(&runtime_dir) {
        Ok(Some(file)) => file,
        Ok(None) => std::process::exit(0),
        Err(_) => {
            return Err(HerdError::new(
                code::UNAVAILABLE,
                "could not lock the runtime directory",
            ))
        }
    };
    let _ = fs::remove_file(&socket);
    daemonize();
    let _ = fs::remove_file(runtime_dir.join(runtime::ERR_NAME));
    let _ = writeln!(lock, "{}", std::process::id());
    let log = match Logger::open(&runtime_dir.join(runtime::LOG_NAME)) {
        Ok(log) => Arc::new(log),
        Err(_) => startup_error(&runtime_dir, "could not open the log"),
    };
    let listener = match bind_socket(&socket) {
        Ok(listener) => listener,
        Err(err) => startup_error(&runtime_dir, &err.message),
    };
    let data_dir = persist::data_dir().ok();
    let memory = data_dir
        .as_ref()
        .map(|dir| persist::load(dir))
        .unwrap_or_default();
    let server = Arc::new(Server {
        pid: std::process::id(),
        instance: random_hex(16),
        socket: socket.clone(),
        runtime: runtime_dir.clone(),
        data_dir,
        log: Arc::clone(&log),
        panes: Mutex::new(HashMap::new()),
        memory: Mutex::new(memory),
        shutdown: AtomicBool::new(false),
    });
    log.event("daemon_start", &[("pid", &server.pid.to_string())]);
    serve(listener, server);
    Ok(())
}

fn startup_error(runtime_dir: &Path, message: &str) -> ! {
    let _ = fs::write(runtime_dir.join(runtime::ERR_NAME), message);
    std::process::exit(1);
}

fn daemonize() {
    unsafe {
        let pid = libc::fork();
        if pid < 0 {
            libc::_exit(1);
        }
        if pid > 0 {
            libc::_exit(0);
        }
        if libc::setsid() < 0 {
            libc::_exit(1);
        }
        let pid = libc::fork();
        if pid != 0 {
            libc::_exit(if pid < 0 { 1 } else { 0 });
        }
        libc::umask(0o077);
        libc::chdir(c"/".as_ptr());
        let null_fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null_fd >= 0 {
            libc::dup2(null_fd, 0);
            libc::dup2(null_fd, 1);
            libc::dup2(null_fd, 2);
            if null_fd > 2 {
                libc::close(null_fd);
            }
        }
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

fn bind_socket(path: &Path) -> Result<UnixListener, HerdError> {
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path).map_err(|_| {
        HerdError::new(code::UNAVAILABLE, "could not bind the socket")
    })?;
    // `fchmod` on a socket descriptor is rejected here, so chmod the path.
    // `lstat` before and after keeps a symlink from being the chmod target.
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        HerdError::new(code::UNAVAILABLE, "could not set the socket mode")
    })?;
    if !socket_mode_is(&c_path, None) {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "could not set the socket mode",
        ));
    }
    let rc = unsafe { libc::chmod(c_path.as_ptr(), 0o600) };
    if rc != 0 || !socket_mode_is(&c_path, Some(0o600)) {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "could not set the socket mode",
        ));
    }
    Ok(listener)
}

fn socket_mode_is(path: &CString, mode: Option<u16>) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(path.as_ptr(), &mut st) } != 0 {
        return false;
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return false;
    }
    match mode {
        Some(expected) => st.st_mode & 0o777 == expected as libc::mode_t,
        None => true,
    }
}

fn serve(listener: UnixListener, server: Arc<Server>) {
    let _ = listener.set_nonblocking(true);
    loop {
        if server.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let mut poll_fd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut poll_fd, 1, 200) };
        drain_spool(&server);
        if rc <= 0 {
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let server = Arc::clone(&server);
                thread::spawn(move || client_thread(server, stream));
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {}
        }
    }
    let _ = fs::remove_file(&server.socket);
}

fn client_thread(server: Arc<Server>, stream: UnixStream) {
    let self_uid = unsafe { libc::geteuid() };
    let cred = peer_uid(stream.as_raw_fd());
    let allowed = protocol::authorize_peer(cred.is_some(), cred.unwrap_or(0), self_uid);
    if !allowed {
        server.log.event("client_reject", &[]);
        let mut conn = Conn {
            stream,
            buf: Vec::new(),
        };
        let _ = conn.write_json(&error_response(
            Value::Null,
            code::PEER_REJECTED,
            "peer uid rejected",
        ));
        return;
    }
    let peer = ancestry::peer_pid(stream.as_raw_fd());
    let mut conn = Conn {
        stream,
        buf: Vec::new(),
    };
    loop {
        match conn.read_line(MAX_REQUEST_BYTES) {
            Ok(None) => return,
            Ok(Some(line)) => {
                let text = String::from_utf8_lossy(&line);
                let (response, stop_daemon) = dispatch(&server, &text, peer);
                if conn.write_json(&response).is_err() {
                    return;
                }
                if stop_daemon {
                    finish_shutdown(&server);
                }
            }
            Err(err) => {
                let _ = conn.write_json(&error_response(Value::Null, err.code, &err.message));
                return;
            }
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

fn finish_shutdown(server: &Arc<Server>) -> ! {
    let panes: Vec<Arc<Pane>> = {
        let map = lock_map(&server.panes);
        map.values().cloned().collect()
    };
    for pane in &panes {
        let _ = stop_pane(server, pane);
        remember_pane(server, pane);
    }
    let _ = fs::remove_file(&server.socket);
    server
        .log
        .event("daemon_stop", &[("pid", &server.pid.to_string())]);
    std::process::exit(0);
}

fn dispatch(server: &Arc<Server>, line: &str, peer: Option<i32>) -> (Value, bool) {
    let parsed: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(_) => {
            return (
                error_response(Value::Null, code::INVALID_REQUEST, "malformed json"),
                false,
            )
        }
    };
    let id = parsed.get("id").cloned().unwrap_or(Value::Null);
    if parsed.get("id").is_none() {
        return (
            error_response(id, code::INVALID_REQUEST, "missing id"),
            false,
        );
    }
    let method = parsed.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = parsed.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "hello" => Ok(hello_result(server)),
        "pane.spawn" => spawn_pane(server, &params),
        "pane.list" => Ok(list_panes(server)),
        "pane.get" => get_pane(server, &params),
        "pane.read" => read_pane(server, &params),
        "pane.send_text" => send_text(server, &params),
        "pane.prompt" => prompt(server, &params),
        "pane.send_keys" => send_keys(server, &params),
        "pane.wait" => wait_pane(server, &params),
        "pane.stop" => stop_method(server, &params),
        "pane.seen" => seen_pane(server, &params),
        "pane.seen_all" => Ok(seen_all(server)),
        "hook.report" => hook_report(server, &params, peer),
        "daemon.stop" => {
            return (ok_response(id, json!({"stopping": true})), true);
        }
        "" => Err(HerdError::new(code::INVALID_REQUEST, "missing method")),
        _ => Err(HerdError::new(code::INVALID_REQUEST, "unknown method")),
    };
    (respond(id, result), false)
}

fn respond(id: Value, result: Result<Value, HerdError>) -> Value {
    match result {
        Ok(value) => ok_response(id, value),
        Err(err) => error_response(id, err.code, &err.message),
    }
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({"id": id, "result": result})
}

fn error_response(id: Value, code_name: &str, message: &str) -> Value {
    json!({
        "id": id,
        "error": {"code": code_name, "message": message}
    })
}

fn hello_result(server: &Arc<Server>) -> Value {
    json!({
        "protocol": VERSION,
        "pid": server.pid,
        "socket": server.socket,
        "instance": server.instance,
    })
}

fn spawn_pane(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let name = required_str(params, "name")?;
    if !name::validate(name) {
        return Err(HerdError::new(code::INVALID_NAME, "invalid pane name"));
    }
    let argv = required_strings(params, "argv")?;
    if argv.is_empty() {
        return Err(HerdError::new(code::INVALID_REQUEST, "missing argv"));
    }
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("/")
        .to_string();
    if name_taken(server, name) {
        return Err(HerdError::new(code::NAME_TAKEN, "pane name is taken"));
    }
    let owned_env = parent_env();
    let pairs: Vec<(&str, &str)> = owned_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let socket = server.socket.to_string_lossy().into_owned();
    let env = pty::build_child_env(&pairs, &server.instance, &socket);
    let pty = match pty::spawn(&argv, Path::new(&cwd), &env) {
        Ok(pty) => pty,
        Err(err) => {
            server
                .log
                .event("pane_spawn_failed", &[("name", name)]);
            return Err(err);
        }
    };
    let pane = install_pane(server, name, &cwd, &argv, pty)?;
    Ok(json!({
        "name": pane.name,
        "id": pane.id,
        "pid": pane.pid,
    }))
}

fn install_pane(
    server: &Arc<Server>,
    name: &str,
    cwd: &str,
    argv: &[String],
    pty: Pty,
) -> Result<Arc<Pane>, HerdError> {
    let writer = pty.master.try_clone().map_err(|_| {
        let _ = pty::kill_ladder(pty.pid);
        HerdError::new(code::SPAWN_FAILED, "spawn failed")
    })?;
    let now = unix_ms();
    let start_sec = ancestry::proc_info(pty.pid)
        .map(|info| info.start_sec)
        .unwrap_or(0);
    let mut status = restored_status(server, name);
    if status.cwd.is_empty() {
        status.cwd = cwd.to_string();
    }
    let pane = Arc::new(Pane {
        name: name.to_string(),
        id: random_hex(8),
        pid: pty.pid,
        writer: Mutex::new(writer),
        vt: Mutex::new(Vt::new(vt::DEFAULT_COLS, vt::DEFAULT_ROWS)),
        meta: Mutex::new(Meta {
            cwd: cwd.to_string(),
            argv: argv.to_vec(),
            lifecycle: Lifecycle::Running,
            started_ms: now,
            last_change_ms: now,
            last_output: Instant::now(),
            exit_code: None,
            status,
            start_sec,
            cpu_ns: 0,
            cpu_ready: false,
            title_seen: String::new(),
            title_flips: 0,
            title_flip_at: Instant::now(),
        }),
    });
    {
        let mut map = lock_map(&server.panes);
        if map.get(name).is_some_and(|existing| !is_exited(existing)) {
            drop(map);
            let _ = pty::kill_ladder(pty.pid);
            return Err(HerdError::new(code::NAME_TAKEN, "pane name is taken"));
        }
        map.insert(name.to_string(), Arc::clone(&pane));
    }
    server.log.event(
        "pane_spawn",
        &[("name", name), ("pid", &pane.pid.to_string())],
    );
    remember_pane(server, &pane);
    let reader_pane = Arc::clone(&pane);
    let reader_server = Arc::clone(server);
    let reader_fd = pty.master;
    thread::Builder::new()
        .name(format!("pty-{name}"))
        .spawn(move || reader_loop(reader_server, reader_pane, reader_fd))
        .map_err(|_| {
            let _ = pty::kill_ladder(pane.pid);
            HerdError::new(code::SPAWN_FAILED, "spawn failed")
        })?;
    Ok(pane)
}

fn reader_loop(server: Arc<Server>, pane: Arc<Pane>, fd: OwnedFd) {
    let raw = fd.as_raw_fd();
    let mut buf = [0u8; READ_CHUNK];
    loop {
        let n = unsafe { libc::read(raw, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 {
            let before = lock_vt(&pane.vt).title().to_string();
            lock_vt(&pane.vt).feed(&buf[..n as usize]);
            let after = lock_vt(&pane.vt).title().to_string();
            note_output_hints(&pane, &before, &after);
            continue;
        }
        if n < 0 {
            let err = std::io::Error::last_os_error().raw_os_error();
            if err == Some(libc::EINTR) {
                continue;
            }
        }
        break;
    }
    let code = reap_pane(&pane);
    remember_pane(&server, &pane);
    server.log.event(
        "pane_exit",
        &[
            ("name", &pane.name),
            ("pid", &pane.pid.to_string()),
            (
                "code",
                &code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
            ),
        ],
    );
}

fn list_panes(server: &Arc<Server>) -> Value {
    let map = lock_map(&server.panes);
    let mut panes: Vec<Value> = map.values().map(|pane| summary(pane)).collect();
    let memory = lock_memory(&server.memory);
    for (name, rec) in memory.iter() {
        if map.contains_key(name) {
            continue;
        }
        panes.push(remembered_summary(rec));
    }
    drop(memory);
    drop(map);
    panes.sort_by(|a, b| {
        a.get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .cmp(b.get("name").and_then(|v| v.as_str()).unwrap_or(""))
    });
    json!({"panes": panes})
}

fn summary(pane: &Pane) -> Value {
    let meta = lock_meta(&pane.meta);
    let mut body = status_fields(&pane.name, meta.lifecycle, &meta);
    body["pid"] = json!(pane.pid);
    body["cwd"] = json!(shown_cwd(&meta));
    body["cmd"] = json!(meta.argv.first().cloned().unwrap_or_default());
    body
}

fn get_pane(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let pane = match lookup(server, params) {
        Ok(pane) => pane,
        Err(err) if err.code == code::NOT_FOUND => return remembered_get(server, params),
        Err(err) => return Err(err),
    };
    let meta = lock_meta(&pane.meta);
    let vt = lock_vt(&pane.vt);
    let (row, col) = vt.cursor();
    Ok(json!({
        "name": pane.name,
        "id": pane.id,
        "pid": pane.pid,
        "started_unix_ms": meta.started_ms,
        "cwd": shown_cwd(&meta),
        "argv": meta.argv,
        "cols": vt.cols(),
        "rows": vt.rows(),
        "cursor_row": row,
        "cursor_col": col,
        "cursor_visible": vt.cursor_visible(),
        "title": vt.title(),
        "lifecycle": shown_lifecycle(meta.lifecycle, &meta.status),
        "activity": meta.status.activity.as_str(),
        "source": meta.status.source.as_str(),
        "confidence": meta.status.source.confidence(),
        "evidence": meta.status.source.as_str(),
        "completion_id": meta.status.completion_id,
        "acked_id": meta.status.acked_id,
        "session_id": meta.status.session_id,
        "last_change_unix_ms": meta.last_change_ms,
        "exit_code": meta.exit_code,
    }))
}

fn read_pane(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let pane = lookup(server, params)?;
    let history = params.get("history").and_then(|v| v.as_bool()).unwrap_or(false);
    let screen = params.get("screen").and_then(|v| v.as_bool()).unwrap_or(false);
    let lines_n = match params.get("lines") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or_else(|| {
            HerdError::new(code::INVALID_REQUEST, "lines must be a number")
        })? as usize),
    };
    let vt = lock_vt(&pane.vt);
    let use_history = history || (lines_n.is_some() && !screen);
    let base = if use_history {
        vt.history_lines()
    } else {
        vt.screen_lines()
    };
    let lines = if let Some(n) = lines_n {
        vt::last_nonempty(&base, n)
    } else {
        vt::trim_trailing_empty(base)
    };
    let (row, col) = vt.cursor();
    Ok(json!({
        "cols": vt.cols(),
        "rows": vt.rows(),
        "cursor_row": row,
        "cursor_col": col,
        "cursor_visible": vt.cursor_visible(),
        "title": vt.title(),
        "lines": lines,
    }))
}

fn send_text(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let pane = lookup(server, params)?;
    let text = required_str(params, "text")?;
    let bytes = write_pane(&pane, text.as_bytes())?;
    server.log.event(
        "pane_send",
        &[
            ("name", &pane.name),
            ("bytes", &bytes.to_string()),
        ],
    );
    Ok(json!({"bytes": bytes}))
}

fn prompt(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let pane = lookup(server, params)?;
    let text = required_str(params, "text")?;
    let clean = sanitize_prompt(text);
    let mut bytes = write_pane(&pane, clean.as_bytes())?;
    if lock_vt(&pane.vt).bracketed_paste() {
        thread::sleep(Duration::from_millis(20));
    }
    bytes += write_pane(&pane, b"\r")?;
    server.log.event(
        "pane_prompt",
        &[
            ("name", &pane.name),
            ("bytes", &bytes.to_string()),
        ],
    );
    if params.get("wait").and_then(|v| v.as_bool()).unwrap_or(false) {
        return wait_on(&pane, params, Some("quiet"));
    }
    Ok(json!({"bytes": bytes}))
}

fn send_keys(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let pane = lookup(server, params)?;
    let keys = required_strings(params, "keys")?;
    let mut bytes = 0usize;
    for key in &keys {
        let seq = key_bytes(key)
            .ok_or_else(|| HerdError::new(code::INVALID_REQUEST, "unknown key"))?;
        bytes += write_pane(&pane, seq)?;
    }
    server.log.event(
        "pane_keys",
        &[
            ("name", &pane.name),
            ("count", &keys.len().to_string()),
            ("bytes", &bytes.to_string()),
        ],
    );
    Ok(json!({"bytes": bytes}))
}

fn wait_pane(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let pane = lookup(server, params)?;
    wait_on(&pane, params, Some("exited"))
}

fn wait_on(pane: &Pane, params: &Value, default_until: Option<&str>) -> Result<Value, HerdError> {
    let until = params
        .get("until")
        .and_then(|v| v.as_str())
        .or(default_until)
        .unwrap_or("exited");
    if !matches!(
        until,
        "exited" | "quiet" | "running" | "working" | "idle" | "blocked" | "done"
    ) {
        return Err(HerdError::new(
            code::INVALID_REQUEST,
            "state is not available",
        ));
    }
    let timeout_ms = match params.get("timeout_ms") {
        None | Some(Value::Null) => 30_000u64,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| HerdError::new(code::INVALID_REQUEST, "timeout must be a number"))?,
    };
    if timeout_ms > MAX_WAIT_MS {
        return Err(HerdError::new(
            code::INVALID_REQUEST,
            "timeout is too large",
        ));
    }
    let start = Instant::now();
    let budget = Duration::from_millis(timeout_ms);
    loop {
        let meta = lock_meta(&pane.meta);
        let exited = meta.lifecycle == Lifecycle::Exited || meta.status.session_ended;
        let running = matches!(meta.lifecycle, Lifecycle::Running | Lifecycle::Starting)
            && !meta.status.session_ended;
        let quiet = meta.last_output.elapsed() >= QUIET_SETTLE || meta.lifecycle == Lifecycle::Exited;
        let activity = meta.status.activity;
        drop(meta);
        let matched = match until {
            "exited" => exited,
            "quiet" => quiet,
            "running" => running,
            "working" => activity == Activity::Working,
            "idle" => activity == Activity::Idle,
            "blocked" => activity == Activity::Blocked,
            "done" => activity == Activity::Done,
            _ => false,
        };
        if matched {
            return Ok(state_value(pane));
        }
        if start.elapsed() >= budget {
            return Err(HerdError::new(code::TIMEOUT, "timed out"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn state_value(pane: &Pane) -> Value {
    let meta = lock_meta(&pane.meta);
    status_fields(&pane.name, meta.lifecycle, &meta)
}

fn stop_method(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let pane = lookup(server, params)?;
    let code = stop_pane(server, &pane)?;
    Ok(json!({
        "name": pane.name,
        "pid": pane.pid,
        "lifecycle": "exited",
        "exit_code": code,
    }))
}

fn stop_pane(server: &Arc<Server>, pane: &Pane) -> Result<Option<i32>, HerdError> {
    let code = pty::kill_ladder(pane.pid);
    {
        let mut meta = lock_meta(&pane.meta);
        meta.lifecycle = Lifecycle::Exited;
        meta.last_change_ms = unix_ms();
        if meta.exit_code.is_none() {
            meta.exit_code = code;
        }
    }
    server.log.event(
        "pane_stop",
        &[("name", &pane.name), ("pid", &pane.pid.to_string())],
    );
    remember_pane(server, pane);
    Ok(code)
}

fn write_pane(pane: &Pane, bytes: &[u8]) -> Result<usize, HerdError> {
    let writer = lock_fd(&pane.writer);
    pty::write_master(writer.as_raw_fd(), bytes).map_err(|_| {
        HerdError::new(code::UNAVAILABLE, "pane is not accepting input")
    })?;
    Ok(bytes.len())
}

fn lookup(server: &Arc<Server>, params: &Value) -> Result<Arc<Pane>, HerdError> {
    let name = required_str(params, "name")?;
    if !name::validate(name) {
        return Err(HerdError::new(code::INVALID_NAME, "invalid pane name"));
    }
    let map = lock_map(&server.panes);
    map.get(name)
        .cloned()
        .ok_or_else(|| HerdError::new(code::NOT_FOUND, "no such pane"))
}

fn name_taken(server: &Arc<Server>, name: &str) -> bool {
    let map = lock_map(&server.panes);
    map.get(name).is_some_and(|pane| !is_exited(pane))
}

fn is_exited(pane: &Pane) -> bool {
    lock_meta(&pane.meta).lifecycle == Lifecycle::Exited
}

fn reap_pane(pane: &Pane) -> Option<i32> {
    let mut status = 0;
    let rc = unsafe { libc::waitpid(pane.pid, &mut status, libc::WNOHANG) };
    let code = if rc == pane.pid {
        Some(exit_status(status))
    } else {
        None
    };
    let mut meta = lock_meta(&pane.meta);
    if meta.lifecycle != Lifecycle::Exited {
        meta.lifecycle = Lifecycle::Exited;
        meta.last_change_ms = unix_ms();
    }
    if meta.exit_code.is_none() {
        meta.exit_code = code;
    }
    meta.exit_code
}

fn exit_status(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        -1
    }
}

fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, HerdError> {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HerdError::new(code::INVALID_REQUEST, "invalid request"))
}

fn required_strings(params: &Value, key: &str) -> Result<Vec<String>, HerdError> {
    let Some(value) = params.get(key) else {
        return Err(HerdError::new(code::INVALID_REQUEST, "invalid request"));
    };
    let Some(items) = value.as_array() else {
        return Err(HerdError::new(code::INVALID_REQUEST, "invalid request"));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| HerdError::new(code::INVALID_REQUEST, "invalid request"))
        })
        .collect()
}

fn parent_env() -> Vec<(String, String)> {
    std::env::vars().collect()
}

fn random_hex(nbytes: usize) -> String {
    let mut buf = vec![0u8; nbytes];
    if let Ok(mut file) = File::open("/dev/urandom") {
        let _ = file.read_exact(&mut buf);
    } else {
        let tick = unix_ms();
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte = (tick >> ((i % 8) * 8)) as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn shown_lifecycle(lifecycle: Lifecycle, status: &Status) -> &'static str {
    if lifecycle == Lifecycle::Exited || status.session_ended {
        "exited"
    } else {
        lifecycle.as_str()
    }
}

fn shown_cwd(meta: &Meta) -> String {
    if meta.status.cwd.is_empty() {
        meta.cwd.clone()
    } else {
        meta.status.cwd.clone()
    }
}

fn status_fields(name: &str, lifecycle: Lifecycle, meta: &Meta) -> Value {
    json!({
        "name": name,
        "lifecycle": shown_lifecycle(lifecycle, &meta.status),
        "activity": meta.status.activity.as_str(),
        "source": meta.status.source.as_str(),
        "confidence": meta.status.source.confidence(),
        "evidence": meta.status.source.as_str(),
        "completion_id": meta.status.completion_id,
        "acked_id": meta.status.acked_id,
        "session_id": meta.status.session_id,
    })
}

fn remembered_summary(rec: &Record) -> Value {
    json!({
        "name": rec.name,
        "pid": 0,
        "lifecycle": "exited",
        "activity": rec.status.activity.as_str(),
        "source": rec.status.source.as_str(),
        "confidence": rec.status.source.confidence(),
        "evidence": rec.status.source.as_str(),
        "completion_id": rec.status.completion_id,
        "acked_id": rec.status.acked_id,
        "session_id": rec.status.session_id,
        "cwd": rec.status.cwd,
        "cmd": "",
    })
}

fn remembered_get(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let name = required_str(params, "name")?;
    if !name::validate(name) {
        return Err(HerdError::new(code::INVALID_NAME, "invalid pane name"));
    }
    let memory = lock_memory(&server.memory);
    let rec = memory
        .get(name)
        .ok_or_else(|| HerdError::new(code::NOT_FOUND, "no such pane"))?;
    Ok(remembered_summary(rec))
}

fn restored_status(server: &Arc<Server>, name: &str) -> Status {
    let memory = lock_memory(&server.memory);
    let Some(rec) = memory.get(name) else {
        return Status::new();
    };
    let mut status = Status::new();
    status.completion_id = rec.status.completion_id;
    status.acked_id = rec.status.acked_id;
    status.session_id = rec.status.session_id.clone();
    status.cwd = rec.status.cwd.clone();
    if rec.status.completion_id > rec.status.acked_id && rec.status.source == Source::Hook {
        status.activity = Activity::Done;
        status.source = Source::Hook;
    }
    status
}

fn note_output_hints(pane: &Pane, before: &str, after: &str) {
    let mut meta = lock_meta(&pane.meta);
    meta.last_output = Instant::now();
    meta.last_change_ms = unix_ms();
    if after != before && !after.is_empty() {
        if meta.title_flip_at.elapsed() > Duration::from_secs(2) {
            meta.title_flips = 0;
        }
        meta.title_flips = meta.title_flips.saturating_add(1);
        meta.title_flip_at = Instant::now();
        meta.title_seen = after.to_string();
        if meta.title_flips >= 2 {
            let _ = activity::note_hint(&mut meta.status, Activity::Working);
        }
    }
    if let Some(now_ns) = ancestry::cpu_ns(pane.pid) {
        if meta.cpu_ready {
            if let Some(working) = activity::hint_from_cpu(meta.cpu_ns, now_ns, 1) {
                if working || meta.status.source == Source::Hint {
                    let requested = if working {
                        Activity::Working
                    } else {
                        Activity::Idle
                    };
                    let _ = activity::note_hint(&mut meta.status, requested);
                }
            }
        }
        meta.cpu_ns = now_ns;
        meta.cpu_ready = true;
    }
}

fn remember_pane(server: &Arc<Server>, pane: &Pane) {
    let meta = lock_meta(&pane.meta);
    let rec = Record {
        name: pane.name.clone(),
        status: meta.status.clone(),
        last_pid: pane.pid.max(0) as u32,
        start_sec: meta.start_sec,
    };
    drop(meta);
    remember_record(server, rec);
}

fn remember_record(server: &Arc<Server>, rec: Record) {
    let mut memory = lock_memory(&server.memory);
    memory.insert(rec.name.clone(), rec);
    let snapshot = memory.clone();
    drop(memory);
    if let Some(dir) = &server.data_dir {
        let _ = persist::store(dir, &snapshot);
    }
}

fn seen_pane(server: &Arc<Server>, params: &Value) -> Result<Value, HerdError> {
    let name = required_str(params, "name")?;
    if !name::validate(name) {
        return Err(HerdError::new(code::INVALID_NAME, "invalid pane name"));
    }
    let id = params.get("completion_id").and_then(|v| v.as_u64());
    if let Some(pane) = lock_map(&server.panes).get(name).cloned() {
        let view = {
            let mut meta = lock_meta(&pane.meta);
            let id = id.unwrap_or(meta.status.completion_id);
            activity::acknowledge(&mut meta.status, id);
            meta.last_change_ms = unix_ms();
            status_fields(&pane.name, meta.lifecycle, &meta)
        };
        remember_pane(server, &pane);
        server.log.event(
            "pane_seen",
            &[("name", name), ("activity", view["activity"].as_str().unwrap_or(""))],
        );
        return Ok(view);
    }
    let mut memory = lock_memory(&server.memory);
    let Some(rec) = memory.get_mut(name) else {
        return Err(HerdError::new(code::NOT_FOUND, "no such pane"));
    };
    let id = id.unwrap_or(rec.status.completion_id);
    activity::acknowledge(&mut rec.status, id);
    let view = remembered_summary(rec);
    let snapshot = memory.clone();
    drop(memory);
    if let Some(dir) = &server.data_dir {
        let _ = persist::store(dir, &snapshot);
    }
    server.log.event(
        "pane_seen",
        &[("name", name), ("activity", view["activity"].as_str().unwrap_or(""))],
    );
    Ok(view)
}

fn seen_all(server: &Arc<Server>) -> Value {
    let panes: Vec<Arc<Pane>> = lock_map(&server.panes).values().cloned().collect();
    let mut names = Vec::new();
    for pane in &panes {
        let mut meta = lock_meta(&pane.meta);
        let id = meta.status.completion_id;
        activity::acknowledge(&mut meta.status, id);
        meta.last_change_ms = unix_ms();
        names.push(pane.name.clone());
        drop(meta);
        remember_pane(server, pane);
    }
    let mut memory = lock_memory(&server.memory);
    let keys: Vec<String> = memory.keys().cloned().collect();
    for key in keys {
        if names.iter().any(|name| name == &key) {
            continue;
        }
        if let Some(rec) = memory.get_mut(&key) {
            let id = rec.status.completion_id;
            activity::acknowledge(&mut rec.status, id);
        }
    }
    let snapshot = memory.clone();
    drop(memory);
    if let Some(dir) = &server.data_dir {
        let _ = persist::store(dir, &snapshot);
    }
    json!({"seen": names.len()})
}

fn hook_report(server: &Arc<Server>, params: &Value, peer: Option<i32>) -> Result<Value, HerdError> {
    let Some(report) = report_from_params(params) else {
        return Ok(json!({"applied": false}));
    };
    let Some(effect) = hooks::effect(&report) else {
        return Ok(json!({"applied": false}));
    };
    apply_report(server, &report, effect, peer.map(ancestry::ancestors).unwrap_or_default())
}

fn apply_report(
    server: &Arc<Server>,
    report: &Report,
    effect: activity::Effect,
    ancestors: Vec<i32>,
) -> Result<Value, HerdError> {
    if let Some(pane) = find_live(server, &ancestors, &report.session_id) {
        apply_live(server, &pane, report, effect);
        return Ok(json!({"applied": true, "name": pane.name}));
    }
    if report.session_id.is_empty() {
        return Ok(json!({"applied": false}));
    }
    let mut memory = lock_memory(&server.memory);
    let Some(name) = memory
        .values()
        .find(|rec| rec.status.session_id == report.session_id)
        .map(|rec| rec.name.clone())
    else {
        return Ok(json!({"applied": false}));
    };
    if let Some(rec) = memory.get_mut(&name) {
        activity::apply_hook(&mut rec.status, effect);
        if !report.cwd.is_empty() {
            rec.status.cwd = report.cwd.clone();
        }
        if !report.session_id.is_empty() {
            rec.status.session_id = report.session_id.clone();
        }
    }
    let snapshot = memory.clone();
    let activity = snapshot
        .get(&name)
        .map(|rec| rec.status.activity.as_str())
        .unwrap_or("unknown")
        .to_string();
    drop(memory);
    if let Some(dir) = &server.data_dir {
        let _ = persist::store(dir, &snapshot);
    }
    server.log.event(
        "hook",
        &[("name", name.as_str()), ("activity", activity.as_str()), ("source", "hook")],
    );
    Ok(json!({"applied": true, "name": name}))
}

fn apply_live(server: &Arc<Server>, pane: &Pane, report: &Report, effect: activity::Effect) {
    let activity = {
        let mut meta = lock_meta(&pane.meta);
        activity::apply_hook(&mut meta.status, effect);
        if !report.session_id.is_empty() {
            meta.status.session_id = report.session_id.clone();
        }
        if !report.cwd.is_empty() {
            meta.status.cwd = report.cwd.clone();
        }
        meta.last_change_ms = unix_ms();
        meta.status.activity.as_str().to_string()
    };
    remember_pane(server, pane);
    server.log.event(
        "hook",
        &[
            ("name", pane.name.as_str()),
            ("activity", activity.as_str()),
            ("source", "hook"),
        ],
    );
}

fn find_live(server: &Arc<Server>, ancestors: &[i32], session_id: &str) -> Option<Arc<Pane>> {
    let map = lock_map(&server.panes);
    for pane in map.values() {
        if ancestors.contains(&pane.pid) && process_matches(pane) && !is_exited(pane) {
            return Some(Arc::clone(pane));
        }
    }
    if session_id.is_empty() {
        return None;
    }
    for pane in map.values() {
        let meta = lock_meta(&pane.meta);
        if meta.status.session_id == session_id && !is_exited_meta(&meta) {
            return Some(Arc::clone(pane));
        }
    }
    None
}

fn process_matches(pane: &Pane) -> bool {
    let start = lock_meta(&pane.meta).start_sec;
    match ancestry::proc_info(pane.pid) {
        Some(info) => start == 0 || info.start_sec == start,
        None => false,
    }
}

fn is_exited_meta(meta: &Meta) -> bool {
    meta.lifecycle == Lifecycle::Exited
}

fn report_from_params(params: &Value) -> Option<Report> {
    let kind = params.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let raw = json!({
        "hook_event_name": params.get("event").and_then(|v| v.as_str()).unwrap_or(""),
        "session_id": params.get("session_id").and_then(|v| v.as_str()).unwrap_or(""),
        "cwd": params.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
        "notification_type": params.get("notification_type").and_then(|v| v.as_str()).unwrap_or(""),
        "tool_name": params.get("tool_name").and_then(|v| v.as_str()).unwrap_or(""),
        "type": params.get("event").and_then(|v| v.as_str()).unwrap_or(""),
    });
    let bytes = serde_json::to_vec(&raw).ok()?;
    hooks::parse_allowlisted(kind, &bytes)
}

fn drain_spool(server: &Arc<Server>) {
    for item in spool::take(&server.runtime) {
        let Some(effect) = hooks::effect(&item.report) else {
            continue;
        };
        let _ = apply_report(server, &item.report, effect, item.ancestors);
    }
}

fn lock_memory(
    map: &Mutex<BTreeMap<String, Record>>,
) -> std::sync::MutexGuard<'_, BTreeMap<String, Record>> {
    map.lock().unwrap_or_else(|err| err.into_inner())
}

fn lock_map(
    map: &Mutex<HashMap<String, Arc<Pane>>>,
) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Pane>>> {
    map.lock().unwrap_or_else(|err| err.into_inner())
}

fn lock_meta(meta: &Mutex<Meta>) -> std::sync::MutexGuard<'_, Meta> {
    meta.lock().unwrap_or_else(|err| err.into_inner())
}

fn lock_vt(vt: &Mutex<Vt>) -> std::sync::MutexGuard<'_, Vt> {
    vt.lock().unwrap_or_else(|err| err.into_inner())
}

fn lock_fd(fd: &Mutex<OwnedFd>) -> std::sync::MutexGuard<'_, OwnedFd> {
    fd.lock().unwrap_or_else(|err| err.into_inner())
}

struct Conn {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl Conn {
    fn read_line(&mut self, max: usize) -> Result<Option<Vec<u8>>, HerdError> {
        loop {
            if let Some(index) = self.buf.iter().position(|b| *b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=index).collect();
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(Some(line));
            }
            if self.buf.len() > max {
                return Err(HerdError::new(
                    code::TOO_LARGE,
                    "request exceeds 65536 bytes",
                ));
            }
            let mut tmp = [0u8; 4096];
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    return Err(HerdError::new(
                        code::INVALID_REQUEST,
                        "truncated request",
                    ));
                }
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    return Err(HerdError::new(code::INVALID_REQUEST, "read failed"))
                }
            }
        }
    }

    fn write_json(&mut self, value: &Value) -> std::io::Result<()> {
        let mut data = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        data.push(b'\n');
        self.stream.write_all(&data)?;
        self.stream.flush()
    }
}
