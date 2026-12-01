//! Harnesses: the agent programs a new agent can be started with (the
//! new-agent dropdown of the Neovim float, and `bird new`).
//!
//! The list lives in `harnesses.json` next to `config.json` (owner-only:
//! the directory is 0700, the file 0600). A missing file means the default
//! list: grok, claude, codex, all enabled. The first change writes the whole
//! list. A file that is not a regular file owned by this user with mode
//! 0600 (no group or other bits) is refused, since its commands get run.
//!
//! Each harness has a `name` (`[A-Za-z0-9._-]`, 1 to 32), a `label` for
//! menus, a `command` and `args`, optional `env` (`KEY=VALUE`, set with
//! `env`), `enabled`, an optional `shell`, and optional `waiting` and
//! `permission` text hints.
//!
//! `shell` runs the command through an interactive login shell, so a shell
//! function or alias from the user's rc files works (`bash`, `zsh`, `sh`,
//! `ksh`, `dash`, an absolute path to one of them, or `login` for `$SHELL`).
//! The argv is then `SHELL -lic 'COMMAND "$@"' COMMAND ARGS...`: the script
//! is fixed text plus the command word, which must be a plain word
//! (`[A-Za-z0-9._+-]`, not starting with `-`), and every arg is passed as a
//! positional parameter, never pasted into the script.
//!
//! Hints are extra lowercase-insensitive substrings: when one appears near
//! the bottom of a pane started from this harness, the pane is `waiting`
//! (a question or a permission prompt needs an answer), next to the
//! built-in markers.

use crate::config;
use crate::error::{code, BirdError};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

