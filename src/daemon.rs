//! `birdd`: one process per user, owner of the PTYs, no network and no UI.

use crate::activity::{self, Activity, Source, Status};
use crate::agentapi;
use crate::alert;
use crate::attach::{self, FrameReader};
use crate::ancestry;
use crate::error::{code, BirdError};
use crate::hooks::{self, Report};
use crate::keys::{key_bytes, prompt_body};
use crate::logbuf::Logger;
use crate::name;
use crate::persist::{self, Record};
use crate::protocol::{self, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, VERSION};
use crate::pty::{self, Pty};
use crate::relaunch;
use crate::runtime;
use crate::sessions;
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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const READ_CHUNK: usize = 8 * 1024;
const QUIET_SETTLE: Duration = Duration::from_millis(150);
const MAX_WAIT_MS: u64 = 120_000;
/// A pane is `starting` until its first output or this long after spawn.
const STARTING_GRACE: Duration = Duration::from_secs(1);
/// Concurrent client connections. Further connects get `busy` and are closed.
pub const MAX_CLIENTS: usize = 32;
/// How long a connection may sit without sending a full request line.
pub const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// `pane.read` lines are trimmed (oldest first) to keep the reply under the
/// protocol cap with room for the other fields.
const READ_BUDGET: usize = MAX_RESPONSE_BYTES - 64 * 1024;
/// Scrollback rows sent ahead of the screen in an attach snapshot.
const SNAPSHOT_HISTORY: usize = 1_000;
/// Output queued for one attach. A client that falls this far behind is
/// dropped; it can attach again and gets a fresh snapshot.
const ATTACH_QUEUE_CAP: usize = 8 * 1024 * 1024;
/// How often a live attach rechecks that Bird is still enabled. Both the
/// output and the input side check, so a disable ends the attach within
/// about this long even while a write to the client is blocked.
const ATTACH_ENABLED_CHECK: Duration = Duration::from_millis(250);
/// How often every live pane's screen is read to update its activity when
/// there is no hook evidence.
const SAMPLE_EVERY: Duration = Duration::from_millis(500);
/// A screen the agent changed this recently (not typing echo) is working.
const MOVING_FOR: Duration = Duration::from_millis(1_500);
/// A screen that has not changed for this long is idle.
const STILL_FOR: Duration = Duration::from_secs(3);
/// Screen changes this soon after input are the echo of that input.
const ECHO_FOR: Duration = Duration::from_millis(1_200);
/// After a resize the agent redraws for the new size (Codex can take
/// seconds). Until the screen has been still this long, nothing on it is
/// taken for work: the state stays as it was (a question still shows).
const REDRAW_SETTLE: Duration = Duration::from_millis(1_000);
/// A redraw that never settles stops being one after this long.
const REDRAW_MAX: Duration = Duration::from_secs(10);
/// Screens are not judged this soon after spawn: the first draw is not work.
const SAMPLE_GRACE: Duration = Duration::from_secs(2);
/// An agent's own working sign this soon after its footer showed a
/// background task ending is the agent waking up on its own (a `self` turn).
/// Claude wakes in the same frame the task leaves its footer.
const SELF_WAKE_FOR: Duration = Duration::from_secs(30);

/// Rate-limited `config::is_enabled()` for one attach.
struct EnabledGate {
    checked: Instant,
    enabled: bool,
}

impl EnabledGate {
    fn new() -> Self {
        Self {
            checked: Instant::now(),
            enabled: true,
        }
    }

    fn still(&mut self) -> bool {
        if self.enabled && self.checked.elapsed() >= ATTACH_ENABLED_CHECK {
            self.checked = Instant::now();
            self.enabled = crate::config::is_enabled();
        }
        self.enabled
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lifecycle {
    Starting,
    Running,
    Exited,
}

impl Pane {
    fn name(&self) -> String {
        self.name.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    fn set_name(&self, name: &str) {
        *self.name.lock().unwrap_or_else(|err| err.into_inner()) = name.to_string();
    }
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
    /// Launch cwd and argv: what `restart` runs again.
    cwd: String,
    argv: Vec<String>,
    /// The argv actually running (a resume argv after `resume`).
    run_argv: Vec<String>,
    lifecycle: Lifecycle,
    started_ms: u64,
    started_at: Instant,
    last_change_ms: u64,
    last_output: Instant,
    exit_code: Option<i32>,
    status: Status,
    start_sec: u64,
    title_seen: String,
    title_flips: u8,
    title_flip_at: Instant,
    /// Last input written to the pane (send, prompt, keys, attach typing).
    last_input: Option<Instant>,
    /// Screen sampler state: a hash of the screen text, when it last
    /// changed, and when it last changed without input just before.
    screen_hash: u64,
    screen_changed: Instant,
    agent_moved: Option<Instant>,
    /// The screen says a background task is running (a note, not activity).
    background: bool,
    /// The last screen judged `working` showed the agent's own sign (a
    /// spinner or "esc to interrupt" line, a spinner title), not only a
    /// screen that moved.
    busy_sign: bool,
    /// The background tasks the agent's footer (below its input box)
    /// counted when last read.
    tasks: usize,
    /// When that count was seen to drop between turns, and what it was
    /// before: a task the agent left running ended, so it may wake up on
    /// its own (SELF_WAKE_FOR). The count back at that level cancels it.
    task_ended: Option<(Instant, usize)>,
    /// The agent's output (`output_hash`).
    output_hash: u64,
    /// When the agent last showed it was working: its own sign (a spinner
    /// or "esc to interrupt" line, a spinner title), or its output changing
    /// while no marker showed.
    busy_at: Option<Instant>,
    /// When the agent's own records were last read for its session id.
    session_checked: Option<Instant>,
    /// The last prompt sent through `pane.prompt` (its first 200 chars,
    /// kept in memory only) and the line it was typed on: `pane.reply`
    /// returns what came after it.
    last_prompt: Option<(String, u64)>,
    /// When the PTY was last resized: the redraw that follows is no work.
    resized: Option<Instant>,
    /// The resize whose redraw has settled (the screen went still after it).
    redraw_settled: Option<Instant>,
    /// The current turn: started by a prompt or an answer through Bird,
    /// by Enter typed in an attach, or by the agent itself waking up after
    /// a background task (`self`).
    turn: Turn,
    /// The last turn whose `done` was sent: one per turn, never again.
    done_reported: u64,
    /// The hook completion count already reported (None until first
    /// seen, so marks from before a restart never fire).
    completion_reported: Option<u64>,
    /// Stopped by Bird itself to relaunch it (a daemon restart, `restart`
    /// or `resume --stop`): its exit is not an event.
    quiet_exit: bool,
    /// A bot's lease on this pane (`bird claim`): bot id, until (unix ms).
    claim: Option<(String, u64)>,
    /// How this process was started: `fresh`, `restarted`, `resumed` (the
    /// agent's own conversation), or `clean` (a resume that had to start
    /// fresh), and why.
    launch: (&'static str, String),
    /// The model and context left last read from the agent's footer, and
    /// when.
    telemetry: (agentapi::Telemetry, u64),
}

/// One turn of an agent: what started it, and how its end was known.
#[derive(Clone, Debug, Default)]
struct Turn {
    /// 0 until the first prompt or answer; rises by one per turn.
    id: u64,
    kind: &'static str,
    started_ms: u64,
    /// The agent was seen working or waiting since the turn (re)started.
    busy_seen: bool,
    /// The hook completion count when the turn (re)started.
    start_completion: u64,
    /// How the end was known: `hook` (confirmed by the agent's own hook),
    /// `screen` (guessed from a still screen), or `exited`; and when.
    done: Option<(&'static str, u64)>,
}

/// The live claim, if any (an expired one is no claim).
fn active_claim(meta: &Meta) -> Option<(String, u64)> {
    meta.claim.clone().filter(|(_, until)| *until > unix_ms())
}

fn claim_json(meta: &Meta) -> Value {
    match active_claim(meta) {
        Some((bot, until)) => json!({"bot": bot, "until_ms": until}),
        None => Value::Null,
    }
}

/// Input from a bot: refused while another bot holds a claim on the pane.
fn check_claim(pane: &Pane, params: &Value) -> Result<(), BirdError> {
    let meta = lock_meta(&pane.meta);
    let Some((owner, until)) = active_claim(&meta) else {
        return Ok(());
    };
    let bot = params.get("bot").and_then(Value::as_str).unwrap_or("");
    if bot == owner {
        return Ok(());
    }
    let left = until.saturating_sub(unix_ms()) / 1000;
    Err(BirdError::new(
        code::CLAIMED,
        format!("claimed by bot {owner} for {left}s more: pass --bot {owner}, or release it (bird claim NAME --release --force)"),
    ))
}

/// The input guards, from the config (both on unless set off).
fn guards() -> (bool, bool) {
    let g = crate::config::guard_object();
    (g["block_esc"] != false, g["refuse_mid_turn"] != false)
}

/// `refuse_mid_turn`: raw input to an agent while it works is refused, so
/// it never lands in the middle of a turn. A question (waiting) may still
/// be navigated with keys.
fn check_mid_turn(pane: &Pane) -> Result<(), BirdError> {
    if !guards().1 {
        return Ok(());
    }
    let meta = lock_meta(&pane.meta);
    if pane_agent(&meta).is_some() && meta.status.activity == Activity::Working {
        return Err(BirdError::new(
            code::BUSY,
            "the agent is working: raw input is refused mid-turn (guard.refuse_mid_turn); wait until it is idle",
        ));
    }
    Ok(())
}

/// A lone Escape byte (not the start of a CSI or SS3 sequence such as an
/// arrow key).
fn has_lone_esc(bytes: &[u8]) -> bool {
    bytes.iter().enumerate().any(|(i, b)| *b == 0x1b && !matches!(bytes.get(i + 1), Some(b'[') | Some(b'O')))
}

fn esc_blocked() -> BirdError {
    BirdError::new(code::BLOCKED, "Escape is blocked (guard.block_esc): bird config guard.block_esc off to allow it")
}

/// `pane.claim {name, bot, ttl_ms?, release?, force?}`: take, renew, or
/// release a bot's lease on a pane. Another bot's live claim is refused
/// (`claimed`) unless `force` (for the person at the keyboard).
fn pane_claim(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let bot = params.get("bot").and_then(Value::as_str).unwrap_or("");
    let release = params.get("release").and_then(Value::as_bool).unwrap_or(false);
    let force = params.get("force").and_then(Value::as_bool).unwrap_or(false);
    let mut meta = lock_meta(&pane.meta);
    if let Some((owner, until)) = active_claim(&meta) {
        if owner != bot && !force {
            let left = until.saturating_sub(unix_ms()) / 1000;
            return Err(BirdError::new(code::CLAIMED, format!("claimed by bot {owner} for {left}s more")));
        }
    }
    if release {
        meta.claim = None;
    } else {
        if !crate::name::validate(bot) {
            return Err(BirdError::new(code::INVALID_REQUEST, "--bot ID: [A-Za-z0-9._-], 1 to 64 characters"));
        }
        let ttl = params.get("ttl_ms").and_then(Value::as_u64).unwrap_or(30 * 60 * 1000).clamp(1000, 24 * 3600 * 1000);
        meta.claim = Some((bot.to_string(), unix_ms() + ttl));
    }
    let out = json!({"name": pane.name(), "claim": claim_json(&meta)});
    drop(meta);
    server.log.event("pane_claim", &[("name", &pane.name()), ("bot", bot), ("release", if release { "true" } else { "false" })]);
    Ok(out)
}

fn turn_json(t: &Turn) -> Value {
    if t.id == 0 {
        return Value::Null;
    }
    json!({
        "id": t.id,
        "kind": t.kind,
        "started_ms": t.started_ms,
        "done": t.done.is_some(),
        "done_by": t.done.map(|(by, _)| by),
        "done_ms": t.done.map(|(_, ms)| ms),
    })
}

/// A prompt starts a new turn. An answer continues the open turn (the
/// agent asked mid-turn), or starts one when none is open.
fn start_turn(meta: &mut Meta, kind: &'static str) -> u64 {
    let open = meta.turn.id > 0 && meta.turn.done.is_none();
    if !(kind == "answer" && open) {
        meta.turn.id += 1;
        meta.turn.kind = kind;
        meta.turn.done = None;
    }
    meta.turn.started_ms = unix_ms();
    meta.turn.busy_seen = false;
    meta.turn.start_completion = meta.status.completion_id;
    // Work from here on belongs to this turn: a task's end seen before it
    // is spent.
    meta.task_ended = None;
    meta.turn.id
}

/// Settle the open turn from what the pane shows now: done once the agent
/// is idle again after it was seen busy (or a hook completion arrived, or
/// the screen changed and went still), labelled `hook` when the agent's
/// own hook says so, else `screen`. Between turns, an agent that wakes up
/// on its own when a background task ends starts a turn of kind `self`.
fn update_turn(meta: &mut Meta) {
    let state = bot_state(meta);
    if meta.turn.id == 0 || meta.turn.done.is_some() {
        if !woke_itself(meta, state) {
            return;
        }
        start_turn(meta, "self");
    }
    if matches!(state, "working" | "waiting") {
        meta.turn.busy_seen = true;
        return;
    }
    let now = unix_ms();
    let hook_done = meta.status.completion_id > meta.turn.start_completion;
    let moved = meta.last_change_ms > meta.turn.started_ms && now.saturating_sub(meta.turn.started_ms) > 3000;
    if let Some(by) = turn_end(state, meta.turn.busy_seen, hook_done, moved, meta.status.source == Source::Hook) {
        meta.turn.done = Some((by, now));
    }
}

/// Between turns: whether the agent has started work on its own. An agent
/// whose turn ended while a background task still ran (a shell, a
/// background terminal) wakes up when that task ends. So: an agent pane
/// whose footer showed a task ending (its count dropped, `note_tasks`) less
/// than SELF_WAKE_FOR ago, and that now shows its own working sign (a
/// spinner or "esc to interrupt" line, a spinner title, or its hook), not
/// only a screen that moved. Background text left in the transcript, or a
/// footer that still counts the task, is no end: a spinner next to it (a
/// redraw, a restart, a resize) is no turn.
fn woke_itself(meta: &Meta, state: &str) -> bool {
    let own_sign = meta.busy_sign || meta.status.source == Source::Hook;
    state == "working" && own_sign && meta.task_ended.is_some() && pane_agent(meta).is_some()
}

/// How a turn ended, if it has: `exited`; else idle after being seen busy
/// (or after a hook completion, or a screen that changed and went still).
/// `hook` only when the agent's own hook reported it.
fn turn_end(state: &str, busy_seen: bool, hook_done: bool, moved: bool, hook_source: bool) -> Option<&'static str> {
    match state {
        "exited" => Some("exited"),
        "idle" if hook_done || (busy_seen || moved) => Some(if hook_source || hook_done { "hook" } else { "screen" }),
        _ => None,
    }
}

/// Reap state. Signalling and reaping both happen under this lock, so a
/// pid is never signalled after it has been reaped (and possibly recycled).
#[derive(Default)]
struct Proc {
    reaped: bool,
    code: Option<i32>,
}

struct Pane {
    /// Changed only by `pane.rename`, under the pane map and memory locks.
    name: Mutex<String>,
    /// When the PTY was last resized (a leaf lock: taken under the vt lock).
    resized: Mutex<Option<Instant>>,
    id: String,
    pid: i32,
    writer: Mutex<OwnedFd>,
    vt: Mutex<Vt>,
    meta: Mutex<Meta>,
    proc: Mutex<Proc>,
    /// Live attaches. Locked after `vt`, so a snapshot and the stream that
    /// follows it never miss or repeat bytes.
    attach: Mutex<Attachers>,
}

/// One attached client. Output goes through `tx` to its writer thread.
struct Attacher {
    id: u64,
    writable: bool,
    tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    scroll_back: usize,
}

#[derive(Default)]
struct Attachers {
    next_id: u64,
    list: Vec<Attacher>,
}

impl Attachers {
    fn has_writer(&self) -> bool {
        self.list.iter().any(|a| a.writable)
    }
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
    /// The daemon is stopping its panes to exit: their exits are no events.
    stopping: AtomicBool,
    clients: AtomicUsize,
    started_ms: u64,
    /// Set by `daemon.restart`: the panes live at shutdown are marked to be
    /// started again by the next daemon.
    relaunch: AtomicBool,
    /// State changes for `events.list` (bots poll it instead of a push).
    events: Mutex<Events>,
    /// Feeds the webhook notifier thread (see `notify.rs`).
    notifier: Mutex<Option<mpsc::Sender<NotifyMsg>>>,
    /// The last hook report per agent kind (event name, unix ms, whether
    /// it matched a pane): `hooks.health`.
    hook_seen: Mutex<HashMap<String, (String, u64, bool)>>,
}

/// Up to EVENTS_KEPT state changes, numbered from 1, and the last state
/// seen per pane id. A cursor is `<boot>.<seq>`: a different boot (a new
/// daemon) starts the list over.
struct Events {
    seq: u64,
    ring: std::collections::VecDeque<Value>,
    last: HashMap<String, (String, &'static str)>,
}

const EVENTS_KEPT: usize = 500;

pub fn run() -> Result<(), BirdError> {
    if !crate::config::is_enabled() {
        return Err(crate::config::disabled_error());
    }
    let runtime_dir = runtime::runtime_dir()?;
    runtime::ensure_runtime_dir(&runtime_dir)?;
    let socket = runtime::socket_path(&runtime_dir);
    if socket.as_os_str().len() >= 100 {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "socket path is too long",
        ));
    }
    let mut lock = match runtime::try_lock(&runtime_dir) {
        Ok(Some(file)) => file,
        Ok(None) => std::process::exit(0),
        Err(_) => {
            return Err(BirdError::new(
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
    prune_inbox(&log, data_dir.as_deref(), &memory);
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
        stopping: AtomicBool::new(false),
        clients: AtomicUsize::new(0),
        started_ms: unix_ms(),
        relaunch: AtomicBool::new(false),
        events: Mutex::new(Events {
            seq: 0,
            ring: std::collections::VecDeque::new(),
            last: HashMap::new(),
        }),
        notifier: Mutex::new(None),
        hook_seen: Mutex::new(HashMap::new()),
    });
    let tx = spawn_notifier(Arc::clone(&server));
    *server.notifier.lock().unwrap_or_else(|e| e.into_inner()) = tx;
    log.event("daemon_start", &[("pid", &server.pid.to_string())]);
    relaunch_marked(&server);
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

fn bind_socket(path: &Path) -> Result<UnixListener, BirdError> {
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "could not bind the socket")
    })?;
    // `fchmod` on a socket descriptor is rejected here, so chmod the path.
    // `lstat` before and after keeps a symlink from being the chmod target.
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "could not set the socket mode")
    })?;
    if !socket_mode_is(&c_path, None) {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "could not set the socket mode",
        ));
    }
    let rc = unsafe { libc::chmod(c_path.as_ptr(), 0o600) };
    if rc != 0 || !socket_mode_is(&c_path, Some(0o600)) {
        return Err(BirdError::new(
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
    let mut sampled = Instant::now();
    loop {
        if server.shutdown.load(Ordering::SeqCst) {
            break;
        }
        if sampled.elapsed() >= SAMPLE_EVERY {
            sampled = Instant::now();
            sample_screens(&server);
            watch_states(&server);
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
                // BSD sockets inherit O_NONBLOCK from the listener.
                let _ = stream.set_nonblocking(false);
                // Only this thread increments, so check-then-add cannot race.
                if server.clients.load(Ordering::SeqCst) >= MAX_CLIENTS {
                    reject_busy(&server, stream);
                    continue;
                }
                server.clients.fetch_add(1, Ordering::SeqCst);
                let slot = ClientSlot(Arc::clone(&server));
                let worker = Arc::clone(&server);
                let spawned = thread::Builder::new().spawn(move || {
                    let _slot = slot;
                    client_thread(worker, stream)
                });
                if spawned.is_err() {
                    server.log.event("client_spawn_failed", &[]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {}
        }
    }
    let _ = fs::remove_file(&server.socket);
}

/// Frees a connection slot when the client thread ends (or never starts).
struct ClientSlot(Arc<Server>);

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
    }
}

fn reject_busy(server: &Arc<Server>, stream: UnixStream) {
    let self_uid = unsafe { libc::geteuid() };
    let cred = peer_uid(stream.as_raw_fd());
    server.log.event("client_busy", &[]);
    if !protocol::authorize_peer(cred.is_some(), cred.unwrap_or(0), self_uid) {
        return;
    }
    let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
    let mut conn = Conn {
        stream,
        buf: Vec::new(),
    };
    let _ = conn.write_json(&error_response(
        Value::Null,
        code::UNAVAILABLE,
        "busy: too many connections",
    ));
}

fn client_thread(server: Arc<Server>, stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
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
                if let Some((id, params)) = attach_request(&text) {
                    // The connection becomes the attach stream.
                    attach_session(&server, conn, id, &params);
                    return;
                }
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
    // From here on, panes exit because the daemon stops them: no events.
    server.stopping.store(true, Ordering::SeqCst);
    let panes: Vec<Arc<Pane>> = {
        let map = lock_map(&server.panes);
        map.values().cloned().collect()
    };
    let relaunch = server.relaunch.load(Ordering::SeqCst);
    let live: Vec<String> = panes
        .iter()
        .filter(|pane| !is_exited(pane))
        .map(|pane| pane.name())
        .collect();
    for pane in &panes {
        let _ = stop_pane(server, pane);
        remember_pane(server, pane);
    }
    if relaunch && !live.is_empty() {
        let snapshot = {
            let mut memory = lock_memory(&server.memory);
            for name in &live {
                if let Some(rec) = memory.get_mut(name) {
                    rec.relaunch = true;
                }
            }
            memory.clone()
        };
        if let Some(dir) = &server.data_dir {
            let _ = persist::store(dir, &snapshot);
        }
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
    // New work is refused while Bird is disabled, even for a client that
    // talks to the socket directly. Inspect and wind-down methods still work.
    if is_new_work(method) && !crate::config::is_enabled() {
        let err = crate::config::disabled_error();
        return (error_response(id, err.code, &err.message), false);
    }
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
        "pane.rename" if params.get("self") == Some(&Value::Bool(true)) => rename_self(server, &params, peer),
        "pane.rename" => rename_pane(server, &params),
        "pane.remove" => remove_pane(server, &params),
        "pane.restart" => restart_method(server, &params, false),
        "pane.resume" => restart_method(server, &params, true),
        "hook.report" => hook_report(server, &params, peer),
        "hooks.health" => Ok(hooks_health(server)),
        "pane.claim" => pane_claim(server, &params),
        "config.get" => Ok(crate::config::settings_json()),
        "pane.state" => pane_state(server, &params),
        "pane.lines" => pane_lines(server, &params),
        "pane.reply" => pane_reply(server, &params),
        "pane.pending" => Ok(pane_pending(server)),
        "pane.answer" => pane_answer(server, &params),
        "events.list" => Ok(events_list(server, &params)),
        "notify.send" => notify_send(server, &params, peer),
        "notify.test" => notify_test(),
        "notify.replay" => notify_replay(server, &params),
        "config.set" => config_set(&params),
        "daemon.stop" => {
            return (ok_response(id, json!({"stopping": true})), true);
        }
        "daemon.restart" => {
            server.relaunch.store(true, Ordering::SeqCst);
            let live: Vec<String> = lock_map(&server.panes)
                .values()
                .filter(|pane| !is_exited(pane))
                .map(|pane| pane.name())
                .collect();
            return (
                ok_response(id, json!({"stopping": true, "relaunch": live})),
                true,
            );
        }
        "" => Err(BirdError::new(code::INVALID_REQUEST, "missing method")),
        _ => Err(BirdError::new(code::INVALID_REQUEST, "unknown method")),
    };
    (respond(id, result), false)
}

fn is_new_work(method: &str) -> bool {
    matches!(
        method,
        "pane.spawn"
            | "pane.send_text"
            | "pane.prompt"
            | "pane.send_keys"
            | "pane.attach"
            | "pane.restart"
            | "pane.resume"
            | "daemon.restart"
    )
}

fn respond(id: Value, result: Result<Value, BirdError>) -> Value {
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
        "started_unix_ms": server.started_ms,
    })
}

