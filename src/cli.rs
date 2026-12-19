//! `bird` command line. Flags are parsed here; the daemon receives argv lists.

use crate::client::{self, call};
use crate::config;
use crate::error::{code, BirdError};
use crate::name;
use crate::runtime;
use serde_json::{json, Value};
use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

mod commands;
mod harness_cmd;
use commands::{find_command, Ctx};

struct Outcome {
    text: String,
    exit: i32,
}

pub fn entry() -> i32 {
    let args: Vec<String> = env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("bird {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if leading_command(&args) == Some("hook") {
        crate::hook::ingest(&hook_args(&args));
        return 0;
    }
    let json = json_flag(&args);
    match dispatch(&args) {
        Ok(outcome) => {
            emit(&outcome.text);
            outcome.exit
        }
        Err(err) => {
            if json {
                let body = json!({
                    "error": {"code": err.code, "message": err.message}
                });
                emit(&body.to_string());
            } else {
                let _ = writeln!(io::stderr(), "bird: {}", err.message);
            }
            1
        }
    }
}

fn emit(text: &str) {
    if text.is_empty() {
        return;
    }
    if text.ends_with('\n') {
        print!("{text}");
    } else {
        println!("{text}");
    }
}

/// The bot this call speaks for: `--bot ID` anywhere before `--`, else
/// `$BIRD_BOT`. Input commands pass it so a claim by another bot refuses
/// them; the inbox keeps a read cursor per bot.
static BOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

fn bot() -> Option<String> {
    BOT.get()
        .cloned()
        .flatten()
        .or_else(|| env::var("BIRD_BOT").ok().filter(|b| !b.is_empty()))
}

/// `params` plus `bot`, when there is one.
fn with_bot(mut params: Value) -> Value {
    if let Some(b) = bot() {
        params["bot"] = json!(b);
    }
    params
}

fn dispatch(args: &[String]) -> Result<Outcome, BirdError> {
    if args.is_empty() || is_help(args) {
        return Ok(Outcome {
            text: help_text(),
            exit: if args.is_empty() { 1 } else { 0 },
        });
    }
    let (left, right, has_dd) = split_double_dash(args);
    let json = left.iter().any(|arg| arg == "--json");
    let mut left: Vec<&str> = left
        .iter()
        .filter(|arg| **arg != "--json")
        .map(String::as_str)
        .collect();
    if let Some(at) = left.iter().position(|a| *a == "--bot") {
        let id = left.get(at + 1).copied().ok_or_else(|| usage("--bot takes a bot id"))?;
        if !crate::name::validate(id) {
            return Err(usage("--bot ID: [A-Za-z0-9._-], 1 to 64 characters"));
        }
        let _ = BOT.set(Some(id.to_string()));
        left.drain(at..at + 2);
    }
    let cmd = left.first().copied().unwrap_or("");
    let ctx = Ctx { args: &left[1..], right, has_dd, json };
    match find_command(cmd) {
        Some(def) => (def.run)(&ctx),
        None => Err(usage("unknown command")),
    }
}

fn cmd_run(args: &[&str], cmd: &[String], has_dd: bool, json: bool) -> Result<Outcome, BirdError> {
    let run_usage = "usage: bird run <name> [--cwd PATH] -- <cmd> [args...]\n       bird run --name <name> [--cwd PATH] -- <cmd> [args...]";
    if !has_dd || cmd.is_empty() {
        return Err(usage(run_usage));
    }
    let mut positional = None;
    let mut flagged = None;
    let mut cwd_arg = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--cwd" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --cwd path"))?;
                cwd_arg = Some(*value);
                index += 2;
            }
            "--name" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --name value"))?;
                if flagged.is_some() {
                    return Err(usage("--name given twice"));
                }
                flagged = Some(*value);
                index += 2;
            }
            other if index == 0 && positional.is_none() && !other.starts_with("--") => {
                positional = Some(other);
                index += 1;
            }
            _ => return Err(usage("unknown argument")),
        }
    }
    let name = match (positional, flagged) {
        (Some(_), Some(_)) => return Err(usage("give the name once: positional or --name")),
        (Some(name), None) | (None, Some(name)) => name,
        (None, None) => return Err(usage("missing pane name")),
    };
    validate_name(name)?;
    let cwd = match cwd_arg {
        Some(path) => runtime::absolute(Path::new(path)).map_err(|_| {
            BirdError::new(code::INVALID_REQUEST, "cwd is not usable")
        })?,
        None => env::current_dir().map_err(|_| {
            BirdError::new(code::INVALID_REQUEST, "cwd is not usable")
        })?,
    };
    let runtime_dir = prepared_runtime()?;
    let result = call(
        &runtime_dir,
        "pane.spawn",
        with_client_env(
            "pane.spawn",
            json!({
                "name": name,
                "cwd": cwd,
                "argv": cmd,
            }),
        ),
        Duration::from_secs(10),
    )?;
    if json {
        return Ok(ok(result.to_string()));
    }
    let pid = result.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(ok(format!("name: {name}\npid: {pid}")))
}

fn cmd_list(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if !args.is_empty() {
        return Err(usage("usage: bird list"));
    }
    let runtime_dir = observe_runtime()?;
    let result = call(&runtime_dir, "pane.list", json!({}), Duration::from_secs(10))?;
    let panes = result
        .get("panes")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if json_out {
        return Ok(ok(panes.to_string()));
    }
    let mut lines = Vec::new();
    if let Some(items) = panes.as_array() {
        for pane in items {
            let name = pane.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let pid = pane.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
            let lifecycle = pane.get("lifecycle").and_then(|v| v.as_str()).unwrap_or("");
            let activity = pane.get("activity").and_then(|v| v.as_str()).unwrap_or("");
            let source = pane.get("source").and_then(|v| v.as_str()).unwrap_or("");
            let confidence = pane.get("confidence").and_then(|v| v.as_str()).unwrap_or("");
            let cwd = pane.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            let cmd = pane.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
            lines.push(format!(
                "{name}\t{pid}\t{lifecycle}/{activity}\t{source}/{confidence}\t{cwd}\t{cmd}"
            ));
        }
    }
    Ok(ok(lines.join("\n")))
}

fn cmd_get(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let name = one_name(args, "usage: bird get <name>")?;
    let runtime_dir = observe_runtime()?;
    let result = call(
        &runtime_dir,
        "pane.get",
        json!({"name": name}),
        Duration::from_secs(10),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format_get(&result)))
}

fn cmd_read(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let mut name = None;
    let mut history = false;
    let mut screen = false;
    let mut lines = None;
    let mut since = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--since" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --since line"))?;
                since = Some(parse_u64(value, "since")?);
                index += 1;
            }
            "--history" => history = true,
            "--screen" => screen = true,
            "--lines" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --lines value"))?;
                lines = Some(parse_u64(value, "lines")?);
                index += 1;
            }
            other if name.is_none() && !other.starts_with('-') => name = Some(other),
            _ => return Err(usage("usage: bird read <name> [--lines N] [--history] [--screen] [--since LINE]")),
        }
        index += 1;
    }
    let name = name.ok_or_else(|| usage("missing pane name"))?;
    validate_name(name)?;
    let runtime_dir = observe_runtime()?;
    if let Some(since) = since {
        let result = call(
            &runtime_dir,
            "pane.lines",
            json!({"name": name, "since": since}),
            Duration::from_secs(10),
        )?;
        if json_out {
            return Ok(ok(result.to_string()));
        }
        let mut text = string_lines(&result["lines"]);
        text.push_str(&format!("\n[cursor {}]", result["cursor"]));
        return Ok(ok(text.trim_start_matches('\n').to_string()));
    }
    let result = call(
        &runtime_dir,
        "pane.read",
        json!({
            "name": name,
            "history": history,
            "screen": screen,
            "lines": lines,
        }),
        Duration::from_secs(10),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    let lines = result
        .get("lines")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    Ok(ok(lines))
}

fn cmd_attach(args: &[&str]) -> Result<Outcome, BirdError> {
    let attach_usage = "usage: bird attach <name> [--observe] [--cols N --rows N]";
    let mut name = None;
    let mut observe = false;
    let mut cols = None;
    let mut rows = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--observe" => observe = true,
            flag @ ("--cols" | "--rows") => {
                let value = args.get(index + 1).ok_or_else(|| usage(attach_usage))?;
                let n = parse_u64(value, &flag[2..])?;
                if n == 0 || n > crate::vt::MAX_DIM as u64 {
                    return Err(usage("size is out of range"));
                }
                if flag == "--cols" {
                    cols = Some(n as u16);
                } else {
                    rows = Some(n as u16);
                }
                index += 1;
            }
            other if name.is_none() && !other.starts_with('-') => name = Some(other),
            _ => return Err(usage(attach_usage)),
        }
        index += 1;
    }
    let name = name.ok_or_else(|| usage("missing pane name"))?;
    validate_name(name)?;
    let size = match (cols, rows) {
        (Some(c), Some(r)) => Some((c, r)),
        (None, None) => None,
        _ => return Err(usage("give both --cols and --rows")),
    };
    let runtime_dir = prepared_runtime()?;
    let exit = crate::attach::run(
        &runtime_dir,
        &crate::attach::Options { name, observe, size },
    )?;
    Ok(Outcome { text: String::new(), exit })
}

fn cmd_send(args: &[&str], text_parts: &[String], has_dd: bool, json_out: bool) -> Result<Outcome, BirdError> {
    if !has_dd {
        return Err(usage("usage: bird send <name> -- <text>"));
    }
    let name = one_name(args, "usage: bird send <name> -- <text>")?;
    if text_parts.is_empty() {
        return Err(usage("missing text"));
    }
    let text = join_text(text_parts);
    let runtime_dir = prepared_runtime()?;
    let result = call(
        &runtime_dir,
        "pane.send_text",
        with_bot(json!({"name": name, "text": text})),
        Duration::from_secs(10),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    let bytes = result.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(ok(format!("bytes: {bytes}")))
}

fn cmd_prompt(
    args: &[&str],
    right: &[String],
    has_dd: bool,
    json_out: bool,
) -> Result<Outcome, BirdError> {
    let mut name = None;
    let mut wait = false;
    let mut until = None;
    let mut timeout_ms = None;
    let mut words = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--wait" => wait = true,
            "--until" => {
                until = Some(
                    args.get(index + 1)
                        .ok_or_else(|| usage("missing --until state"))?
                        .to_string(),
                );
                index += 1;
            }
            "--timeout" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --timeout value (60s, 500ms, 2m)"))?;
                timeout_ms = Some(parse_duration_ms(value)?);
                index += 1;
            }
            other if name.is_none() && !other.starts_with('-') => name = Some(other),
            other if !other.starts_with('-') => words.push(other.to_string()),
            _ => return Err(usage("usage: bird prompt <name> [--wait] [--until STATE] [--timeout 60s] <text>")),
        }
        index += 1;
    }
    let name = name.ok_or_else(|| usage("missing pane name"))?;
    validate_name(name)?;
    let text = if has_dd {
        join_text(right)
    } else {
        words.join(" ")
    };
    if text.is_empty() {
        return Err(usage("missing text"));
    }
    let runtime_dir = prepared_runtime()?;
    // Agents get a prompt only between turns (the daemon checks). The bot
    // states (idle, waiting, settled) are awaited here, one poll at a time.
    if wait && bot_until(until.as_deref().unwrap_or("idle")) {
        let sent_ms = now_ms();
        let sent = call(
            &runtime_dir,
            "pane.prompt",
            with_bot(json!({"name": name, "text": text, "if_ready": true})),
            Duration::from_secs(10),
        )?;
        let until = until.unwrap_or_else(|| "idle".to_string());
        return bot_wait(&runtime_dir, name, &until, timeout_ms, sent_ms, sent["turn"].as_u64(), true, json_out);
    }
    let result = call(
        &runtime_dir,
        "pane.prompt",
        with_bot(json!({
            "name": name,
            "text": text,
            "wait": wait,
            "until": until,
            "timeout_ms": timeout_ms,
            "if_ready": true,
        })),
        Duration::from_millis(timeout_ms.unwrap_or(30_000) + 5_000),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format_state_or_bytes(&result)))
}