pub const FILE_NAME: &str = "harnesses.json";
const MAX_FILE: u64 = 64 * 1024;
const MAX_HARNESSES: usize = 64;
const MAX_ARGS: usize = 64;
const MAX_HINTS: usize = 16;
const MAX_HINT: usize = 200;
const MAX_ITEM: usize = 4096;
const SHELLS: &[&str] = &["bash", "zsh", "sh", "ksh", "dash"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Harness {
    pub name: String,
    pub label: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub enabled: bool,
    pub shell: Option<String>,
    pub waiting: Vec<String>,
    pub permission: Vec<String>,
}

impl Harness {
    pub fn new(name: &str, command: &str) -> Self {
        Self {
            name: name.to_string(),
            label: name.to_string(),
            command: command.to_string(),
            args: Vec::new(),
            env: Vec::new(),
            enabled: true,
            shell: None,
            waiting: Vec::new(),
            permission: Vec::new(),
        }
    }

    /// The argv `bird new` runs. `login_shell` is `$SHELL`, used when
    /// `shell` is `login`.
    pub fn argv(&self, login_shell: Option<&str>) -> Result<Vec<String>, BirdError> {
        let mut argv = Vec::new();
        if !self.env.is_empty() {
            argv.push("env".to_string());
            argv.extend(self.env.iter().cloned());
        }
        match &self.shell {
            None => argv.push(self.command.clone()),
            Some(shell) => {
                let shell = resolve_shell(shell, login_shell)?;
                let script = shell_script(&self.command, &shell)?;
                argv.push(shell);
                argv.push("-lic".to_string());
                argv.push(script);
                argv.push(self.command.clone());
            }
        }
        argv.extend(self.args.iter().cloned());
        Ok(argv)
    }

    /// Is `argv` what this harness starts? The shell program itself may
    /// differ (`login` follows `$SHELL`); every other item must match.
    /// Started from this harness: its argv, possibly with more arguments
    /// after it (`bird new --model M -- ARGS`).
    pub fn matches(&self, argv: &[String]) -> bool {
        let shell_at = if self.env.is_empty() { 0 } else { 1 + self.env.len() };
        let login = argv.get(shell_at).map(String::as_str);
        self.argv(login).is_ok_and(|mine| argv.starts_with(&mine))
    }

    /// Can this harness start here? A plain command must be on `PATH` (or
    /// an existing executable path); a shell harness needs its shell.
    pub fn available(&self, path_var: Option<&str>, login_shell: Option<&str>) -> bool {
        match &self.shell {
            Some(shell) => resolve_shell(shell, login_shell)
                .map(|s| find_program(&s, path_var).is_some())
                .unwrap_or(false),
            None => find_program(&self.command, path_var).is_some(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "label": self.label,
            "command": self.command,
            "args": self.args,
            "env": self.env,
            "enabled": self.enabled,
            "shell": self.shell,
            "waiting": self.waiting,
            "permission": self.permission,
        })
    }

    fn from_json(value: &Value) -> Result<Self, BirdError> {
        let bad = |what: &str| BirdError::new(code::INVALID_REQUEST, format!("harnesses.json: {what}"));
        let obj = value.as_object().ok_or_else(|| bad("each harness must be an object"))?;
        let s = |key: &str| obj.get(key).and_then(Value::as_str).map(str::to_string);
        let list = |key: &str| -> Result<Vec<String>, BirdError> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|v| v.as_str().map(str::to_string).ok_or_else(|| bad(&format!("{key} must hold strings"))))
                    .collect(),
                Some(_) => Err(bad(&format!("{key} must be a list"))),
            }
        };
        let name = s("name").ok_or_else(|| bad("a harness has no name"))?;
        let command = s("command").ok_or_else(|| bad("a harness has no command"))?;
        let h = Harness {
            label: s("label").unwrap_or_else(|| name.clone()),
            name,
            command,
            args: list("args")?,
            env: list("env")?,
            enabled: obj.get("enabled").and_then(Value::as_bool) != Some(false),
            shell: s("shell"),
            waiting: list("waiting")?,
            permission: list("permission")?,
        };
        h.validate()?;
        Ok(h)
    }

    /// Every rule a harness must pass before it is saved or used.
    pub fn validate(&self) -> Result<(), BirdError> {
        let bad = |what: String| Err(BirdError::new(code::INVALID_REQUEST, what));
        if !valid_name(&self.name) {
            return bad("harness name: 1 to 32 of [A-Za-z0-9._-], not starting with - or .".into());
        }
        if self.label.is_empty() || self.label.chars().count() > 64 || self.label.chars().any(char::is_control) {
            return bad("label: 1 to 64 printable characters".into());
        }
        if self.command.is_empty() || !plain_text(&self.command) {
            return bad("command: a program name or path, no control characters".into());
        }
        if self.command.starts_with('-') {
            return bad("command must not start with -".into());
        }
        if self.args.len() > MAX_ARGS || !self.args.iter().all(|a| plain_text(a)) {
            return bad(format!("args: at most {MAX_ARGS}, no control characters"));
        }
        if self.env.len() > MAX_ARGS || !self.env.iter().all(|e| valid_env(e)) {
            return bad("env: KEY=VALUE, KEY of [A-Za-z_][A-Za-z0-9_]*".into());
        }
        if let Some(shell) = &self.shell {
            shell_ok(shell)?;
            shell_script(&self.command, shell)?;
        }
        for (key, hints) in [("waiting", &self.waiting), ("permission", &self.permission)] {
            if hints.len() > MAX_HINTS
                || !hints.iter().all(|h| !h.trim().is_empty() && h.chars().count() <= MAX_HINT && plain_text(h))
            {
                return bad(format!("{key} hints: at most {MAX_HINTS}, each 1 to {MAX_HINT} characters"));
            }
        }
        Ok(())
    }
}

pub fn valid_name(name: &str) -> bool {
    name.len() <= 32 && crate::name::validate(name) && !name.starts_with('.')
}

fn plain_text(s: &str) -> bool {
    s.len() <= MAX_ITEM && !s.chars().any(char::is_control)
}

fn valid_env(e: &str) -> bool {
    let Some((key, value)) = e.split_once('=') else {
        return false;
    };
    let mut chars = key.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && plain_text(value)
}

/// `bash`, `zsh`, ... by name or absolute path, or `login` (`$SHELL`).
fn shell_ok(shell: &str) -> Result<(), BirdError> {
    if shell == "login" {
        return Ok(());
    }
    let base = shell.rsplit('/').next().unwrap_or(shell);
    let path_ok = !shell.contains('/') || (shell.starts_with('/') && plain_text(shell));
    if path_ok && SHELLS.contains(&base) {
        return Ok(());
    }
    Err(BirdError::new(
        code::INVALID_REQUEST,
        format!("shell: one of {}, an absolute path to one, or login ($SHELL)", SHELLS.join(", ")),
    ))
}