fn spawn_pane(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let name = required_str(params, "name")?;
    if !name::validate(name) {
        return Err(BirdError::new(code::INVALID_NAME, "invalid pane name"));
    }
    let argv = required_strings(params, "argv")?;
    if argv.is_empty() {
        return Err(BirdError::new(code::INVALID_REQUEST, "missing argv"));
    }
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("/")
        .to_string();
    if name_taken(server, name) {
        return Err(BirdError::new(code::NAME_TAKEN, "pane name is taken"));
    }
    // Optional: start the agent on this earlier session (`claude --resume`).
    let resume = params
        .get("resume_session")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    // Optional client environment. Absent means the daemon's own environment
    // (an older client, or this daemon relaunching a pane itself).
    let client_env = client_env_param(params)?;
    let (pane, resumed) = launch(server, name, &argv, &cwd, resume.as_deref(), client_env)?;
    Ok(launch_reply(&pane, resumed))
}

/// Start `argv` (or its resume form for `resume_session`) as pane `name`.
/// The pane keeps `argv` as its launch argv either way.
fn launch(
    server: &Arc<Server>,
    name: &str,
    argv: &[String],
    cwd: &str,
    resume_session: Option<&str>,
    client_env: Option<Vec<(String, String)>>,
) -> Result<(Arc<Pane>, bool), BirdError> {
    let resumed_argv = resume_session.and_then(|sid| relaunch::resume_argv(argv, sid));
    let resumed = resumed_argv.is_some();
    let run_argv = resumed_argv.unwrap_or_else(|| argv.to_vec());
    // The client's environment when it sent one; otherwise this daemon's.
    // Neither is logged or written to the state file.
    let owned_env = client_env.unwrap_or_else(parent_env);
    let pairs: Vec<(&str, &str)> = owned_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let socket = server.socket.to_string_lossy().into_owned();
    let mut env = pty::build_child_env(&pairs, &server.instance, &socket);
    // The pane's stable id, so an agent can name its own pane
    // (`bird rename --self`). Decided here so the child sees it.
    let planned_id = lock_memory(&server.memory)
        .get(name)
        .map(|rec| rec.id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(new_pane_id);
    env.push(("BIRD_PANE".to_string(), planned_id.clone()));
    let pty = match pty::spawn(&run_argv, Path::new(cwd), &env) {
        Ok(pty) => pty,
        Err(err) => {
            server
                .log
                .event("pane_spawn_failed", &[("name", name)]);
            return Err(err);
        }
    };
    let session = if resumed { resume_session } else { None };
    let pane = install_pane(server, name, cwd, argv, &run_argv, pty, session, planned_id)?;
    lock_meta(&pane.meta).launch = match resume_session {
        None => ("fresh", String::new()),
        Some(_) if resumed => ("resumed", String::new()),
        Some(sid) => ("clean", clean_reason(argv, sid).to_string()),
    };
    Ok((pane, resumed))
}

fn launch_reply(pane: &Pane, resumed: bool) -> Value {
    let meta = lock_meta(&pane.meta);
    json!({
        "name": pane.name(),
        "id": pane.id,
        "pid": pane.pid,
        "lifecycle": meta.lifecycle.as_str(),
        "resumed": resumed,
        "launch": launch_json(&meta),
        "argv": meta.run_argv,
    })
}

/// Why a resume started clean instead of reopening the conversation.
fn clean_reason(argv: &[String], session: &str) -> &'static str {
    if relaunch::agent_of(argv).is_none() {
        "not an agent Bird can resume (only claude, codex, grok)"
    } else if session.is_empty() {
        "no session id known: the hooks are off and none was found in the agent's own records"
    } else {
        "the stored session id is not usable"
    }
}

fn launch_json(meta: &Meta) -> Value {
    json!({
        "mode": meta.launch.0,
        "why": if meta.launch.1.is_empty() { Value::Null } else { json!(meta.launch.1) },
        "session_id": if meta.launch.0 == "resumed" { json!(meta.status.session_id) } else { Value::Null },
    })
}

/// Model and context left, from the agent's footer now or as last seen:
/// `{"model","model_requested","model_seen","context_left","seen_ms"}`.
fn telemetry_json(pane: &Pane) -> Value {
    let screen = lock_vt(&pane.vt).screen_lines();
    let now = agentapi::telemetry(&screen);
    let mut meta = lock_meta(&pane.meta);
    if now.model.is_some() || now.context_left.is_some() {
        let mut t = meta.telemetry.0.clone();
        if now.model.is_some() {
            t.model = now.model;
        }
        if now.context_left.is_some() {
            t.context_left = now.context_left;
        }
        meta.telemetry = (t, unix_ms());
    }
    let requested = agentapi::requested_model(&meta.argv);
    let (t, ms) = &meta.telemetry;
    json!({
        "model": t.model.clone().or(requested.clone()),
        "model_requested": requested,
        "model_seen": t.model,
        "context_left": t.context_left,
        "seen_ms": if *ms == 0 { Value::Null } else { json!(ms) },
    })
}

fn add_telemetry(body: &mut Value, pane: &Pane) {
    let t = telemetry_json(pane);
    if let Some(obj) = t.as_object() {
        for (k, v) in obj {
            let key = if k == "seen_ms" { "telemetry_ms".to_string() } else { k.clone() };
            body[key] = v.clone();
        }
    }
}

fn install_pane(
    server: &Arc<Server>,
    name: &str,
    cwd: &str,
    argv: &[String],
    run_argv: &[String],
    pty: Pty,
    session: Option<&str>,
    planned_id: String,
) -> Result<Arc<Pane>, BirdError> {
    let writer = pty.master.try_clone().map_err(|_| {
        let _ = pty::kill_ladder(pty.pid);
        BirdError::new(code::SPAWN_FAILED, "spawn failed")
    })?;
    let start_sec = ancestry::proc_info(pty.pid)
        .map(|info| info.start_sec)
        .unwrap_or(0);
    // The name keeps its id across stop, restart, resume, and daemon
    // restarts, until `bird remove`.
    let (mut status, id) = {
        let memory = lock_memory(&server.memory);
        let rec = memory.get(name);
        let id = rec
            .map(|rec| rec.id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or(planned_id);
        (restore_status(rec, pty.pid, start_sec), id)
    };
    if status.cwd.is_empty() {
        status.cwd = cwd.to_string();
    }
    if let Some(session) = session {
        status.session_id = session.to_string();
    }
    let mut meta = new_meta(cwd, argv, status, start_sec);
    meta.run_argv = run_argv.to_vec();
    let pane = Arc::new(Pane {
        name: Mutex::new(name.to_string()),
        resized: Mutex::new(None),
        id,
        pid: pty.pid,
        writer: Mutex::new(writer),
        vt: Mutex::new(Vt::new(vt::DEFAULT_COLS, vt::DEFAULT_ROWS)),
        meta: Mutex::new(meta),
        proc: Mutex::new(Proc::default()),
        attach: Mutex::new(Attachers::default()),
    });
    {
        let mut map = lock_map(&server.panes);
        if map.get(name).is_some_and(|existing| !is_exited(existing)) {
            drop(map);
            let _ = pty::kill_ladder(pty.pid);
            return Err(BirdError::new(code::NAME_TAKEN, "pane name is taken"));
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
            BirdError::new(code::SPAWN_FAILED, "spawn failed")
        })?;
    Ok(pane)
}

fn new_meta(cwd: &str, argv: &[String], status: Status, start_sec: u64) -> Meta {
    let now = unix_ms();
    Meta {
        cwd: cwd.to_string(),
        argv: argv.to_vec(),
        run_argv: argv.to_vec(),
        lifecycle: Lifecycle::Starting,
        started_ms: now,
        started_at: Instant::now(),
        last_change_ms: now,
        last_output: Instant::now(),
        exit_code: None,
        status,
        start_sec,
        title_seen: String::new(),
        title_flips: 0,
        title_flip_at: Instant::now(),
        last_input: None,
        screen_hash: 0,
        screen_changed: Instant::now(),
        agent_moved: None,
        background: false,
        busy_sign: false,
        tasks: 0,
        task_ended: None,
        output_hash: 0,
        busy_at: None,
        session_checked: None,
        last_prompt: None,
        resized: None,
        redraw_settled: None,
        turn: Turn::default(),
        done_reported: 0,
        completion_reported: None,
        quiet_exit: false,
        claim: None,
        launch: ("fresh", String::new()),
        telemetry: (agentapi::Telemetry::default(), 0),
    }
}

fn reader_loop(server: Arc<Server>, pane: Arc<Pane>, fd: OwnedFd) {
    let raw = fd.as_raw_fd();
    let mut buf = [0u8; READ_CHUNK];
    loop {
        let n = unsafe { libc::read(raw, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 {
            let chunk = &buf[..n as usize];
            let (before, after) = {
                let mut vt = lock_vt(&pane.vt);
                let before = vt.title().to_string();
                vt.feed(chunk);
                // Fan out under the vt lock: an attach registers under the
                // same lock, so its snapshot and this chunk never overlap.
                fan_out(&pane, chunk);
                (before, vt.title().to_string())
            };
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
    drop(fd);
    // EOF only means every slave fd closed. The process may still run
    // (it closed its terminal), so keep it live until it is really reaped.
    let mut pause = Duration::from_millis(5);
    while !try_reap(&pane) {
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(200));
    }
    let code = mark_exited(&pane);
    // No more output: end every attach once its queue has drained. This
    // comes after the reap so a client that asks sees lifecycle `exited`.
    lock_attach(&pane.attach).list.clear();
    remember_pane(&server, &pane);
    server.log.event(
        "pane_exit",
        &[
            ("name", &pane.name()),
            ("pid", &pane.pid.to_string()),
            (
                "code",
                &code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
            ),
        ],
    );
}

/// Queue PTY output for every attach. Called with the vt lock held.
fn fan_out(pane: &Pane, bytes: &[u8]) {
    let mut attach = lock_attach(&pane.attach);
    if attach.list.is_empty() {
        return;
    }
    attach.list.retain(|a| {
        if a.scroll_back > 0 { return true; }
        let pending = a.pending.fetch_add(bytes.len(), Ordering::SeqCst) + bytes.len();
        if pending > ATTACH_QUEUE_CAP {
            a.dropped.store(true, Ordering::SeqCst);
            return false;
        }
        a.tx.send(bytes.to_vec()).is_ok()
    });
}

/// `Some((id, params))` when the line is a `pane.attach` request.
fn attach_request(line: &str) -> Option<(Value, Value)> {
    let parsed: Value = serde_json::from_str(line).ok()?;
    if parsed.get("method").and_then(|m| m.as_str()) != Some("pane.attach") {
        return None;
    }
    let id = parsed.get("id").cloned().unwrap_or(Value::Null);
    let params = parsed.get("params").cloned().unwrap_or_else(|| json!({}));
    Some((id, params))
}

fn attach_size(params: &Value) -> Result<Option<(u16, u16)>, BirdError> {
    let get = |key: &str| -> Result<Option<u16>, BirdError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=vt::MAX_DIM as u64).contains(n))
                .map(|n| Some(n as u16))
                .ok_or_else(|| BirdError::new(code::INVALID_REQUEST, "invalid size")),
        }
    };
    match (get("cols")?, get("rows")?) {
        (Some(cols), Some(rows)) => Ok(Some((cols, rows))),
        (None, None) => Ok(None),
        _ => Err(BirdError::new(code::INVALID_REQUEST, "give both cols and rows")),
    }
}