fn cmd_keys(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if args.is_empty() {
        return Err(usage("usage: bird keys <name> <KEY>..."));
    }
    let name = args[0];
    validate_name(name)?;
    if args.len() < 2 {
        return Err(usage("missing keys"));
    }
    let keys: Vec<&str> = args[1..].to_vec();
    let runtime_dir = prepared_runtime()?;
    let result = call(
        &runtime_dir,
        "pane.send_keys",
        with_bot(json!({"name": name, "keys": keys})),
        Duration::from_secs(10),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    let bytes = result.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(ok(format!("bytes: {bytes}")))
}

fn cmd_wait(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let mut name = None;
    let mut until = None;
    let mut timeout_ms = None;
    let mut turn = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--turn" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --turn id"))?;
                turn = Some(value.parse::<u64>().map_err(|_| usage("--turn takes the turn id from prompt or answer"))?);
                index += 1;
            }
            "--until" => {
                until = Some(
                    args.get(index + 1)
                        .ok_or_else(|| usage("missing --until state"))?
                        .to_string(),
                );
                index += 1;
            }
            "--timeout" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --timeout value (60s, 500ms, 2m)"))?;
                timeout_ms = Some(parse_duration_ms(value)?);
                index += 1;
            }
            other if name.is_none() && !other.starts_with('-') => name = Some(other),
            _ => return Err(usage("usage: bird wait <name> [--until STATE] [--turn ID] [--timeout 60s]")),
        }
        index += 1;
    }
    let name = name.ok_or_else(|| usage("missing pane name"))?;
    validate_name(name)?;
    let runtime_dir = observe_runtime()?;
    if turn.is_some() {
        let u = until.as_deref().unwrap_or("idle");
        if !bot_until(u) {
            return Err(usage("--turn works with --until idle, waiting or settled"));
        }
        return bot_wait(&runtime_dir, name, u, timeout_ms, 0, turn, true, json_out);
    }
    if let Some(u) = until.as_deref().filter(|u| bot_until(u)) {
        return bot_wait(&runtime_dir, name, u, timeout_ms, 0, None, false, json_out);
    }
    let result = call(
        &runtime_dir,
        "pane.wait",
        json!({
            "name": name,
            "until": until,
            "timeout_ms": timeout_ms,
        }),
        Duration::from_millis(timeout_ms.unwrap_or(30_000) + 5_000),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format_state_or_bytes(&result)))
}

/// `bird notify route add NAME --match GLOB --url URL [--secret-file PATH]`,
/// `route remove NAME`, `route list`: per-bot destinations by pane name.
/// Panes no route matches use notify.url. URLs are never printed.
fn notify_route(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let route_usage = "usage: bird notify route add NAME --match GLOB --url URL [--secret-file PATH] | bird notify route remove NAME | bird notify route list";
    let mut routes: Vec<Value> = crate::config::notify_object()["routes"].as_array().cloned().unwrap_or_default();
    match args {
        ["list"] | [] => {}
        ["remove", name] => {
            let before = routes.len();
            routes.retain(|r| r["name"] != *name);
            if routes.len() == before {
                return Err(BirdError::new(code::NOT_FOUND, "no route by that name"));
            }
            config::set_notify_key("routes", json!(routes))?;
        }
        ["add", name, rest @ ..] => {
            if !crate::name::validate(name) {
                return Err(usage("route names: [A-Za-z0-9._-], 1 to 64 characters"));
            }
            let mut pattern = None;
            let mut url = None;
            let mut secret = None;
            let mut i = 0;
            while i < rest.len() {
                let v = rest.get(i + 1).copied().ok_or_else(|| usage(route_usage))?;
                match rest[i] {
                    "--match" => pattern = Some(v),
                    "--url" => url = Some(v),
                    "--secret-file" => secret = Some(v),
                    _ => return Err(usage(route_usage)),
                }
                i += 2;
            }
            let (Some(pattern), Some(url)) = (pattern, url) else {
                return Err(usage(route_usage));
            };
            if !crate::notify::url_ok(url) {
                return Err(usage("the route url must be https (or http to 127.0.0.1)"));
            }
            routes.retain(|r| r["name"] != *name);
            let mut r = json!({"name": name, "match": pattern, "url": url});
            if let Some(sf) = secret {
                r["secret_file"] = json!(sf);
            }
            routes.push(r);
            config::set_notify_key("routes", json!(routes))?;
        }
        _ => return Err(usage(route_usage)),
    }
    let shown = crate::notify::Settings::load().describe_routes();
    if json_out {
        return Ok(ok(shown.to_string()));
    }
    let lines: Vec<String> = shown
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| format!("{}: {} -> url {}, secret {}", r["name"].as_str().unwrap_or(""), r["match"].as_str().unwrap_or(""), r["url"].as_str().unwrap_or(""), r["secret"].as_str().unwrap_or("")))
        .collect();
    Ok(ok(if lines.is_empty() { "no routes: every event goes to notify.url".into() } else { lines.join("\n") }))
}

/// `bird claim NAME --bot ID [--ttl 30m]`, `bird claim NAME --release
/// [--force]`: a bot's lease on a pane.
fn cmd_claim(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let claim_usage = "usage: bird claim <name> --bot ID [--ttl 30m] | bird claim <name> --release [--bot ID] [--force]";
    let mut name = None;
    let mut ttl = None;
    let mut release = false;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--ttl" => {
                ttl = Some(parse_duration_ms(args.get(i + 1).ok_or_else(|| usage(claim_usage))?)?);
                i += 1;
            }
            "--release" => release = true,
            "--force" => force = true,
            other if name.is_none() && !other.starts_with('-') => name = Some(other),
            _ => return Err(usage(claim_usage)),
        }
        i += 1;
    }
    let name = name.ok_or_else(|| usage(claim_usage))?;
    validate_name(name)?;
    if !release && bot().is_none() {
        return Err(usage("a claim needs --bot ID (or BIRD_BOT)"));
    }
    let runtime_dir = observe_runtime()?;
    let mut params = with_bot(json!({"name": name, "release": release, "force": force}));
    if let Some(t) = ttl {
        params["ttl_ms"] = json!(t);
    }
    let result = call(&runtime_dir, "pane.claim", params, Duration::from_secs(10))?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(match result["claim"]["bot"].as_str() {
        Some(b) => format!("{name}: claimed by {b} for {}s", result["claim"]["until_ms"].as_u64().unwrap_or(0).saturating_sub(now_ms()) / 1000),
        None => format!("{name}: not claimed"),
    }))
}

/// `bird notify test` sends a test event now; `bird notify [--agent NAME]
/// <text>` sends a note (event `notify`), named after the pane it runs in
/// unless `--agent` says otherwise.
fn cmd_notify(args: &[&str], right: &[String], has_dd: bool, json_out: bool) -> Result<Outcome, BirdError> {
    let notify_usage = "usage: bird notify <text> [--agent NAME] | bird notify on|off|status|test | bird notify replay --since N";
    if !has_dd {
        match args {
            ["on"] | ["off"] | ["status"] => return notify_switch(args[0], json_out),
            _ => {}
        }
    }
    if !has_dd && args.first() == Some(&"route") {
        return notify_route(&args[1..], json_out);
    }
    if !has_dd && args.first() == Some(&"replay") {
        let replay_usage = "usage: bird notify replay --since N [--json]";
        let since = match args {
            ["replay", "--since", n] => n.parse::<u64>().map_err(|_| usage(replay_usage))?,
            _ => return Err(usage(replay_usage)),
        };
        let runtime_dir = prepared_runtime()?;
        let result = call(&runtime_dir, "notify.replay", json!({"since": since}), Duration::from_secs(10))?;
        if json_out {
            return Ok(ok(result.to_string()));
        }
        return Ok(ok(format!("queued {} inbox entries for the webhook", result["queued"])));
    }
    if args == ["test"] && !has_dd {
        let runtime_dir = prepared_runtime()?;
        let result = call(&runtime_dir, "notify.test", json!({}), Duration::from_secs(25))?;
        if json_out {
            return Ok(ok(result.to_string()));
        }
        let mut line = format!("sent: http {}", result["status"]);
        if result["enabled"] == false {
            line.push_str("\nnotify is off: events are not sent until bird notify on");
        }
        return Ok(ok(line));
    }
    let mut agent = None;
    let mut words: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--agent" => {
                agent = Some(*args.get(index + 1).ok_or_else(|| usage(notify_usage))?);
                index += 1;
            }
            other if !other.starts_with("--") => words.push(other.to_string()),
            _ => return Err(usage(notify_usage)),
        }
        index += 1;
    }
    let text = if has_dd { join_text(right) } else { words.join(" ") };
    if text.trim().is_empty() {
        return Err(usage(notify_usage));
    }
    let params = json!({"text": text, "agent": agent});
    // Inside a pane, BIRD_SOCKET names the daemon that runs it (as for
    // `bird hook`), so the note goes there and is named after this pane.
    let pane_socket = env::var_os("BIRD_SOCKET")
        .filter(|v| !v.is_empty() && env::var_os("BIRD_RUNTIME_DIR").is_none());
    let result = match pane_socket {
        Some(sock) => client::call_socket(Path::new(&sock), "notify.send", params, Duration::from_secs(10))?,
        None => call(&prepared_runtime()?, "notify.send", params, Duration::from_secs(10))?,
    };
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok("queued".to_string()))
}

/// `bird notify on|off|status`. The switch lives in the config file; birdd
/// reads it on every event, so no restart is needed. `on` refuses unless the
/// url and the secret are usable. Status never shows the url or the secret.
fn notify_switch(action: &str, json_out: bool) -> Result<Outcome, BirdError> {
    match action {
        "on" => {
            crate::notify::Settings::load()
                .ready()
                .map_err(|why| BirdError::new(code::UNAVAILABLE, format!("notify stays off: {why}")))?;
            config::set_notify_key("enabled", json!(true))?;
        }
        "off" => config::set_notify_key("enabled", json!(false))?,
        _ => {}
    }
    let mut status = crate::notify::Settings::load().status();
    let delivery = crate::inbox::dir().map(|d| crate::outbox::status(&d, now_ms())).unwrap_or(Value::Null);
    status["delivery"] = delivery.clone();
    if json_out {
        return Ok(ok(status.to_string()));
    }
    let mut text = format!(
        "notify: {}\nurl: {}\nsecret: {}",
        if status["enabled"] == true { "on" } else { "off" },
        status["url"].as_str().unwrap_or(""),
        status["secret"].as_str().unwrap_or(""),
    );
    if delivery.is_object() {
        let ago = |key: &str| delivery[key].as_u64().map(|ms| format!("{}s ago", now_ms().saturating_sub(ms) / 1000)).unwrap_or_else(|| "never".into());
        text.push_str(&format!(
            "\ndelivery: {} (queued {}, of which questions {}; sent {}, retried {}, dropped {})\nlast ok: {}",
            if delivery["ok"] == true { "ok" } else { "failing" },
            delivery["queued"],
            delivery["queued_waiting"],
            delivery["sent"],
            delivery["retried"],
            delivery["dropped"],
            ago("last_ok_ms"),
        ));
        if let Some(err) = delivery["last_error"].as_str() {
            text.push_str(&format!("\nlast error: {err} ({})", ago("last_error_ms")));
        }
    }
    Ok(ok(text))
}

