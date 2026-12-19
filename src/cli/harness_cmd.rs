//! `bird harness list|add|edit|remove|enable|disable` and `bird new`.

use super::*;
use crate::harness::{self, Harness};

pub(super) const HARNESS_USAGE: &str = "usage: bird harness list [--enabled] [--json]
       bird harness add <name> --command CMD [--label L] [--shell SH] [--env K=V]... [--waiting TEXT]... [--permission TEXT]... [--disabled] [--args ARG...]
       bird harness edit <name> [--command CMD] [--label L] [--shell SH|none] [--env K=V]... [--clear-env] [--waiting TEXT]... [--permission TEXT]... [--clear-hints] [--args ARG...]
       bird harness remove|enable|disable <name>";

pub(super) const NEW_USAGE: &str = "usage: bird new <harness> [--name NAME] [--cwd PATH] [--model M] [--json] [-- ARGS...]";

fn shell_env() -> Option<String> {
    env::var("SHELL").ok().filter(|s| !s.is_empty())
}

fn path_env() -> Option<String> {
    env::var("PATH").ok()
}

/// One harness as `bird harness list --json` prints it: the stored fields,
/// plus `argv` (what `bird new` would run here, null when it cannot) and
/// `available` (its program, or its shell, is on PATH).
fn harness_json(h: &Harness) -> Value {
    let shell = shell_env();
    let mut v = h.to_json();
    v["argv"] = json!(h.argv(shell.as_deref()).ok());
    v["available"] = json!(h.available(path_env().as_deref(), shell.as_deref()));
    v
}

pub(super) fn cmd_harness(args: &[&str], right: &[String], json_out: bool) -> Result<Outcome, BirdError> {
    let sub = args.first().copied().unwrap_or("list");
    let rest = if args.is_empty() { args } else { &args[1..] };
    match sub {
        "list" => harness_list(rest, json_out),
        "add" => harness_add(rest, right, json_out),
        "edit" => harness_edit(rest, right, json_out),
        "remove" | "rm" => harness_remove(rest, json_out),
        "enable" => harness_switch(rest, true, json_out),
        "disable" => harness_switch(rest, false, json_out),
        _ => Err(usage(HARNESS_USAGE)),
    }
}

fn harness_list(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    let enabled_only = match args {
        [] => false,
        ["--enabled"] => true,
        _ => return Err(usage(HARNESS_USAGE)),
    };
    let list = harness::load()?;
    let shown: Vec<&Harness> = list.iter().filter(|h| !enabled_only || h.enabled).collect();
    if json_out {
        return Ok(ok(Value::Array(shown.iter().map(|h| harness_json(h)).collect()).to_string()));
    }
    let shell = shell_env();
    let path = path_env();
    let mut lines = Vec::new();
    for h in shown {
        let state = if h.enabled { "enabled" } else { "disabled" };
        let avail = if h.available(path.as_deref(), shell.as_deref()) { "" } else { "  (not found)" };
        let via = h.shell.as_deref().map(|s| format!("  via {s} -lic")).unwrap_or_default();
        let mut cmd = vec![h.command.clone()];
        cmd.extend(h.args.iter().cloned());
        lines.push(format!("{:<12} {:<9} {:<12} {}{via}{avail}", h.name, state, h.label, cmd.join(" ")));
    }
    Ok(ok(lines.join("\n")))
}

/// Flags shared by add and edit. `None` leaves a field as it is.
#[derive(Default)]
struct Changes {
    command: Option<String>,
    label: Option<String>,
    shell: Option<Option<String>>,
    env: Vec<String>,
    clear_env: bool,
    waiting: Vec<String>,
    permission: Vec<String>,
    clear_hints: bool,
    args: Option<Vec<String>>,
    disabled: bool,
}

fn parse_changes(args: &[&str], right: &[String], adding: bool) -> Result<Changes, BirdError> {
    let mut c = Changes::default();
    let mut i = 0;
    let value = |i: usize, flag: &str| -> Result<String, BirdError> {
        args.get(i + 1)
            .map(|v| v.to_string())
            .ok_or_else(|| usage(&format!("missing value for {flag}")))
    };
    while i < args.len() {
        match args[i] {
            "--command" => c.command = Some(value(i, "--command")?),
            "--label" => c.label = Some(value(i, "--label")?),
            "--shell" => {
                let s = value(i, "--shell")?;
                c.shell = Some(if s == "none" { None } else { Some(s) });
            }
            "--env" => c.env.push(value(i, "--env")?),
            "--waiting" => c.waiting.push(value(i, "--waiting")?),
            "--permission" => c.permission.push(value(i, "--permission")?),
            "--clear-env" if !adding => {
                c.clear_env = true;
                i += 1;
                continue;
            }
            "--clear-hints" if !adding => {
                c.clear_hints = true;
                i += 1;
                continue;
            }
            "--disabled" if adding => {
                c.disabled = true;
                i += 1;
                continue;
            }
            // --args takes everything after it (put it last).
            "--args" => {
                c.args = Some(args[i + 1..].iter().map(|a| a.to_string()).collect());
                break;
            }
            _ => return Err(usage(HARNESS_USAGE)),
        }
        i += 2;
    }
    if !right.is_empty() {
        c.args.get_or_insert_with(Vec::new).extend(right.iter().cloned());
    }
    Ok(c)
}