fn resolve_shell(shell: &str, login_shell: Option<&str>) -> Result<String, BirdError> {
    shell_ok(shell)?;
    if shell != "login" {
        return Ok(shell.to_string());
    }
    let login = login_shell.filter(|s| !s.is_empty()).ok_or_else(|| {
        BirdError::new(code::INVALID_REQUEST, "shell login: $SHELL is not set")
    })?;
    shell_ok(login).map_err(|_| {
        BirdError::new(
            code::INVALID_REQUEST,
            format!("shell login: $SHELL is not one of {}; name the shell instead", SHELLS.join(", ")),
        )
    })?;
    Ok(login.to_string())
}

/// The fixed `-c` script for a shell harness: the command word, then
/// `"$@"`. The word is checked to be plain, so nothing in it is shell syntax.
/// `bash -lic` reads `~/.bash_profile`, not `~/.bashrc`; when the command
/// is not defined after that, bash sources `~/.bashrc` first (on its own
/// line, so an alias defined there applies to the next one).
pub fn shell_script(command: &str, shell: &str) -> Result<String, BirdError> {
    let plain = !command.is_empty()
        && !command.starts_with('-')
        && command.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'));
    if !plain {
        return Err(BirdError::new(
            code::INVALID_REQUEST,
            "with --shell, the command must be one plain word ([A-Za-z0-9._+-]); put arguments in --args",
        ));
    }
    if shell.rsplit('/').next() == Some("bash") {
        return Ok(format!(
            "type {command} >/dev/null 2>&1 || {{ [ -r \"$HOME/.bashrc\" ] && . \"$HOME/.bashrc\"; }}\n{command} \"$@\""
        ));
    }
    Ok(format!("{command} \"$@\""))
}

fn find_program(program: &str, path_var: Option<&str>) -> Option<PathBuf> {
    let executable = |p: &Path| {
        fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let p = PathBuf::from(program);
        return executable(&p).then_some(p);
    }
    path_var?
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(program))
        .find(|p| executable(p))
}

/// The list used when there is no `harnesses.json`.
pub fn defaults() -> Vec<Harness> {
    let mut grok = Harness::new("grok", "grok");
    grok.label = "Grok".into();
    let mut claude = Harness::new("claude", "claude");
    claude.label = "Claude".into();
    // The classic renderer: the fullscreen one pins the last prompt in a
    // bar at the top of the pane.
    claude.env = vec![
        "CLAUDE_CODE_NO_FLICKER=0".into(),
        "CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1".into(),
    ];
    let mut codex = Harness::new("codex", "codex");
    codex.label = "Codex".into();
    vec![grok, claude, codex]
}

pub fn file_path() -> Result<PathBuf, BirdError> {
    Ok(config::dir()?.join(FILE_NAME))
}

/// The harness list: `harnesses.json`, or the defaults when it is missing.
pub fn load() -> Result<Vec<Harness>, BirdError> {
    load_from(&file_path()?)
}

pub fn load_from(path: &Path) -> Result<Vec<Harness>, BirdError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(defaults()),
        Err(_) => return Err(unusable("cannot be read")),
    };
    if !meta.file_type().is_file() {
        return Err(unusable("is not a regular file"));
    }
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(unusable("is not owned by you"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(unusable("is open to others (chmod 600 it)"));
    }
    if meta.len() > MAX_FILE {
        return Err(unusable("is too large"));
    }
    let text = fs::read_to_string(path).map_err(|_| unusable("cannot be read"))?;
    parse(&text)
}

fn unusable(why: &str) -> BirdError {
    BirdError::new(code::UNAVAILABLE, format!("harnesses.json {why}"))
}

pub fn parse(text: &str) -> Result<Vec<Harness>, BirdError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| BirdError::new(code::INVALID_REQUEST, "harnesses.json is not valid JSON"))?;
    let items = value
        .get("harnesses")
        .and_then(Value::as_array)
        .ok_or_else(|| BirdError::new(code::INVALID_REQUEST, "harnesses.json: no \"harnesses\" list"))?;
    let list: Vec<Harness> = items.iter().map(Harness::from_json).collect::<Result<_, _>>()?;
    check_list(&list)?;
    Ok(list)
}