// Inbox: what birdd recorded, read from its files. See inbox.rs. ------------

const INBOX_USAGE: &str = "usage: bird inbox [--since N | --unread] [--limit N] [--wait 25s] [--bot ID] | bird inbox ack N [--bot ID] | bird inbox clear [<agent>] | bird inbox on|off|status";

/// `bird inbox on|off|status`, `bird inbox ack N`, and the read: entries
/// after `--since N` (or after the acknowledged number with `--unread`; the
/// newest `--limit` with neither). Reads the files, so it works whether or
/// not birdd runs, and while the inbox is off.
fn cmd_inbox(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let dir = crate::inbox::dir()?;
    match args {
        ["on"] | ["off"] | ["status"] => {
            match args[0] {
                "on" => config::set_inbox_key("enabled", json!(true))?,
                "off" => config::set_inbox_key("enabled", json!(false))?,
                _ => {}
            }
            let st = crate::inbox::status(&dir, &crate::inbox::Settings::load());
            if json_out {
                return Ok(ok(st.to_string()));
            }
            return Ok(ok(format!(
                "inbox: {}\nlatest: {}\nacked: {}\nunread: {}\nkept: {} (max {})",
                if st["enabled"] == true { "on" } else { "off" },
                st["latest"],
                st["acked"],
                st["unread"],
                st["kept"],
                st["max_entries"],
            )));
        }
        ["ack", n] => {
            let n = parse_u64(n, "the number")?;
            let acked = match bot() {
                Some(b) => crate::inbox::ack_by(&dir, &b, n)?,
                None => crate::inbox::ack(&dir, n)?,
            };
            if json_out {
                let mut v = json!({"acked": acked});
                if let Some(b) = bot() {
                    v["bot"] = json!(b);
                }
                return Ok(ok(v.to_string()));
            }
            return Ok(ok(format!("acked: {acked}")));
        }
        ["ack", ..] => return Err(usage(INBOX_USAGE)),
        ["clear"] | ["clear", _] => {
            let agents = args.get(1).map(|agent| inbox_agent_keys(agent));
            let (cleared, latest) = crate::inbox::clear(&dir, agents.as_deref())?;
            if json_out {
                return Ok(ok(json!({"cleared": cleared, "latest": latest}).to_string()));
            }
            return Ok(ok(format!("cleared: {cleared}")));
        }
        ["clear", ..] => return Err(usage(INBOX_USAGE)),
        _ => {}
    }
    let mut since = None;
    let mut unread = false;
    let mut limit = None;
    let mut wait_ms = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--since" => {
                let v = args.get(index + 1).ok_or_else(|| usage(INBOX_USAGE))?;
                since = Some(parse_u64(v, "--since")?);
                index += 2;
            }
            "--wait" => {
                let v = args.get(index + 1).ok_or_else(|| usage(INBOX_USAGE))?;
                wait_ms = Some(parse_duration_ms(v)?.min(120_000));
                index += 2;
            }
            "--limit" => {
                let v = args.get(index + 1).ok_or_else(|| usage(INBOX_USAGE))?;
                let n = parse_u64(v, "--limit")?;
                if n == 0 {
                    return Err(usage("--limit must be at least 1"));
                }
                limit = Some(n.min(1000) as usize);
                index += 2;
            }
            "--unread" => {
                unread = true;
                index += 1;
            }
            _ => return Err(usage(INBOX_USAGE)),
        }
    }
    if unread && since.is_some() {
        return Err(usage("give --since or --unread, not both"));
    }
    let since = match (since, unread) {
        (Some(n), _) => n,
        (None, true) => match bot() {
            Some(b) => crate::inbox::acked_by(&dir, &b),
            None => crate::inbox::acked(&dir),
        },
        (None, false) => {
            // The newest N kept entries, counted by entry, not by number:
            // after a clear or prune `latest` can be far above the kept ones.
            let entries = crate::inbox::read_entries(&dir);
            let n = limit.unwrap_or(20).max(1);
            entries
                .len()
                .checked_sub(n)
                .and_then(|first| entries[first]["seq"].as_u64())
                .map_or(0, |seq| seq.saturating_sub(1))
        }
    };
    let mut result = crate::inbox::query(&dir, since, limit.unwrap_or(100));
    // --wait: a short long-poll. Returns as soon as an entry above `since`
    // arrives, or empty when the time is up; call again with the same
    // --since (or the last seq) to resume.
    if let Some(ms) = wait_ms {
        let start = std::time::Instant::now();
        while result["entries"].as_array().is_some_and(|e| e.is_empty()) && start.elapsed() < Duration::from_millis(ms) {
            std::thread::sleep(Duration::from_millis(250));
            result = crate::inbox::query(&dir, since, limit.unwrap_or(100));
        }
        if result["entries"].as_array().is_some_and(|e| e.is_empty()) {
            result["timed_out"] = json!(true);
        }
    }
    result["enabled"] = json!(crate::inbox::Settings::load().enabled);
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format_inbox(&result)))
}

/// What `bird inbox clear <agent>` matches: the word itself (a pane name
/// or id), plus the pane's id and current name when a running birdd knows
/// it, so entries recorded before a rename go too. Never starts birdd.
fn inbox_agent_keys(agent: &str) -> Vec<String> {
    let mut keys = vec![agent.to_string()];
    if let Ok(runtime_dir) = runtime::runtime_dir() {
        if client::try_hello(&runtime_dir).is_ok() {
            if let Ok(pane) = call(&runtime_dir, "pane.get", json!({"name": agent}), Duration::from_secs(5)) {
                for key in ["id", "name"] {
                    if let Some(v) = pane[key].as_str().filter(|v| !v.is_empty()) {
                        keys.push(v.to_string());
                    }
                }
            }
        }
    }
    keys
}

fn format_inbox(result: &Value) -> String {
    let mut lines = vec![format!(
        "inbox: {}  latest: {}  acked: {}",
        if result["enabled"] == true { "on" } else { "off" },
        result["latest"],
        result["acked"]
    )];
    if result["gap"] == true {
        lines.push("(older entries were trimmed)".to_string());
    }
    for entry in result["entries"].as_array().into_iter().flatten() {
        let name = entry["name"].as_str().unwrap_or("-");
        let agent = entry["agent"].as_str().map(|a| format!(" ({a})")).unwrap_or_default();
        let text = entry["text"].as_str().unwrap_or("").replace('\n', " ");
        lines.push(format!(
            "#{} {} {name}{agent} {}: {}",
            entry["seq"],
            clock(entry["ts"].as_u64().unwrap_or(0)),
            entry["kind"].as_str().unwrap_or(""),
            text.trim()
        ));
        if let Some(options) = entry["question"]["options"].as_array() {
            let opts: Vec<String> = options
                .iter()
                .map(|o| format!("{}) {}", o[0], o[1].as_str().unwrap_or("")))
                .collect();
            if !opts.is_empty() {
                lines.push(format!("    {}", opts.join("  ")));
            }
        }
    }
    if result["more"] == true {
        lines.push("(more: page with --since)".to_string());
    }
    lines.join("\n")
}

/// Local `YYYY-MM-DD HH:MM:SS` for Unix milliseconds.
fn clock(ms: u64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return ms.to_string();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

// Bot commands: one-shot, compact JSON, safe to poll. See AGENTS.md. --------

/// `--until` values awaited by polling `pane.state`: `idle` (also returns
/// when the agent asks a question or exits), `waiting`, and `settled`
/// (same as idle).
fn bot_until(until: &str) -> bool {
    matches!(until, "idle" | "waiting" | "settled")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Default wait: under a bot's ~30 s per-call budget.
const BOT_WAIT_MS: u64 = 25_000;

/// Poll `pane.state` until `until` holds or `timeout_ms` passes, then
/// answer with the state, the question when waiting, and (`with_reply`) the
/// reply so far. A timeout is not an error: `timed_out` is set and the bot
/// checks again later. `sent_ms`: a prompt or answer just went out, so for
/// the first 2 s a stale `idle` or `waiting` does not count.
#[allow(clippy::too_many_arguments)]
fn bot_wait(
    runtime_dir: &std::path::Path,
    name: &str,
    until: &str,
    timeout_ms: Option<u64>,
    sent_ms: u64,
    turn: Option<u64>,
    with_reply: bool,
    json_out: bool,
) -> Result<Outcome, BirdError> {
    let limit = Duration::from_millis(timeout_ms.unwrap_or(BOT_WAIT_MS));
    let start = std::time::Instant::now();
    let mut state;
    loop {
        state = call(runtime_dir, "pane.state", json!({"name": name}), Duration::from_secs(10))?;
        let word = state["state"].as_str().unwrap_or("unknown");
        let settled = match until {
            "waiting" => matches!(word, "waiting" | "exited"),
            _ => matches!(word, "idle" | "waiting" | "exited"),
        };
        // Right after input the screen may still show the old idle box or
        // the question just answered: give the agent 2 s to move on.
        // With a turn id (from the daemon), idle counts only once that turn
        // is over: no grace period, and no early idle from a still screen.
        let turn_now = state["turn"]["id"].as_u64();
        let settled = match (turn, turn_now) {
            (Some(want), Some(now)) if until != "waiting" => {
                matches!(word, "waiting" | "exited") || now > want || (now == want && state["turn"]["done"] == true)
            }
            _ => settled,
        };
        let grace = turn.is_none()
            && sent_ms != 0
            && matches!(word, "idle" | "waiting")
            && start.elapsed() < Duration::from_secs(2);
        if settled && !grace {
            break;
        }
        if start.elapsed() >= limit {
            state["timed_out"] = json!(true);
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if with_reply {
        if let Ok(reply) = call(runtime_dir, "pane.reply", json!({"name": name}), Duration::from_secs(10)) {
            let mut text = reply["reply"].as_str().unwrap_or("").to_string();
            if let Some(q) = state.get("question").and_then(|q| q["text"].as_str()) {
                text = crate::agentapi::before_question(&text, q);
            }
            state["reply"] = json!(text);
        }
    }
    // Hook-era fields (activity, completion_id) for older callers.
    if let Ok(full) = call(runtime_dir, "pane.get", json!({"name": name}), Duration::from_secs(10)) {
        for key in ["activity", "lifecycle", "completion_id", "acked_id", "source"] {
            if let Some(v) = full.get(key) {
                state[key] = v.clone();
            }
        }
    }
    if json_out {
        return Ok(ok(state.to_string()));
    }
    Ok(ok(format_bot_state(&state)))
}

fn string_lines(value: &Value) -> String {
    value
        .as_array()
        .map(|items| items.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n"))
        .unwrap_or_default()
}

fn format_bot_state(state: &Value) -> String {
    let mut out = format!(
        "{}: {}",
        state["name"].as_str().unwrap_or(""),
        state["state"].as_str().unwrap_or("unknown")
    );
    if state.get("timed_out").is_some() {
        out.push_str(" (timed out)");
    }
    if let Some(q) = state.get("question").filter(|q| !q.is_null()) {
        out.push_str(&format!("\n{}", q["text"].as_str().unwrap_or("")));
        for opt in q["options"].as_array().into_iter().flatten() {
            out.push_str(&format!("\n  {}. {}", opt[0], opt[1].as_str().unwrap_or("")));
        }
    }
    if let Some(reply) = state.get("reply").and_then(|r| r.as_str()).filter(|r| !r.is_empty()) {
        out.push_str(&format!("\n{reply}"));
    }
    out
}

/// `$HOME/x` as `~/x`: shorter, and no home path in bot output.
fn short_path(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && (path == home || path.starts_with(&format!("{home}/"))) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    }
}

/// `bird agents`: every pane as `{name, agent, state, cwd}`.
fn cmd_agents(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if !args.is_empty() {
        return Err(usage("usage: bird agents [--json]"));
    }
    let runtime_dir = observe_runtime()?;
    let result = call(&runtime_dir, "pane.list", json!({}), Duration::from_secs(10))?;
    let agents: Vec<Value> = result["panes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            json!({
                "name": p["name"],
                "agent": p["agent"],
                "state": crate::agentapi::state_word(
                    p["lifecycle"].as_str().unwrap_or(""),
                    p["activity"].as_str().unwrap_or(""),
                ),
                "cwd": short_path(p["cwd"].as_str().unwrap_or("")),
                "model": p["model"],
                "context_left": p["context_left"],
            })
        })
        .collect();
    if json_out {
        return Ok(ok(Value::Array(agents).to_string()));
    }
    Ok(ok(agents
        .iter()
        .map(|a| {
            format!(
                "{}\t{}\t{}\t{}",
                a["name"].as_str().unwrap_or(""),
                a["state"].as_str().unwrap_or(""),
                a["agent"].as_str().unwrap_or("-"),
                a["cwd"].as_str().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")))
}

/// `bird state NAME`: `{name, agent, state, cursor}` plus `question` while waiting.
fn cmd_state(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let name = one_name(args, "usage: bird state <name> [--json]")?;
    let runtime_dir = observe_runtime()?;
    let result = call(&runtime_dir, "pane.state", json!({"name": name}), Duration::from_secs(10))?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format_bot_state(&result)))
}

/// `bird reply NAME`: the answer to the last prompt sent through Bird.
fn cmd_reply(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let name = one_name(args, "usage: bird reply <name> [--json]")?;
    let runtime_dir = observe_runtime()?;
    let result = call(&runtime_dir, "pane.reply", json!({"name": name}), Duration::from_secs(10))?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format_bot_state(&result)))
}

/// `bird pending`: agents waiting for an answer, with their questions.
fn cmd_pending(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if !args.is_empty() {
        return Err(usage("usage: bird pending [--json]"));
    }
    let runtime_dir = observe_runtime()?;
    let result = call(&runtime_dir, "pane.pending", json!({}), Duration::from_secs(10))?;
    let pending = result["pending"].clone();
    if json_out {
        return Ok(ok(pending.to_string()));
    }
    Ok(ok(pending
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let mut item = p.clone();
            item["state"] = json!("waiting");
            format_bot_state(&item)
        })
        .collect::<Vec<_>>()
        .join("\n\n")))
}