fn apply(h: &mut Harness, c: Changes) {
    if let Some(cmd) = c.command {
        h.command = cmd;
    }
    if let Some(label) = c.label {
        h.label = label;
    }
    if let Some(shell) = c.shell {
        h.shell = shell;
    }
    if c.clear_env {
        h.env.clear();
    }
    if !c.env.is_empty() {
        h.env = c.env;
    }
    if c.clear_hints {
        h.waiting.clear();
        h.permission.clear();
    }
    if !c.waiting.is_empty() {
        h.waiting = c.waiting;
    }
    if !c.permission.is_empty() {
        h.permission = c.permission;
    }
    if let Some(args) = c.args {
        h.args = args;
    }
}

fn harness_name<'a>(args: &[&'a str]) -> Result<&'a str, BirdError> {
    let name = *args.first().ok_or_else(|| usage(HARNESS_USAGE))?;
    if !harness::valid_name(name) {
        return Err(BirdError::new(
            code::INVALID_NAME,
            "harness name: 1 to 32 of [A-Za-z0-9._-], not starting with - or .",
        ));
    }
    Ok(name)
}

fn not_found(name: &str) -> BirdError {
    BirdError::new(code::NOT_FOUND, format!("no harness named {name} (bird harness list)"))
}

fn changed(h: &Harness, json_out: bool, verb: &str) -> Outcome {
    if json_out {
        return ok(json!({"harness": harness_json(h)}).to_string());
    }
    ok(format!("{verb}: {}", h.name))
}

fn harness_add(args: &[&str], right: &[String], json_out: bool) -> Result<Outcome, BirdError> {
    let name = harness_name(args)?;
    let changes = parse_changes(&args[1..], right, true)?;
    let command = changes
        .command
        .clone()
        .ok_or_else(|| usage("bird harness add needs --command CMD"))?;
    let mut list = harness::load()?;
    if harness::find(&list, name).is_some() {
        return Err(BirdError::new(
            code::NAME_TAKEN,
            format!("harness {name} exists (bird harness edit {name} ...)"),
        ));
    }
    let mut h = Harness::new(name, &command);
    h.enabled = !changes.disabled;
    apply(&mut h, changes);
    h.validate()?;
    list.push(h.clone());
    harness::save(&list)?;
    Ok(changed(&h, json_out, "added"))
}

fn harness_edit(args: &[&str], right: &[String], json_out: bool) -> Result<Outcome, BirdError> {
    let name = harness_name(args)?;
    let changes = parse_changes(&args[1..], right, false)?;
    let mut list = harness::load()?;
    let h = list.iter_mut().find(|h| h.name == name).ok_or_else(|| not_found(name))?;
    apply(h, changes);
    h.validate()?;
    let h = h.clone();
    harness::save(&list)?;
    Ok(changed(&h, json_out, "edited"))
}

fn harness_remove(args: &[&str], json_out: bool) -> Result<Outcome, BirdError> {
    if args.len() != 1 {
        return Err(usage(HARNESS_USAGE));
    }
    let name = harness_name(args)?;
    let mut list = harness::load()?;
    let before = list.len();
    list.retain(|h| h.name != name);
    if list.len() == before {
        return Err(not_found(name));
    }
    harness::save(&list)?;
    if json_out {
        return Ok(ok(json!({"removed": name}).to_string()));
    }
    Ok(ok(format!("removed: {name}")))
}

fn harness_switch(args: &[&str], on: bool, json_out: bool) -> Result<Outcome, BirdError> {
    if args.len() != 1 {
        return Err(usage(HARNESS_USAGE));
    }
    let name = harness_name(args)?;
    let mut list = harness::load()?;
    let h = list.iter_mut().find(|h| h.name == name).ok_or_else(|| not_found(name))?;
    h.enabled = on;
    harness::save(&list)?;
    if json_out {
        return Ok(ok(json!({"name": name, "enabled": on}).to_string()));
    }
    Ok(ok(format!("{name}: {}", if on { "enabled" } else { "disabled" })))
}

/// `<harness>-<project>`, then `-2`, `-3`, ... while taken.
pub(super) fn free_name(harness: &str, cwd: &Path, taken: &[String]) -> String {
    let project: String = cwd
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
        .collect();
    let project = project.trim_start_matches(['-', '.']);
    let project: String = project.chars().take(40).collect();
    let base = if project.is_empty() { harness.to_string() } else { format!("{harness}-{project}") };
    let base: String = base.chars().take(58).collect();
    let mut name = base.clone();
    let mut n = 1;
    while taken.iter().any(|t| *t == name) || !name::validate(&name) {
        n += 1;
        name = format!("{base}-{n}");
    }
    name
}