/// Resize the PTY (the kernel signals the program with SIGWINCH) and the
/// screen. The caller holds the vt lock.
fn resize_locked(pane: &Pane, vt: &mut Vt, cols: u16, rows: u16) {
    if vt.cols() == cols && vt.rows() == rows {
        return;
    }
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let writer = lock_fd(&pane.writer);
    unsafe { libc::ioctl(writer.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    drop(writer);
    vt.resize(cols as usize, rows as usize);
    // The agent redraws for the new size: that is not work.
    *pane.resized.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

/// Run one attach on `conn` until the client detaches, the pane exits, the
/// client falls too far behind, or Bird is disabled.
///
/// Writer rule: one writable attach per pane. A second `write` attach is
/// refused with `attach_busy`; `observe` attaches are unlimited, see the same
/// stream, and have their input ignored. Resize is applied from the writer,
/// or from an observer while no writer is attached.
fn attach_session(server: &Arc<Server>, mut conn: Conn, id: Value, params: &Value) {
    let fail = |conn: &mut Conn, err: BirdError| {
        let _ = conn.write_json(&error_response(id.clone(), err.code, &err.message));
    };
    if !crate::config::is_enabled() {
        return fail(&mut conn, crate::config::disabled_error());
    }
    let pane = match lookup(server, params) {
        Ok(pane) => pane,
        Err(err) => return fail(&mut conn, err),
    };
    if is_exited(&pane) {
        return fail(&mut conn, BirdError::new(code::UNAVAILABLE, "pane has exited"));
    }
    let writable = match params.get("mode").and_then(|v| v.as_str()).unwrap_or("write") {
        "write" => true,
        "observe" => false,
        _ => return fail(&mut conn, BirdError::new(code::INVALID_REQUEST, "mode must be write or observe")),
    };
    let size = match attach_size(params) {
        Ok(size) => size,
        Err(err) => return fail(&mut conn, err),
    };
    let pending = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let (attach_id, cols, rows) = {
        let mut vt = lock_vt(&pane.vt);
        let mut attach = lock_attach(&pane.attach);
        if writable && attach.has_writer() {
            drop(attach);
            drop(vt);
            return fail(
                &mut conn,
                BirdError::new(code::ATTACH_BUSY, "pane already has a writable attach"),
            );
        }
        if let Some((cols, rows)) = size {
            if writable || !attach.has_writer() {
                resize_locked(&pane, &mut vt, cols, rows);
            }
        }
        let snapshot = vt.snapshot_ansi(SNAPSHOT_HISTORY);
        pending.store(snapshot.len(), Ordering::SeqCst);
        let _ = tx.send(snapshot);
        attach.next_id += 1;
        let attach_id = attach.next_id;
        attach.list.push(Attacher {
            id: attach_id,
            writable,
            tx,
            pending: Arc::clone(&pending),
            dropped: Arc::clone(&dropped),
            scroll_back: 0,
        });
        (attach_id, vt.cols(), vt.rows())
    };
    let mode = if writable { "write" } else { "observe" };
    let reply = ok_response(
        id.clone(),
        json!({"name": pane.name(), "mode": mode, "cols": cols, "rows": rows}),
    );
    let out = match conn.stream.try_clone() {
        Ok(out) if conn.write_json(&reply).is_ok() => out,
        _ => {
            detach(&pane, attach_id);
            return;
        }
    };
    server
        .log
        .event("pane_attach", &[("name", &pane.name()), ("mode", mode)]);
    let writer = thread::Builder::new()
        .name("attach-out".into())
        .spawn(move || attach_writer(out, rx, pending, dropped));
    if writer.is_err() {
        detach(&pane, attach_id);
        return;
    }
    // Short reads so the input side notices a disable or a dropped writer.
    let _ = conn.stream.set_read_timeout(Some(ATTACH_ENABLED_CHECK));
    attach_input(&pane, &mut conn, attach_id, writable);
    detach(&pane, attach_id);
    let _ = conn.stream.shutdown(std::net::Shutdown::Both);
    server.log.event("pane_detach", &[("name", &pane.name())]);
}

fn detach(pane: &Pane, attach_id: u64) {
    lock_attach(&pane.attach).list.retain(|a| a.id != attach_id);
}

/// Client frames: input bytes go to the PTY untouched; nothing is
/// interpreted, so an Escape byte is only ever one the client sent.
fn attach_input(pane: &Pane, conn: &mut Conn, attach_id: u64, writable: bool) {
    let mut frames = FrameReader::default();
    frames.push(&std::mem::take(&mut conn.buf));
    let mut tmp = [0u8; 16 * 1024];
    let mut gate = EnabledGate::new();
    loop {
        // Every pass, whatever arrived (input, resize, half a frame, or
        // nothing): a disable or a dropped writer ends the attach here,
        // so a client that keeps sending cannot keep it open.
        if !gate.still() || !attach_listed(pane, attach_id) {
            return;
        }
        while let Some((kind, payload)) = frames.next_frame() {
            match kind {
                attach::FRAME_INPUT => {
                    // Disabled: no more input reaches the pane.
                    if !gate.still() {
                        return;
                    }
                    if writable && write_pane(pane, &payload).is_err() {
                        return;
                    }
                    if writable && payload.contains(&b'\r') {
                        typed_enter(pane);
                    }
                }
                attach::FRAME_RESIZE => {
                    let Some((cols, rows)) = attach::parse_resize(&payload) else {
                        return;
                    };
                    if cols == 0 || rows == 0 || cols as usize > vt::MAX_DIM || rows as usize > vt::MAX_DIM {
                        continue;
                    }
                    let mut vt = lock_vt(&pane.vt);
                    let allowed = {
                        let attach = lock_attach(&pane.attach);
                        if !attach.list.iter().any(|a| a.id == attach_id) {
                            return;
                        }
                        writable || !attach.has_writer()
                    };
                    if allowed {
                        resize_locked(pane, &mut vt, cols, rows);
                    }
                }
                attach::FRAME_SCROLL => {
                    if payload.len() != 2 { return; }
                    let delta = i16::from_be_bytes([payload[0], payload[1]]);
                    let vt = lock_vt(&pane.vt);
                    let mut attaches = lock_attach(&pane.attach);
                    let Some(target) = attaches.list.iter_mut().find(|a| a.id == attach_id) else { return; };
                    target.scroll_back = if delta > 0 {
                        target.scroll_back.saturating_add(delta as usize).min(SNAPSHOT_HISTORY)
                    } else {
                        target.scroll_back.saturating_sub((-delta) as usize)
                    };
                    let frame = if target.scroll_back == 0 { vt.snapshot_ansi(0) } else { vt.scroll_view_ansi(target.scroll_back) };
                    let pending = target.pending.fetch_add(frame.len(), Ordering::SeqCst) + frame.len();
                    if pending > ATTACH_QUEUE_CAP || target.tx.send(frame).is_err() {
                        target.dropped.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                _ => return,
            }
        }
        match conn.stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => frames.push(&tmp[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {}
            Err(_) => return,
        }
    }
}

/// Enter typed in an attach is a turn too, so the person's own prompt
/// ends in one `done` like a bot's: an answer while a question waits,
/// else a new turn when none is open.
fn typed_enter(pane: &Pane) {
    let mut meta = lock_meta(&pane.meta);
    if pane_agent(&meta).is_none() {
        return;
    }
    let open = meta.turn.id > 0 && meta.turn.done.is_none();
    match bot_state(&meta) {
        "waiting" => {
            start_turn(&mut meta, "answer");
        }
        "idle" if !open => {
            start_turn(&mut meta, "input");
        }
        _ => {}
    }
}

fn attach_listed(pane: &Pane, attach_id: u64) -> bool {
    lock_attach(&pane.attach).list.iter().any(|a| a.id == attach_id)
}

fn attach_writer(
    mut out: UnixStream,
    rx: mpsc::Receiver<Vec<u8>>,
    pending: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
) {
    let mut checked = Instant::now();
    loop {
        if dropped.load(Ordering::SeqCst) {
            break;
        }
        if checked.elapsed() >= ATTACH_ENABLED_CHECK {
            checked = Instant::now();
            if !crate::config::is_enabled() {
                break;
            }
        }
        match rx.recv_timeout(ATTACH_ENABLED_CHECK) {
            Ok(chunk) => {
                if out.write_all(&chunk).is_err() {
                    break;
                }
                pending.fetch_sub(chunk.len(), Ordering::SeqCst);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Ends the client's stream and the input loop's read.
    let _ = out.shutdown(std::net::Shutdown::Both);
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
    let mut body = status_fields(&pane.name(), &meta);
    body["pid"] = json!(pane.pid);
    body["cwd"] = json!(shown_cwd(&meta));
    body["cmd"] = json!(meta.argv.first().cloned().unwrap_or_default());
    body["id"] = json!(pane.id);
    body["exit_code"] = json!(meta.exit_code);
    body["resumed"] = json!(meta.run_argv != meta.argv);
    body["launch"] = launch_json(&meta);
    body["background"] = json!(meta.background && meta.lifecycle != Lifecycle::Exited);
    add_relaunch_fields(&mut body, &meta.argv, &meta.status.session_id);
    drop(meta);
    add_telemetry(&mut body, pane);
    body
}

/// `agent` (claude, codex, grok, or null) and `resumable`: whether
/// `resume` would reopen the agent's conversation instead of starting clean.
fn add_relaunch_fields(body: &mut Value, argv: &[String], session_id: &str) {
    body["agent"] = json!(relaunch::agent_of(argv).map(|a| a.as_str()));
    body["resumable"] = json!(relaunch::resume_argv(argv, session_id).is_some());
    body["restartable"] = json!(!argv.is_empty());
    // The harness (`harnesses.json`) this argv came from, or null.
    body["harness"] = json!(crate::harness::hints_for(argv).map(|(name, _)| name));
}

fn get_pane(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = match lookup(server, params) {
        Ok(pane) => pane,
        Err(err) if err.code == code::NOT_FOUND => return remembered_get(server, params),
        Err(err) => return Err(err),
    };
    let meta = lock_meta(&pane.meta);
    let vt = lock_vt(&pane.vt);
    let (row, col) = vt.cursor();
    let mut body = json!({
        "name": pane.name(),
        "id": pane.id,
        "pid": pane.pid,
        "started_unix_ms": meta.started_ms,
        "cwd": shown_cwd(&meta),
        "launch_cwd": meta.cwd,
        "argv": meta.argv,
        "run_argv": meta.run_argv,
        "cols": vt.cols(),
        "rows": vt.rows(),
        "cursor_row": row,
        "cursor_col": col,
        "cursor_visible": vt.cursor_visible(),
        "title": vt.title(),
        "lifecycle": meta.lifecycle.as_str(),
        "session_ended": meta.status.session_ended,
        "activity": meta.status.activity.as_str(),
        "source": meta.status.source.as_str(),
        "confidence": meta.status.source.confidence(),
        "evidence": meta.status.source.as_str(),
        "completion_id": meta.status.completion_id,
        "acked_id": meta.status.acked_id,
        "turn": turn_json(&meta.turn),
        "claim": claim_json(&meta),
        "session_id": meta.status.session_id,
        "last_change_unix_ms": meta.last_change_ms,
        "exit_code": meta.exit_code,
        "agent": relaunch::agent_of(&meta.argv).map(|a| a.as_str()),
        "resumable": relaunch::resume_argv(&meta.argv, &meta.status.session_id).is_some(),
        "restartable": !meta.argv.is_empty(),
        "harness": crate::harness::hints_for(&meta.argv).map(|(name, _)| name),
        "screen_kept": true,
        "background": meta.background && meta.lifecycle != Lifecycle::Exited,
        "launch": launch_json(&meta),
    });
    drop(meta);
    drop(vt);
    add_telemetry(&mut body, &pane);
    Ok(body)
}

fn read_pane(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let history = params.get("history").and_then(|v| v.as_bool()).unwrap_or(false);
    let screen = params.get("screen").and_then(|v| v.as_bool()).unwrap_or(false);
    let lines_n = match params.get("lines") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or_else(|| {
            BirdError::new(code::INVALID_REQUEST, "lines must be a number")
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
    let (lines, truncated) = fit_lines(lines, READ_BUDGET);
    let (row, col) = vt.cursor();
    Ok(json!({
        "cols": vt.cols(),
        "rows": vt.rows(),
        "cursor_row": row,
        "cursor_col": col,
        "cursor_visible": vt.cursor_visible(),
        "title": vt.title(),
        "lines": lines,
        "truncated": truncated,
    }))
}

/// Drop the oldest lines until the JSON-encoded list fits in `budget` bytes.
fn fit_lines(lines: Vec<String>, budget: usize) -> (Vec<String>, bool) {
    let sizes: Vec<usize> = lines
        .iter()
        .map(|line| serde_json::to_string(line).map(|t| t.len()).unwrap_or(0) + 1)
        .collect();
    let mut total: usize = sizes.iter().sum::<usize>() + 2;
    let mut skip = 0;
    while total > budget && skip < lines.len() {
        total -= sizes[skip];
        skip += 1;
    }
    if skip == 0 {
        return (lines, false);
    }
    (lines.into_iter().skip(skip).collect(), true)
}

fn send_text(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let text = required_str(params, "text")?;
    check_claim(&pane, params)?;
    if guards().0 && has_lone_esc(text.as_bytes()) {
        return Err(esc_blocked());
    }
    check_mid_turn(&pane)?;
    let bytes = write_pane(&pane, text.as_bytes())?;
    if text.contains('\r') {
        typed_enter(&pane);
    }
    server.log.event(
        "pane_send",
        &[
            ("name", &pane.name()),
            ("bytes", &bytes.to_string()),
        ],
    );
    Ok(json!({"bytes": bytes}))
}

fn prompt(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let text = required_str(params, "text")?;
    check_claim(&pane, params)?;
    if params.get("if_ready").and_then(|v| v.as_bool()).unwrap_or(false) {
        ready_for_prompt(&pane)?;
    }
    let turn;
    {
        let line = lock_vt(&pane.vt).cursor_line();
        let mut meta = lock_meta(&pane.meta);
        meta.last_prompt = Some((text.chars().take(200).collect(), line));
        turn = start_turn(&mut meta, "prompt");
        // A safe prompt starts a turn: say so now, so a second prompt or a
        // poll right after this one does not see the old `idle`. The screen
        // sampler settles it again (idle after the screen goes still).
        if params.get("if_ready").and_then(|v| v.as_bool()).unwrap_or(false)
            && meta.status.source != Source::Hook
        {
            meta.status.activity = Activity::Working;
            meta.status.source = Source::Screen;
            meta.screen_changed = Instant::now();
            meta.last_change_ms = unix_ms();
        }
    }
    let paste = lock_vt(&pane.vt).bracketed_paste();
    let body = prompt_body(text, paste);
    let written_at = Instant::now();
    let mut bytes = write_pane(&pane, &body)?;
    if paste {
        thread::sleep(Duration::from_millis(20));
    }
    bytes += write_pane(&pane, b"\r")?;
    server.log.event(
        "pane_prompt",
        &[
            ("name", &pane.name()),
            ("bytes", &bytes.to_string()),
            ("turn", &turn.to_string()),
        ],
    );
    if params.get("wait").and_then(|v| v.as_bool()).unwrap_or(false) {
        let mut out = wait_on(&pane, params, Some("quiet"), Some(written_at))?;
        out["turn"] = json!(turn);
        return Ok(out);
    }
    Ok(json!({"bytes": bytes, "turn": turn}))
}

fn send_keys(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let keys = required_strings(params, "keys")?;
    check_claim(&pane, params)?;
    if guards().0 && keys.iter().any(|k| k == "Esc") {
        return Err(esc_blocked());
    }
    check_mid_turn(&pane)?;
    // Check every name first, so a typo sends nothing.
    let mut seqs = Vec::new();
    for key in &keys {
        seqs.push(key_bytes(key).ok_or_else(|| {
            BirdError::new(
                code::INVALID_REQUEST,
                format!("unknown key {key:?}: use a letter or digit, or one of {}", crate::keys::NAMES.join(" ")),
            )
        })?);
    }
    let mut bytes = 0usize;
    for seq in seqs {
        bytes += write_pane(&pane, seq)?;
        if seq.contains(&b'\r') {
            typed_enter(&pane);
        }
    }
    server.log.event(
        "pane_keys",
        &[
            ("name", &pane.name()),
            ("count", &keys.len().to_string()),
            ("bytes", &bytes.to_string()),
        ],
    );
    Ok(json!({"bytes": bytes}))
}

fn wait_pane(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    wait_on(&pane, params, Some("exited"), None)
}

/// `after`, when set, is the moment input was written: `quiet` then needs
/// output newer than that write, followed by the settle period.
fn wait_on(
    pane: &Pane,
    params: &Value,
    default_until: Option<&str>,
    after: Option<Instant>,
) -> Result<Value, BirdError> {
    let until = params
        .get("until")
        .and_then(|v| v.as_str())
        .or(default_until)
        .unwrap_or("exited");
    if !matches!(
        until,
        "exited" | "quiet" | "running" | "working" | "idle" | "blocked" | "done"
    ) {
        return Err(BirdError::new(
            code::INVALID_REQUEST,
            "state is not available",
        ));
    }
    let timeout_ms = match params.get("timeout_ms") {
        None | Some(Value::Null) => 30_000u64,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| BirdError::new(code::INVALID_REQUEST, "timeout must be a number"))?,
    };
    if timeout_ms > MAX_WAIT_MS {
        return Err(BirdError::new(
            code::INVALID_REQUEST,
            "timeout is too large",
        ));
    }
    let start = Instant::now();
    let budget = Duration::from_millis(timeout_ms);
    loop {
        let meta = lock_meta(&pane.meta);
        let exited = meta.lifecycle == Lifecycle::Exited;
        let running = matches!(meta.lifecycle, Lifecycle::Running | Lifecycle::Starting);
        let fresh = after.is_none_or(|written| meta.last_output > written);
        let quiet = exited || (fresh && meta.last_output.elapsed() >= QUIET_SETTLE);
        let activity = meta.status.activity;
        drop(meta);
        let matched = match until {
            "exited" => exited,
            "quiet" => quiet,
            "running" => running,
            "working" => activity == Activity::Working,
            // A finished turn is idle too; `done` only adds "not yet seen".
            "idle" => matches!(activity, Activity::Idle | Activity::Done),
            "blocked" => activity == Activity::Blocked,
            "done" => activity == Activity::Done,
            _ => false,
        };
        if matched {
            return Ok(state_value(pane));
        }
        if start.elapsed() >= budget {
            return Err(BirdError::new(code::TIMEOUT, "timed out"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn state_value(pane: &Pane) -> Value {
    let meta = lock_meta(&pane.meta);
    status_fields(&pane.name(), &meta)
}

fn stop_method(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let code = stop_pane(server, &pane)?;
    Ok(json!({
        "name": pane.name(),
        "pid": pane.pid,
        "lifecycle": "exited",
        "exit_code": code,
    }))
}

fn stop_pane(server: &Arc<Server>, pane: &Pane) -> Result<Option<i32>, BirdError> {
    let signalled = !is_exited(pane);
    // The conversation it has open now, so a later resume reopens that one.
    refresh_session(server, pane, true);
    let result = stop_process(pane);
    if signalled {
        server.log.event(
            "pane_stop",
            &[("name", &pane.name()), ("pid", &pane.pid.to_string())],
        );
    }
    remember_pane(server, pane);
    result
}

/// Stop the pane's process group. A pane that has already exited (and was
/// reaped) is never signalled, and neither is a pid whose start time no
/// longer matches the process this pane started.
fn stop_process(pane: &Pane) -> Result<Option<i32>, BirdError> {
    if is_exited(pane) || lock_proc(&pane.proc).reaped {
        return Ok(mark_exited(pane));
    }
    let reaped = pty::stop_ladder(|sig| signal_live(pane, sig), || try_reap(pane));
    if reaped {
        return Ok(mark_exited(pane));
    }
    if !process_matches(pane) {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "pane process identity changed; not signalled",
        ));
    }
    Err(BirdError::new(code::UNAVAILABLE, "pane did not exit"))
}

/// Send `sig` to the pane's group only while the process is unreaped and
/// still matches its recorded start time. The check and the signal happen
/// under the reap lock, so the reader thread cannot reap in between.
fn signal_live(pane: &Pane, sig: i32) -> bool {
    let proc = lock_proc(&pane.proc);
    if proc.reaped || !process_matches(pane) {
        return false;
    }
    pty::signal_group(pane.pid, sig).is_ok()
}

/// One non-blocking reap attempt. Returns true once the child is reaped.
fn try_reap(pane: &Pane) -> bool {
    let mut proc = lock_proc(&pane.proc);
    if proc.reaped {
        return true;
    }
    let mut status = 0;
    let rc = unsafe { libc::waitpid(pane.pid, &mut status, libc::WNOHANG) };
    if rc == pane.pid {
        proc.reaped = true;
        proc.code = Some(exit_status(status));
    } else if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
        proc.reaped = true;
    }
    proc.reaped
}

/// Record exit after a confirmed reap. Returns the exit code.
fn mark_exited(pane: &Pane) -> Option<i32> {
    let code = {
        let proc = lock_proc(&pane.proc);
        if !proc.reaped {
            return lock_meta(&pane.meta).exit_code;
        }
        proc.code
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

fn write_pane(pane: &Pane, bytes: &[u8]) -> Result<usize, BirdError> {
    {
        let writer = lock_fd(&pane.writer);
        pty::write_master(writer.as_raw_fd(), bytes).map_err(|_| {
            BirdError::new(code::UNAVAILABLE, "pane is not accepting input")
        })?;
    }
    lock_meta(&pane.meta).last_input = Some(Instant::now());
    Ok(bytes.len())
}

fn lookup(server: &Arc<Server>, params: &Value) -> Result<Arc<Pane>, BirdError> {
    let name = resolve(server, params)?;
    let map = lock_map(&server.panes);
    map.get(&name)
        .cloned()
        .ok_or_else(|| BirdError::new(code::NOT_FOUND, "no such pane"))
}

/// The pane name for `params.id` or `params.name`. `name` may also hold a
/// pane id: a name wins over an id when both match.
fn resolve(server: &Arc<Server>, params: &Value) -> Result<String, BirdError> {
    let key = match params.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        Some(id) => id,
        None => required_str(params, "name")?,
    };
    if !name::validate(key) {
        return Err(BirdError::new(code::INVALID_NAME, "invalid pane name"));
    }
    let map = lock_map(&server.panes);
    let memory = lock_memory(&server.memory);
    if map.contains_key(key) || memory.contains_key(key) {
        return Ok(key.to_string());
    }
    if let Some(pane) = map.values().find(|pane| pane.id == key) {
        return Ok(pane.name());
    }
    if let Some(rec) = memory.values().find(|rec| rec.id == key && !map.contains_key(&rec.name)) {
        return Ok(rec.name.clone());
    }
    Err(BirdError::new(code::NOT_FOUND, "no such pane"))
}

/// A new stable pane id: 12 hex characters (also a valid pane name).
fn new_pane_id() -> String {
    random_hex(6)
}

fn name_taken(server: &Arc<Server>, name: &str) -> bool {
    let map = lock_map(&server.panes);
    map.get(name).is_some_and(|pane| !is_exited(pane))
}

fn is_exited(pane: &Pane) -> bool {
    lock_meta(&pane.meta).lifecycle == Lifecycle::Exited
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

fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, BirdError> {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BirdError::new(code::INVALID_REQUEST, "invalid request"))
}

fn required_strings(params: &Value, key: &str) -> Result<Vec<String>, BirdError> {
    let Some(value) = params.get(key) else {
        return Err(BirdError::new(code::INVALID_REQUEST, "invalid request"));
    };
    let Some(items) = value.as_array() else {
        return Err(BirdError::new(code::INVALID_REQUEST, "invalid request"));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| BirdError::new(code::INVALID_REQUEST, "invalid request"))
        })
        .collect()
}

fn parent_env() -> Vec<(String, String)> {
    std::env::vars().collect()
}

/// `env` on `pane.spawn`, `pane.restart`, and `pane.resume`: an object of
/// strings from the client. Missing or null means "use the daemon's
/// environment". Values are never copied into an error message.
fn client_env_param(params: &Value) -> Result<Option<Vec<(String, String)>>, BirdError> {
    match params.get("env") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => {
            let mut pairs = Vec::with_capacity(map.len());
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return Err(BirdError::new(
                        code::INVALID_REQUEST,
                        "env values must be strings",
                    ));
                };
                pairs.push((key.clone(), text.to_string()));
            }
            Ok(Some(pairs))
        }
        Some(_) => Err(BirdError::new(code::INVALID_REQUEST, "env must be an object")),
    }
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

fn shown_cwd(meta: &Meta) -> String {
    if meta.status.cwd.is_empty() {
        meta.cwd.clone()
    } else {
        meta.status.cwd.clone()
    }
}

fn status_fields(name: &str, meta: &Meta) -> Value {
    json!({
        "name": name,
        "lifecycle": meta.lifecycle.as_str(),
        "session_ended": meta.status.session_ended,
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
    let mut body = json!({
        "name": rec.name,
        "id": rec.id,
        "pid": 0,
        "lifecycle": "exited",
        "session_ended": rec.status.session_ended,
        "activity": rec.status.activity.as_str(),
        "source": rec.status.source.as_str(),
        "confidence": rec.status.source.confidence(),
        "evidence": rec.status.source.as_str(),
        "completion_id": rec.status.completion_id,
        "acked_id": rec.status.acked_id,
        "session_id": rec.status.session_id,
        "cwd": if rec.status.cwd.is_empty() { &rec.launch_cwd } else { &rec.status.cwd },
        "cmd": rec.argv.first().cloned().unwrap_or_default(),
        "argv": rec.argv,
        "exit_code": Value::Null,
        "screen_kept": false,
        "background": false,
    });
    add_relaunch_fields(&mut body, &rec.argv, &rec.status.session_id);
    body
}

fn remembered_get(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let name = resolve(server, params)?;
    let memory = lock_memory(&server.memory);
    let rec = memory
        .get(&name)
        .ok_or_else(|| BirdError::new(code::NOT_FOUND, "no such pane"))?;
    Ok(remembered_summary(rec))
}

/// Marks remembered for `name` carry over only to the same process: the
/// pid and its start time must both match. A fresh process with a reused
/// name starts clean (not `done`, no inherited session id).
fn restore_status(rec: Option<&Record>, pid: i32, start_sec: u64) -> Status {
    let Some(rec) = rec else {
        return Status::new();
    };
    if start_sec == 0 || pid <= 0 || rec.last_pid != pid as u32 || rec.start_sec != start_sec {
        return Status::new();
    }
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
    if meta.lifecycle == Lifecycle::Starting {
        meta.lifecycle = Lifecycle::Running;
    }
    meta.last_output = Instant::now();
    meta.last_change_ms = unix_ms();
    if after != before && !after.is_empty() {
        if meta.title_flip_at.elapsed() > Duration::from_secs(2) {
            meta.title_flips = 0;
        }
        meta.title_flips = meta.title_flips.saturating_add(1);
        meta.title_flip_at = Instant::now();
        meta.title_seen = after.to_string();
    }
}

/// How often a live agent's own records are read for its session id.
const SESSION_EVERY: Duration = Duration::from_secs(5);

/// Read the session id a live agent pane has open from the agent's own
/// records (see `sessions`), so `resume` reopens that conversation even when
/// no hook reported it. `force` skips the SESSION_EVERY wait. A changed id
/// is kept in the pane's memory record. Returns true when it changed.
fn refresh_session(server: &Arc<Server>, pane: &Pane, force: bool) -> bool {
    let now = Instant::now();
    let agent = {
        let mut meta = lock_meta(&pane.meta);
        if is_exited_meta(&meta) {
            return false;
        }
        let due = force
            || meta
                .session_checked
                .is_none_or(|at| now.saturating_duration_since(at) >= SESSION_EVERY);
        if !due {
            return false;
        }
        meta.session_checked = Some(now);
        match relaunch::agent_of(&meta.run_argv).or_else(|| relaunch::agent_of(&meta.argv)) {
            Some(agent) => agent,
            None => return false,
        }
    };
    if !process_matches(pane) {
        return false;
    }
    let Some(id) = sessions::discover(agent, &sessions::process_tree(pane.pid)) else {
        return false;
    };
    let changed = {
        let mut meta = lock_meta(&pane.meta);
        let changed = meta.status.session_id != id;
        meta.status.session_id = id;
        changed
    };
    if changed {
        remember_pane(server, pane);
    }
    changed
}

/// Activity from the screen, for every live pane without hook evidence.
/// Called from the accept loop every SAMPLE_EVERY.
fn sample_screens(server: &Arc<Server>) {
    let panes: Vec<Arc<Pane>> = lock_map(&server.panes).values().cloned().collect();
    for pane in panes {
        if is_exited(&pane) {
            continue;
        }
        refresh_session(server, &pane, false);
        let lines = lock_vt(&pane.vt).screen_lines();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&lines, &mut hasher);
        let hash = std::hash::Hasher::finish(&hasher);
        let resized = *pane.resized.lock().unwrap_or_else(|e| e.into_inner());
        let mut meta = lock_meta(&pane.meta);
        meta.resized = resized;
        if let Some(next) = judge_screen(&mut meta, &lines, hash, Instant::now()) {
            if activity::note_screen(&mut meta.status, next) {
                meta.last_change_ms = unix_ms();
            }
        }
    }
}

/// Whether the screen is still the redraw for the last resize: from the
/// resize until the screen has been still for `REDRAW_SETTLE` (at most
/// `REDRAW_MAX`). Once settled, it stays settled until the next resize.
fn redrawing(meta: &mut Meta, now: Instant) -> bool {
    let Some(at) = meta.resized else { return false };
    if meta.redraw_settled == Some(at) {
        return false;
    }
    let since = now.saturating_duration_since(at);
    let quiet = now.saturating_duration_since(meta.screen_changed) >= REDRAW_SETTLE;
    if since >= REDRAW_MAX || (since >= REDRAW_SETTLE && quiet) {
        meta.redraw_settled = Some(at);
        return false;
    }
    true
}

/// What a pane is doing, from its screen. Markers win (an approval prompt is
/// waiting, an "esc to interrupt" line is working). Otherwise a screen the
/// agent keeps changing, or a terminal title that keeps flipping (a spinner),
/// is working, and one that stays still is idle. Changes right after input
/// are typing echo, and changes right after a resize are the redraw for the
/// new size (an app opening, a window resized): neither counts. `None` keeps
/// the current state.
fn judge_screen(meta: &mut Meta, lines: &[String], hash: u64, now: Instant) -> Option<Activity> {
    meta.busy_sign = false;
    let typed = meta.last_input.is_some_and(|at| now.saturating_duration_since(at) < ECHO_FOR);
    let changed = hash != meta.screen_hash;
    if changed {
        meta.screen_hash = hash;
        meta.screen_changed = now;
    }
    let redrawing = redrawing(meta, now);
    if changed && !typed && !redrawing {
        meta.agent_moved = Some(now);
    }
    let marked = activity::classify_screen(lines);
    // Typing echo, a redraw, and the first draw are no news from the agent:
    // they only update what is followed here.
    let grace = now.saturating_duration_since(meta.started_at) < SAMPLE_GRACE;
    let quiet = typed || redrawing || grace;
    let output = output_hash(lines);
    if output != meta.output_hash {
        meta.output_hash = output;
        if !quiet && marked.is_none() {
            meta.busy_at = Some(now);
        }
    }
    note_tasks(meta, lines, quiet, now);
    if grace {
        return None;
    }
    if redrawing {
        // Whatever the redraw shows (old spinner lines, a reflowed footer,
        // a title set again) is not work; only a question counts.
        let hinted = crate::harness::hints_for(&meta.argv).is_some_and(|(_, hints)| activity::screen_has_hint(lines, &hints));
        let blocked = hinted || marked == Some(Activity::Blocked);
        return blocked.then_some(Activity::Blocked);
    }
    meta.background = activity::background_screen(lines);
    // A harness's own waiting/permission hints mark a question, like the
    // built-in waiting markers.
    if let Some((_, hints)) = crate::harness::hints_for(&meta.argv) {
        if activity::screen_has_hint(lines, &hints) {
            return Some(Activity::Blocked);
        }
    }
    if let Some(marked) = marked {
        meta.busy_sign = marked == Activity::Working;
        if meta.busy_sign {
            meta.busy_at = Some(now);
        }
        return Some(marked);
    }
    // Active title evidence is the agent's own: a braille spinner frame set
    // recently, or a title that keeps flipping. It beats the background
    // note below (waiting was checked above and still wins).
    let since_title = now.saturating_duration_since(meta.title_flip_at);
    let braille = activity::spinner_title(&meta.title_seen) && since_title < STILL_FOR;
    let spinning = meta.title_flips >= 2 && since_title < Duration::from_secs(2);
    if braille || spinning {
        meta.busy_sign = true;
        meta.busy_at = Some(now);
        return Some(Activity::Working);
    }
    // The agent is free while its background task runs: a footer or note
    // that ticks (elapsed time, task count) is not work. But the note does
    // not skip the grace a turn gets: as a screen must be still for
    // STILL_FOR to be idle, a working agent stays working for STILL_FOR
    // after its last sign of work (its spinner, its title, its output
    // changing). So a short gap (the spinner gone for a moment, a partial
    // redraw, output still coming) does not end a turn.
    if meta.background {
        let busy = meta.busy_at.is_some_and(|at| now.saturating_duration_since(at) < STILL_FOR);
        if busy && meta.status.activity == Activity::Working {
            return None;
        }
        return Some(Activity::Idle);
    }
    // Only changes after the grace: the first draw is not work.
    let moving = meta.agent_moved.is_some_and(|at| {
        at >= meta.started_at + SAMPLE_GRACE && now.saturating_duration_since(at) < MOVING_FOR
    });
    if moving {
        Some(Activity::Working)
    } else if now.saturating_duration_since(meta.screen_changed) >= STILL_FOR {
        Some(Activity::Idle)
    } else {
        None
    }
}

/// A hash of the agent's own output: the lines above its input box (all of
/// them when none shows), without blank lines and without what ticks on its
/// own (a spinner or "esc to interrupt" line, a timing line, a background
/// task's note).
fn output_hash(lines: &[String]) -> u64 {
    let end = agentapi::input_line(lines).unwrap_or(lines.len());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for line in &lines[..end] {
        let ticking = activity::working_line(line) || activity::background_line(line) || agentapi::is_timing(line);
        if !line.trim().is_empty() && !ticking {
            std::hash::Hash::hash(line, &mut hasher);
        }
    }
    std::hash::Hasher::finish(&hasher)
}

/// How many background tasks the agent's footer (the lines below its input
/// box) counts, or None when no input box shows. Unlike a note left in the
/// transcript, the footer is live: Claude's "1 shell" leaves it when the
/// shell ends.
fn footer_tasks(lines: &[String]) -> Option<usize> {
    let input = agentapi::input_line(lines)?;
    Some(lines[input + 1..].iter().map(|line| activity::background_tasks(line)).sum())
}

/// Follow the background tasks the agent's footer counts. Between turns, a
/// count that drops means a task the agent left running has ended, so the
/// agent may wake up on its own (`woke_itself`). The count back where it
/// was before that drop says no task ended (the footer was hidden for a
/// moment): it cancels the end on any sample. A quiet sample (typing echo,
/// a redraw, the first draw) never arms an end, it only follows the count.
/// A task's end is forgotten after SELF_WAKE_FOR.
fn note_tasks(meta: &mut Meta, lines: &[String], quiet: bool, now: Instant) {
    if meta.task_ended.is_some_and(|(at, _)| now.saturating_duration_since(at) >= SELF_WAKE_FOR) {
        meta.task_ended = None;
    }
    let Some(count) = footer_tasks(lines) else {
        return;
    };
    if meta.task_ended.is_some_and(|(_, before)| count >= before) {
        meta.task_ended = None;
    }
    let between = meta.turn.id == 0 || meta.turn.done.is_some();
    if count < meta.tasks && between && !quiet {
        let before = meta.task_ended.map_or(meta.tasks, |(_, before)| before.max(meta.tasks));
        meta.task_ended = Some((now, before));
    }
    meta.tasks = count;
}

/// `pane.remove`: drop an exited pane (or a remembered name) from the list.
/// A live pane is refused unless `stop` is true, which stops it first.
fn remove_pane(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let name = resolve(server, params)?;
    let name = name.as_str();
    let stop = params.get("stop").and_then(|v| v.as_bool()).unwrap_or(false);
    let live = lock_map(&server.panes).get(name).cloned();
    let mut stopped = false;
    if let Some(pane) = &live {
        if !is_exited(pane) {
            if !stop {
                return Err(BirdError::new(
                    code::PANE_RUNNING,
                    "pane is still running; stop it first",
                ));
            }
            lock_meta(&pane.meta).quiet_exit = true;
            stop_pane(server, pane)?;
            stopped = true;
        }
    }
    let (found, snapshot) = {
        let mut map = lock_map(&server.panes);
        let mut memory = lock_memory(&server.memory);
        // The same pane only: a new pane may have taken the name meanwhile.
        let mut found = false;
        let mut id = None;
        if let Some(pane) = &live {
            if map.get(name).is_some_and(|p| Arc::ptr_eq(p, pane)) {
                map.remove(name);
                lock_attach(&pane.attach).list.clear();
                found = true;
                id = Some(pane.id.clone());
            }
        }
        if !map.contains_key(name) {
            if let Some(rec) = memory.remove(name) {
                found = true;
                id = id.or(Some(rec.id));
            }
        }
        (found, (memory.clone(), id))
    };
    let (snapshot, removed_id) = snapshot;
    if !found {
        return Err(BirdError::new(code::NOT_FOUND, "no such pane"));
    }
    if let Some(dir) = &server.data_dir {
        let _ = persist::store(dir, &snapshot);
    }
    server.log.event("pane_remove", &[("name", name)]);
    // Removed for good: its inbox entries go too (a stop or exit keeps them).
    let mut forgotten = 0;
    if let Ok(dir) = crate::inbox::dir() {
        match crate::inbox::forget_pane(&dir, removed_id.as_deref().unwrap_or(""), name) {
            Ok(n) => forgotten = n,
            Err(_) => server.log.event("inbox_forget_failed", &[("name", name)]),
        }
    }
    if forgotten > 0 {
        server.log.event("inbox_forget", &[("name", name), ("entries", &forgotten.to_string())]);
    }
    Ok(json!({"name": name, "removed": true, "stopped": stopped, "inbox_deleted": forgotten}))
}

/// `pane.restart` (`resume` false) and `pane.resume` (`resume` true): start
/// the named pane again with its launch argv and cwd, keeping its name and
/// id. Resume uses the agent's stored session id and falls back to a clean
/// restart when there is none. A live pane is refused unless `stop` is true.
fn restart_method(server: &Arc<Server>, params: &Value, resume: bool) -> Result<Value, BirdError> {
    let name = resolve(server, params)?;
    let stop = params.get("stop").and_then(|v| v.as_bool()).unwrap_or(false);
    let model = params.get("model").and_then(Value::as_str).filter(|m| !m.is_empty());
    if let Some(m) = model {
        if m.len() > 100 || !m.chars().all(|c| c.is_ascii_alphanumeric() || "._:/-[]".contains(c)) {
            return Err(BirdError::new(code::INVALID_REQUEST, "--model takes one model name, such as opus or gpt-5.5"));
        }
    }
    let client_env = client_env_param(params)?;
    let (pane, resumed) = relaunch_pane(server, &name, resume, stop, model, client_env)?;
    if !resume {
        lock_meta(&pane.meta).launch = ("restarted", String::new());
    }
    server.log.event(
        if resume { "pane_resume" } else { "pane_restart" },
        &[("name", &name), ("resumed", if resumed { "true" } else { "false" })],
    );
    Ok(launch_reply(&pane, resumed))
}

fn relaunch_pane(
    server: &Arc<Server>,
    name: &str,
    resume: bool,
    stop: bool,
    model: Option<&str>,
    client_env: Option<Vec<(String, String)>>,
) -> Result<(Arc<Pane>, bool), BirdError> {
    let live = lock_map(&server.panes).get(name).cloned();
    if let Some(pane) = &live {
        refresh_session(server, pane, true);
    }
    let (argv, cwd, session) = match &live {
        Some(pane) => {
            let meta = lock_meta(&pane.meta);
            (meta.argv.clone(), meta.cwd.clone(), meta.status.session_id.clone())
        }
        None => {
            let memory = lock_memory(&server.memory);
            let rec = memory
                .get(name)
                .ok_or_else(|| BirdError::new(code::NOT_FOUND, "no such pane"))?;
            let cwd = if rec.launch_cwd.is_empty() {
                rec.status.cwd.clone()
            } else {
                rec.launch_cwd.clone()
            };
            (rec.argv.clone(), cwd, rec.status.session_id.clone())
        }
    };
    if argv.is_empty() {
        return Err(BirdError::new(
            code::INVALID_REQUEST,
            "no launch command is stored for this pane; start it with bird run",
        ));
    }
    let cwd = if cwd.is_empty() { "/".to_string() } else { cwd };
    if let Some(pane) = &live {
        if !is_exited(pane) {
            if !stop {
                return Err(BirdError::new(
                    code::PANE_RUNNING,
                    "pane is still running; stop it first",
                ));
            }
            lock_meta(&pane.meta).quiet_exit = true;
            stop_pane(server, pane)?;
        }
    }
    // A new model for this launch (and the ones after it).
    let argv = match model {
        Some(m) => agentapi::with_model(&argv, m),
        None => argv,
    };
    let session = if resume { Some(session.as_str()) } else { None };
    launch(server, name, &argv, &cwd, session, client_env)
}

/// Start the panes `bird daemon restart` marked, resuming where possible.
fn relaunch_marked(server: &Arc<Server>) {
    let (marked, snapshot) = {
        let mut memory = lock_memory(&server.memory);
        let marked: Vec<String> = memory
            .values()
            .filter(|rec| rec.relaunch)
            .map(|rec| rec.name.clone())
            .collect();
        if marked.is_empty() {
            return;
        }
        for name in &marked {
            if let Some(rec) = memory.get_mut(name) {
                rec.relaunch = false;
            }
        }
        (marked, memory.clone())
    };
    if let Some(dir) = &server.data_dir {
        let _ = persist::store(dir, &snapshot);
    }
    for name in marked {
        match relaunch_pane(server, &name, true, false, None, None) {
            Ok((_, resumed)) => server.log.event(
                "pane_relaunch",
                &[("name", &name), ("resumed", if resumed { "true" } else { "false" })],
            ),
            Err(err) => server
                .log
                .event("pane_relaunch_failed", &[("name", &name), ("code", err.code)]),
        }
    }
}

fn remember_pane(server: &Arc<Server>, pane: &Pane) {
    let (status, start_sec, argv, cwd) = {
        let meta = lock_meta(&pane.meta);
        (meta.status.clone(), meta.start_sec, meta.argv.clone(), meta.cwd.clone())
    };
    // Read the name while holding the map and memory locks: a concurrent
    // rename holds the same locks, so the record cannot land under a stale
    // name. A pane that was removed or replaced (restart, resume) under its
    // name no longer owns the record and leaves it alone.
    let map = lock_map(&server.panes);
    let name = pane.name();
    if !map.get(&name).is_some_and(|p| std::ptr::eq(Arc::as_ptr(p), pane)) {
        return;
    }
    let mut memory = lock_memory(&server.memory);
    let rec = Record {
        last_pid: pane.pid.max(0) as u32,
        start_sec,
        id: pane.id.clone(),
        argv,
        launch_cwd: cwd,
        relaunch: false,
        ..Record::new(&name, status)
    };
    memory.insert(name, rec);
    let snapshot = memory.clone();
    drop(memory);
    drop(map);
    if let Some(dir) = &server.data_dir {
        let _ = persist::store(dir, &snapshot);
    }
}

/// `pane.rename {"self": true, "new_name", "pane_id"?}`: rename the pane the
/// caller runs in, found from the connecting process's ancestors (as for
/// `notify.send`). Refused with `not_in_pane` outside a pane, or when
/// `pane_id` (the caller's `BIRD_PANE`) names another pane.
fn rename_self(server: &Arc<Server>, params: &Value, peer: Option<i32>) -> Result<Value, BirdError> {
    let new = required_str(params, "new_name")?;
    let ancestors = peer.map(ancestry::ancestors).unwrap_or_default();
    let pane = find_live(server, &ancestors, "")
        .ok_or_else(|| BirdError::new(code::NOT_IN_PANE, "not running inside a Bird pane"))?;
    if let Some(want) = params.get("pane_id").and_then(Value::as_str).filter(|v| !v.is_empty()) {
        if want != pane.id {
            return Err(BirdError::new(code::NOT_IN_PANE, "BIRD_PANE names another pane"));
        }
    }
    let old = pane.name();
    if old == new {
        let meta = lock_meta(&pane.meta);
        let mut body = status_fields(&old, &meta);
        body["old_name"] = json!(old);
        return Ok(body);
    }
    let mut p = json!({"name": old, "new_name": new});
    p["self"] = json!(true);
    rename_pane(server, &p)
}

fn rename_pane(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let old = required_str(params, "name")?;
    let new = required_str(params, "new_name")?;
    if !name::validate(old) || !name::validate(new) {
        return Err(BirdError::new(code::INVALID_NAME, "invalid pane name"));
    }
    if old == new {
        return Err(BirdError::new(code::NAME_TAKEN, "pane name is taken"));
    }
    let (live, snapshot) = {
        let mut map = lock_map(&server.panes);
        let mut memory = lock_memory(&server.memory);
        if map.contains_key(new) || memory.contains_key(new) {
            return Err(BirdError::new(code::NAME_TAKEN, "pane name is taken"));
        }
        if !map.contains_key(old) && !memory.contains_key(old) {
            return Err(BirdError::new(code::NOT_FOUND, "no such pane"));
        }
        let live = map.remove(old);
        if let Some(pane) = &live {
            pane.set_name(new);
            map.insert(new.to_string(), Arc::clone(pane));
        }
        if let Some(mut rec) = memory.remove(old) {
            rec.name = new.to_string();
            memory.insert(new.to_string(), rec);
        }
        (live, memory.clone())
    };
    if let Some(pane) = &live {
        remember_pane(server, pane);
    } else if let Some(dir) = &server.data_dir {
        let _ = persist::store(dir, &snapshot);
    }
    server
        .log
        .event("pane_rename", &[("name", new), ("old_name", old)]);
    match &live {
        Some(pane) => {
            let meta = lock_meta(&pane.meta);
            let mut body = status_fields(&pane.name(), &meta);
            body["old_name"] = json!(old);
            Ok(body)
        }
        None => {
            let memory = lock_memory(&server.memory);
            let rec = memory
                .get(new)
                .ok_or_else(|| BirdError::new(code::NOT_FOUND, "no such pane"))?;
            let mut body = remembered_summary(rec);
            body["old_name"] = json!(old);
            Ok(body)
        }
    }
}

fn seen_pane(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let name = required_str(params, "name")?;
    if !name::validate(name) {
        return Err(BirdError::new(code::INVALID_NAME, "invalid pane name"));
    }
    let id = params.get("completion_id").and_then(|v| v.as_u64());
    // Bind first: the map guard must not live through the block, since
    // remember_pane takes the map lock too.
    let live = lock_map(&server.panes).get(name).cloned();
    if let Some(pane) = live {
        let view = {
            let mut meta = lock_meta(&pane.meta);
            let id = id.unwrap_or(meta.status.completion_id);
            activity::acknowledge(&mut meta.status, id);
            meta.last_change_ms = unix_ms();
            status_fields(&pane.name(), &meta)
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
        return Err(BirdError::new(code::NOT_FOUND, "no such pane"));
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
        names.push(pane.name());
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

// Bot API: compact, poll-friendly views (see AGENTS.md "For bots"). ----------

/// The one-word state a bot acts on (`agentapi::state_word`).
fn bot_state(meta: &Meta) -> &'static str {
    agentapi::state_word(meta.lifecycle.as_str(), meta.status.activity.as_str())
}

fn pane_agent(meta: &Meta) -> Option<&'static str> {
    relaunch::agent_of(&meta.run_argv)
        .or_else(|| relaunch::agent_of(&meta.argv))
        .map(|a| a.as_str())
}

/// Agent panes (claude, codex, grok) take a prompt only between turns: not
/// while working, and not while a question waits for an answer. Other
/// programs are not gated.
fn ready_for_prompt(pane: &Pane) -> Result<(), BirdError> {
    let meta = lock_meta(&pane.meta);
    if meta.lifecycle == Lifecycle::Exited {
        return Err(BirdError::new(code::UNAVAILABLE, "the agent has exited"));
    }
    if pane_agent(&meta).is_none() {
        return Ok(());
    }
    match meta.status.activity {
        Activity::Idle | Activity::Done => Ok(()),
        Activity::Blocked => Err(BirdError::new(
            code::WAITING,
            "the agent is waiting for an answer: bird state shows the question, bird answer replies",
        )),
        Activity::Working => Err(BirdError::new(
            code::BUSY,
            "the agent is working: wait until it is idle (bird wait NAME --until idle)",
        )),
        Activity::Unknown => Err(BirdError::new(
            code::BUSY,
            "the agent's state is not known yet: retry in a few seconds",
        )),
    }
}

fn question_json(q: &agentapi::Question) -> Value {
    json!({
        "id": q.id(),
        "text": q.text,
        "options": q.options.iter().map(|(n, label)| json!([n, label])).collect::<Vec<_>>(),
        "multi": q.multi,
        "selected": q.selected(),
        "free_text": q.text_choice().map(|c| json!({"key": c.key, "label": c.label})),
        "choices": q.choices.iter().map(|c| {
            let mut v = json!({"key": c.key, "label": c.label});
            if !c.about.is_empty() {
                v["about"] = json!(c.about);
            }
            if c.text {
                v["text"] = json!(true);
            }
            v
        }).collect::<Vec<_>>(),
    })
}

/// `pane.state {name}`: `{name, agent, state, cursor}`, plus `question`
/// (text and `[number, label]` options) while the agent waits.
fn pane_state(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let (screen, cursor) = {
        let vt = lock_vt(&pane.vt);
        let screen = vt.screen_lines();
        let content = vt::trim_trailing_empty(screen.clone());
        (screen, vt.top_line() + agentapi::chrome_start(&content) as u64)
    };
    let meta = lock_meta(&pane.meta);
    let state = bot_state(&meta);
    let mut body = json!({
        "name": pane.name(),
        "agent": pane_agent(&meta),
        "state": state,
        "cursor": cursor,
    });
    if meta.turn.id > 0 {
        body["turn"] = turn_json(&meta.turn);
    }
    if meta.claim.is_some() {
        body["claim"] = claim_json(&meta);
    }
    drop(meta);
    add_telemetry(&mut body, &pane);
    if state == "waiting" {
        if let Some(q) = agentapi::question(&screen) {
            body["question"] = question_json(&q);
        }
    }
    Ok(body)
}

/// `pane.lines {name, since}`: lines numbered `since` and up (history, then
/// the screen), `from` (the first number given), and `cursor` for the next
/// call. `gap` is set when older lines than `from` were asked for but are no
/// longer kept (or did not fit in one reply).
fn pane_lines(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let since = match params.get("since") {
        None | Some(Value::Null) => 0,
        Some(v) => v.as_u64().ok_or_else(|| {
            BirdError::new(code::INVALID_REQUEST, "since must be a line number")
        })?,
    };
    let vt = lock_vt(&pane.vt);
    let (first, lines) = vt.lines_since(since);
    let alt = vt.alt_screen();
    drop(vt);
    let total = lines.len();
    let (lines, _) = fit_lines(lines, READ_BUDGET);
    let first = first + (total - lines.len()) as u64;
    // The agent's bottom chrome (input box, footer, spinner or timing line)
    // is left out; the next read starts where it starts, since the agent
    // draws its next output there.
    let mut lines = lines;
    lines.truncate(agentapi::chrome_start(&lines));
    let cursor = first + lines.len() as u64;
    let mut body = json!({
        "from": first,
        "cursor": cursor,
        "lines": lines,
    });
    if first > since {
        body["gap"] = json!(true);
    }
    if alt {
        body["alt"] = json!(true);
    }
    Ok(body)
}

/// The agent's answer to the last prompt sent through Bird, without its
/// screen chrome.
fn reply_of(pane: &Pane) -> Option<String> {
    let (prompt, line) = lock_meta(&pane.meta).last_prompt.clone()?;
    let vt = lock_vt(&pane.vt);
    let lines = if vt.alt_screen() {
        vt.screen_lines()
    } else {
        // The echo may be redrawn a little above the line it was typed on.
        vt.lines_since(line.saturating_sub(10)).1
    };
    Some(agentapi::reply_text(&lines, &prompt))
}

/// `pane.reply {name}`: `{name, state, reply}` for the last prompt sent
/// through Bird.
fn pane_reply(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let reply = reply_of(&pane).ok_or_else(|| {
        BirdError::new(code::INVALID_REQUEST, "no prompt was sent to this pane through bird")
    })?;
    let meta = lock_meta(&pane.meta);
    Ok(json!({"name": pane.name(), "state": bot_state(&meta), "reply": reply, "turn": turn_json(&meta.turn)}))
}

/// `pane.pending`: every agent waiting for an answer, with its question.
fn pane_pending(server: &Arc<Server>) -> Value {
    let panes: Vec<Arc<Pane>> = lock_map(&server.panes).values().cloned().collect();
    let mut out = Vec::new();
    for pane in panes {
        let (state, agent) = {
            let meta = lock_meta(&pane.meta);
            (bot_state(&meta), pane_agent(&meta))
        };
        if state != "waiting" {
            continue;
        }
        let screen = lock_vt(&pane.vt).screen_lines();
        let mut item = json!({"name": pane.name(), "agent": agent});
        match agentapi::question(&screen) {
            Some(q) => item["question"] = question_json(&q),
            None => item["question"] = Value::Null,
        }
        out.push(item);
    }
    out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    json!({"pending": out})
}

/// `pane.answer {name, choice | text, question?}`: answer the question the
/// agent waits on. `choice` picks options by key or label (several, comma
/// separated, only for checkboxes); `text` fills the free-text field.
/// `question` (an id from `pane.state`) refuses an answer meant for another
/// question. An ambiguous label is refused, never guessed. Nothing is chosen
/// for the caller: no default, no auto-approve. The reply says whether the
/// question moved on (`advanced`).
fn pane_answer(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let pane = lookup(server, params)?;
    let choice = params.get("choice").and_then(Value::as_str);
    let text = params.get("text").and_then(Value::as_str);
    if choice.is_some() == text.is_some() {
        return Err(BirdError::new(code::INVALID_REQUEST, "give a choice or --text, not both"));
    }
    check_claim(&pane, params)?;
    if bot_state(&lock_meta(&pane.meta)) != "waiting" {
        return Err(BirdError::new(code::NOT_WAITING, "the agent is not waiting for an answer"));
    }
    let screen = lock_vt(&pane.vt).screen_lines();
    let q = agentapi::question(&screen).ok_or_else(|| {
        BirdError::new(
            code::INVALID_REQUEST,
            "no options on screen: read it (bird read) and use bird keys",
        )
    })?;
    let qid = q.id();
    let check_stale = params.get("question").and_then(Value::as_str);
    if let Some(want) = check_stale {
        if want != qid {
            return Err(BirdError::new(
                code::STALE_QUESTION,
                format!("the open question is {qid}, not {want}: read it again (bird state)"),
            ));
        }
    }
    let turn = start_turn(&mut lock_meta(&pane.meta), "answer");
    let same = |now: &[String]| agentapi::question(now).is_some_and(|a| a.id() == qid);
    let selected = |now: &[String]| agentapi::question(now).and_then(|a| a.selected().map(str::to_string));
    let mut entered = false;
    let chose: Value;
    let label: String;
    if let Some(text) = text {
        let field = q.text_choice().ok_or_else(|| {
            BirdError::new(code::INVALID_REQUEST, "this question has no free-text field: pick an option")
        })?;
        let clean = crate::keys::answer_text(text);
        if clean.is_empty() {
            return Err(BirdError::new(code::INVALID_REQUEST, "the text is empty"));
        }
        write_pane(&pane, field.key.as_bytes())?;
        // Let the field open (or the selection move) before typing.
        let start = Instant::now();
        let before = screen.clone();
        while start.elapsed() < Duration::from_millis(1200) {
            thread::sleep(Duration::from_millis(100));
            if lock_vt(&pane.vt).screen_lines() != before {
                break;
            }
        }
        thread::sleep(Duration::from_millis(150));
        let paste = lock_vt(&pane.vt).mode(2004);
        write_pane(&pane, &prompt_body(&clean, paste))?;
        thread::sleep(Duration::from_millis(150));
        write_pane(&pane, b"\r")?;
        entered = true;
        chose = json!(field.key);
        label = field.label.clone();
    } else {
        let picked = agentapi::pick(&q, choice.unwrap_or("")).map_err(|e| match e {
            agentapi::PickError::NoMatch => BirdError::new(code::INVALID_REQUEST, "no option matches that choice"),
            agentapi::PickError::Ambiguous(keys) => BirdError::new(
                code::AMBIGUOUS,
                format!("that matches options {}: give the number", keys.join(", ")),
            ),
            agentapi::PickError::NotMulti => BirdError::new(code::INVALID_REQUEST, "this question takes one option"),
            agentapi::PickError::NeedsText => {
                BirdError::new(code::INVALID_REQUEST, "that is the free-text field: use --text \"...\"")
            }
        })?;
        let keys: Vec<String> = picked.iter().map(|c| c.key.clone()).collect();
        for key in &keys {
            write_pane(&pane, key.as_bytes())?;
            if keys.len() > 1 {
                thread::sleep(Duration::from_millis(150));
            }
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1500) {
            thread::sleep(Duration::from_millis(100));
            let now = lock_vt(&pane.vt).screen_lines();
            if !same(&now) {
                break;
            }
            if start.elapsed() < Duration::from_millis(400) {
                continue;
            }
            // Same question still up: Enter only once the selection shows
            // exactly what was asked for.
            let ok = if q.multi {
                agentapi::question(&now).is_some_and(|a| {
                    a.choices.iter().all(|c| c.selected == keys.contains(&c.key))
                })
            } else {
                selected(&now).as_deref() == Some(keys[0].as_str())
            };
            if ok {
                write_pane(&pane, b"\r")?;
                entered = true;
                break;
            }
        }
        chose = if keys.len() == 1 {
            keys[0].parse::<u32>().map(|n| json!(n)).unwrap_or_else(|_| json!(keys[0]))
        } else {
            json!(keys)
        };
        label = picked.iter().map(|c| c.label.as_str()).collect::<Vec<_>>().join(", ");
    }
    // Did the question move on? Wait a little for it to go (or change).
    let start = Instant::now();
    let mut advanced = false;
    while start.elapsed() < Duration::from_millis(2500) {
        if !same(&lock_vt(&pane.vt).screen_lines()) {
            advanced = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if advanced {
        let mut meta = lock_meta(&pane.meta);
        if meta.status.source != Source::Hook {
            meta.status.activity = Activity::Working;
            meta.status.source = Source::Screen;
            meta.screen_changed = Instant::now();
            meta.last_change_ms = unix_ms();
        }
    }
    server.log.event("pane_answer", &[("name", &pane.name()), ("option", &chose.to_string()), ("advanced", if advanced { "true" } else { "false" })]);
    let mut out = json!({"name": pane.name(), "question": qid, "chose": chose, "label": label, "enter": entered, "advanced": advanced, "turn": turn});
    if text.is_some() {
        out["text"] = json!(true);
    }
    if !advanced {
        out["warning"] = json!("the question is still on screen: read it (bird state) before answering again");
    }
    Ok(out)
}

/// Record state changes: called from the accept loop every SAMPLE_EVERY.
fn watch_states(server: &Arc<Server>) {
    let panes: Vec<Arc<Pane>> = lock_map(&server.panes).values().cloned().collect();
    let mut done = Vec::new();
    for p in &panes {
        let mut meta = lock_meta(&p.meta);
        update_turn(&mut meta);
        if take_done(&mut meta) {
            done.push(p.name());
        }
    }
    let quiet: Vec<String> = panes.iter().filter(|p| lock_meta(&p.meta).quiet_exit).map(|p| p.name()).collect();
    let stopping = server.stopping.load(Ordering::SeqCst);
    let now: Vec<(String, String, &'static str)> = panes
        .iter()
        .map(|p| (p.id.clone(), p.name(), bot_state(&lock_meta(&p.meta))))
        .collect();
    let mut ev = server.events.lock().unwrap_or_else(|e| e.into_inner());
    let mut changes = Vec::new();
    for (id, name, state) in &now {
        let prev = ev.last.get(id).map(|(_, s)| *s);
        if prev != Some(*state) {
            push_event(&mut ev, name, prev, state);
            let relaunched = *state == "exited" && (stopping || quiet.contains(name));
            if let (Some(from), false) = (prev, relaunched) {
                changes.push(NotifyMsg::Transition { name: name.clone(), from, to: state });
            }
        }
        ev.last.insert(id.clone(), (name.clone(), state));
    }
    let gone: Vec<String> = ev
        .last
        .keys()
        .filter(|id| !now.iter().any(|(i, _, _)| i == *id))
        .cloned()
        .collect();
    for id in gone {
        if let Some((name, state)) = ev.last.remove(&id) {
            push_event(&mut ev, &name, Some(state), "removed");
        }
    }
    drop(ev);
    changes.extend(done.into_iter().map(|name| NotifyMsg::Done { name }));
    if !changes.is_empty() {
        if let Some(tx) = server.notifier.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            for change in changes {
                let _ = tx.send(change);
            }
        }
    }
}

// Webhook notifications (see notify.rs). -------------------------------------

enum NotifyMsg {
    Transition { name: String, from: &'static str, to: &'static str },
    /// A turn ended (or the agent's hook reported a completion): `done`.
    Done { name: String },
    Note { name: Option<String>, text: String },
    /// Inbox entries to POST again (`bird notify replay`).
    Replay(Vec<Value>),
}

/// A transition waiting out its hold, or a note to send.
struct NotifyPending {
    event: &'static str,
    name: String,
    from: Option<&'static str>,
    to: Option<&'static str>,
    text: Option<String>,
    due: Instant,
    /// The inbox entry recorded for it, once its hold ran out.
    inbox: Option<u64>,
}


/// The notifier runs on its own thread: holds, rate limits, retries, and the
/// curl POSTs never block the daemon's accept loop.
fn spawn_notifier(server: Arc<Server>) -> Option<mpsc::Sender<NotifyMsg>> {
    let (tx, rx) = mpsc::channel::<NotifyMsg>();
    thread::Builder::new()
        .name("notifier".into())
        .spawn(move || notifier_loop(server, rx))
        .ok()?;
    Some(tx)
}

/// The event a state change sends. `done` is not one: a still screen
/// after startup or a redraw is no finished turn. It comes from
/// `take_done`, once per turn.
fn notify_event(from: &str, to: &str) -> Option<&'static str> {
    match (from, to) {
        (_, "waiting") => Some("waiting"),
        (_, "exited") => Some("exited"),
        _ => None,
    }
}

/// Whether a `done` is due now: the open turn (a prompt, an answer, Enter
/// typed in an attach, or the agent waking up on its own) has ended and was
/// not reported yet, or the agent's own hook reported a new completion.
/// Each is reported once; a turn's end and a hook completion seen in the
/// same pass are one `done`.
fn take_done(meta: &mut Meta) -> bool {
    let completion = meta.status.completion_id;
    let seen = *meta.completion_reported.get_or_insert(completion);
    let turn_over = meta.turn.id > meta.done_reported && matches!(meta.turn.done, Some((by, _)) if by != "exited");
    let hook = completion > seen;
    if turn_over {
        meta.done_reported = meta.turn.id;
    }
    meta.completion_reported = Some(completion);
    turn_over || hook
}

fn notifier_loop(server: Arc<Server>, rx: mpsc::Receiver<NotifyMsg>) {
    // Transitions by pane name (the newest replaces an older one), notes in order.
    let mut held: HashMap<String, NotifyPending> = HashMap::new();
    let mut notes: Vec<NotifyPending> = Vec::new();
    // The delivery queue lives on disk: what a restart interrupted is sent now.
    let qdir = crate::inbox::dir().ok();
    let mut outbox: Vec<crate::outbox::Item> = qdir.as_deref().map(crate::outbox::load).unwrap_or_default();
    let mut health = qdir.as_deref().map(crate::outbox::load_health).unwrap_or_else(|| json!({}));
    let mut eids: u64 = 0;
    if !outbox.is_empty() {
        server.log.event("notify_requeued", &[("count", &outbox.len().to_string())]);
    }
    let mut last_sent: HashMap<String, Instant> = HashMap::new();
    let mut hour: std::collections::VecDeque<Instant> = std::collections::VecDeque::new();
    let mut warned: Option<&'static str> = None;
    let mut inbox_writer: Option<crate::inbox::Writer> = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(msg) => {
                let settings = crate::notify::Settings::load();
                let now = Instant::now();
                match msg {
                    NotifyMsg::Transition { name, from, to } => {
                        // A state that did not last: drop what it would have sent.
                        if held.get(&name).is_some_and(|p| p.to != Some(to)) {
                            held.remove(&name);
                        }
                        if let Some(event) = notify_event(from, to) {
                            let wait = if event == "exited" { Duration::ZERO } else { settings.hold };
                            held.insert(
                                name.clone(),
                                NotifyPending { event, name, from: Some(from), to: Some(to), text: None, due: now + wait, inbox: None },
                            );
                        }
                    }
                    NotifyMsg::Done { name } => {
                        held.insert(
                            name.clone(),
                            NotifyPending { event: "done", name, from: Some("working"), to: Some("idle"), text: None, due: now + settings.hold, inbox: None },
                        );
                    }
                    NotifyMsg::Note { name, text } => notes.push(NotifyPending {
                        event: "notify",
                        name: name.unwrap_or_default(),
                        from: None,
                        to: None,
                        text: Some(text),
                        due: now,
                        inbox: None,
                    }),
                    NotifyMsg::Replay(entries) => {
                        let now_ms = unix_ms();
                        let routing = crate::notify::Settings::load();
                        for e in entries {
                            let event = e["kind"].as_str().unwrap_or("notify").to_string();
                            let eid = crate::outbox::new_eid(now_ms, &mut eids);
                            let mut body = json!({
                                "event": event, "name": e["name"], "agent": e["agent"], "from": e["from"], "to": e["to"],
                                "question": e["question"], "reply_tail": e["text"], "cursor": e["cursor"], "ts": e["ts"],
                                "inbox": e["seq"], "turn": e["turn"], "done_by": e["done_by"], "replay": true, "event_id": eid,
                            });
                            if event == "notify" {
                                body["text"] = e["text"].clone();
                            }
                            let name = e["name"].as_str().unwrap_or("").to_string();
                            for (k, route) in routing.destinations(&name).into_iter().enumerate() {
                                let eid = if k == 0 { eid.clone() } else { crate::outbox::new_eid(now_ms, &mut eids) };
                                body["event_id"] = json!(eid);
                                body["route"] = json!(route);
                                outbox.push(crate::outbox::Item {
                                    eid, event: event.clone(), name: name.clone(), route,
                                    body: body.to_string(), attempt: 0, next_ms: now_ms, created_ms: now_ms,
                                });
                            }
                        }
                        if let Some(d) = qdir.as_deref() {
                            let _ = crate::outbox::save(d, &outbox);
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if held.is_empty() && notes.is_empty() && outbox.is_empty() {
            continue;
        }
        let settings = crate::notify::Settings::load();
        let inbox = crate::inbox::Settings::load();
        let now = Instant::now();
        let notify_on = settings.enabled && settings.url.is_some();
        if !notify_on && !inbox.enabled {
            held.clear();
            notes.clear();
            if !outbox.is_empty() {
                outbox.clear();
                if let Some(d) = qdir.as_deref() {
                    let _ = crate::outbox::save(d, &outbox);
                }
            }
            continue;
        }
        if !notify_on && !outbox.is_empty() {
            // Off sends nothing: the queue goes too (a question asked while
            // off is still in the inbox).
            outbox.clear();
            if let Some(d) = qdir.as_deref() {
                let _ = crate::outbox::save(d, &outbox);
            }
        }
        let mut dirty = false;
        // Due transitions and notes become POSTs, within the rate limits.
        let mut due: Vec<NotifyPending> = Vec::new();
        let names: Vec<String> = held.iter().filter(|(_, p)| p.due <= now).map(|(n, _)| n.clone()).collect();
        for name in names {
            if let Some(p) = held.remove(&name) {
                due.push(p);
            }
        }
        let (ready, later): (Vec<_>, Vec<_>) = notes.drain(..).partition(|p| p.due <= now);
        notes = later;
        due.extend(ready);
        while hour.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(3600)) {
            hour.pop_front();
        }
        for mut p in due {
            if p.event == "exited" && server.stopping.load(Ordering::SeqCst) {
                continue; // the daemon itself is stopping it
            }
            if let Some(to) = p.to {
                let current = lock_map(&server.panes)
                    .get(&p.name)
                    .map(|pane| bot_state(&lock_meta(&pane.meta)));
                if current != Some(to) {
                    continue; // it changed again before the hold ran out
                }
            }
            // The inbox records every event once, before notify's filters
            // and rate limits.
            if inbox.enabled && p.inbox.is_none() {
                p.inbox = inbox_record(&server, &mut inbox_writer, &p, inbox.max_entries);
            }
            if !notify_on || !settings.wants(p.event) {
                continue;
            }
            if let Some(at) = last_sent.get(&p.name) {
                let next = *at + settings.agent_gap;
                if next > now {
                    p.due = next;
                    if p.to.is_some() {
                        held.insert(p.name.clone(), p);
                    } else {
                        notes.push(p);
                    }
                    continue;
                }
            }
            if hour.len() >= settings.max_per_hour {
                if !crate::outbox::must_deliver(p.event) {
                    server.log.event("notify_dropped", &[("event", p.event), ("name", &p.name), ("why", "rate")]);
                    crate::outbox::note(&mut health, "dropped", p.event, "rate limit", unix_ms());
                    dirty = true;
                    continue;
                }
                // A question always goes out, over the hourly limit too.
                server.log.event("notify_over_rate", &[("event", p.event), ("name", &p.name)]);
            }
            let now_ms = unix_ms();
            let eid = crate::outbox::new_eid(now_ms, &mut eids);
            let mut body = notify_body(&server, p.event, &p.name, p.from, p.to, p.text.as_deref());
            if inbox.enabled {
                body["inbox"] = json!(p.inbox);
            }
            last_sent.insert(p.name.clone(), now);
            hour.push_back(now);
            // One delivery per destination: each matching route, else the
            // default url. Each has its own event id.
            for (k, route) in settings.destinations(&p.name).into_iter().enumerate() {
                let eid = if k == 0 { eid.clone() } else { crate::outbox::new_eid(now_ms, &mut eids) };
                body["event_id"] = json!(eid);
                body["route"] = json!(route);
                outbox.push(crate::outbox::Item {
                    eid,
                    event: p.event.to_string(),
                    name: p.name.clone(),
                    route,
                    body: body.to_string(),
                    attempt: 0,
                    next_ms: now_ms,
                    created_ms: now_ms,
                });
            }
            dirty = true;
        }
        // Send what is due; retry network errors with backoff. Questions
        // keep retrying; the rest give up after a few tries.
        let mut keep = Vec::new();
        let mut pending: std::collections::VecDeque<crate::outbox::Item> = std::mem::take(&mut outbox).into();
        while let Some(mut out) = pending.pop_front() {
            let now_ms = unix_ms();
            if out.next_ms > now_ms || !notify_on {
                keep.push(out);
                continue;
            }
            dirty = true;
            let age = now_ms.saturating_sub(out.created_ms);
            let retry = |out: &mut crate::outbox::Item, why: &str, health: &mut Value| -> bool {
                match crate::outbox::backoff(&out.event, out.attempt, age) {
                    Some(wait) => {
                        out.attempt += 1;
                        out.next_ms = now_ms + wait.as_millis() as u64;
                        server.log.event("notify_retry", &[("event", &out.event), ("name", &out.name), ("why", why)]);
                        crate::outbox::note(health, "retry", &out.event, why, now_ms);
                        true
                    }
                    None => {
                        server.log.event("notify_dropped", &[("event", &out.event), ("name", &out.name), ("why", why)]);
                        crate::outbox::note(health, "dropped", &out.event, why, now_ms);
                        false
                    }
                }
            };
            let Some((url, secret_file)) = settings.target(&out.route) else {
                server.log.event("notify_dropped", &[("event", &out.event), ("name", &out.name), ("why", "route_removed")]);
                crate::outbox::note(&mut health, "dropped", &out.event, "route removed", now_ms);
                continue;
            };
            let secret = match crate::notify::read_secret(&secret_file) {
                Ok(secret) => {
                    warned = None;
                    secret
                }
                Err(problem) => {
                    if warned != Some(problem.code()) {
                        warned = Some(problem.code());
                        server.log.event("notify_secret", &[("problem", problem.code())]);
                    }
                    // The secret file may be fixed: a question waits for it.
                    if crate::outbox::must_deliver(&out.event) && retry(&mut out, "secret", &mut health) {
                        keep.push(out);
                    } else if !crate::outbox::must_deliver(&out.event) {
                        server.log.event("notify_dropped", &[("event", &out.event), ("name", &out.name), ("why", "secret")]);
                        crate::outbox::note(&mut health, "dropped", &out.event, "secret", now_ms);
                    }
                    continue;
                }
            };
            match crate::notify::post(&url, &secret, &out.body) {
                crate::notify::Outcome::Sent(code) => {
                    server.log.event("notify_sent", &[("event", &out.event), ("name", &out.name), ("route", &out.route), ("status", &code.to_string())]);
                    crate::outbox::note(&mut health, "sent", &out.event, &code.to_string(), unix_ms());
                }
                crate::notify::Outcome::Retry(why) => {
                    if retry(&mut out, &why, &mut health) {
                        keep.push(out);
                    }
                }
                crate::notify::Outcome::Fail(why) => {
                    server.log.event("notify_dropped", &[("event", &out.event), ("name", &out.name), ("why", &why)]);
                    crate::outbox::note(&mut health, "dropped", &out.event, &why, now_ms);
                }
            }
            // Keep the queue on disk current after every attempt.
            if let Some(d) = qdir.as_deref() {
                let rest: Vec<_> = keep.iter().chain(pending.iter()).cloned().collect();
                let _ = crate::outbox::save(d, &rest);
            }
        }
        outbox = keep;
        if dirty {
            if let Some(d) = qdir.as_deref() {
                let _ = crate::outbox::save(d, &outbox);
                crate::outbox::save_health(d, &health);
            }
        }
    }
}

/// `{event, name, agent, from, to, question, reply_tail, cursor, ts}` (and
/// `text` for a note). `reply_tail`: the end (500 chars) of the reply to the
/// last prompt, or of the screen's text.
fn notify_body(
    server: &Arc<Server>,
    event: &str,
    name: &str,
    from: Option<&str>,
    to: Option<&str>,
    text: Option<&str>,
) -> Value {
    let pane = lock_map(&server.panes).get(name).cloned();
    let mut body = json!({
        "event": event,
        "name": if name.is_empty() { Value::Null } else { json!(name) },
        "agent": Value::Null,
        "from": from,
        "to": to,
        "question": Value::Null,
        "reply_tail": "",
        "cursor": Value::Null,
        "ts": unix_ms(),
    });
    if let Some(text) = text {
        body["text"] = json!(text);
    }
    if let Some(pane) = pane {
        {
            let meta = lock_meta(&pane.meta);
            body["agent"] = json!(pane_agent(&meta));
            body["turn"] = turn_json(&meta.turn);
            if event == "done" {
                // Confirmed by the agent's hook, or guessed from the screen.
                body["done_by"] = json!(meta.turn.done.map(|(by, _)| by).unwrap_or(
                    if meta.status.source == Source::Hook { "hook" } else { "screen" },
                ));
            }
        }
        let (screen, top) = {
            let vt = lock_vt(&pane.vt);
            (vt.screen_lines(), vt.top_line())
        };
        let content = vt::trim_trailing_empty(screen.clone());
        let edge = agentapi::chrome_start(&content);
        body["cursor"] = json!(top + edge as u64);
        if to == Some("waiting") {
            if let Some(q) = agentapi::question(&screen) {
                body["question"] = question_json(&q);
            }
        }
        let reply = reply_of(&pane).unwrap_or_else(|| content[..edge].join("\n"));
        let reply = match body["question"]["text"].as_str() {
            Some(q) => agentapi::before_question(&reply, q),
            None => reply,
        };
        // Cut at the question, the box around it may leave an edge behind.
        let lines: Vec<String> = reply.lines().map(str::to_string).collect();
        let reply = lines[..agentapi::chrome_start(&lines)].join("\n");
        body["reply_tail"] = json!(crate::notify::tail(reply.trim(), 500));
    }
    body
}

/// On start: drop inbox entries of panes this daemon no longer remembers
/// (removed while no daemon ran, or with an older one). Skipped when the
/// state file exists but held no panes, so an unreadable state file never
/// empties the inbox.
fn prune_inbox(log: &Logger, data_dir: Option<&Path>, memory: &BTreeMap<String, persist::Record>) {
    let Some(data_dir) = data_dir else { return };
    if memory.is_empty() && persist::state_file_exists(data_dir) {
        return;
    }
    let Ok(dir) = crate::inbox::dir() else { return };
    let known: std::collections::HashSet<String> = memory.values().map(|rec| rec.id.clone()).collect();
    match crate::inbox::prune(&dir, &known) {
        Ok(0) => {}
        Ok(n) => log.event("inbox_prune", &[("entries", &n.to_string())]),
        Err(_) => log.event("inbox_prune_failed", &[]),
    }
}

/// Append the inbox entry for one due event: `{seq, ts, name, agent, kind,
/// from, to, text, question, cursor}`. `text` is the note, the question, or
/// the end of the reply. Failures are logged, never fatal.
fn inbox_record(
    server: &Arc<Server>,
    writer: &mut Option<crate::inbox::Writer>,
    p: &NotifyPending,
    max_entries: usize,
) -> Option<u64> {
    if writer.is_none() {
        *writer = crate::inbox::dir().ok().map(crate::inbox::Writer::open);
    }
    let body = notify_body(server, p.event, &p.name, p.from, p.to, p.text.as_deref());
    let text = match p.text.as_deref() {
        Some(note) => note.to_string(),
        None => match body["question"]["text"].as_str() {
            Some(q) => q.to_string(),
            None => body["reply_tail"].as_str().unwrap_or("").to_string(),
        },
    };
    // The pane id ties the entry to the pane through renames, so removing
    // the pane (and pruning on start) finds it.
    let live_id = lock_map(&server.panes).get(&p.name).map(|pane| pane.id.clone());
    let id = live_id.or_else(|| {
        lock_memory(&server.memory).get(&p.name).map(|rec| rec.id.clone()).filter(|id| !id.is_empty())
    });
    let fields = json!({
        "id": id,
        "name": body["name"],
        "agent": body["agent"],
        "kind": p.event,
        "from": p.from,
        "to": p.to,
        "text": text,
        "question": body["question"],
        "cursor": body["cursor"],
        "turn": body["turn"]["id"],
        "done_by": body["done_by"],
    });
    let result = writer.as_mut()?.append(fields, unix_ms(), max_entries);
    match result {
        Ok(seq) => Some(seq),
        Err(_) => {
            server.log.event("inbox_dropped", &[("event", p.event), ("name", &p.name)]);
            None
        }
    }
}

/// `notify.replay {since}`: POST the inbox entries numbered above `since`
/// again (at most 100), each with `replay: true` and a new `event_id`.
fn notify_replay(server: &Arc<Server>, params: &Value) -> Result<Value, BirdError> {
    let since = params.get("since").and_then(Value::as_u64).unwrap_or(0);
    notify_ready()?;
    let dir = crate::inbox::dir()?;
    let page = crate::inbox::query(&dir, since, 100);
    let entries = page["entries"].as_array().cloned().unwrap_or_default();
    let n = entries.len();
    if n > 0 {
        let tx = server.notifier.lock().unwrap_or_else(|e| e.into_inner()).clone();
        tx.ok_or_else(|| BirdError::new(code::UNAVAILABLE, "the notifier is not running"))?
            .send(NotifyMsg::Replay(entries))
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "the notifier is not running"))?;
    }
    Ok(json!({"queued": n, "more": page["more"], "gap": page["gap"]}))
}

fn notify_ready() -> Result<(crate::notify::Settings, String, String), BirdError> {
    let settings = crate::notify::Settings::load();
    let (url, secret) = settings.ready().map_err(|why| BirdError::new(code::UNAVAILABLE, why))?;
    Ok((settings, url, secret))
}

/// `notify.send {text, agent?}`: queue a note (event `notify`). The pane name
/// is `agent`, or the pane the caller runs in.
fn notify_send(server: &Arc<Server>, params: &Value, peer: Option<i32>) -> Result<Value, BirdError> {
    let text = required_str(params, "text")?;
    if text.trim().is_empty() || text.chars().count() > 2000 {
        return Err(BirdError::new(code::INVALID_REQUEST, "text must be 1 to 2000 characters"));
    }
    // With the inbox on, a note is always recorded there; the webhook gets
    // it only when notify is on. With the inbox off, notify must take it.
    let inbox_on = crate::inbox::Settings::load().enabled;
    let webhook = (|| {
        let (settings, _, _) = notify_ready()?;
        if !settings.enabled {
            return Err(BirdError::new(code::UNAVAILABLE, "notify is off; nothing is sent: bird notify on"));
        }
        if !settings.wants("notify") {
            return Err(BirdError::new(code::UNAVAILABLE, "the notify event is filtered out (notify.events)"));
        }
        Ok(())
    })();
    if let (Err(err), false) = (&webhook, inbox_on) {
        return Err(BirdError::new(err.code, err.message.clone()));
    }
    let name = match params.get("agent").and_then(|v| v.as_str()).filter(|a| !a.is_empty()) {
        Some(agent) => Some(agent.to_string()),
        None => {
            let ancestors = peer.map(ancestry::ancestors).unwrap_or_default();
            find_live(server, &ancestors, "").map(|pane| pane.name())
        }
    };
    let sent = server
        .notifier
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|tx| tx.send(NotifyMsg::Note { name: name.clone(), text: text.to_string() }).is_ok());
    if !sent {
        return Err(BirdError::new(code::UNAVAILABLE, "the notifier is not running"));
    }
    if inbox_on {
        return Ok(json!({"queued": true, "name": name, "inbox": true, "notify": webhook.is_ok()}));
    }
    Ok(json!({"queued": true, "name": name}))
}

/// `notify.test`: one POST now (event `test`), and its HTTP status. It
/// works while notify is off, and says so in `enabled`.
fn notify_test() -> Result<Value, BirdError> {
    let (settings, url, secret) = notify_ready()?;
    let body = json!({
        "event": "test",
        "name": Value::Null,
        "agent": Value::Null,
        "from": Value::Null,
        "to": Value::Null,
        "question": Value::Null,
        "reply_tail": "",
        "cursor": Value::Null,
        "ts": unix_ms(),
        "text": "birdd test notification",
    });
    match crate::notify::post(&url, &secret, &body.to_string()) {
        crate::notify::Outcome::Sent(code) => Ok(json!({"sent": true, "status": code, "enabled": settings.enabled})),
        crate::notify::Outcome::Retry(why) | crate::notify::Outcome::Fail(why) => Err(BirdError::new(
            code::UNAVAILABLE,
            format!("the webhook did not take the test: {why}"),
        )),
    }
}

fn push_event(ev: &mut Events, name: &str, from: Option<&str>, to: &str) {
    ev.seq += 1;
    let seq = ev.seq;
    ev.ring.push_back(json!({"seq": seq, "t": unix_ms(), "name": name, "from": from, "to": to}));
    while ev.ring.len() > EVENTS_KEPT {
        ev.ring.pop_front();
    }
}

/// `events.list {since}`: state changes after cursor `since` (from an earlier
/// reply), and the new `cursor`. Without `since`: the last 20. `reset` says
/// the cursor came from another daemon run (everything kept is returned);
/// `gap` says changes between the cursor and the first one returned are gone.
fn events_list(server: &Arc<Server>, params: &Value) -> Value {
    let boot = format!("{:x}", server.started_ms);
    let ev = server.events.lock().unwrap_or_else(|e| e.into_inner());
    let cursor = format!("{boot}.{}", ev.seq);
    let since = params.get("since").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    let Some(since) = since else {
        let skip = ev.ring.len().saturating_sub(20);
        let events: Vec<Value> = ev.ring.iter().skip(skip).cloned().collect();
        return json!({"cursor": cursor, "events": events});
    };
    let (from_boot, from_seq) = since
        .split_once('.')
        .map(|(b, s)| (b.to_string(), s.parse::<u64>().unwrap_or(0)))
        .unwrap_or_default();
    let reset = from_boot != boot;
    let after = if reset { 0 } else { from_seq };
    let events: Vec<Value> = ev
        .ring
        .iter()
        .filter(|e| e["seq"].as_u64().unwrap_or(0) > after)
        .cloned()
        .collect();
    let oldest = ev.ring.front().and_then(|e| e["seq"].as_u64()).unwrap_or(ev.seq + 1);
    let mut body = json!({"cursor": cursor, "events": events});
    if reset {
        body["reset"] = json!(true);
    } else if after + 1 < oldest && after < ev.seq {
        body["gap"] = json!(true);
    }
    body
}

/// `config.set {"key": K, "value": bool}`: change one setting
/// (`sounds`, `notifications`, `show_last_screen`); replies with every setting.
fn config_set(params: &Value) -> Result<Value, BirdError> {
    let key = params.get("key").and_then(|v| v.as_str()).unwrap_or("");
    let Some(value) = params.get("value").and_then(|v| v.as_bool()) else {
        return Err(BirdError::new(code::INVALID_REQUEST, "value must be true or false"));
    };
    crate::config::set_flag(key, value)?;
    Ok(crate::config::settings_json())
}

fn hook_report(server: &Arc<Server>, params: &Value, peer: Option<i32>) -> Result<Value, BirdError> {
    let Some(report) = report_from_params(params) else {
        return Ok(json!({"applied": false}));
    };
    let Some(effect) = hooks::effect(&report) else {
        note_hook(server, &report, false);
        return Ok(json!({"applied": false}));
    };
    let out = apply_report(server, &report, effect, peer.map(ancestry::ancestors).unwrap_or_default());
    let applied = out.as_ref().is_ok_and(|v| v["applied"] == true);
    note_hook(server, &report, applied);
    out
}

/// Remember the last hook report per agent kind, for `bird hooks status`.
fn note_hook(server: &Arc<Server>, report: &Report, applied: bool) {
    server
        .hook_seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(report.kind.clone(), (report.event.clone(), unix_ms(), applied));
}

/// `hooks.health`: per agent kind, the last hook event this daemon got
/// (`{"event","ms","applied"}`), and when the daemon started.
fn hooks_health(server: &Arc<Server>) -> Value {
    let seen = server.hook_seen.lock().unwrap_or_else(|e| e.into_inner());
    let mut kinds = serde_json::Map::new();
    for (kind, (event, ms, applied)) in seen.iter() {
        kinds.insert(kind.clone(), json!({"event": event, "ms": ms, "applied": applied}));
    }
    json!({"since_ms": server.started_ms, "kinds": kinds})
}

fn apply_report(
    server: &Arc<Server>,
    report: &Report,
    effect: activity::Effect,
    ancestors: Vec<i32>,
) -> Result<Value, BirdError> {
    if let Some(pane) = find_live(server, &ancestors, &report.session_id) {
        apply_live(server, &pane, report, effect);
        return Ok(json!({"applied": true, "name": pane.name()}));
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
    let (before, after) = {
        let mut meta = lock_meta(&pane.meta);
        let before = meta.status.activity;
        activity::apply_hook(&mut meta.status, effect);
        if !report.session_id.is_empty() {
            meta.status.session_id = report.session_id.clone();
        }
        if !report.cwd.is_empty() {
            meta.status.cwd = report.cwd.clone();
        }
        meta.last_change_ms = unix_ms();
        (before, meta.status.activity)
    };
    let activity = after.as_str();
    remember_pane(server, pane);
    alert_on_change(server, pane, before, after);
    server.log.event(
        "hook",
        &[
            ("name", pane.name().as_str()),
            ("activity", activity),
            ("source", "hook"),
        ],
    );
}

/// Sound and/or notify when a live pane newly becomes done or blocked.
/// Settings are read from the config file each time, so toggles apply at
/// once. Only the pane name and state are logged.
fn alert_on_change(server: &Arc<Server>, pane: &Pane, before: Activity, after: Activity) {
    if before == after {
        return;
    }
    let event = match after {
        Activity::Done => alert::Event::Done,
        Activity::Blocked => alert::Event::Blocked,
        _ => return,
    };
    let name = pane.name();
    let plans = alert::plan(&crate::config::alerts(), event, &name);
    if plans.is_empty() {
        return;
    }
    let started = alert::fire(plans);
    server.log.event(
        "alert",
        &[
            ("name", name.as_str()),
            ("state", event.as_str()),
            ("started", &started.to_string()),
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

/// Also promotes `starting` to `running` once the grace period has passed,
/// so every reader sees the same lifecycle.
fn lock_meta(meta: &Mutex<Meta>) -> std::sync::MutexGuard<'_, Meta> {
    let mut guard = meta.lock().unwrap_or_else(|err| err.into_inner());
    if guard.lifecycle == Lifecycle::Starting && guard.started_at.elapsed() >= STARTING_GRACE {
        guard.lifecycle = Lifecycle::Running;
        guard.last_change_ms = unix_ms();
    }
    guard
}

fn lock_proc(proc: &Mutex<Proc>) -> std::sync::MutexGuard<'_, Proc> {
    proc.lock().unwrap_or_else(|err| err.into_inner())
}

fn lock_vt(vt: &Mutex<Vt>) -> std::sync::MutexGuard<'_, Vt> {
    vt.lock().unwrap_or_else(|err| err.into_inner())
}

fn lock_attach(attach: &Mutex<Attachers>) -> std::sync::MutexGuard<'_, Attachers> {
    attach.lock().unwrap_or_else(|err| err.into_inner())
}

fn lock_fd(fd: &Mutex<OwnedFd>) -> std::sync::MutexGuard<'_, OwnedFd> {
    fd.lock().unwrap_or_else(|err| err.into_inner())
}

struct Conn {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl Conn {
    fn read_line(&mut self, max: usize) -> Result<Option<Vec<u8>>, BirdError> {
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
                return Err(BirdError::new(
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
                    return Err(BirdError::new(
                        code::INVALID_REQUEST,
                        "truncated request",
                    ));
                }
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return Err(BirdError::new(code::TIMEOUT, "connection idle"))
                }
                Err(_) => {
                    return Err(BirdError::new(code::INVALID_REQUEST, "read failed"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn client_env_is_optional_and_errors_do_not_echo_values() {
        assert!(client_env_param(&json!({})).unwrap().is_none());
        assert!(client_env_param(&json!({"env": null})).unwrap().is_none());
        let pairs = client_env_param(&json!({
            "env": {
                "XAI_API_KEY": "bird-env-secret-7c2e9a",
                "HTTPS_PROXY": "http://proxy.example:8443"
            }
        }))
        .unwrap()
        .unwrap();
        assert!(pairs.iter().any(|(k, v)| k == "XAI_API_KEY" && v == "bird-env-secret-7c2e9a"));
        let bad_type = client_env_param(&json!({"env": "bird-env-secret-7c2e9a"})).unwrap_err();
        assert_eq!(bad_type.code, code::INVALID_REQUEST);
        assert_eq!(bad_type.message, "env must be an object");
        assert!(!bad_type.message.contains("bird-env-secret"));
        let bad_value = client_env_param(&json!({"env": {"XAI_API_KEY": 1}})).unwrap_err();
        assert_eq!(bad_value.message, "env values must be strings");
        assert!(!bad_value.message.contains("XAI_API_KEY"));
    }

    fn sleeper() -> std::process::Child {
        std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn test_pane(pid: i32, start_sec: u64) -> Pane {
        let null = File::open("/dev/null").unwrap();
        let mut meta = new_meta("/", &[], Status::new(), start_sec);
        meta.lifecycle = Lifecycle::Running;
        Pane {
            name: Mutex::new("t".into()),
            resized: Mutex::new(None),
            id: "t".into(),
            pid,
            writer: Mutex::new(OwnedFd::from(null)),
            vt: Mutex::new(Vt::new(10, 3)),
            meta: Mutex::new(meta),
            proc: Mutex::new(Proc::default()),
            attach: Mutex::new(Attachers::default()),
        }
    }

    #[test]
    fn a_resize_redraw_is_not_work_however_long_until_it_settles() {
        let t0 = Instant::now();
        let mut meta = new_meta("/", &[], Status::new(), 0);
        meta.started_at = t0;
        let plain = vec!["> ".to_string()];
        judge_screen(&mut meta, &plain, 1, t0);
        let at = t0 + SAMPLE_GRACE + STILL_FOR;
        assert_eq!(judge_screen(&mut meta, &plain, 1, at), Some(Activity::Idle));
        // Resized: a Codex-like redraw that keeps changing for 4 s, an old
        // spinner line among its frames. Nothing in it is work.
        meta.resized = Some(at);
        let old_spinner = vec!["• Working (3s • esc to interrupt)".to_string(), "> ".to_string()];
        for i in 0..8u64 {
            let frame = if i == 3 { &old_spinner } else { &plain };
            let got = judge_screen(&mut meta, frame, 10 + i, at + Duration::from_millis(500 * i));
            assert_eq!(got, None, "frame {i}: the state stays as it was");
        }
        // A question during the redraw still shows.
        let ask = vec!["Do you want to proceed?".to_string(), "❯ 1. Yes".to_string(), "  2. No".to_string()];
        let t = at + Duration::from_millis(4000);
        assert_eq!(judge_screen(&mut meta, &ask, 30, t), Some(Activity::Blocked));
        assert_eq!(judge_screen(&mut meta, &plain, 31, t + Duration::from_millis(500)), None);
        // Still for REDRAW_SETTLE: settled, idle; the next change is work.
        let t = t + Duration::from_millis(500) + REDRAW_SETTLE;
        assert_ne!(judge_screen(&mut meta, &plain, 31, t), Some(Activity::Working));
        assert!(!redrawing(&mut meta, t));
        assert_eq!(judge_screen(&mut meta, &plain, 32, t + Duration::from_millis(500)), Some(Activity::Working));
        // A real spinner after a resize shows once the redraw settled.
        let t = t + Duration::from_secs(20);
        meta.resized = Some(t);
        assert_eq!(judge_screen(&mut meta, &old_spinner, 40, t + Duration::from_millis(200)), None);
        assert_eq!(judge_screen(&mut meta, &old_spinner, 40, t + Duration::from_millis(1300)), Some(Activity::Working));
        // A redraw that never settles ends after REDRAW_MAX.
        let t = t + Duration::from_secs(20);
        meta.resized = Some(t);
        for i in 0..25u64 {
            judge_screen(&mut meta, &plain, 100 + i, t + Duration::from_millis(400 * i));
        }
        assert!(!redrawing(&mut meta, t + REDRAW_MAX));
    }

    #[test]
    fn title_spinner_beats_the_background_note_but_not_waiting() {
        let t0 = Instant::now();
        let mut meta = new_meta("/", &[], Status::new(), 0);
        meta.started_at = t0;
        let footer = vec!["> ".to_string(), "  ⏵⏵ auto mode on · 1 shell · ← 1 agent".to_string()];
        let at = t0 + SAMPLE_GRACE + STILL_FOR;
        // No title evidence: the shell footer alone is idle, with the note.
        assert_eq!(judge_screen(&mut meta, &footer, 1, at), Some(Activity::Idle));
        assert!(meta.background);
        // A braille frame in the title, set just now: working, no verb line needed.
        meta.title_seen = "⠋ Claude Code".to_string();
        meta.title_flip_at = at;
        let at = at + Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &footer, 1, at), Some(Activity::Working));
        assert!(meta.background, "the note stays next to working");
        // A title that keeps flipping (any glyphs): working too.
        meta.title_seen = "✳ Claude Code".to_string();
        meta.title_flips = 3;
        meta.title_flip_at = at;
        let at = at + Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &footer, 1, at), Some(Activity::Working));
        // A waiting prompt still wins over the title spinner.
        meta.title_seen = "⠙ Claude Code".to_string();
        meta.title_flip_at = at;
        let mut ask = footer.clone();
        ask.extend(["❯ 1. Allow".to_string(), "  2. Deny".to_string()]);
        let at = at + Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &ask, 2, at), Some(Activity::Blocked));
        // A stale braille frame (no title change for STILL_FOR) is evidence no more.
        meta.title_flips = 0;
        let at = at + STILL_FOR + Duration::from_millis(100);
        assert_eq!(judge_screen(&mut meta, &footer, 1, at), Some(Activity::Idle));
    }

    #[test]
    fn screen_judge_tells_working_waiting_idle_and_ignores_typing() {
        let t0 = Instant::now();
        let mut meta = new_meta("/", &[], Status::new(), 0);
        meta.started_at = t0;
        let plain = vec!["> ".to_string()];
        // The first draw, inside the grace, is not judged.
        assert_eq!(judge_screen(&mut meta, &plain, 1, t0 + Duration::from_millis(100)), None);
        // Still past the grace: idle.
        let at = t0 + SAMPLE_GRACE + STILL_FOR;
        assert_eq!(judge_screen(&mut meta, &plain, 1, at), Some(Activity::Idle));
        // The agent changes the screen on its own: working.
        let at = at + Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &plain, 2, at), Some(Activity::Working));
        let at = at + Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &plain, 3, at), Some(Activity::Working));
        // It stops: undecided for a moment, then idle.
        let at = at + MOVING_FOR;
        assert_eq!(judge_screen(&mut meta, &plain, 3, at), None);
        let at = at + STILL_FOR;
        assert_eq!(judge_screen(&mut meta, &plain, 3, at), Some(Activity::Idle));
        // Typing echo right after input is not work.
        meta.last_input = Some(at);
        let at = at + Duration::from_millis(200);
        assert_eq!(judge_screen(&mut meta, &plain, 4, at), None);
        // An approval prompt is waiting, even on a still screen.
        let ask = vec!["Do you want to proceed?".to_string(), "❯ 1. Yes".to_string()];
        let at = at + STILL_FOR;
        assert_eq!(judge_screen(&mut meta, &ask, 5, at), Some(Activity::Blocked));
        let busy = vec!["✻ Working… (esc to interrupt)".to_string()];
        let at = at + STILL_FOR;
        assert_eq!(judge_screen(&mut meta, &busy, 5, at), Some(Activity::Working));
        // A background task with a ticking footer: idle, with the note.
        let bg = |n: u32| vec!["> ".to_string(), format!("  1 background task · {n}s")];
        let at = at + Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &bg(1), 6, at), Some(Activity::Idle));
        let at = at + Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &bg(2), 7, at), Some(Activity::Idle));
        assert!(meta.background);
        // The permission box wins over the moving screen.
        let mut ask = bg(3);
        ask.extend(["❯ 1. Allow".to_string(), "  2. Deny".to_string()]);
        let at = at + Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &ask, 8, at), Some(Activity::Blocked));
        // Auto-mode Claude: only the spinner glyph and elapsed time change,
        // no "esc to interrupt" anywhere. Working, then idle once done.
        let spin = |g: &str| vec![format!("{g} Shenaniganing…"), "  Tip: Use /voice for push-to-talk dictation".to_string(), "> ".to_string()];
        let mut at = at;
        for (i, g) in ["*", "✶", "✻", "✽", "*"].iter().enumerate() {
            at += Duration::from_millis(500);
            assert_eq!(judge_screen(&mut meta, &spin(g), 20 + i as u64, at), Some(Activity::Working), "frame {i}");
        }
        // The same frame for a while (a still spinner) is still working.
        at += STILL_FOR + STILL_FOR;
        assert_eq!(judge_screen(&mut meta, &spin("*"), 24, at), Some(Activity::Working));
        // A "Running in the background" line left in the transcript does
        // not turn a spinning turn into idle (the regression the user hit).
        let mixed = vec![
            "⏺ Bash(sleep 10)".to_string(),
            "  ⎿  Running in the background (↓ to manage)".to_string(),
            "* Shenaniganing…".to_string(),
            "> ".to_string(),
        ];
        at += Duration::from_millis(500);
        assert_eq!(judge_screen(&mut meta, &mixed, 25, at), Some(Activity::Working));
        at += STILL_FOR;
        assert_eq!(judge_screen(&mut meta, &mixed, 25, at), Some(Activity::Working));
        let fin = vec!["* Brewed for 8s · done 8:33 AM".to_string(), "> ".to_string()];
        at += Duration::from_millis(500);
        judge_screen(&mut meta, &fin, 30, at);
        at += MOVING_FOR + STILL_FOR;
        assert_eq!(judge_screen(&mut meta, &fin, 30, at), Some(Activity::Idle));
    }

    /// One pass of the daemon's loop over one pane at `at`: the screen is
    /// judged (as `sample_screens` does), then the turn is settled and a due
    /// `done` taken (as `watch_states` does). True when a `done` is sent.
    fn tick(meta: &mut Meta, screen: &[&str], at: Instant) -> bool {
        let lines: Vec<String> = screen.iter().map(|s| s.to_string()).collect();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&lines, &mut hasher);
        let hash = std::hash::Hasher::finish(&hasher);
        if let Some(next) = judge_screen(meta, &lines, hash, at) {
            if activity::note_screen(&mut meta.status, next) {
                meta.last_change_ms = unix_ms();
            }
        }
        update_turn(meta);
        take_done(meta)
    }

    /// Ticks every 500 ms for `secs` seconds on the same screen; the
    /// number of `done`s sent.
    fn ticks(meta: &mut Meta, screen: &[&str], at: &mut Instant, secs: u64) -> usize {
        let mut sent = 0;
        for _ in 0..secs * 2 {
            *at += Duration::from_millis(500);
            sent += tick(meta, screen, *at) as usize;
        }
        sent
    }

    /// The field case: a Claude turn ends with "1 shell still running";
    /// when the shell ends, Claude wakes up on its own, works, and goes idle
    /// again. That second working-to-idle change is a `self` turn with
    /// exactly one `done`. A spinner with no task's end seen (a redraw) or
    /// a screen that only moves is still no turn.
    #[test]
    fn an_agent_waking_itself_after_a_background_task_ends_a_self_turn_with_one_done() {
        let t0 = Instant::now();
        let mut meta = new_meta("/", &["/opt/bin/claude".to_string()], Status::new(), 0);
        meta.lifecycle = Lifecycle::Running;
        meta.started_at = t0;
        let idle = ["❯ ", "  ? for shortcuts"];
        // The first draw, inside the grace; then still: idle.
        assert!(!tick(&mut meta, &idle, t0 + Duration::from_millis(100)));
        let mut at = t0 + SAMPLE_GRACE + STILL_FOR;
        assert!(!tick(&mut meta, &idle, at));
        assert_eq!(bot_state(&meta), "idle");

        // A redraw with a spinner line and nothing pending: no turn, no done.
        let mut sent = 0;
        for n in 0..4 {
            at += Duration::from_millis(500);
            sent += tick(&mut meta, &["❯ old task", "", &format!("✶ Redrawing… {n}"), "❯ "], at) as usize;
        }
        assert_eq!(bot_state(&meta), "working");
        sent += ticks(&mut meta, &idle, &mut at, 6);
        assert_eq!((bot_state(&meta), meta.turn.id, sent), ("idle", 0, 0), "a redraw is no turn");

        // The prompt's turn starts the suite in the background and ends
        // with the shell still running: one done.
        start_turn(&mut meta, "prompt");
        let head = ["❯ run the suite", "", "⏺ Bash(cargo test)", "  ⎿  Running in the background (↓ to manage)", ""];
        for (n, glyph) in ["✶", "✻", "✽", "✶"].iter().enumerate() {
            at += Duration::from_millis(500);
            let spin = format!("{glyph} Pondering…");
            // Its answer comes in while the spinner still shows.
            let answer = if n >= 2 { "⏺ The suite runs in the background." } else { "" };
            let screen: Vec<&str> = head.iter().copied().chain([answer, "", spin.as_str(), "", "❯ ", "  1 shell"]).collect();
            sent += tick(&mut meta, &screen, at) as usize;
        }
        assert_eq!(bot_state(&meta), "working");
        let rest: Vec<&str> = head
            .iter()
            .copied()
            .chain(["⏺ The suite runs in the background.", "", "✻ Worked for 3s · done 10:52 PM · 1 shell still running", "", "❯ ", "  1 shell"])
            .collect();
        // Idle STILL_FOR after the spinner's last frame, the background
        // note or not: one done.
        sent += ticks(&mut meta, &rest, &mut at, 4);
        assert_eq!((bot_state(&meta), meta.turn.id, meta.turn.kind, sent), ("idle", 1, "prompt", 1));
        // Idle while the shell runs: nothing more.
        assert_eq!(ticks(&mut meta, &rest, &mut at, 10), 0);

        // The shell ends (the note goes): a screen that only moves is no turn.
        let ended = ["⏺ Background command \"cargo test\" completed (exit code 0)", "", "❯ ", "  ? for shortcuts"];
        assert_eq!(ticks(&mut meta, &ended, &mut at, 6), 0);
        assert_eq!((bot_state(&meta), meta.turn.id), ("idle", 1), "moving alone starts no turn");

        // Claude wakes up on its own: its spinner starts a `self` turn.
        for glyph in ["✶", "✻", "✽", "✶"] {
            at += Duration::from_millis(500);
            let spin = format!("{glyph} Reading…");
            assert!(!tick(&mut meta, &[ended[0], "", &spin, "", "❯ ", "  ? for shortcuts"], at));
        }
        assert_eq!(bot_state(&meta), "working");
        assert_eq!((meta.turn.id, meta.turn.kind, meta.turn.done), (2, "self", None), "the agent started a turn on its own");

        // It goes idle again: one done, for that turn, once.
        let fin = [ended[0], "", "⏺ All 412 tests passed.", "", "✻ Worked for 5s · done 10:57 PM", "", "❯ ", "  ? for shortcuts"];
        assert_eq!(ticks(&mut meta, &fin, &mut at, 6), 1, "one done for the self turn");
        assert_eq!(bot_state(&meta), "idle");
        assert_eq!(meta.turn.done.map(|(by, _)| by), Some("screen"));
        assert_eq!(ticks(&mut meta, &fin, &mut at, 10), 0, "never twice for one idle change");

        // The shell's end was the reason, and it is spent: a redraw with a
        // spinner is no turn again.
        for n in 0..4 {
            at += Duration::from_millis(500);
            assert!(!tick(&mut meta, &[ended[0], "", &format!("✶ Redrawing… {n}"), "❯ "], at));
        }
        assert_eq!(ticks(&mut meta, &fin, &mut at, 6), 0);
        assert_eq!(meta.turn.id, 2, "that task's end is spent: no turn");
    }

    /// The bounds of a `self` turn: an agent pane only, only within
    /// SELF_WAKE_FOR of its footer showing a background task ending, and
    /// with hooks the self turn's end and the hook's completion are one
    /// `done`.
    #[test]
    fn a_self_turn_needs_an_agent_and_a_task_that_just_ended_and_ends_in_one_done() {
        let setup = |program: &str| {
            let t0 = Instant::now();
            let mut meta = new_meta("/", &[program.to_string()], Status::new(), 0);
            meta.lifecycle = Lifecycle::Running;
            meta.started_at = t0;
            tick(&mut meta, &["❯ "], t0 + Duration::from_millis(100));
            (meta, t0 + SAMPLE_GRACE + STILL_FOR)
        };
        // Idle with a shell still running (the footer counts it); the shell
        // ended (it left the footer); a spinner.
        let shell = ["⏺ The suite runs in the background.", "", "✻ Worked for 3s · done 10:52 PM · 1 shell still running", "", "❯ ", "  1 shell"];
        let ended = ["⏺ Background command \"cargo test\" completed (exit code 0)", "", "❯ "];
        let spin = [ended[0], "", "✶ Reading…", "", "❯ "];

        // Not an agent (a shell script drawing the same): never a self turn.
        let (mut meta, mut at) = setup("/bin/sh");
        ticks(&mut meta, &shell, &mut at, 2);
        assert_eq!(bot_state(&meta), "idle");
        assert_eq!(ticks(&mut meta, &spin, &mut at, 2), 0);
        assert_eq!((bot_state(&meta), meta.turn.id), ("working", 0));

        // An agent whose shell ended too long ago: no self turn.
        let (mut meta, mut at) = setup("/opt/bin/claude");
        ticks(&mut meta, &shell, &mut at, 2);
        ticks(&mut meta, &ended, &mut at, 1);
        assert!(meta.task_ended.is_some(), "the shell left the footer: it ended");
        ticks(&mut meta, &ended, &mut at, SELF_WAKE_FOR.as_secs());
        assert!(meta.task_ended.is_none(), "forgotten after SELF_WAKE_FOR");
        assert_eq!(ticks(&mut meta, &spin, &mut at, 2), 0);
        assert_eq!((bot_state(&meta), meta.turn.id), ("working", 0), "too long after the shell ended");
        // Another shell ends, then the spinner: a self turn.
        ticks(&mut meta, &shell, &mut at, 4);
        ticks(&mut meta, &ended, &mut at, 1);
        assert_eq!(ticks(&mut meta, &spin, &mut at, 1), 0);
        assert_eq!((meta.turn.id, meta.turn.kind), (1, "self"));

        // With hooks: the hook says working, then reports the completion.
        // The self turn's end and that completion are one done.
        let (mut meta, mut at) = setup("/opt/bin/claude");
        ticks(&mut meta, &shell, &mut at, 2);
        ticks(&mut meta, &ended, &mut at, 1);
        activity::apply_hook(&mut meta.status, activity::Effect::ToolWorking);
        at += Duration::from_millis(500);
        assert!(!tick(&mut meta, &ended, at));
        assert_eq!((bot_state(&meta), meta.turn.id, meta.turn.kind), ("working", 1, "self"));
        activity::apply_hook(&mut meta.status, activity::Effect::TurnEnded);
        at += Duration::from_millis(500);
        assert!(tick(&mut meta, &ended, at), "the turn ended: one done");
        assert_eq!(meta.turn.done.map(|(by, _)| by), Some("hook"));
        assert_eq!(ticks(&mut meta, &ended, &mut at, 3), 0, "the completion is not a second done");
    }

    /// Text a background task left in the transcript ("Running in the
    /// background") is no sign that the task ended, and neither is a footer
    /// that still counts it: a spinner next to either (a redraw) is no turn,
    /// however often it comes. Only the footer's count dropping is an end,
    /// and that end opens one self turn: redraws after it open no other.
    #[test]
    fn background_text_on_screen_never_turns_a_redraw_into_a_turn() {
        let t0 = Instant::now();
        let mut meta = new_meta("/", &["claude".to_string()], Status::new(), 0);
        meta.lifecycle = Lifecycle::Running;
        meta.started_at = t0;
        tick(&mut meta, &["❯ "], t0 + Duration::from_millis(100));
        let mut at = t0 + SAMPLE_GRACE + STILL_FOR;
        let old = "Old output: Running in the background";

        // Idle with old background output in the transcript; a redraw with a
        // spinner next to it, again and again: no turn, no done.
        let stale = [old, "❯ "];
        assert_eq!(ticks(&mut meta, &stale, &mut at, 3), 0);
        assert!(meta.background, "the old text is noted");
        assert_eq!(bot_state(&meta), "idle");
        for _ in 0..3 {
            ticks(&mut meta, &[old, "✶ Redrawing…", "❯ "], &mut at, 2);
            assert_eq!(ticks(&mut meta, &stale, &mut at, 4), 0, "a redraw next to old background text is no turn");
        }
        assert_eq!(meta.turn.id, 0);

        // A shell still running (the footer counts it): a redraw is no turn,
        // nor is one after the footer was hidden for a moment.
        let footer = "  ⏵⏵ auto mode on · 1 shell · ↓ to manage";
        let running = [old, "❯ ", footer];
        assert_eq!(ticks(&mut meta, &running, &mut at, 4), 0);
        for hidden in [false, true] {
            if hidden {
                ticks(&mut meta, &stale, &mut at, 1);
                ticks(&mut meta, &running, &mut at, 1);
            }
            ticks(&mut meta, &[old, "✶ Redrawing…", "❯ ", footer], &mut at, 2);
            assert_eq!(ticks(&mut meta, &running, &mut at, 4), 0, "a redraw while the shell runs is no turn");
        }
        assert_eq!(meta.turn.id, 0);

        // The shell ends as the agent wakes up: "1 shell" leaves the footer
        // in the frame its spinner appears, as seen in the field. One self
        // turn, one done.
        let ended = "⏺ Background command \"cargo test\" completed (exit code 0)";
        ticks(&mut meta, &[old, ended, "✶ Reading…", "❯ ", "  ⏵⏵ auto mode on"], &mut at, 1);
        assert_eq!((bot_state(&meta), meta.turn.id, meta.turn.kind), ("working", 1, "self"));
        ticks(&mut meta, &[old, ended, "⏺ All 412 tests passed.", "✶ Reading…", "❯ ", "  ⏵⏵ auto mode on"], &mut at, 1);
        let fin = [old, ended, "⏺ All 412 tests passed.", "✻ Worked for 5s · done 10:57 PM", "❯ ", "  ⏵⏵ auto mode on"];
        assert_eq!(ticks(&mut meta, &fin, &mut at, 4), 1, "one done for the self turn");
        // Redraws after it, again and again: that task's end is spent.
        for _ in 0..3 {
            ticks(&mut meta, &[old, ended, "⏺ All 412 tests passed.", "✶ Redrawing…", "❯ ", "  ⏵⏵ auto mode on"], &mut at, 2);
            assert_eq!(ticks(&mut meta, &fin, &mut at, 4), 0, "a redraw after the self turn is no turn");
        }
        assert_eq!(meta.turn.id, 1, "one task's end, one self turn");
    }

    /// A turn is not over while its output still comes, even with its
    /// spinner gone for a moment and a background note on screen: the note
    /// says the agent may be free, not that it is (a tool's output, a
    /// partial redraw). Once that output has been still for STILL_FOR the
    /// turn is over: one done. So for a prompt's turn and for a self turn.
    #[test]
    fn a_turn_is_not_over_while_its_output_comes_with_the_spinner_gone() {
        let t0 = Instant::now();
        let mut meta = new_meta("/", &["/opt/bin/claude".to_string()], Status::new(), 0);
        meta.lifecycle = Lifecycle::Running;
        meta.started_at = t0;
        tick(&mut meta, &["❯ "], t0 + Duration::from_millis(100));
        let mut at = t0 + SAMPLE_GRACE + STILL_FOR;
        let note = "  ⎿  Running in the background (↓ to manage)";

        // A prompt's turn with a background task's note on screen: its
        // spinner goes while its output keeps coming.
        start_turn(&mut meta, "prompt");
        ticks(&mut meta, &[note, "✶ Pondering…", "❯ ", "  1 shell"], &mut at, 2);
        assert_eq!(bot_state(&meta), "working");
        for n in 0..8 {
            at += Duration::from_millis(500);
            let out = format!("Streaming result {n}");
            assert!(!tick(&mut meta, &[note, &out, "❯ ", "  1 shell"], at), "no done while output comes ({n})");
            assert_eq!(bot_state(&meta), "working", "still working ({n})");
        }
        // The output stops: idle after STILL_FOR, one done.
        let still = [note, "Streaming result 7", "❯ ", "  1 shell"];
        assert_eq!(ticks(&mut meta, &still, &mut at, 4), 1, "one done once the output stops");
        assert_eq!((bot_state(&meta), meta.turn.id, meta.turn.kind), ("idle", 1, "prompt"));
        assert_eq!(ticks(&mut meta, &still, &mut at, 4), 0);

        // The shell ends and the agent wakes up: the same for its own turn.
        let ended = "⏺ Background command \"cargo test\" completed (exit code 0)";
        ticks(&mut meta, &[note, "Streaming result 7", ended, "✶ Reading…", "❯ "], &mut at, 1);
        assert_eq!((bot_state(&meta), meta.turn.id, meta.turn.kind), ("working", 2, "self"));
        for n in 0..8 {
            at += Duration::from_millis(500);
            let out = format!("Result line {n}");
            assert!(!tick(&mut meta, &[note, "Streaming result 7", ended, &out, "❯ "], at), "no done while output comes ({n})");
            assert_eq!(bot_state(&meta), "working", "still working ({n})");
        }
        let still = [note, "Streaming result 7", ended, "Result line 7", "❯ "];
        assert_eq!(ticks(&mut meta, &still, &mut at, 4), 1, "one done once the output stops");
        assert_eq!((bot_state(&meta), meta.turn.id, meta.turn.kind), ("idle", 2, "self"));
        assert_eq!(ticks(&mut meta, &still, &mut at, 6), 0, "never twice");
    }

    /// A turn is not over when only its spinner is gone for a moment (a
    /// partial redraw), even after a working phase with no new output and
    /// with old background text on screen: the turn's last sign of work
    /// keeps it working for STILL_FOR, and the background note does not
    /// skip that. Once the spinner is gone for good, it is idle STILL_FOR
    /// after its last frame: one done. So for a self turn and a prompt's.
    #[test]
    fn a_spinner_gone_for_a_moment_does_not_end_a_turn() {
        let t0 = Instant::now();
        let mut meta = new_meta("/", &["claude".to_string()], Status::new(), 0);
        meta.lifecycle = Lifecycle::Running;
        meta.started_at = t0;
        tick(&mut meta, &["❯ "], t0 + Duration::from_millis(100));
        let mut at = t0 + SAMPLE_GRACE + STILL_FOR;
        let old = "Old output: Running in the background";

        // A shell runs, then ends as the agent wakes up: a self turn whose
        // spinner shows for 4 s with no new output.
        ticks(&mut meta, &[old, "❯ ", "  1 shell"], &mut at, 4);
        ticks(&mut meta, &[old, "Result 0", "✶ Reading…", "❯ "], &mut at, 4);
        assert_eq!((bot_state(&meta), meta.turn.kind), ("working", "self"));
        // A partial redraw drops only the spinner; the next frame goes on.
        at += Duration::from_millis(500);
        assert!(!tick(&mut meta, &[old, "Result 0", "❯ "], at), "one frame without the spinner is no end");
        assert_eq!(bot_state(&meta), "working");
        at += Duration::from_millis(500);
        assert!(!tick(&mut meta, &[old, "Result 1", "✶ Reading…", "❯ "], at));
        assert!(meta.turn.done.is_none(), "the turn goes on");
        // The spinner goes for good: idle STILL_FOR after its last frame.
        let fin = [old, "Result 1", "❯ "];
        assert_eq!(ticks(&mut meta, &fin, &mut at, 2), 0, "within STILL_FOR of the last sign");
        assert_eq!(bot_state(&meta), "working");
        assert_eq!(ticks(&mut meta, &fin, &mut at, 2), 1, "then idle: one done");
        assert_eq!((bot_state(&meta), meta.turn.id, meta.turn.kind), ("idle", 1, "self"));

        // A prompt's turn: the same.
        start_turn(&mut meta, "prompt");
        ticks(&mut meta, &[old, "Result 1", "✶ Pondering…", "❯ "], &mut at, 4);
        at += Duration::from_millis(500);
        assert!(!tick(&mut meta, &fin, at), "one frame without the spinner is no end");
        at += Duration::from_millis(500);
        assert!(!tick(&mut meta, &[old, "Result 2", "✶ Pondering…", "❯ "], at));
        let fin = [old, "Result 2", "❯ "];
        assert_eq!(ticks(&mut meta, &fin, &mut at, 2), 0, "within STILL_FOR of the last sign");
        assert_eq!(ticks(&mut meta, &fin, &mut at, 2), 1, "then idle: one done");
        assert_eq!((bot_state(&meta), meta.turn.id, meta.turn.kind), ("idle", 2, "prompt"));
    }

    /// A footer count that comes back contradicts the task's end it
    /// seemed to show, even when it comes back on a sample that only
    /// follows the count (typing echo, a resize redraw): the pending wake
    /// is cancelled, so a spinner redraw after it is no turn. Those samples
    /// hold back an end, never a cancellation.
    #[test]
    fn a_task_count_restored_while_typing_or_redrawing_cancels_the_wake() {
        for path in ["typing", "resize"] {
            let t0 = Instant::now();
            let mut meta = new_meta("/", &["claude".to_string()], Status::new(), 0);
            meta.lifecycle = Lifecycle::Running;
            meta.started_at = t0;
            tick(&mut meta, &["❯ "], t0 + Duration::from_millis(100));
            let mut at = t0 + SAMPLE_GRACE + STILL_FOR;
            let old = "Old output: Running in the background";
            let running = [old, "❯ ", "  1 shell"];
            ticks(&mut meta, &running, &mut at, 3);
            // The footer is hidden for a moment: that reads as the shell ending.
            ticks(&mut meta, &[old, "❯ "], &mut at, 1);
            assert!(meta.task_ended.is_some(), "{path}: the count dropped");
            // It comes back while the person types, or while the pane
            // redraws for a new size.
            if path == "typing" {
                meta.last_input = Some(at);
            } else {
                meta.resized = Some(at);
            }
            ticks(&mut meta, &running, &mut at, 1);
            assert!(meta.task_ended.is_none(), "{path}: the shell is counted again: no end");
            ticks(&mut meta, &running, &mut at, 2);
            // A spinner redraw with the shell still counted: no turn, no done.
            ticks(&mut meta, &[old, "✶ Redrawing…", "❯ ", "  1 shell"], &mut at, 1);
            assert_eq!(ticks(&mut meta, &running, &mut at, 4), 0, "{path}: no done");
            assert_eq!(meta.turn.id, 0, "{path}: no turn");
        }
    }

    fn alive(child: &mut std::process::Child) -> bool {
        child.try_wait().map(|status| status.is_none()).unwrap_or(false)
    }

    #[test]
    fn start_time_mismatch_is_never_signalled() {
        let mut child = sleeper();
        let pid = child.id() as i32;
        let start = ancestry::proc_info(pid).unwrap().start_sec;
        // The recorded start time stands for the process the pane started;
        // a different live process now holds that pid.
        let pane = test_pane(pid, start + 1000);
        assert!(!signal_live(&pane, libc::SIGKILL));
        let err = stop_process(&pane).unwrap_err();
        assert!(err.message.contains("not signalled"), "{}", err.message);
        thread::sleep(Duration::from_millis(100));
        assert!(alive(&mut child), "a mismatched pid was signalled");
        assert_ne!(lock_meta(&pane.meta).lifecycle, Lifecycle::Exited);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn reaped_or_exited_panes_are_never_signalled() {
        let mut child = sleeper();
        let pid = child.id() as i32;
        let start = ancestry::proc_info(pid).unwrap().start_sec;

        let reaped = test_pane(pid, start);
        lock_proc(&reaped.proc).reaped = true;
        assert!(!signal_live(&reaped, libc::SIGKILL));
        assert!(stop_process(&reaped).is_ok());

        let exited = test_pane(pid, start);
        lock_meta(&exited.meta).lifecycle = Lifecycle::Exited;
        assert!(stop_process(&exited).is_ok());

        thread::sleep(Duration::from_millis(100));
        assert!(alive(&mut child), "an exited pane's pid was signalled");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn live_matching_pane_is_stopped_and_reaped() {
        let child = sleeper();
        let pid = child.id() as i32;
        let start = ancestry::proc_info(pid).unwrap().start_sec;
        let pane = test_pane(pid, start);
        let code = stop_process(&pane).unwrap();
        assert_eq!(code, Some(128 + libc::SIGHUP));
        assert!(lock_proc(&pane.proc).reaped);
        assert_eq!(lock_meta(&pane.meta).lifecycle, Lifecycle::Exited);
        // A second stop on the reaped pane sends nothing.
        assert!(!signal_live(&pane, libc::SIGKILL));
        assert_eq!(stop_process(&pane).unwrap(), Some(128 + libc::SIGHUP));
        std::mem::forget(child);
    }

    #[test]
    fn try_reap_does_not_report_a_running_child() {
        let mut child = sleeper();
        let pid = child.id() as i32;
        let pane = test_pane(pid, 0);
        assert!(!try_reap(&pane));
        assert_eq!(mark_exited(&pane), None);
        assert_ne!(lock_meta(&pane.meta).lifecycle, Lifecycle::Exited);
        assert!(alive(&mut child));
        child.kill().unwrap();
        let start = Instant::now();
        while !try_reap(&pane) && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(mark_exited(&pane), Some(128 + libc::SIGKILL));
        assert_eq!(lock_meta(&pane.meta).lifecycle, Lifecycle::Exited);
        std::mem::forget(child);
    }

    fn done_record(pid: u32, start_sec: u64) -> Record {
        let mut status = Status::new();
        status.activity = Activity::Done;
        status.source = Source::Hook;
        status.completion_id = 3;
        status.acked_id = 2;
        status.session_id = "old-session".into();
        status.cwd = "/old".into();
        Record {
            last_pid: pid,
            start_sec,
            ..Record::new("agent", status)
        }
    }

    #[test]
    fn marks_restore_only_for_the_same_process() {
        let rec = done_record(4242, 100);
        let fresh = restore_status(Some(&rec), 5151, 200);
        assert_eq!(fresh, Status::new(), "a new process inherited marks");
        assert_eq!(restore_status(Some(&rec), 4242, 200), Status::new());
        assert_eq!(restore_status(Some(&rec), 5151, 100), Status::new());
        assert_eq!(restore_status(Some(&done_record(4242, 0)), 4242, 0), Status::new());
        assert_eq!(restore_status(None, 4242, 100), Status::new());
        let same = restore_status(Some(&rec), 4242, 100);
        assert_eq!(same.activity, Activity::Done);
        assert_eq!(same.session_id, "old-session");
        assert_eq!(same.completion_id, 3);
    }

    #[test]
    fn starting_promotes_to_running_after_grace() {
        let pane = test_pane(0, 0);
        {
            let mut meta = lock_meta(&pane.meta);
            meta.lifecycle = Lifecycle::Starting;
            meta.started_at = Instant::now();
        }
        assert_eq!(lock_meta(&pane.meta).lifecycle, Lifecycle::Starting);
        lock_meta(&pane.meta).started_at = Instant::now() - STARTING_GRACE;
        assert_eq!(lock_meta(&pane.meta).lifecycle, Lifecycle::Running);
    }

    #[test]
    fn history_reply_fits_the_response_cap() {
        let mut vt = Vt::new(vt::DEFAULT_COLS, vt::DEFAULT_ROWS);
        let line = format!("{}\r\n", "\"\\\u{20ac}".repeat(39));
        for _ in 0..3000 {
            vt.feed(line.as_bytes());
        }
        let (small, cut) = fit_lines(vt.history_lines(), 4096);
        assert!(cut);
        assert!(serde_json::to_vec(&small).unwrap().len() <= 4096);
        assert_eq!(small.last(), vt.history_lines().last(), "newest lines were dropped");
        let (lines, _) = fit_lines(vt.history_lines(), READ_BUDGET);
        let reply = json!({"id": 1, "result": {"lines": lines, "truncated": true}});
        assert!(serde_json::to_vec(&reply).unwrap().len() < MAX_RESPONSE_BYTES);
        let (all, cut) = fit_lines(vec!["a".into(), "b".into()], 1000);
        assert!(!cut);
        assert_eq!(all, vec!["a".to_string(), "b".to_string()]);
    }
}
#[cfg(test)]
mod turn_tests {
    use super::turn_end;

    #[test]
    fn a_turn_ends_confirmed_by_a_hook_or_guessed_from_the_screen() {
        assert_eq!(turn_end("idle", true, false, false, false), Some("screen"));
        assert_eq!(turn_end("idle", true, false, false, true), Some("hook"));
        assert_eq!(turn_end("idle", false, true, false, false), Some("hook"), "a hook completion");
        assert_eq!(turn_end("idle", false, false, true, false), Some("screen"), "changed and went still");
        assert_eq!(turn_end("idle", false, false, false, false), None, "the old idle before it started");
        assert_eq!(turn_end("working", true, false, false, true), None);
        assert_eq!(turn_end("waiting", true, false, false, false), None);
        assert_eq!(turn_end("exited", false, false, false, false), Some("exited"));
    }
}

#[cfg(test)]
mod answer_tests {
    #[test]
    fn the_selected_option_is_found_above_blank_rows() {
        let mut lines: Vec<String> = ["❯ count to 3", "│ Do you want to proceed? │", "│ ❯ 1. Yes │", "│   2. No  │", "  Enter to select"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        lines.extend(std::iter::repeat_n(String::new(), 40));
        let sel = |l: &[String]| crate::agentapi::question(l).and_then(|q| q.selected().map(str::to_string));
        assert_eq!(sel(&lines).as_deref(), Some("1"));
        assert_eq!(sel(&["  1. Yes".to_string(), "  2. No".to_string()]), None);
    }
}