/// `bird answer NAME CHOICE|--text TEXT [--question ID] [--wait [--until
/// idle|waiting]] [--timeout 60s]`: answer the question the agent waits on.
fn cmd_answer(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let answer_usage = "usage: bird answer <name> <number|key|label>[,more] | --text \"...\" [--question ID] [--wait] [--until idle|waiting] [--timeout 60s] [--json]";
    let mut words = Vec::new();
    let mut wait = false;
    let mut until = None;
    let mut timeout_ms = None;
    let mut text = None;
    let mut question = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--wait" => wait = true,
            "--until" => {
                until = Some(args.get(index + 1).ok_or_else(|| usage(answer_usage))?.to_string());
                index += 1;
            }
            "--timeout" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --timeout value (60s, 500ms, 2m)"))?;
                timeout_ms = Some(parse_duration_ms(value)?);
                index += 1;
            }
            "--text" => {
                text = Some(args.get(index + 1).ok_or_else(|| usage(answer_usage))?.to_string());
                index += 1;
            }
            "--question" => {
                question = Some(args.get(index + 1).ok_or_else(|| usage(answer_usage))?.to_string());
                index += 1;
            }
            other if !other.starts_with("--") => words.push(other),
            _ => return Err(usage(answer_usage)),
        }
        index += 1;
    }
    let (name, choice) = match (&words[..], &text) {
        ([name, choice], None) => (*name, Some(*choice)),
        ([name], Some(_)) => (*name, None),
        _ => return Err(usage(answer_usage)),
    };
    validate_name(name)?;
    let runtime_dir = prepared_runtime()?;
    let sent_ms = now_ms();
    let mut params = json!({"name": name});
    if let Some(c) = choice {
        params["choice"] = json!(c);
    }
    if let Some(t) = &text {
        params["text"] = json!(t);
    }
    if let Some(q) = &question {
        params["question"] = json!(q);
    }
    let answered = call(&runtime_dir, "pane.answer", with_bot(params), Duration::from_secs(15))?;
    if !wait {
        if json_out {
            return Ok(ok(answered.to_string()));
        }
        let mut line = format!(
            "{name}: chose {} {}",
            answered["chose"].to_string().trim_matches('"'),
            answered["label"].as_str().unwrap_or("")
        );
        if let Some(w) = answered["warning"].as_str() {
            line.push_str(&format!("\nwarning: {w}"));
        }
        return Ok(ok(line));
    }
    let until = until.unwrap_or_else(|| "idle".to_string());
    if !bot_until(&until) {
        return Err(usage(answer_usage));
    }
    let mut out = bot_wait(&runtime_dir, name, &until, timeout_ms, sent_ms, answered["turn"].as_u64(), true, true)?;
    let mut state: Value = serde_json::from_str(&out.text).unwrap_or(Value::Null);
    for key in ["chose", "label", "advanced", "warning"] {
        if !answered[key].is_null() {
            state[key] = answered[key].clone();
        }
    }
    state["answered"] = answered["question"].clone();
    out.text = if json_out { state.to_string() } else { format_bot_state(&state) };
    Ok(out)
}

/// `bird events [--since CURSOR] [--wait 25s]`: state changes since a cursor
/// from an earlier call, and the next cursor. `--wait` polls until one
/// arrives (or that much time passes).
fn cmd_events(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let events_usage = "usage: bird events [--since CURSOR] [--wait 25s] [--json]";
    let mut since = None;
    let mut wait_ms = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--since" => {
                since = Some(args.get(index + 1).ok_or_else(|| usage(events_usage))?.to_string());
                index += 1;
            }
            "--wait" => {
                let value = args.get(index + 1).ok_or_else(|| usage(events_usage))?;
                wait_ms = Some(parse_duration_ms(value)?);
                index += 1;
            }
            _ => return Err(usage(events_usage)),
        }
        index += 1;
    }
    let runtime_dir = observe_runtime()?;
    let start = std::time::Instant::now();
    let result = loop {
        let result = call(&runtime_dir, "events.list", json!({"since": since}), Duration::from_secs(10))?;
        let empty = result["events"].as_array().is_none_or(|e| e.is_empty());
        let waited = start.elapsed() >= Duration::from_millis(wait_ms.unwrap_or(0));
        if !empty || waited || since.is_none() {
            break result;
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    if json_out {
        return Ok(ok(result.to_string()));
    }
    let mut out: Vec<String> = result["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            format!(
                "{} {} {} -> {}",
                e["seq"],
                e["name"].as_str().unwrap_or(""),
                e["from"].as_str().unwrap_or("-"),
                e["to"].as_str().unwrap_or("")
            )
        })
        .collect();
    out.push(format!("[cursor {}]", result["cursor"].as_str().unwrap_or("")));
    Ok(ok(out.join("\n")))
}

fn cmd_seen(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if args == ["--all"] {
        let runtime_dir = observe_runtime()?;
        let result = call(
            &runtime_dir,
            "pane.seen_all",
            json!({}),
            Duration::from_secs(10),
        )?;
        if json_out {
            return Ok(ok(result.to_string()));
        }
        let count = result.get("seen").and_then(|v| v.as_u64()).unwrap_or(0);
        return Ok(ok(format!("seen: {count}")));
    }
    let usage_text = "usage: bird seen <name> [--id N] | bird seen --all";
    let mut name = None;
    let mut given_id = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--id" => {
                let value = args.get(index + 1).ok_or_else(|| usage("missing --id value"))?;
                given_id = Some(parse_u64(value, "id")?);
                index += 1;
            }
            other if name.is_none() && !other.starts_with('-') => name = Some(other),
            _ => return Err(usage(usage_text)),
        }
        index += 1;
    }
    let name = name.ok_or_else(|| usage(usage_text))?;
    validate_name(name)?;
    let runtime_dir = observe_runtime()?;
    // With --id, acknowledge exactly the completion the caller observed, so
    // a newer completion that arrived since is left standing. Without it,
    // acknowledge whatever is current right now.
    let id = match given_id {
        Some(id) => id,
        None => {
            let current = call(
                &runtime_dir,
                "pane.get",
                json!({"name": name}),
                Duration::from_secs(10),
            )?;
            current
                .get("completion_id")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        }
    };
    let result = call(
        &runtime_dir,
        "pane.seen",
        json!({"name": name, "completion_id": id}),
        Duration::from_secs(10),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format_state_or_bytes(&result)))
}

fn cmd_rename(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if let ["--self", new] = args {
        return rename_self(new, json_out);
    }
    let [old, new] = args else {
        return Err(usage("usage: bird rename <old> <new>"));
    };
    validate_name(old)?;
    validate_name(new)?;
    let runtime_dir = observe_runtime()?;
    let result = call(
        &runtime_dir,
        "pane.rename",
        json!({"name": old, "new_name": new}),
        Duration::from_secs(10),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format!("renamed: {old} -> {new}\n{}", format_state_or_bytes(&result))))
}

/// `bird rename --self NEW`: inside a Bird pane, rename that pane. The
/// daemon checks the caller really runs in it (process ancestry, and
/// `BIRD_PANE` when set).
fn rename_self(new: &str, json_out: bool) -> Result<Outcome, BirdError> {
    validate_name(new)?;
    let mut params = json!({"self": true, "new_name": new});
    if let Some(id) = env::var_os("BIRD_PANE").filter(|v| !v.is_empty()) {
        params["pane_id"] = json!(id.to_string_lossy());
    }
    let pane_socket = env::var_os("BIRD_SOCKET")
        .filter(|v| !v.is_empty() && env::var_os("BIRD_RUNTIME_DIR").is_none());
    let result = match pane_socket {
        Some(sock) => client::call_socket(Path::new(&sock), "pane.rename", params, Duration::from_secs(10))?,
        None => call(&observe_runtime()?, "pane.rename", params, Duration::from_secs(10))?,
    };
    if json_out {
        return Ok(ok(result.to_string()));
    }
    let old = result["old_name"].as_str().unwrap_or("");
    Ok(ok(format!("renamed: {old} -> {new}")))
}