fn check_list(list: &[Harness]) -> Result<(), BirdError> {
    if list.len() > MAX_HARNESSES {
        return Err(BirdError::new(code::INVALID_REQUEST, format!("at most {MAX_HARNESSES} harnesses")));
    }
    let mut seen = std::collections::HashSet::new();
    for h in list {
        if !seen.insert(h.name.as_str()) {
            return Err(BirdError::new(code::INVALID_REQUEST, format!("harness {} is listed twice", h.name)));
        }
    }
    Ok(())
}

pub fn render(list: &[Harness]) -> Result<Vec<u8>, BirdError> {
    check_list(list)?;
    for h in list {
        h.validate()?;
    }
    let value = json!({"harnesses": list.iter().map(Harness::to_json).collect::<Vec<_>>()});
    let mut body = serde_json::to_vec_pretty(&value)
        .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write harnesses.json"))?;
    body.push(b'\n');
    if body.len() as u64 > MAX_FILE {
        return Err(BirdError::new(code::TOO_LARGE, "harnesses.json would be too large"));
    }
    Ok(body)
}

/// Write the whole list (0600, atomically).
pub fn save(list: &[Harness]) -> Result<(), BirdError> {
    let body = render(list)?;
    config::write_private_file(FILE_NAME, &body)
}

pub fn find<'a>(list: &'a [Harness], name: &str) -> Option<&'a Harness> {
    list.iter().find(|h| h.name == name)
}

/// The harness a pane's launch argv came from, if any.
pub fn of_argv<'a>(list: &'a [Harness], argv: &[String]) -> Option<&'a Harness> {
    list.iter().find(|h| h.matches(argv))
}

/// Cached view of the list for the daemon's screen sampler: the file is
/// looked at again at most every two seconds, and read again only when
/// its size or mtime changed.
struct Cache {
    checked: Option<Instant>,
    stamp: Option<(u64, SystemTime)>,
    list: Vec<Harness>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache { checked: None, stamp: None, list: Vec::new() });

fn cached() -> Vec<Harness> {
    let mut cache = match CACHE.lock() {
        Ok(c) => c,
        Err(p) => p.into_inner(),
    };
    let due = cache.checked.is_none_or(|at| at.elapsed() >= Duration::from_secs(2));
    if due {
        cache.checked = Some(Instant::now());
        let path = file_path().ok();
        let stamp = path
            .as_ref()
            .and_then(|p| fs::symlink_metadata(p).ok())
            .and_then(|m| Some((m.len(), m.modified().ok()?)));
        if stamp != cache.stamp || cache.stamp.is_none() {
            cache.stamp = stamp;
            cache.list = path.map(|p| load_from(&p).unwrap_or_default()).unwrap_or_default();
        }
    }
    cache.list.clone()
}

