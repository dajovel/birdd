//! Outbound webhook notifications, so a remote assistant is woken without
//! polling. birdd POSTs one compact JSON object per event to `notify.url`
//! with `Authorization: Bearer <secret>`.
//!
//! Settings live in the config file under `notify`:
//!
//! - `enabled` (false): the on/off switch (`bird notify on|off`). Missing
//!   means off. While off nothing is sent, except `bird notify test`; the
//!   url and the secret file are kept as they are.
//! - `url`: https (or http to 127.0.0.1 / localhost, for tests). Unset means off.
//! - `secret_file`: default `$HOME/.config/birdd/webhook-secret`. It must be a
//!   regular file owned by this user with mode 0600 (no group or other bits);
//!   otherwise nothing is sent and a warning is logged. The secret is never
//!   logged or printed.
//! - `events`: default `["waiting", "done", "exited", "notify"]`.
//! - `hold_s` (2): a state must last this long to be sent (flaps are dropped).
//! - `agent_gap_s` (10): at most one POST per agent per this many seconds
//!   (the newest state waits and replaces older ones).
//! - `max_per_hour` (30): beyond this, events are dropped and logged.
//!
//! The POST goes through `/usr/bin/curl`. URL, headers, and body are passed
//! on curl's stdin (`--config -`), never in argv, so the secret does not
//! show up in `ps`.

use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

pub const DEFAULT_EVENTS: [&str; 4] = ["waiting", "done", "exited", "notify"];
const CURL: &str = "/usr/bin/curl";

/// A route: events of panes whose name matches `pattern` (a glob with `*`
/// and `?`) go to this url, with this secret file, instead of the default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub name: String,
    pub pattern: String,
    pub url: String,
    pub secret_file: PathBuf,
}

/// `*` matches any run (also empty), `?` one character; the rest is exact.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub enabled: bool,
    pub url: Option<String>,
    pub secret_file: PathBuf,
    /// Per-bot destinations by pane name; the url above is the fallback.
    pub routes: Vec<Route>,
    pub events: Vec<String>,
    pub hold: Duration,
    pub agent_gap: Duration,
    pub max_per_hour: usize,
}

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

/// `$HOME/x` and `~/x` become absolute.
pub fn expand(path: &str) -> PathBuf {
    let home = home();
    if let Some(rest) = path.strip_prefix("$HOME") {
        return PathBuf::from(format!("{home}{rest}"));
    }
    if let Some(rest) = path.strip_prefix('~') {
        return PathBuf::from(format!("{home}{rest}"));
    }
    PathBuf::from(path)
}

fn seconds(value: Option<&Value>, default: f64) -> Duration {
    let s = value.and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(default);
    Duration::from_secs_f64(s.min(86_400.0))
}

impl Settings {
    pub fn load() -> Self {
        Self::from_value(&crate::config::notify_object())
    }

    pub fn from_value(v: &Value) -> Self {
        let url = v
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string);
        let secret_file = expand(
            v.get("secret_file")
                .and_then(Value::as_str)
                .unwrap_or("$HOME/.config/birdd/webhook-secret"),
        );
        let events = v
            .get("events")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_else(|| DEFAULT_EVENTS.iter().map(|e| e.to_string()).collect());
        let routes = v
            .get("routes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|r| {
                        Some(Route {
                            name: r.get("name")?.as_str()?.to_string(),
                            pattern: r.get("match")?.as_str()?.to_string(),
                            url: r.get("url")?.as_str()?.to_string(),
                            secret_file: r.get("secret_file").and_then(Value::as_str).map(expand).unwrap_or_else(|| secret_file.clone()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            enabled: v.get("enabled").and_then(Value::as_bool) == Some(true),
            url,
            routes,
            secret_file,
            events,
            hold: seconds(v.get("hold_s"), 2.0),
            agent_gap: seconds(v.get("agent_gap_s"), 10.0),
            max_per_hour: v.get("max_per_hour").and_then(Value::as_u64).unwrap_or(30) as usize,
        }
    }

    /// Where an event of pane `name` goes: every route whose pattern
    /// matches, else `default` (when the url is set).
    pub fn destinations(&self, name: &str) -> Vec<String> {
        let hits: Vec<String> = self.routes.iter().filter(|r| glob(&r.pattern, name)).map(|r| r.name.clone()).collect();
        if !hits.is_empty() {
            return hits;
        }
        if self.url.is_some() {
            vec!["default".into()]
        } else {
            vec![]
        }
    }

    /// The url and secret file of a destination (`default` or a route).
    pub fn target(&self, route: &str) -> Option<(String, PathBuf)> {
        if route == "default" {
            return self.url.clone().map(|u| (u, self.secret_file.clone()));
        }
        self.routes.iter().find(|r| r.name == route).map(|r| (r.url.clone(), r.secret_file.clone()))
    }

    /// The routes for `config --json` and `notify route list`: never a url.
    pub fn describe_routes(&self) -> Value {
        Value::Array(
            self.routes
                .iter()
                .map(|r| {
                    json!({
                        "name": r.name,
                        "match": r.pattern,
                        "url": if url_ok(&r.url) { "set" } else { "invalid" },
                        "secret_file": r.secret_file.display().to_string(),
                        "secret": secret_state(&r.secret_file),
                    })
                })
                .collect(),
        )
    }

    pub fn wants(&self, event: &str) -> bool {
        event == "test" || self.events.iter().any(|e| e == event)
    }

    /// Whether the url and the secret are usable: `Err` says what is not.
    pub fn ready(&self) -> Result<(String, String), String> {
        let url = self.url.clone().ok_or("notify.url is not set: bird config notify.url URL")?;
        if !url_ok(&url) {
            return Err("notify.url must be https (or http to 127.0.0.1)".into());
        }
        let secret = read_secret(&self.secret_file).map_err(|p| p.message().to_string())?;
        Ok((url, secret))
    }

    /// For `bird notify status`: never the url or the secret themselves.
    pub fn status(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "url": match &self.url {
                None => "unset",
                Some(url) if url_ok(url) => "set",
                Some(_) => "invalid",
            },
            "secret": secret_state(&self.secret_file),
        })
    }