/// `bird config notify.KEY VALUE`: url (or off), secret_file, events
/// (comma list), hold_s, agent_gap_s, max_per_hour.
fn set_notify(key: &str, value: &str) -> Result<(), BirdError> {
    let bad = || usage("usage: bird config notify.url URL|off | notify.secret_file PATH | notify.events waiting,done,exited,notify | notify.hold_s N | notify.agent_gap_s N | notify.max_per_hour N");
    let value = match key {
        "url" if value == "off" => Value::Null,
        "url" => {
            if !crate::notify::url_ok(value) {
                return Err(usage("notify.url must be https (or http to 127.0.0.1)"));
            }
            json!(value)
        }
        "secret_file" if !value.is_empty() => json!(value),
        "events" => {
            let events: Vec<&str> = value.split(',').map(str::trim).filter(|e| !e.is_empty()).collect();
            if events.iter().any(|e| !crate::notify::DEFAULT_EVENTS.contains(e)) {
                return Err(usage("notify.events takes waiting, done, exited, notify"));
            }
            json!(events)
        }
        "hold_s" | "agent_gap_s" => {
            let n: f64 = value.parse().map_err(|_| bad())?;
            if !n.is_finite() || n < 0.0 {
                return Err(bad());
            }
            json!(n)
        }
        "max_per_hour" => json!(value.parse::<u64>().map_err(|_| bad())?),
        _ => return Err(bad()),
    };
    config::set_notify_key(key, value)
}

/// `bird config inbox.max_entries N` (the switch is `bird inbox on|off`).
fn set_inbox(key: &str, value: &str) -> Result<(), BirdError> {
    let bad = || {
        usage(&format!(
            "usage: bird config inbox.max_entries N ({} to {}); the switch is bird inbox on|off",
            crate::inbox::MIN_MAX_ENTRIES,
            crate::inbox::MAX_MAX_ENTRIES
        ))
    };
    match key {
        "max_entries" => {
            let n: usize = value.parse().map_err(|_| bad())?;
            if !(crate::inbox::MIN_MAX_ENTRIES..=crate::inbox::MAX_MAX_ENTRIES).contains(&n) {
                return Err(bad());
            }
            config::set_inbox_key("max_entries", json!(n))
        }
        _ => Err(bad()),
    }
}

const CONFIG_USAGE: &str =
    "usage: bird config [sounds|notifications|show_last_screen on|off] [--json]\n       bird config sound_events.done|sound_events.blocked|notification_events.done|notification_events.blocked on|off\n       bird config tui.mouse|tui.ascii|tui.motion on|off | tui.leader KEY (a Ctrl key: C-] default, C-b, C-a, ...) | tui.attach rendered|passthrough | tui.labels words|shapes\n       bird config guard.block_esc|guard.refuse_mid_turn on|off";

fn cmd_config(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    match args {
        [] => {}
        [key, value] if key.starts_with("notify.") => set_notify(&key["notify.".len()..], value)?,
        [key, value] if key.starts_with("inbox.") => set_inbox(&key["inbox.".len()..], value)?,
        [key, value] if key.starts_with("guard.") => {
            let on = match *value {
                "on" | "true" => true,
                "off" | "false" => false,
                _ => return Err(usage(CONFIG_USAGE)),
            };
            config::set_guard_key(&key["guard.".len()..], on)?;
        }
        [key, value] if key.starts_with("sound_events.") || key.starts_with("notification_events.") => {
            let (group, event) = key.split_once('.').unwrap_or_default();
            let on = match *value {
                "on" | "true" => true,
                "off" | "false" => false,
                _ => return Err(usage(CONFIG_USAGE)),
            };
            config::set_event(group, event, on).map_err(|_| usage(CONFIG_USAGE))?;
        }
        [key, value] if key.starts_with("tui.") => {
            let k = &key["tui.".len()..];
            let v = match (k, *value) {
                ("leader", l) => json!(l),
                ("attach", a) => json!(a),
                ("labels", a) => json!(a),
                (_, "on" | "true") => json!(true),
                (_, "off" | "false") => json!(false),
                _ => return Err(usage(CONFIG_USAGE)),
            };
            // A refused leader says why (Ctrl-C interrupts the agent, ...).
            config::set_tui_key(k, v).map_err(|e| if k == "leader" { e } else { usage(CONFIG_USAGE) })?;
        }
        [key, value] => {
            let on = match *value {
                "on" | "true" => true,
                "off" | "false" => false,
                _ => return Err(usage(CONFIG_USAGE)),
            };
            if !config::SETTINGS.contains(key) {
                return Err(usage(CONFIG_USAGE));
            }
            config::set_flag(key, on)?;
        }
        _ => return Err(usage(CONFIG_USAGE)),
    }
    if json_out {
        return Ok(ok(config::settings_json().to_string()));
    }
    let alerts = config::alerts();
    let enabled = config::is_enabled();
    let word = |b: bool| if b { "on" } else { "off" };
    let notify = crate::notify::Settings::load().describe();
    let inbox = crate::inbox::Settings::load();
    Ok(ok(format!(
        "enabled: {enabled}\nsounds: {}\nnotifications: {}\nsound_events: done={} blocked={}\nnotification_events: done={} blocked={}\nshow_last_screen: {}\nnotify: {}\nnotify.url: {}\nnotify.secret_file: {} ({})\nnotify.events: {}\ninbox: {}\ninbox.max_entries: {}",
        word(alerts.sounds),
        word(alerts.notifications),
        word(alerts.sound_done),
        word(alerts.sound_blocked),
        word(alerts.notify_done),
        word(alerts.notify_blocked),
        word(config::show_last_screen()),
        word(notify["enabled"] == true),
        notify["url"].as_str().unwrap_or("off"),
        notify["secret_file"].as_str().unwrap_or(""),
        notify["secret"].as_str().unwrap_or(""),
        notify["events"]
            .as_array()
            .map(|e| e.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(","))
            .unwrap_or_default(),
        word(inbox.enabled),
        inbox.max_entries,
    )))
}

fn cmd_hooks(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let hooks_usage = "usage: bird hooks on|off <claude|codex|grok> [--dir PATH] | bird hooks status [claude|codex|grok] | bird hooks print|install|uninstall <kind> [--dir PATH]";
    let mut action = None;
    let mut kind = None;
    let mut dir = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--dir" => {
                dir = Some(*args.get(index + 1).ok_or_else(|| usage("missing --dir path"))?);
                index += 2;
            }
            other if action.is_none() && !other.starts_with('-') => {
                action = Some(other);
                index += 1;
            }
            other if kind.is_none() && !other.starts_with('-') => {
                kind = Some(other);
                index += 1;
            }
            _ => return Err(usage(hooks_usage)),
        }
    }
    let action = action.ok_or_else(|| usage(hooks_usage))?;
    if action == "status" {
        return hooks_status(kind, dir, json_out);
    }
    let kind = kind.ok_or_else(|| usage("hook kind must be claude, codex or grok"))?;
    if crate::hookcfg::events_for(kind).is_none() {
        return Err(usage("hook kind must be claude, codex or grok"));
    }
    let exe = env::current_exe().map_err(|_| BirdError::new(code::UNAVAILABLE, "could not find the bird binary"))?;
    match action {
        "print" => Ok(ok(crate::hookcfg::snippet(&exe, kind)?)),
        "on" | "off" => {
            let path = match dir {
                Some(d) => PathBuf::from(d),
                None => crate::hookcfg::default_dir(kind)
                    .ok_or_else(|| BirdError::new(code::UNAVAILABLE, "no home directory to find the agent's config"))?,
            };
            let text = if action == "on" {
                crate::hookcfg::install(&path, &exe, kind)?
            } else {
                crate::hookcfg::uninstall(&path, &exe, kind)?
            };
            let st = crate::hookcfg::status(&path, kind);
            let changed = !text.starts_with("unchanged");
            let backup = text.lines().next().and_then(|l| l.strip_prefix("backup: ")).filter(|b| !b.starts_with("none")).map(str::to_string);
            if json_out {
                return Ok(ok(json!({"kind": kind, "on": st["on"], "changed": changed, "file": st["file"], "backup": backup}).to_string()));
            }
            let mut line = format!(
                "hooks {kind}: {}{} ({})",
                if st["on"] == true { "on" } else { "off" },
                if changed { "" } else { ", unchanged" },
                st["file"].as_str().unwrap_or("")
            );
            if let Some(b) = backup {
                line.push_str(&format!("\nbackup: {b}"));
            }
            Ok(ok(line))
        }
        "install" | "uninstall" => {
            let dir = dir.ok_or_else(|| usage("usage: bird hooks install|uninstall <claude|codex|grok> --dir PATH"))?;
            let path = Path::new(dir);
            let text = if action == "install" {
                crate::hookcfg::install(path, &exe, kind)?
            } else {
                crate::hookcfg::uninstall(path, &exe, kind)?
            };
            Ok(ok(text))
        }
        _ => Err(usage(hooks_usage)),
    }
}

/// `bird hooks status`: for each agent, whether Bird's hooks are in its
/// config, and whether this daemon has heard from them (health).
fn hooks_status(kind: Option<&str>, dir: Option<&str>, json_out: bool) -> Result<Outcome, BirdError> {
    let kinds: Vec<&str> = match kind {
        Some(k) if crate::hookcfg::events_for(k).is_some() => vec![k],
        Some(_) => return Err(usage("hook kind must be claude, codex or grok")),
        None => crate::hookcfg::KINDS.to_vec(),
    };
    let health = runtime::runtime_dir()
        .ok()
        .and_then(|rt| call(&rt, "hooks.health", json!({}), Duration::from_secs(3)).ok());
    let mut out = Vec::new();
    for k in kinds {
        let path = match dir {
            Some(d) => Some(PathBuf::from(d)),
            None => crate::hookcfg::default_dir(k),
        };
        let mut st = path.map(|p| crate::hookcfg::status(&p, k)).unwrap_or_else(|| json!({"on": false, "missing": [], "file": null}));
        let seen = health.as_ref().map(|h| h["kinds"][k].clone()).unwrap_or(Value::Null);
        let on = st["on"] == true;
        let partial = st["missing"].as_array().is_some_and(|m| !m.is_empty());
        let word = if !on {
            "off"
        } else if partial {
            "partial"
        } else if health.is_none() {
            "daemon_stopped"
        } else if seen.is_null() {
            "no_events_yet"
        } else if seen["applied"] == false {
            "no_pane_matched"
        } else {
            "ok"
        };
        st["kind"] = json!(k);
        st["health"] = json!(word);
        st["last_event"] = seen.get("event").cloned().unwrap_or(Value::Null);
        st["last_event_ms"] = seen.get("ms").cloned().unwrap_or(Value::Null);
        out.push(st);
    }
    if json_out {
        return Ok(ok(Value::Array(out).to_string()));
    }
    let lines: Vec<String> = out
        .iter()
        .map(|st| {
            let mut line = format!("{}: {} ({})", st["kind"].as_str().unwrap_or(""), st["health"].as_str().unwrap_or(""), st["file"].as_str().unwrap_or(""));
            if let Some(ev) = st["last_event"].as_str() {
                let ago = now_ms().saturating_sub(st["last_event_ms"].as_u64().unwrap_or(0)) / 1000;
                line.push_str(&format!(", last {ev} {ago}s ago"));
            }
            if let Some(m) = st["missing"].as_array().filter(|m| !m.is_empty() && st["on"] == true) {
                let names: Vec<&str> = m.iter().filter_map(Value::as_str).collect();
                line.push_str(&format!(", missing {}", names.join(" ")));
            }
            line
        })
        .collect();
    Ok(ok(lines.join("\n")))
}