/// The harness name and lowercased hints for a pane started with `argv`.
pub fn hints_for(argv: &[String]) -> Option<(String, Vec<String>)> {
    let list = cached();
    let h = of_argv(&list, argv)?;
    let hints = h
        .waiting
        .iter()
        .chain(&h.permission)
        .map(|s| s.trim().to_lowercase())
        .collect();
    Some((h.name.clone(), hints))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn scratch(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("bird-harness-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_are_grok_claude_codex_enabled() {
        let d = defaults();
        let names: Vec<&str> = d.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["grok", "claude", "codex"]);
        assert!(d.iter().all(|h| h.enabled && h.validate().is_ok()));
        assert_eq!(
            find(&d, "claude").unwrap().argv(None).unwrap(),
            v(&["env", "CLAUDE_CODE_NO_FLICKER=0", "CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1", "claude"])
        );
        assert_eq!(find(&d, "grok").unwrap().argv(None).unwrap(), v(&["grok"]));
    }

    #[test]
    fn missing_file_means_defaults() {
        let dir = scratch("missing");
        assert_eq!(load_from(&dir.join(FILE_NAME)).unwrap(), defaults());
    }

    #[test]
    fn shell_harness_passes_args_as_positional_parameters() {
        let mut h = Harness::new("cursor", "agent");
        h.shell = Some("bash".into());
        h.args = v(&["--model", "x; rm -rf /", "$(id)"]);
        let bash_script = "type agent >/dev/null 2>&1 || { [ -r \"$HOME/.bashrc\" ] && . \"$HOME/.bashrc\"; }\nagent \"$@\"";
        assert_eq!(
            h.argv(None).unwrap(),
            v(&["bash", "-lic", bash_script, "agent", "--model", "x; rm -rf /", "$(id)"])
        );
        assert!(h.matches(&h.argv(None).unwrap()));
        h.shell = Some("login".into());
        assert_eq!(h.argv(Some("/bin/zsh")).unwrap()[0], "/bin/zsh");
        assert!(h.argv(None).is_err(), "login needs $SHELL");
        assert!(h.argv(Some("/usr/local/bin/fish")).is_err(), "only POSIX-style shells");
        assert!(h.matches(&v(&["/bin/zsh", "-lic", "agent \"$@\"", "agent", "--model", "x; rm -rf /", "$(id)"])));
        assert!(!h.matches(&v(&["/bin/zsh", "-lic", "agent \"$@\"", "agent"])));
    }

    #[test]
    fn shell_command_must_be_one_plain_word() {
        for bad in ["agent; id", "a b", "$(id)", "`id`", "-x", "a|b", "a\"b", "", "a/b"] {
            let mut h = Harness::new("x", bad);
            h.shell = Some("bash".into());
            assert!(h.validate().is_err(), "{bad:?}");
        }
        for good in ["agent", "cursor-agent", "pi", "c++", "a.b_c"] {
            let mut h = Harness::new("x", good);
            h.shell = Some("zsh".into());
            assert!(h.validate().is_ok(), "{good:?}");
        }
    }

    #[test]
    fn validation_rejects_bad_fields() {
        let ok = Harness::new("pi", "pi");
        assert!(ok.validate().is_ok());
        for name in ["", "-a", ".a", "a b", &"a".repeat(33)] {
            let mut h = ok.clone();
            h.name = name.to_string();
            assert!(h.validate().is_err(), "{name:?}");
        }
        let mut h = ok.clone();
        h.command = "-c".into();
        assert!(h.validate().is_err());
        let mut h = ok.clone();
        h.args = vec!["a\nb".into()];
        assert!(h.validate().is_err());
        let mut h = ok.clone();
        h.env = vec!["1X=y".into()];
        assert!(h.validate().is_err());
        let mut h = ok.clone();
        h.shell = Some("python".into());
        assert!(h.validate().is_err());
        let mut h = ok.clone();
        h.shell = Some("bin/bash".into());
        assert!(h.validate().is_err(), "relative shell path");
        let mut h = ok.clone();
        h.waiting = vec!["  ".into()];
        assert!(h.validate().is_err());
    }

    #[test]
    fn round_trips_and_refuses_duplicates() {
        let mut list = defaults();
        let mut cursor = Harness::new("cursor", "agent");
        cursor.shell = Some("bash".into());
        cursor.waiting = vec!["Run this command?".into()];
        cursor.permission = vec!["Allow?".into()];
        list.push(cursor);
        list[2].enabled = false;
        let body = render(&list).unwrap();
        assert_eq!(parse(std::str::from_utf8(&body).unwrap()).unwrap(), list);
        list.push(Harness::new("grok", "grok"));
        assert!(render(&list).is_err());
    }

    #[test]
    fn file_must_be_owner_only() {
        let dir = scratch("perm");
        let path = dir.join(FILE_NAME);
        fs::write(&path, render(&defaults()).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_from(&path).unwrap_err();
        assert!(err.message.contains("chmod 600"), "{}", err.message);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load_from(&path).unwrap(), defaults());
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(load_from(&link).is_err(), "symlink refused");
    }

    #[test]
    fn available_checks_path_or_shell() {
        let dir = scratch("path");
        let bin = dir.join("pi");
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.to_string_lossy().into_owned();
        assert!(Harness::new("pi", "pi").available(Some(&path), None));
        assert!(!Harness::new("nope", "nope-not-here").available(Some(&path), None));
        let mut f = Harness::new("cursor", "agent");
        f.shell = Some("/bin/sh".into());
        assert!(f.available(Some(&path), None), "a shell harness needs only its shell");
    }
}