    /// For `bird config`: everything but the secret itself.
    pub fn describe(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "url": self.url,
            "secret_file": self.secret_file.display().to_string(),
            "secret": secret_state(&self.secret_file),
            "events": self.events,
            "hold_s": self.hold.as_secs_f64(),
            "agent_gap_s": self.agent_gap.as_secs_f64(),
            "max_per_hour": self.max_per_hour,
            "routes": self.describe_routes(),
        })
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;

    #[test]
    fn globs_and_routes_pick_destinations() {
        assert!(glob("claude-*", "claude-fix-login"));
        assert!(glob("*-herd", "codex-herd"));
        assert!(glob("a?c", "abc") && !glob("a?c", "ac"));
        assert!(glob("*", "") && glob("x*y*z", "xAyBz") && !glob("x*y", "xyz"));
        assert!(!glob("claude-*", "grok-nvim"));
        let s = Settings::from_value(&json!({
            "url": "https://example.invalid/default",
            "routes": [
                {"name": "ops", "match": "claude-*", "url": "https://example.invalid/ops", "secret_file": "/s/ops"},
                {"name": "all-herd", "match": "*-herd", "url": "https://example.invalid/herd"},
            ],
        }));
        assert_eq!(s.destinations("claude-herd"), vec!["ops".to_string(), "all-herd".into()]);
        assert_eq!(s.destinations("grok-nvim"), vec!["default".to_string()], "the url is the fallback");
        assert_eq!(s.target("ops").unwrap().1, PathBuf::from("/s/ops"));
        assert_eq!(s.target("all-herd").unwrap().1, s.secret_file, "a route without a secret file uses the default one");
        assert!(s.target("gone").is_none());
        let shown = s.describe().to_string();
        assert!(!shown.contains("invalid/ops") && !shown.contains("invalid/herd"), "route urls are never shown: {shown}");
        let none = Settings::from_value(&json!({}));
        assert!(none.destinations("x").is_empty());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretProblem {
    Missing,
    NotAFile,
    NotOwned,
    TooOpen,
    Empty,
}

impl SecretProblem {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::NotAFile => "not_a_file",
            Self::NotOwned => "not_owned",
            Self::TooOpen => "too_open",
            Self::Empty => "empty",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Missing => "the webhook secret file is missing; nothing is sent",
            Self::NotAFile => "the webhook secret path is not a regular file; nothing is sent",
            Self::NotOwned => "the webhook secret file is not owned by this user; nothing is sent",
            Self::TooOpen => "the webhook secret file must be mode 0600 (chmod 600 it); nothing is sent",
            Self::Empty => "the webhook secret file is empty; nothing is sent",
        }
    }
}

/// `ok`, or the problem's code (`missing`, `too_open`, ...).
pub fn secret_state(path: &std::path::Path) -> &'static str {
    match read_secret(path) {
        Ok(_) => "ok",
        Err(problem) => problem.code(),
    }
}

/// The secret, trimmed, only from a regular 0600 file this user owns.
pub fn read_secret(path: &std::path::Path) -> Result<String, SecretProblem> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| SecretProblem::Missing)?;
    if !meta.file_type().is_file() {
        return Err(SecretProblem::NotAFile);
    }
    if meta.uid() != unsafe { libc::getuid() } {
        return Err(SecretProblem::NotOwned);
    }
    if meta.mode() & 0o077 != 0 {
        return Err(SecretProblem::TooOpen);
    }
    let text = std::fs::read_to_string(path).map_err(|_| SecretProblem::Missing)?;
    let secret = text.trim().to_string();
    if secret.is_empty() || secret.contains(['\n', '\r', '"', '\\']) {
        return Err(SecretProblem::Empty);
    }
    Ok(secret)
}