fn cmd_stop(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let name = one_name(args, "usage: bird stop <name>")?;
    let runtime_dir = observe_runtime()?;
    let result = call(
        &runtime_dir,
        "pane.stop",
        json!({"name": name}),
        Duration::from_secs(10),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    let pid = result.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(ok(format!("name: {name}\npid: {pid}\nlifecycle: exited\nnote: the pane and its last screen are kept; bird resume, bird restart, or bird remove")))
}

/// `bird reattach <id|name>`: attach to a live pane. An exited pane prints
/// its frozen last screen and how to start it again. `--json` never
/// attaches: it prints the pane and its screen.
fn cmd_reattach(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    const USAGE: &str = "usage: bird reattach <id|name> [--observe]";
    let observe = args.contains(&"--observe");
    let rest: Vec<&str> = args.iter().copied().filter(|a| *a != "--observe").collect();
    let key = one_name(&rest, USAGE)?;
    let runtime_dir = observe_runtime()?;
    let info = call(&runtime_dir, "pane.get", json!({"name": key}), Duration::from_secs(10))?;
    let name = info.get("name").and_then(|v| v.as_str()).unwrap_or(key).to_string();
    let exited = info.get("lifecycle").and_then(|v| v.as_str()) == Some("exited");
    let screen = if exited || json_out {
        call(
            &runtime_dir,
            "pane.read",
            json!({"name": name, "screen": true}),
            Duration::from_secs(10),
        )
        .ok()
        .and_then(|r| r.get("lines").cloned())
    } else {
        None
    };
    if json_out {
        return Ok(ok(json!({
            "pane": info,
            "live": !exited,
            "screen": screen.unwrap_or(Value::Null),
        })
        .to_string()));
    }
    if !exited {
        let runtime_dir = prepared_runtime()?;
        let exit = crate::attach::run(
            &runtime_dir,
            &crate::attach::Options { name: &name, observe, size: None },
        )?;
        return Ok(Outcome { text: String::new(), exit });
    }
    let mut lines: Vec<String> = screen
        .as_ref()
        .and_then(|v| v.as_array())
        .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if screen.is_none() {
        lines.push("(no screen kept: this pane is from an earlier daemon)".to_string());
    }
    let code = match info.get("exit_code").and_then(|v| v.as_i64()) {
        Some(c) => format!(" (code {c})"),
        None => String::new(),
    };
    lines.push(String::new());
    lines.push(format!(
        "[bird: {name} exited{code}. bird resume {name} · bird restart {name} · bird remove {name}]"
    ));
    Ok(ok(lines.join("\n")))
}

/// `bird resume` and `bird restart`.
fn cmd_relaunch(args: &[&str], json_out: bool, resume: bool) -> Result<Outcome, BirdError> {
    let usage_text = if resume {
        "usage: bird resume <id|name> [--stop] [--model M]"
    } else {
        "usage: bird restart <id|name> [--stop] [--model M]"
    };
    let stop = args.contains(&"--stop");
    let mut model = None;
    let mut rest: Vec<&str> = Vec::new();
    let mut it = args.iter().copied().filter(|a| *a != "--stop");
    while let Some(a) = it.next() {
        if a == "--model" {
            model = Some(it.next().ok_or_else(|| usage(usage_text))?);
        } else {
            rest.push(a);
        }
    }
    let key = one_name(&rest, usage_text)?;
    let runtime_dir = prepared_runtime()?;
    let method = if resume { "pane.resume" } else { "pane.restart" };
    let mut params = json!({"name": key, "stop": stop});
    if let Some(m) = model {
        params["model"] = json!(m);
    }
    let result = call(
        &runtime_dir,
        method,
        with_client_env(method, params),
        Duration::from_secs(30),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format_launch(&result)))
}

fn format_launch(result: &Value) -> String {
    let field = |key: &str| result.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let pid = result.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
    let resumed = result.get("resumed").and_then(|v| v.as_bool()).unwrap_or(false);
    let argv = result
        .get("argv")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let launch = &result["launch"];
    let how = match launch["mode"].as_str() {
        Some("resumed") => format!("resumed its conversation ({})", launch["session_id"].as_str().unwrap_or("")),
        Some("clean") => format!("started clean: {}", launch["why"].as_str().unwrap_or("")),
        Some("restarted") => "restarted with its launch command (a new conversation)".to_string(),
        Some(other) => other.to_string(),
        None => if resumed { "resumed".into() } else { "started".into() },
    };
    format!(
        "name: {}\nid: {}\npid: {pid}\nresumed: {resumed}\nlaunch: {how}\nargv: {argv}",
        field("name"),
        field("id"),
    )
}

fn cmd_remove(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    const USAGE: &str = "usage: bird remove <name> [--stop]";
    let stop = args.contains(&"--stop");
    let rest: Vec<&str> = args.iter().copied().filter(|a| *a != "--stop").collect();
    let name = one_name(&rest, USAGE)?;
    let runtime_dir = observe_runtime()?;
    let result = call(
        &runtime_dir,
        "pane.remove",
        json!({"name": name, "stop": stop}),
        Duration::from_secs(10),
    )?;
    if json_out {
        return Ok(ok(result.to_string()));
    }
    Ok(ok(format!("name: {name}\nremoved: true")))
}

fn cmd_daemon(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let action = args.first().copied().unwrap_or("");
    if args.len() > 1 {
        return Err(usage("usage: bird daemon start|stop|restart|status"));
    }
    match action {
        "start" => daemon_start(json_out),
        "stop" => daemon_stop(json_out),
        "restart" => daemon_restart(json_out),
        "status" => daemon_status(json_out),
        _ => Err(usage("usage: bird daemon start|stop|restart|status")),
    }
}

fn daemon_start(json_out: bool) -> Result<Outcome, BirdError> {
    let runtime_dir = prepared_runtime()?;
    client::ensure_daemon(&runtime_dir)?;
    status_from_hello(&runtime_dir, json_out, false)
}

fn daemon_stop(json_out: bool) -> Result<Outcome, BirdError> {
    let runtime_dir = runtime::runtime_dir()?;
    match call(&runtime_dir, "daemon.stop", json!({}), Duration::from_secs(10)) {
        Ok(_) => {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(3) && client::try_hello(&runtime_dir).is_ok() {
                thread::sleep(Duration::from_millis(20));
            }
        }
        Err(err) if err.code == code::UNAVAILABLE => {}
        Err(err) => return Err(err),
    }
    let socket = runtime::socket_path(&runtime_dir);
    if json_out {
        return Ok(ok(json!({"status": "stopped", "socket": socket}).to_string()));
    }
    Ok(ok(format!("status: stopped\nsocket: {}", socket.display())))
}

/// One pane to start again after a restart of an older birdd that does not
/// know `daemon.restart`.
struct Relaunch {
    name: String,
    argv: Vec<String>,
    cwd: String,
    session: String,
}