pub(super) fn cmd_new(args: &[&str], extra: &[String], json_out: bool) -> Result<Outcome, BirdError> {
    let which = *args.first().ok_or_else(|| usage(NEW_USAGE))?;
    if which.starts_with('-') {
        return Err(usage(NEW_USAGE));
    }
    let mut name_arg = None;
    let mut cwd_arg = None;
    let mut model = None;
    let mut i = 1;
    while i < args.len() {
        let v = args.get(i + 1).copied();
        match (args[i], v) {
            ("--name", Some(v)) => name_arg = Some(v),
            ("--cwd", Some(v)) => cwd_arg = Some(v),
            ("--model", Some(v)) => model = Some(v),
            _ => return Err(usage(NEW_USAGE)),
        }
        i += 2;
    }
    if let Some(m) = model {
        if m.is_empty() || m.starts_with('-') || m.len() > 128 || m.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(usage("--model takes one model name, such as opus or gpt-5.5"));
        }
    }
    let list = harness::load()?;
    let h = harness::find(&list, which).ok_or_else(|| not_found(which))?;
    if !h.enabled {
        return Err(BirdError::new(
            code::HARNESS_DISABLED,
            format!("harness {which} is disabled (bird harness enable {which})"),
        ));
    }
    let mut argv = h.argv(shell_env().as_deref())?;
    // Per launch: --model (each agent takes --model M) and anything after
    // `--`, appended as plain arguments (never through a shell script).
    if let Some(m) = model {
        argv.push("--model".into());
        argv.push(m.to_string());
    }
    argv.extend(extra.iter().cloned());
    let cwd = match cwd_arg {
        Some(path) => runtime::absolute(Path::new(path)),
        None => env::current_dir(),
    }
    .map_err(|_| BirdError::new(code::INVALID_REQUEST, "cwd is not usable"))?;
    if !cwd.is_dir() {
        return Err(BirdError::new(code::INVALID_REQUEST, "cwd is not usable"));
    }
    let runtime_dir = prepared_runtime()?;
    let name = match name_arg {
        Some(n) => {
            validate_name(n)?;
            n.to_string()
        }
        None => {
            let panes = call(&runtime_dir, "pane.list", json!({}), Duration::from_secs(10))?;
            let taken: Vec<String> = panes["panes"]
                .as_array()
                .map(|a| a.iter().filter_map(|p| p["name"].as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            free_name(&h.name, &cwd, &taken)
        }
    };
    let mut result = call(
        &runtime_dir,
        "pane.spawn",
        super::with_client_env("pane.spawn", json!({"name": name, "cwd": cwd, "argv": argv})),
        Duration::from_secs(10),
    )?;
    if json_out {
        result["harness"] = json!(h.name);
        if let Some(m) = model {
            result["model_requested"] = json!(m);
        }
        return Ok(ok(result.to_string()));
    }
    let pid = result.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
    let mut text = format!("name: {name}\nharness: {}\npid: {pid}", h.name);
    if let Some(m) = model {
        text.push_str(&format!("\nmodel: {m}"));
    }
    Ok(ok(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn add_flags_and_args_parse() {
        let c = parse_changes(
            &["--command", "agent", "--shell", "bash", "--label", "Cursor", "--waiting", "Run?", "--waiting", "Ok?", "--args", "--model", "x"],
            &[],
            true,
        )
        .unwrap();
        assert_eq!(c.command.as_deref(), Some("agent"));
        assert_eq!(c.shell, Some(Some("bash".into())));
        assert_eq!(c.waiting, s(&["Run?", "Ok?"]));
        assert_eq!(c.args, Some(s(&["--model", "x"])), "--args takes the rest");
        let c = parse_changes(&["--command", "pi"], &s(&["--provider", "a b"]), true).unwrap();
        assert_eq!(c.args, Some(s(&["--provider", "a b"])), "-- ARG... works too");
        assert!(parse_changes(&["--clear-env"], &[], true).is_err(), "edit-only flag");
        assert!(parse_changes(&["--disabled"], &[], false).is_err(), "add-only flag");
        assert!(parse_changes(&["--command"], &[], true).is_err(), "missing value");
        assert!(parse_changes(&["--bogus", "x"], &[], true).is_err());
    }

    #[test]
    fn edit_replaces_only_what_is_given() {
        let mut h = Harness::new("cursor", "agent");
        h.shell = Some("bash".into());
        h.args = s(&["-a"]);
        h.waiting = s(&["w"]);
        apply(&mut h, parse_changes(&["--label", "Cursor CLI"], &[], false).unwrap());
        assert_eq!((h.label.as_str(), h.args.clone(), h.shell.clone()), ("Cursor CLI", s(&["-a"]), Some("bash".into())));
        apply(&mut h, parse_changes(&["--shell", "none", "--clear-hints", "--args"], &[], false).unwrap());
        assert_eq!((h.shell.clone(), h.args.len(), h.waiting.len()), (None, 0, 0));
    }

    #[test]
    fn free_name_skips_taken_names() {
        let cwd = Path::new("/x/my project");
        assert_eq!(free_name("pi", cwd, &[]), "pi-my-project");
        assert_eq!(free_name("pi", cwd, &s(&["pi-my-project"])), "pi-my-project-2");
        assert_eq!(free_name("pi", Path::new("/"), &[]), "pi");
    }
}