/// https anywhere; plain http only to this machine (tests, a local relay).
pub fn url_ok(url: &str) -> bool {
    if url.starts_with("https://") {
        return url.len() > "https://".len() && !url.contains(['"', '\\', '\n', '\r', ' ']);
    }
    ["http://127.0.0.1:", "http://127.0.0.1/", "http://localhost:", "http://localhost/"]
        .iter()
        .any(|p| url.starts_with(p))
        && !url.contains(['"', '\\', '\n', '\r', ' '])
}

/// A curl config string: `"` and `\` escaped.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The curl config fed on stdin: everything sensitive stays out of argv.
pub fn curl_config(url: &str, secret: &str, body: &str) -> String {
    format!(
        "url = {}\nheader = {}\nheader = \"Content-Type: application/json\"\ndata-binary = {}\n",
        quoted(url),
        quoted(&format!("Authorization: Bearer {secret}")),
        quoted(body),
    )
}

/// What one POST attempt did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Sent(u16),
    /// Worth another try: a network error, a timeout, 429, or 5xx.
    Retry(String),
    /// Not worth retrying: a 4xx answer, or a local problem.
    Fail(String),
}

/// POST `body` once. Blocks up to about 15 s; call it off the daemon's main loop.
pub fn post(url: &str, secret: &str, body: &str) -> Outcome {
    if !url_ok(url) {
        return Outcome::Fail("notify.url must be https (or http to 127.0.0.1)".into());
    }
    let child = Command::new(CURL)
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            "15",
            "--connect-timeout",
            "5",
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return Outcome::Fail("could not run /usr/bin/curl".into());
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(curl_config(url, secret, body).as_bytes());
    }
    let Ok(out) = child.wait_with_output() else {
        return Outcome::Retry("curl did not finish".into());
    };
    let code: u16 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0);
    match code {
        200..=299 => Outcome::Sent(code),
        0 => Outcome::Retry(format!("network error (curl exit {})", out.status.code().unwrap_or(-1))),
        429 | 500..=599 => Outcome::Retry(format!("http {code}")),
        _ => Outcome::Fail(format!("http {code}")),
    }
}

/// The last `max` characters of `text`, on a character boundary.
pub fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    text.chars().skip(count - max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn settings_default_and_parse() {
        let s = Settings::from_value(&Value::Null);
        assert!(!s.enabled, "no enabled field means off");
        assert_eq!(s.url, None);
        assert!(s.secret_file.ends_with(".config/birdd/webhook-secret"));
        assert!(s.wants("waiting") && s.wants("done") && s.wants("exited") && s.wants("notify"));
        assert!(!s.wants("working"));
        assert_eq!((s.hold, s.agent_gap, s.max_per_hour), (Duration::from_secs(2), Duration::from_secs(10), 30));
        let s = Settings::from_value(&json!({"url": "https://x/y", "events": ["waiting"], "hold_s": 0.5}));
        assert_eq!(s.url.as_deref(), Some("https://x/y"));
        assert!(s.wants("waiting") && !s.wants("done") && s.wants("test"));
        assert_eq!(s.hold, Duration::from_millis(500));
        assert!(!s.enabled, "a url alone does not turn notify on");
        assert!(Settings::from_value(&json!({"enabled": true})).enabled);
        assert!(!Settings::from_value(&json!({"enabled": "yes"})).enabled);
    }

    #[test]
    fn status_never_shows_the_url_or_the_secret() {
        let s = Settings::from_value(&json!({"url": "https://h/secret-path", "secret_file": "/nonexistent/x"}));
        let st = s.status();
        assert_eq!(st, json!({"enabled": false, "url": "set", "secret": "missing"}));
        assert!(s.ready().unwrap_err().contains("missing"));
        let s = Settings::from_value(&json!({"secret_file": "/nonexistent/x"}));
        assert_eq!(s.status()["url"], "unset");
        assert!(s.ready().unwrap_err().contains("notify.url"));
    }

    #[test]
    fn urls_must_be_https_or_local() {
        assert!(url_ok("https://api2.cursor.sh/automations/webhook/abc"));
        assert!(url_ok("http://127.0.0.1:8080/hook"));
        assert!(!url_ok("http://example.com/hook"));
        assert!(!url_ok("https://x/\"y"));
        assert!(!url_ok("ftp://x"));
    }

    #[test]
    fn the_secret_needs_a_private_file() {
        let dir = std::env::temp_dir().join(format!("bird-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        assert_eq!(read_secret(&path), Err(SecretProblem::Missing));
        std::fs::write(&path, "tok-123\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_secret(&path), Err(SecretProblem::TooOpen));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_secret(&path).as_deref(), Ok("tok-123"));
        assert_eq!(read_secret(&dir), Err(SecretProblem::NotAFile));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_curl_config_escapes_and_keeps_the_secret_off_argv() {
        let cfg = curl_config("https://h/p", "s3cr3t", r#"{"a":"b\"c\\d"}"#);
        assert!(cfg.contains("header = \"Authorization: Bearer s3cr3t\""), "{cfg}");
        assert!(cfg.contains(r#"data-binary = "{\"a\":\"b\\\"c\\\\d\"}""#), "{cfg}");
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 3), "ab");
    }
}