/// `bird daemon restart`: stop birdd (its panes stop too), start the
/// on-disk birdd, and bring back every pane that was live, resuming the
/// agent's conversation where a session id is known. Never run on its own.
fn daemon_restart(json_out: bool) -> Result<Outcome, BirdError> {
    if !config::is_enabled() {
        return Err(config::disabled_error());
    }
    let runtime_dir = runtime::runtime_dir()?;
    runtime::ensure_runtime_dir(&runtime_dir)?;
    let mut legacy: Vec<Relaunch> = Vec::new();
    if let Ok(hello) = client::try_hello(&runtime_dir) {
        let old_pid = client::daemon_pid_from_hello(&hello).unwrap_or(0);
        match call(&runtime_dir, "daemon.restart", json!({}), Duration::from_secs(10)) {
            Ok(_) => {}
            Err(err) if err.message == "unknown method" => {
                legacy = legacy_plan(&runtime::socket_path(&runtime_dir))?;
                call(&runtime_dir, "daemon.stop", json!({}), Duration::from_secs(10))?;
            }
            Err(err) => return Err(err),
        }
        wait_daemon_gone(&runtime::socket_path(&runtime_dir), old_pid)?;
    } else if let Some((sock, old_pid)) = legacy_daemon() {
        // A herdd from before the rename: move its live agents over.
        legacy = legacy_plan(&sock)?;
        client::call_socket(&sock, "daemon.stop", json!({}), Duration::from_secs(10))?;
        wait_daemon_gone(&sock, old_pid)?;
    }
    client::ensure_daemon(&runtime_dir)?;
    let mut failed = Vec::new();
    for plan in &legacy {
        let mut params = json!({"name": plan.name, "argv": plan.argv, "cwd": plan.cwd});
        if !plan.session.is_empty() {
            params["resume_session"] = json!(plan.session);
        }
        if call(
            &runtime_dir,
            "pane.spawn",
            with_client_env("pane.spawn", params),
            Duration::from_secs(10),
        )
        .is_err()
        {
            failed.push(plan.name.clone());
        }
    }
    let hello = client::try_hello(&runtime_dir)?;
    let pid = client::daemon_pid_from_hello(&hello).unwrap_or(0);
    let list = call(&runtime_dir, "pane.list", json!({}), Duration::from_secs(10))?;
    let live: Vec<Value> = list
        .get("panes")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter(|p| p.get("lifecycle").and_then(|v| v.as_str()) != Some("exited"))
                .map(|p| {
                    json!({
                        "name": p.get("name").cloned().unwrap_or(Value::Null),
                        "id": p.get("id").cloned().unwrap_or(Value::Null),
                        "resumed": p.get("resumed").cloned().unwrap_or(json!(false)),
                        "launch": p.get("launch").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if json_out {
        return Ok(ok(json!({
            "status": "running",
            "pid": pid,
            "panes": live,
            "failed": failed,
        })
        .to_string()));
    }
    let mut lines = vec!["status: running".to_string(), format!("pid: {pid}")];
    for pane in &live {
        let name = pane["name"].as_str().unwrap_or("");
        let how = match (pane["launch"]["mode"].as_str(), pane["resumed"] == true) {
            (Some("clean"), _) => format!("started clean ({})", pane["launch"]["why"].as_str().unwrap_or("")),
            (_, true) => "resumed its conversation".to_string(),
            _ => "restarted".to_string(),
        };
        lines.push(format!("pane: {name} {how}"));
    }
    for name in &failed {
        lines.push(format!("pane: {name} failed to start"));
    }
    Ok(ok(lines.join("\n")))
}

/// What an older birdd can tell us about its live panes before it stops.
fn legacy_plan(sock: &Path) -> Result<Vec<Relaunch>, BirdError> {
    let list = client::call_socket(sock, "pane.list", json!({}), Duration::from_secs(10))?;
    let mut out = Vec::new();
    for pane in list.get("panes").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
        if pane.get("lifecycle").and_then(|v| v.as_str()) == Some("exited") {
            continue;
        }
        let Some(name) = pane.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Ok(info) = client::call_socket(sock, "pane.get", json!({"name": name}), Duration::from_secs(10))
        else {
            continue;
        };
        let argv: Vec<String> = info
            .get("argv")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if argv.is_empty() {
            continue;
        }
        let text = |key: &str| info.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
        out.push(Relaunch {
            name: name.to_string(),
            argv,
            cwd: text("cwd"),
            session: text("session_id"),
        });
    }
    Ok(out)
}

/// Wait until the old daemon no longer answers and its process is gone, so
/// the new one can take the runtime lock.
/// Wait until the old daemon, process `pid`, has exited. It stops its
/// panes first, so this can take a while. Another client may start a new
/// birdd on the same socket meanwhile (that is fine and is not the old one):
/// the old process itself is what is watched, by pid and start time, so a
/// recycled pid does not count. With no pid, the socket must go quiet or be
/// answered by a different daemon.
fn wait_daemon_gone(sock: &Path, pid: u32) -> Result<(), BirdError> {
    let started = (pid > 0)
        .then(|| crate::ancestry::proc_info(pid as i32).map(|info| info.start_sec))
        .flatten();
    let old_alive = || match started {
        Some(start) => crate::ancestry::proc_info(pid as i32).is_some_and(|info| info.start_sec == start),
        None => pid > 0 && unsafe { libc::kill(pid as i32, 0) } == 0,
    };
    let limit = Duration::from_secs(90);
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        if pid > 0 {
            if !old_alive() {
                return Ok(());
            }
        } else {
            match client::call_socket(sock, "hello", json!({}), Duration::from_millis(300)) {
                Err(_) => return Ok(()),
                Ok(hello) if client::daemon_pid_from_hello(&hello).is_some_and(|p| p != pid) => return Ok(()),
                Ok(_) => {}
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(BirdError::new(
        code::TIMEOUT,
        &format!("the old birdd (pid {pid}) is still running after 90 s (it may still be stopping its agents); check bird status"),
    ))
}

/// A herdd from before the rename that still answers: its socket and pid.
fn legacy_daemon() -> Option<(std::path::PathBuf, u32)> {
    let sock = runtime::legacy_socket()?;
    let hello = client::call_socket(&sock, "hello", json!({}), Duration::from_millis(300)).ok()?;
    Some((sock, client::daemon_pid_from_hello(&hello).unwrap_or(0)))
}

const LEGACY_NOTE: &str = "a herdd from before the rename to Bird is still running; `bird daemon restart` moves its agents to birdd";

/// True when the birdd binary on disk is newer than the running daemon.
pub fn binary_newer(binary_mtime_sec: u64, daemon_start_sec: u64) -> bool {
    daemon_start_sec != 0 && binary_mtime_sec > daemon_start_sec
}

fn daemon_outdated(pid: u32) -> bool {
    let Some(info) = crate::ancestry::proc_info(pid as i32) else {
        return false;
    };
    let Ok(path) = runtime::sibling_birdd() else {
        return false;
    };
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    binary_newer(mtime, info.start_sec)
}

/// For the app: the birdd on disk is newer than the running daemon `pid`.
pub fn daemon_is_outdated(pid: u32) -> bool {
    daemon_outdated(pid)
}

const OUTDATED_NOTE: &str = "birdd on disk is newer than the running daemon; run `bird daemon restart` to load it (agents restart and resume where possible)";

fn daemon_status(json_out: bool) -> Result<Outcome, BirdError> {
    let runtime_dir = runtime::runtime_dir()?;
    status_from_hello(&runtime_dir, json_out, true)
}

fn status_from_hello(runtime_dir: &Path, json_out: bool, allow_stopped: bool) -> Result<Outcome, BirdError> {
    let socket = runtime::socket_path(runtime_dir);
    match client::try_hello(runtime_dir) {
        Ok(hello) if client::protocol_ok(&hello) => {
            let pid = client::daemon_pid_from_hello(&hello).unwrap_or(0);
            let outdated = daemon_outdated(pid);
            if json_out {
                return Ok(ok(json!({
                    "status": "running",
                    "pid": pid,
                    "socket": socket,
                    "protocol": 1,
                    "daemon_outdated": outdated,
                })
                .to_string()));
            }
            let mut text = format!(
                "status: running\npid: {pid}\nsocket: {}\nprotocol: 1",
                socket.display()
            );
            if outdated {
                text.push_str(&format!("\nupdate: {OUTDATED_NOTE}"));
            }
            Ok(ok(text))
        }
        Ok(_) => Err(BirdError::new(
            code::UNAVAILABLE,
            "birdd speaks an unexpected protocol",
        )),
        Err(_) if allow_stopped => {
            if json_out {
                return Ok(Outcome {
                    text: json!({"status": "stopped", "socket": socket}).to_string(),
                    exit: 1,
                });
            }
            Ok(Outcome {
                text: format!(
                    "status: stopped\nsocket: {}\nnote: a stopped daemon does not keep panes",
                    socket.display()
                ),
                exit: 1,
            })
        }
        Err(err) => Err(err),
    }
}

fn cmd_enable(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if !args.is_empty() {
        return Err(usage("usage: bird enable"));
    }
    config::set_enabled(true)?;
    if json_out {
        return Ok(ok(json!({"enabled": true}).to_string()));
    }
    Ok(ok("enabled: true".to_string()))
}

fn cmd_disable(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if !args.is_empty() {
        return Err(usage("usage: bird disable"));
    }
    config::set_enabled(false)?;
    let daemon = daemon_label();
    let note = "Bird is disabled for new work. Neovim will use herdr again.";
    if json_out {
        return Ok(ok(json!({
            "enabled": false,
            "daemon": daemon,
            "note": note,
        })
        .to_string()));
    }
    Ok(ok(format!(
        "enabled: false\ndaemon: {daemon}\nnote: {note}"
    )))
}

fn cmd_feature_status(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if !args.is_empty() {
        return Err(usage("usage: bird status"));
    }
    let enabled = config::is_enabled();
    let runtime_dir = runtime::runtime_dir()?;
    let socket = runtime::socket_path(&runtime_dir);
    let hello = client::try_hello(&runtime_dir);
    let running = match &hello {
        Ok(value) if client::protocol_ok(value) => true,
        Ok(_) => {
            return Err(BirdError::new(
                code::UNAVAILABLE,
                "birdd speaks an unexpected protocol",
            ))
        }
        Err(_) => false,
    };
    let notify_on = crate::notify::Settings::load().enabled;
    let inbox_on = crate::inbox::Settings::load().enabled;
    // No answer is not the same as stopped: a birdd that holds its lock is
    // running even when this process cannot reach it (or it is slow).
    let unreached = if running { None } else { daemon_unreached(&runtime_dir) };
    let word = if running {
        "running"
    } else if unreached.is_some() {
        "unreachable"
    } else {
        "stopped"
    };
    if json_out {
        let mut body = json!({
            "enabled": enabled,
            "notify": notify_on,
            "inbox": inbox_on,
            "daemon": word,
            "socket": socket,
        });
        if let Some((pid, why)) = &unreached {
            body["pid"] = json!(pid);
            body["daemon_note"] = json!(why);
        }
        if running {
            let pid = hello
                .ok()
                .as_ref()
                .and_then(client::daemon_pid_from_hello)
                .unwrap_or(0);
            body["pid"] = json!(pid);
            body["daemon_outdated"] = json!(daemon_outdated(pid));
        }
        if let Some((_, legacy_pid)) = legacy_daemon() {
            body["legacy_daemon_pid"] = json!(legacy_pid);
        }
        return Ok(ok(body.to_string()));
    }
    let mut lines = vec![
        format!("enabled: {}", if enabled { "true" } else { "false" }),
        format!("notify: {}", if notify_on { "on" } else { "off" }),
        format!("inbox: {}", if inbox_on { "on" } else { "off" }),
        match &unreached {
            Some((pid, why)) => format!("daemon: unreachable (birdd pid {pid} is running, but {why})"),
            None => format!("daemon: {word}"),
        },
    ];
    if running {
        let pid = hello
            .ok()
            .as_ref()
            .and_then(client::daemon_pid_from_hello)
            .unwrap_or(0);
        lines.push(format!("pid: {pid}"));
        if daemon_outdated(pid) {
            lines.push(format!("update: {OUTDATED_NOTE}"));
        }
    }
    if legacy_daemon().is_some() {
        lines.push(format!("legacy: {LEGACY_NOTE}"));
    }
    lines.push(format!("socket: {}", socket.display()));
    Ok(ok(lines.join("\n")))
}

fn daemon_label() -> &'static str {
    match runtime::runtime_dir() {
        Ok(dir) if client::try_hello(&dir).is_ok() => "running",
        Ok(dir) => daemon_unreached(&dir).map(|_| "unreachable").unwrap_or("stopped"),
        _ => "stopped",
    }
}

/// When the socket did not answer: is a birdd running anyway (it holds the
/// lock)? Then why this process could not reach it. `None`: stopped.
fn daemon_unreached(runtime_dir: &Path) -> Option<(u32, String)> {
    let pid = runtime::lock_holder(runtime_dir)?;
    let why = match std::os::unix::net::UnixStream::connect(runtime::socket_path(runtime_dir)) {
        Err(e) if matches!(e.kind(), std::io::ErrorKind::PermissionDenied) || e.raw_os_error() == Some(libc::EPERM) => {
            "this process may not connect to its socket (a sandbox may block it)".to_string()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "its socket file is missing".to_string(),
        Err(_) => "its socket refused the connection".to_string(),
        Ok(_) => "it did not answer in time (busy?)".to_string(),
    };
    Some((pid, why))
}

/// `bird help` (human), `bird help --json` (every command, from the same
/// table `dispatch` runs), `bird help <command> [--json]`, `bird help --agent`.
fn cmd_help(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    match args {
        [] if json_out => Ok(ok(commands::help_json().to_string())),
        [] => Ok(ok(help_text())),
        ["--agent"] => Ok(ok(include_str!("../AGENTS.md").to_string())),
        [name] if !name.starts_with('-') => {
            let def = find_command(name).ok_or_else(|| {
                usage(&format!("unknown command: {name} (bird help --json lists them all)"))
            })?;
            if json_out {
                return Ok(ok(commands::command_json(def).to_string()));
            }
            Ok(ok(commands::command_text(def)))
        }
        _ => Err(usage("usage: bird help [<command>] [--json] | bird help --agent")),
    }
}

/// Every command of the table, as `bird help --json` lists them (for the
/// app's Commands tab: the same table, so it cannot drift).
pub fn help_json() -> Value {
    commands::help_json()
}

fn cmd_tui(args: &[&str]) -> Result<Outcome, BirdError> {
    if !args.is_empty() {
        return Err(usage("usage: bird tui"));
    }
    let exit = crate::tui::run_main();
    Ok(Outcome { text: String::new(), exit })
}

fn cmd_socket_path(args: &[&str]) -> Result<Outcome, BirdError> {
    if !args.is_empty() {
        return Err(usage("usage: bird socket-path"));
    }
    let runtime_dir = runtime::runtime_dir()?;
    Ok(ok(runtime::socket_path(&runtime_dir).display().to_string()))
}

/// Attach this process's environment to a pane launch. Host terminal
/// identifiers are removed in `forward_env`; the daemon sets Bird's own.
fn with_client_env(method: &str, params: Value) -> Value {
    crate::pty::forward_env(
        env::vars().collect(),
        method,
        params,
        crate::protocol::MAX_REQUEST_BYTES,
    )
}

fn prepared_runtime() -> Result<std::path::PathBuf, BirdError> {
    open_runtime(true)
}

fn observe_runtime() -> Result<std::path::PathBuf, BirdError> {
    open_runtime(false)
}

fn open_runtime(new_work: bool) -> Result<std::path::PathBuf, BirdError> {
    let enabled = config::is_enabled();
    if new_work && !enabled {
        return Err(config::disabled_error());
    }
    let runtime_dir = runtime::runtime_dir()?;
    if enabled {
        client::ensure_daemon(&runtime_dir)?;
    }
    Ok(runtime_dir)
}

fn one_name<'a>(args: &[&'a str], usage_text: &str) -> Result<&'a str, BirdError> {
    if args.len() != 1 {
        return Err(usage(usage_text));
    }
    validate_name(args[0])?;
    Ok(args[0])
}

fn validate_name(name: &str) -> Result<(), BirdError> {
    if name::validate(name) {
        Ok(())
    } else {
        Err(BirdError::new(code::INVALID_NAME, "invalid pane name"))
    }
}

/// A duration for `--timeout` and `--wait`, in milliseconds: `500ms`, `60s`,
/// `2m`, `1.5s`. A bare number is seconds.
pub fn parse_duration_ms(text: &str) -> Result<u64, BirdError> {
    let bad = || usage("durations look like 60s, 500ms, 2m (a bare number is seconds)");
    let t = text.trim();
    let (number, scale) = if let Some(n) = t.strip_suffix("ms") {
        (n, 1.0)
    } else if let Some(n) = t.strip_suffix('s') {
        (n, 1000.0)
    } else if let Some(n) = t.strip_suffix('m') {
        (n, 60_000.0)
    } else {
        (t, 1000.0)
    };
    let value: f64 = number.trim().parse().map_err(|_| bad())?;
    if !value.is_finite() || value < 0.0 || number.trim().starts_with('+') {
        return Err(bad());
    }
    let ms = value * scale;
    if ms > u64::MAX as f64 / 2.0 {
        return Err(bad());
    }
    Ok(ms.round() as u64)
}

fn parse_u64(text: &str, label: &str) -> Result<u64, BirdError> {
    text.parse::<u64>().map_err(|_| {
        BirdError::new(code::INVALID_REQUEST, format!("{label} must be a number"))
    })
}

fn join_text(parts: &[String]) -> String {
    if parts.len() == 1 {
        parts[0].clone()
    } else {
        parts.join(" ")
    }
}

fn format_get(value: &Value) -> String {
    let field = |key: &str| value.get(key).map(|v| v.to_string()).unwrap_or_else(|| "-".into());
    let text = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("-")
            .to_string()
    };
    format!(
        "name: {}\nid: {}\npid: {}\nstarted_unix_ms: {}\ncwd: {}\nargv: {}\nsize: {}x{}\ncursor: {},{}\ntitle: {}\nlifecycle: {}\nactivity: {}\nsource: {}\nconfidence: {}\nevidence: {}\ncompletion_id: {}\nacked_id: {}\nsession_ended: {}\nlast_change_unix_ms: {}\nexit_code: {}",
        text("name"),
        text("id"),
        field("pid"),
        field("started_unix_ms"),
        text("cwd"),
        field("argv"),
        field("cols"),
        field("rows"),
        field("cursor_row"),
        field("cursor_col"),
        text("title"),
        text("lifecycle"),
        text("activity"),
        text("source"),
        text("confidence"),
        text("evidence"),
        field("completion_id"),
        field("acked_id"),
        field("session_ended"),
        field("last_change_unix_ms"),
        field("exit_code"),
    )
}

fn format_state_or_bytes(value: &Value) -> String {
    if let Some(lifecycle) = value.get("lifecycle").and_then(|v| v.as_str()) {
        let activity = value.get("activity").and_then(|v| v.as_str()).unwrap_or("unknown");
        let source = value.get("source").and_then(|v| v.as_str()).unwrap_or("unknown");
        let confidence = value
            .get("confidence")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let completion = value
            .get("completion_id")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let name = value.get("name").and_then(|v| v.as_str()).unwrap_or("-");
        return format!(
            "name: {name}\nlifecycle: {lifecycle}\nactivity: {activity}\nsource: {source}\nconfidence: {confidence}\ncompletion_id: {completion}"
        );
    }
    let bytes = value.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
    format!("bytes: {bytes}")
}

fn ok(text: String) -> Outcome {
    Outcome { text, exit: 0 }
}

fn usage(message: &str) -> BirdError {
    BirdError::new(code::INVALID_REQUEST, message)
}

fn json_flag(args: &[String]) -> bool {
    let (left, _, _) = split_double_dash(args);
    left.iter().any(|arg| arg == "--json")
}

fn is_help(args: &[String]) -> bool {
    let (left, _, has_dd) = split_double_dash(args);
    !has_dd && left.iter().any(|arg| arg == "--help" || arg == "-h")
}

fn leading_command(args: &[String]) -> Option<&str> {
    let end = args.iter().position(|arg| arg == "--").unwrap_or(args.len());
    args[..end]
        .iter()
        .find(|arg| *arg != "--json")
        .map(String::as_str)
}

fn hook_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = false;
    for arg in args {
        if !seen {
            if arg == "hook" {
                seen = true;
                out.push(arg.clone());
            }
            continue;
        }
        if arg == "--" || arg == "--json" {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

fn split_double_dash(args: &[String]) -> (Vec<String>, &[String], bool) {
    if let Some(index) = args.iter().position(|arg| arg == "--") {
        (args[..index].to_vec(), &args[index + 1..], true)
    } else {
        (args.to_vec(), &[], false)
    }
}

fn help_text() -> String {
    "\
bird — headless agent panes

Bird is off until `bird enable`.

  bird enable
  bird disable
  bird status
  bird run <name> [--cwd PATH] -- <cmd> [args...]
  bird run --name <name> [--cwd PATH] -- <cmd> [args...]
  bird new <harness> [--name NAME] [--cwd PATH]
  bird harness list [--enabled]
  bird harness add <name> --command CMD [--label L] [--shell SH] [--args ARG...]
  bird harness edit <name> [--command CMD] [--shell SH|none] [--args ARG...]
  bird harness remove|enable|disable <name>
  bird rename <old> <new>
  bird rename --self <new>            (inside a pane: name your own pane)
  bird list
  bird get <name>
  bird read <name> [--lines N] [--history] [--screen]
  bird attach <name> [--observe] [--cols N --rows N]
  bird send <name> -- <text>
  bird prompt <name> [--wait] [--until STATE] [--timeout 60s] <text>
  bird keys <name> <KEY>...
  bird claim <name> --bot ID [--ttl 30m] | --release [--force]
  bird wait <name> [--until STATE] [--timeout 60s]
  bird seen <name> [--id N]
  bird seen --all
  bird config
  bird config sounds on|off
  bird config notifications on|off
  bird config show_last_screen on|off
  bird config notify.url URL|off
  bird config notify.secret_file PATH
  bird config notify.events waiting,done,exited,notify
  bird config sound_events.done|sound_events.blocked on|off
  bird config notification_events.done|notification_events.blocked on|off
  bird config tui.mouse|tui.ascii|tui.motion on|off
  bird config tui.leader C-]|C-b|C-a|... (a Ctrl key)
  bird config tui.attach rendered|passthrough
  bird config tui.labels words|shapes
  bird notify on|off|status [--json]
  bird notify <text> [--agent NAME]
  bird notify test
  bird notify replay --since N
  bird notify route add|remove|list
  bird inbox on|off|status [--json]
  bird inbox [--since N | --unread] [--limit N] [--wait 25s] [--bot ID] [--json]
  bird inbox ack N [--bot ID]
  bird inbox clear [<agent>]
  bird hook <claude|codex>
  bird hooks status|on|off [claude|codex|grok]
  bird hooks print|install|uninstall <claude|codex|grok> [--dir PATH]
  bird stop <id|name>                 (alias: exit)
  bird reattach <id|name> [--observe]
  bird resume <id|name> [--stop]
  bird restart <id|name> [--stop]
  bird remove <id|name> [--stop]
  bird daemon start|stop|restart|status
  bird socket-path
  bird tui                            (alias: ui; bare birdd in a terminal opens it too)
  bird help [<command>] [--json]
  bird help --agent
  bird --version | -V

For bots (one-shot calls, compact JSON; see AGENTS.md \"For bots\"):
  bird agents --json
  bird state <name> --json
  bird prompt <name> <text> --wait --until idle|waiting [--timeout 60s] --json
  bird reply <name> --json
  bird read <name> --since LINE --json
  bird pending --json
  bird answer <name> <number|label> [--question ID] [--wait --until idle] --json
  bird answer <name> --text TEXT [--question ID] --json
  bird events [--since CURSOR] [--wait 25s] --json
  bird inbox --since N --json
  bird help --json                    (every command: purpose, args, output, example)

Commands accept --json. Bird stays off until `bird enable`.
Activity comes from hooks at high confidence. Without hooks it comes from
the pane's screen at medium confidence: working (an \"esc to interrupt\" line
or a moving screen), blocked (an approval or yes/no prompt: waiting for
input), or idle (a still screen). The screen never reports done.
--timeout and --wait take 500ms, 60s, 2m; a bare number is seconds.
wait and prompt --wait understand exited, quiet, running, working, idle,
blocked, and done. `idle` also matches `done`. Pass the completion_id you
observed to `bird seen <name> --id N` so a newer completion is not cleared. `bird hook` prints nothing, exits 0, and does not start birdd.
install and uninstall require --dir.
Sounds and notifications are off until `bird config sounds on` or
`bird config notifications on`, even after `bird enable`. They fire when a
live pane becomes done or blocked, and show only the pane name and state.
Webhook notify is off until `bird notify on`, which needs notify.url and a
0600 secret file. `bird notify off` keeps both. `notify test` works while off.
The inbox is off until `bird inbox on`. While on, birdd records each waiting,
done, exited, and notify event on disk, numbered; `bird inbox --since N`
reads them and `bird inbox ack N` marks them read. Off keeps the entries.
remove deletes that agent's entries; exit, stop, and daemon restart keep
them. `bird inbox clear [<agent>]` deletes by hand.
attach streams the pane's live screen, with color, on this terminal and
forwards your keys to it. One writable attach per pane; --observe watches
without writing. Closing attach detaches; the pane keeps running.
Every pane has a stable id (list --json, get) that survives stop, resume,
restart, rename, and daemon restart; commands take the id or the name.
stop ends the agent but keeps the named pane and its last screen; it stays
listed until remove. reattach attaches to a live pane and prints the frozen
screen of an exited one. resume starts the agent again on its own
conversation (claude --resume, codex resume, grok --resume) from the session
id its hooks reported, or restarts it clean when there is none. restart runs
the original argv in the original cwd. resume and restart refuse a live pane
unless --stop. remove drops a pane from the list; --stop stops a live one
first.
A stopped daemon does not keep the process or the screen. Panes from an
earlier daemon come back as exited, with their launch command, so they can
be resumed or restarted. daemon restart stops birdd and its panes, starts
the birdd on disk, and resumes every pane that was live. status says when
the birdd on disk is newer than the running one; Bird never restarts itself.
"
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::binary_newer;

    #[test]
    fn a_newer_binary_is_flagged_only_when_newer() {
        assert!(binary_newer(200, 100));
        assert!(!binary_newer(100, 100));
        assert!(!binary_newer(50, 100));
        assert!(!binary_newer(200, 0), "unknown start time never flags");
    }
}

#[cfg(test)]
mod duration_tests {
    use super::parse_duration_ms;

    #[test]
    fn durations_take_units_and_a_bare_number_is_seconds() {
        assert_eq!(parse_duration_ms("500ms").unwrap(), 500);
        assert_eq!(parse_duration_ms("60s").unwrap(), 60_000);
        assert_eq!(parse_duration_ms("2m").unwrap(), 120_000);
        assert_eq!(parse_duration_ms("1.5s").unwrap(), 1_500);
        assert_eq!(parse_duration_ms("25").unwrap(), 25_000);
        assert_eq!(parse_duration_ms("0").unwrap(), 0);
        for bad in ["", "s", "-1s", "1h", "fast", "+3", "1e400"] {
            assert!(parse_duration_ms(bad).is_err(), "{bad}");
        }
    }
}
