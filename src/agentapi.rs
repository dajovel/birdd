//! Compact views of agent panes for bots that reach this machine through
//! one-shot shell commands: a one-word state, the reply text of the last
//! prompt without the agent's screen chrome, and the question an agent is
//! waiting on with its numbered options.
//!
//! Everything here is pure text handling; the daemon supplies the lines.

/// The state a bot acts on: `working`, `waiting` (a question or permission
/// prompt needs an answer), `idle` (ready for a prompt), `exited`,
/// `starting`, or `unknown`.
pub fn state_word(lifecycle: &str, activity: &str) -> &'static str {
    if lifecycle == "exited" {
        return "exited";
    }
    match activity {
        "working" => "working",
        "blocked" => "waiting",
        "idle" | "done" => "idle",
        _ if lifecycle == "starting" => "starting",
        _ => "unknown",
    }
}

const FRAME: &str = "─━═╭╮╰╯│┃┌┐└┘├┤┬┴┼▔▁▏▕-";
const COMPOSER: [&str; 4] = ["❯", "›", ">", "▌"];

/// A horizontal rule or a box edge: mostly frame characters.
fn is_rule(line: &str) -> bool {
    let t = line.trim();
    // A box edge with a label in it: `╰── Grok 4.7 (high) · plan ─╯`.
    let corner = |c: Option<char>| c.is_some_and(|c| "╭╮╰╯┌┐└┘".contains(c));
    if corner(t.chars().next()) && corner(t.chars().last()) {
        return true;
    }
    let total = t.chars().filter(|c| !c.is_whitespace()).count();
    let frame = t.chars().filter(|c| FRAME.contains(*c)).count();
    frame >= 3 && frame * 10 >= total * 6
}

/// The text inside box borders: `│ text │` gives `text`.
fn unboxed(line: &str) -> &str {
    line.trim()
        .trim_start_matches(['│', '┃'])
        .trim_end_matches(['│', '┃'])
        .trim()
}

/// An input box line: a prompt glyph alone or with placeholder text.
fn is_composer(line: &str) -> bool {
    let t = unboxed(line);
    COMPOSER.iter().any(|g| t == *g || t.starts_with(&format!("{g} ")) || t.starts_with(&format!("{g}\u{a0}")))
}

const HINTS: &[&str] = &[
    "? for shortcuts",
    "shift+tab",
    "esc to",
    "ctrl+",
    "tab:",
    "auto mode",
    "accept edits",
    "bypass permissions",
    "plan mode",
    "% left",
    "context left",
    "shortcuts",
    "enter to send",
    "for newline",
];

fn is_hint(line: &str) -> bool {
    let lower = line.to_lowercase();
    HINTS.iter().any(|h| lower.contains(h))
}

/// The agent's input box, if one shows: the last line that is a prompt
/// glyph alone or with text. Above it is the agent's output; below it, its
/// footer.
pub fn input_line(lines: &[String]) -> Option<usize> {
    lines.iter().rposition(|l| is_composer(l))
}

/// "✻ Brewed for 8s · done", "Worked for 1m22s", "◆ Thought for 16.9s".
pub fn is_timing(line: &str) -> bool {
    let t = line.trim_start_matches(|c: char| !c.is_alphanumeric());
    let Some(at) = t.find(" for ") else {
        return false;
    };
    if t[..at].contains(' ') && !t.starts_with("Worked") && !t.starts_with("Thought") {
        return false;
    }
    let rest = &t[at + 5..];
    let token: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    token.chars().next().is_some_and(|c| c.is_ascii_digit()) && token.ends_with('s')
}

fn is_chrome(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || is_rule(t) || is_composer(t) || is_hint(t) || is_timing(t)
}

/// Grok writes a time ("7:54 PM") and scrollbar glyphs at the right edge.
fn strip_right_marks(line: &str) -> String {
    let mut s = line.trim_end().to_string();
    loop {
        let before = s.len();
        if let Some(pos) = s.rfind("  ") {
            let tail = s[pos..].trim();
            let scroll = !tail.is_empty() && tail.chars().all(|c| "▴▾─━▲▼│┃".contains(c));
            if scroll || is_clock(tail) {
                s.truncate(pos);
                s = s.trim_end().to_string();
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

fn is_clock(t: &str) -> bool {
    let Some(time) = t.strip_suffix(" AM").or_else(|| t.strip_suffix(" PM")) else {
        return false;
    };
    let mut parts = time.split(':');
    let (Some(h), Some(m), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    (1..=2).contains(&h.len()) && m.len() == 2 && h.chars().chain(m.chars()).all(|c| c.is_ascii_digit())
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The agent's answer to `prompt` in `lines` (oldest first): the text after
/// the echoed prompt, without the input box, footer hints, spinner or timing
/// lines, Grok's right-edge clock, and with common indentation removed.
/// An empty `prompt` keeps everything (minus the chrome).
pub fn reply_text(lines: &[String], prompt: &str) -> String {
    let wanted = squash(prompt);
    let key: String = wanted.chars().take(30).collect();
    let mut start = 0;
    if !key.is_empty() {
        if let Some(at) = lines.iter().rposition(|l| squash(l).contains(&key)) {
            start = at + 1;
            // A long prompt wraps: skip its continuation lines.
            while start < lines.len() {
                let piece = squash(unboxed(&lines[start]));
                if piece.is_empty() || !wanted.contains(&piece) {
                    break;
                }
                start += 1;
            }
        }
    }
    let mut body: Vec<String> = lines[start.min(lines.len())..]
        .iter()
        .map(|l| strip_right_marks(l))
        .collect();
    while body.last().is_some_and(|l| is_chrome(l)) {
        body.pop();
    }
    let body: Vec<String> = body
        .into_iter()
        .filter(|l| !is_timing(l) && !(is_rule(l) && !l.trim().is_empty()))
        .collect();
    let indent = body
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out: Vec<String> = Vec::new();
    for l in body {
        let l = if l.len() >= indent { l[indent..].to_string() } else { l.trim_start().to_string() };
        let l = strip_bullet(&l);
        if l.trim().is_empty() && out.last().is_none_or(|p: &String| p.is_empty()) {
            continue;
        }
        out.push(l.trim_end().to_string());
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

/// Where the agent's bottom chrome (input box, footer, timing line, blank
/// rows) starts in `lines`: new output is drawn from about there, so a read
/// cursor stops at it.
pub fn chrome_start(lines: &[String]) -> usize {
    let mut at = lines.len();
    while at > 0 && is_chrome(&lines[at - 1]) {
        at -= 1;
    }
    at
}

/// `reply` up to the question the agent now asks (the question is reported
/// on its own).
pub fn before_question(reply: &str, question_text: &str) -> String {
    let Some(first) = question_text.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return reply.to_string();
    };
    let lines: Vec<&str> = reply.lines().collect();
    match lines.iter().position(|l| l.contains(first)) {
        Some(at) => lines[..at].join("\n").trim_end().to_string(),
        None => reply.to_string(),
    }
}

fn strip_bullet(line: &str) -> String {
    for b in ["● ", "⏺ ", "• "] {
        if let Some(rest) = line.strip_prefix(b) {
            return rest.to_string();
        }
    }
    line.to_string()
}

/// What the agent's own footer says about its model and context, read
/// from the bottom of the screen (Codex `gpt-5.5 high · 80% left`, Grok's
/// box edge `Grok 4.7 (high) · plan`, Claude's `Context left until
/// auto-compact: 12%`). Either may be missing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Telemetry {
    pub model: Option<String>,
    /// Percent of the context window left.
    pub context_left: Option<u8>,
}

fn percent_before(t: &str, at: usize) -> Option<u8> {
    let head = t[..at].trim_end();
    let digits: String = head.chars().rev().take_while(|c| c.is_ascii_digit()).collect::<Vec<_>>().into_iter().rev().collect();
    digits.parse::<u8>().ok().filter(|n| *n <= 100)
}

pub fn telemetry(lines: &[String]) -> Telemetry {
    let tail: Vec<&String> = {
        let kept: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
        let skip = kept.len().saturating_sub(12);
        kept[skip..].to_vec()
    };
    let mut out = Telemetry::default();
    for line in tail.iter().rev() {
        let t = line.trim();
        let lower = t.to_lowercase();
        if out.context_left.is_none() {
            if let Some(at) = lower.find("% context left").or_else(|| lower.find("% left")) {
                out.context_left = percent_before(t, at);
                // Codex: the model is the first part of the same footer line.
                if out.model.is_none() {
                    let first = t.split(" · ").next().unwrap_or("").trim();
                    if !first.is_empty() && !first.contains('%') && first.chars().count() <= 40 {
                        out.model = Some(first.to_string());
                    }
                }
            } else if let Some(at) = lower.find("context left") {
                let rest = &t[at..];
                if let Some(pct) = rest.find('%') {
                    out.context_left = percent_before(rest, pct);
                }
            }
        }
        if out.model.is_none() && is_rule(t) && t.contains("Grok ") {
            let inner: String = t.chars().filter(|c| !FRAME.contains(*c)).collect();
            if let Some(m) = inner.split(" · ").map(str::trim).find(|p| p.starts_with("Grok ")) {
                out.model = Some(m.to_string());
            }
        }
    }
    out
}

/// The model asked for on the command line: `--model M`, `--model=M`, `-m M`.
pub fn requested_model(argv: &[String]) -> Option<String> {
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        if a == "--model" || a == "-m" {
            return it.next().cloned();
        }
        if let Some(m) = a.strip_prefix("--model=") {
            return Some(m.to_string());
        }
    }
    None
}

/// `argv` launching with model `m`: an existing `--model X`, `-m X`, or
/// `--model=X` gets the new value; else `--model M` goes at the end.
pub fn with_model(argv: &[String], m: &str) -> Vec<String> {
    let mut out = argv.to_vec();
    let mut i = 0;
    while i < out.len() {
        if (out[i] == "--model" || out[i] == "-m") && i + 1 < out.len() {
            out[i + 1] = m.to_string();
            return out;
        }
        if out[i].starts_with("--model=") {
            out[i] = format!("--model={m}");
            return out;
        }
        i += 1;
    }
    out.push("--model".into());
    out.push(m.to_string());
    out
}

/// One choice of a question: its key (`1`, `2`, `z`), its label, the
/// description after it, and how it is drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// What to press: a number, or a letter (Grok's `z` text field).
    pub key: String,
    pub label: String,
    /// Grok's description after the label (`Yes  Yes, I heard it.`).
    pub about: String,
    /// Drawn as chosen: `(●)`, `[x]`, or the cursor glyph sits on it.
    pub selected: bool,
    /// A free-text field (`Type something.`, `z (○) Type your answer here`):
    /// answered with `bird answer --text`.
    pub text: bool,
    /// Drawn as a checkbox (`[ ]`): several may be chosen.
    pub checkbox: bool,
}

/// A question an agent is waiting on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// The prompt text above the options (a few lines at most).
    pub text: String,
    /// Numbered options, as `(number, label)`, in screen order.
    pub options: Vec<(u32, String)>,
    /// Every choice in screen order, numbered and lettered.
    pub choices: Vec<Choice>,
    /// Checkboxes: several options may be chosen before Enter.
    pub multi: bool,
}

impl Question {
    /// A short id for this question: the same text and choices give the
    /// same id, so an answer can name the question it means.
    pub fn id(&self) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut eat = |s: &str| {
            for b in s.bytes().chain([0u8]) {
                h ^= b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
        };
        eat(&self.text);
        for c in &self.choices {
            eat(&c.key);
            eat(&c.label);
        }
        format!("{:012x}", h & 0xffff_ffff_ffff)
    }

    /// The key of the selected choice, if one is drawn as selected.
    pub fn selected(&self) -> Option<&str> {
        self.choices.iter().find(|c| c.selected).map(|c| c.key.as_str())
    }

    /// The free-text choice, when the question has exactly one.
    pub fn text_choice(&self) -> Option<&Choice> {
        let mut it = self.choices.iter().filter(|c| c.text);
        let first = it.next()?;
        it.next().is_none().then_some(first)
    }
}

const CURSOR_GLYPHS: [char; 5] = ['❯', '›', '>', '▶', '►'];

/// A choice line: `❯ 1. Allow`, `│ 2. Deny │`, `› 1. Yes, proceed (y)`,
/// Grok's `1 [ ] Lifecycle keys`, `1 (○) Yes  Yes, I heard it.`, and
/// lettered ones like `z (○) Type your answer here`.
fn choice_line(line: &str) -> Option<Choice> {
    let u = unboxed(line);
    let cursor = u.starts_with(CURSOR_GLYPHS);
    let t = u.trim_start_matches(|c: char| " \t❯›>▶►●○◯*".contains(c));
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    let (key, rest) = if !digits.is_empty() {
        if digits.len() > 2 {
            return None;
        }
        let rest = &t[digits.len()..];
        (digits.clone(), rest.strip_prefix('.').or_else(|| rest.strip_prefix(')')).unwrap_or(rest))
    } else {
        // A letter key only with a radio or checkbox mark after it.
        let mut chars = t.chars();
        let c = chars.next().filter(|c| c.is_ascii_alphabetic())?;
        let rest = chars.as_str();
        let after = rest.trim_start();
        if !rest.starts_with(' ') || !(after.starts_with('(') || after.starts_with('[')) {
            return None;
        }
        (c.to_string(), rest)
    };
    if !rest.starts_with(' ') {
        return None;
    }
    let mut label = rest.trim();
    let mut selected = cursor;
    let mut checkbox = false;
    let mut marked = false;
    for (mark, on, boxy) in [
        ("[ ] ", false, true),
        ("[x] ", true, true),
        ("[X] ", true, true),
        ("[✓] ", true, true),
        ("[✔] ", true, true),
        ("(○) ", false, false),
        ("(◯) ", false, false),
        ("( ) ", false, false),
        ("(●) ", true, false),
        ("(◉) ", true, false),
        ("(•) ", true, false),
        ("(x) ", true, false),
    ] {
        if let Some(stripped) = label.strip_prefix(mark) {
            label = stripped.trim_start();
            selected = on;
            checkbox = boxy;
            marked = true;
            break;
        }
    }
    if digits.is_empty() && !marked {
        return None;
    }
    let full = strip_right_marks(label);
    let (label, about) = match full.find("  ") {
        Some(at) => (full[..at].trim().to_string(), full[at..].trim().to_string()),
        None => (full.clone(), String::new()),
    };
    if label.is_empty() || !label.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '`') {
        return None;
    }
    let lower = label.to_lowercase();
    let text = lower.starts_with("type something")
        || lower.starts_with("type your answer")
        || lower.starts_with("type here")
        || lower == "other";
    Some(Choice { key, label, about, selected, text, checkbox })
}

/// The question at the bottom of a waiting agent's screen: the last run of
/// numbered options (numbers rising, lettered choices may follow), and the
/// text just above it.
pub fn question(lines: &[String]) -> Option<Question> {
    let tail: Vec<&String> = {
        let mut kept: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
        let skip = kept.len().saturating_sub(30);
        kept.drain(..skip);
        kept
    };
    let mut run: Vec<(usize, Choice)> = Vec::new();
    let mut last_num: Option<u32> = None;
    for (i, line) in tail.iter().enumerate() {
        let Some(c) = choice_line(line) else { continue };
        match c.key.parse::<u32>() {
            Ok(n) => {
                let lettered = run.last().is_some_and(|(_, l)| l.key.parse::<u32>().is_err());
                if last_num.is_some_and(|last| n <= last) || lettered {
                    run.clear();
                }
                last_num = Some(n);
                run.push((i, c));
            }
            Err(_) if !run.is_empty() => run.push((i, c)),
            Err(_) => {}
        }
    }
    let numbered = run.iter().filter(|(_, c)| c.key.parse::<u32>().is_ok()).count();
    if run.len() < 2 || numbered == 0 {
        return None;
    }
    let first = run[0].0;
    let mut text: Vec<String> = Vec::new();
    for line in tail[..first].iter().rev() {
        let t = unboxed(line);
        if is_rule(line) || t.is_empty() {
            if !text.is_empty() {
                break;
            }
            continue;
        }
        if is_hint(t) || is_composer(t) || t.to_lowercase().contains("waiting for answers") {
            continue;
        }
        text.push(strip_right_marks(t));
        if text.len() >= 4 {
            break;
        }
    }
    text.reverse();
    let choices: Vec<Choice> = run.into_iter().map(|(_, c)| c).collect();
    // Only one choice can carry the selection: radio marks win over a
    // cursor glyph; with no marks, the cursor shows it.
    let mut choices = choices;
    if choices.iter().filter(|c| c.selected).count() > 1 && !choices.iter().any(|c| c.checkbox) {
        let first_sel = choices.iter().position(|c| c.selected);
        for (i, c) in choices.iter_mut().enumerate() {
            c.selected = Some(i) == first_sel;
        }
    }
    Some(Question {
        text: text.join("\n"),
        options: choices.iter().filter_map(|c| Some((c.key.parse().ok()?, c.label.clone()))).collect(),
        multi: choices.iter().any(|c| c.checkbox),
        choices,
    })
}

/// Why `pick` found no single answer.
#[derive(Debug, PartialEq, Eq)]
pub enum PickError {
    /// No choice matches.
    NoMatch,
    /// More than one choice matches a label prefix.
    Ambiguous(Vec<String>),
    /// Several were named, but this question takes one.
    NotMulti,
    /// A free-text field was named: use `--text`.
    NeedsText,
}

/// The choice `want` names: its key (`1`, `z`), its label (exact, any
/// case), a shortcut in parentheses at the label's end (Codex's `(y)`), or
/// the only label that starts with it as a whole word. More than one such
/// label is refused, never guessed.
fn pick_one<'a>(q: &'a Question, want: &str) -> Result<&'a Choice, PickError> {
    let want = want.trim();
    if want.is_empty() {
        return Err(PickError::NoMatch);
    }
    if let Some(c) = q.choices.iter().find(|c| c.key == want) {
        return Ok(c);
    }
    let lower = want.to_lowercase();
    if let Some(c) = q.choices.iter().find(|c| c.label.to_lowercase() == lower) {
        return Ok(c);
    }
    let short = format!("({lower})");
    let shortcut: Vec<&Choice> = q.choices.iter().filter(|c| c.label.to_lowercase().ends_with(&short)).collect();
    if shortcut.len() == 1 {
        return Ok(shortcut[0]);
    }
    let prefix: Vec<&Choice> = q
        .choices
        .iter()
        .filter(|c| {
            let l = c.label.to_lowercase();
            l.starts_with(&lower) && l[lower.len()..].chars().next().is_none_or(|ch| !ch.is_alphanumeric())
        })
        .collect();
    match prefix.len() {
        0 => Err(PickError::NoMatch),
        1 => Ok(prefix[0]),
        _ => Err(PickError::Ambiguous(prefix.iter().map(|c| c.key.clone()).collect())),
    }
}

/// The choices `answer` names: one, or several separated by commas when the
/// question takes several (checkboxes).
pub fn pick<'a>(q: &'a Question, answer: &str) -> Result<Vec<&'a Choice>, PickError> {
    let parts: Vec<&str> = answer.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() > 1 && !q.multi {
        return Err(PickError::NotMulti);
    }
    let mut out: Vec<&Choice> = Vec::new();
    for part in if parts.is_empty() { vec![answer] } else { parts } {
        let c = pick_one(q, part)?;
        if c.text {
            return Err(PickError::NeedsText);
        }
        if !out.iter().any(|o| o.key == c.key) {
            out.push(c);
        }
    }
    Ok(out)
}

/// The option `choice` names, by number or label (see `pick`).
pub fn choose(options: &[(u32, String)], choice: &str) -> Option<u32> {
    let q = Question {
        text: String::new(),
        options: options.to_vec(),
        choices: options
            .iter()
            .map(|(n, l)| Choice { key: n.to_string(), label: l.clone(), about: String::new(), selected: false, text: false, checkbox: false })
            .collect(),
        multi: false,
    };
    pick_one(&q, choice).ok()?.key.parse().ok()
}

#[cfg(test)]
mod tests {

    #[test]
    fn with_model_replaces_or_appends() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(with_model(&v(&["claude"]), "opus"), v(&["claude", "--model", "opus"]));
        assert_eq!(with_model(&v(&["claude", "--model", "opus", "-c"]), "haiku"), v(&["claude", "--model", "haiku", "-c"]));
        assert_eq!(with_model(&v(&["codex", "-m", "a"]), "b"), v(&["codex", "-m", "b"]));
        assert_eq!(with_model(&v(&["grok", "--model=a"]), "b"), v(&["grok", "--model=b"]));
        assert_eq!(with_model(&v(&["bash", "-lic", "x \"$@\"", "x", "--model"]), "m"), v(&["bash", "-lic", "x \"$@\"", "x", "--model", "--model", "m"]), "a dangling --model is left alone");
    }

    use super::*;

    fn v(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn model_and_context_from_each_footer() {
        let codex = v(&["› Implement {feature}", "", "  gpt-5.5 high · 80% left · ~/src"]);
        assert_eq!(telemetry(&codex), Telemetry { model: Some("gpt-5.5 high".into()), context_left: Some(80) });
        let codex2 = v(&["  gpt-5.5 · 64% context left"]);
        assert_eq!(telemetry(&codex2).context_left, Some(64));
        let grok = v(&[" ╭──────╮", " │ ❯    │", " ╰──────────────── Grok 4.7 (high) · plan ─╯", " Ctrl+x:shortcuts"]);
        assert_eq!(telemetry(&grok).model.as_deref(), Some("Grok 4.7 (high)"));
        let claude = v(&["────", "❯ ", "────", "  Context left until auto-compact: 12%"]);
        assert_eq!(telemetry(&claude), Telemetry { model: None, context_left: Some(12) });
        assert_eq!(telemetry(&v(&["nothing here"])), Telemetry::default());
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(requested_model(&argv(&["claude", "--model", "opus"])).as_deref(), Some("opus"));
        assert_eq!(requested_model(&argv(&["codex", "-m", "gpt-5.5"])).as_deref(), Some("gpt-5.5"));
        assert_eq!(requested_model(&argv(&["grok", "--model=grok-4"])).as_deref(), Some("grok-4"));
        assert_eq!(requested_model(&argv(&["grok"])), None);
    }

    #[test]
    fn states_are_one_word() {
        assert_eq!(state_word("running", "blocked"), "waiting");
        assert_eq!(state_word("running", "done"), "idle");
        assert_eq!(state_word("exited", "working"), "exited");
        assert_eq!(state_word("starting", "unknown"), "starting");
        assert_eq!(state_word("running", "unknown"), "unknown");
    }

    #[test]
    fn claude_reply_without_chrome() {
        let lines = v(&[
            " ▐▛███▜▌   Claude Code v2.1.331",
            "",
            "❯ count to 3 please",
            "",
            "● 1, 2, 3",
            "  Done counting.",
            "",
            "✻ Sautéed for 3s · done 10:03 PM",
            "",
            "────────────────────────────────────────",
            "❯ ",
            "────────────────────────────────────────",
            "  ⏵⏵ auto mode on (shift+tab to cycle)",
        ]);
        assert_eq!(reply_text(&lines, "count to 3 please"), "1, 2, 3\n  Done counting.");
    }

    #[test]
    fn grok_reply_drops_clock_scrollbar_and_box() {
        let lines = v(&[
            "    ok i turned it off                                    7:54 PM",
            "    ◆ Thought for 16.9s",
            "    Always-approve is off. I'm requesting access.          7:54 PM   ▴",
            "    Second line of the answer.                                       ─",
            "    Worked for 1m32s",
            " ╭──────────────────────────────────────╮",
            " │ ❯                                    │",
            " ╰──────────────── Grok 4.7 (high) · plan ─╯",
            " Ctrl+x:shortcuts",
        ]);
        assert_eq!(
            reply_text(&lines, "ok i turned it off"),
            "Always-approve is off. I'm requesting access.\nSecond line of the answer."
        );
    }

    #[test]
    fn codex_reply_and_a_wrapped_prompt() {
        let lines = v(&[
            "› please list the three primary colors and nothing",
            "  else at all",
            "",
            "• Red, yellow, and blue.",
            "",
            "─ Worked for 4s ─────────────────────────",
            "",
            "› Implement {feature}",
            "",
            "  gpt-5.5 high · 80% left · ~/src",
        ]);
        assert_eq!(
            reply_text(&lines, "please list the three primary colors and nothing else at all"),
            "Red, yellow, and blue."
        );
    }

    #[test]
    fn cursors_stop_at_the_bottom_chrome_and_replies_at_the_question() {
        let lines = v(&["❯ hi", "", "● Hello", "", "✻ Cooked for 2s · done", "", "────────", "❯ ", "────────", "  ⏵⏵ auto mode on"]);
        assert_eq!(chrome_start(&lines), 3);
        assert_eq!(chrome_start(&v(&["a", "b"])), 2);
        assert_eq!(before_question("Let me ask.\n ☐ Color\n\nRed or Blue?\n❯ 1. Red", "☐ Color\nRed or Blue?"), "Let me ask.");
        assert_eq!(before_question("☐ Color\nRed or Blue?", "☐ Color"), "");
        assert_eq!(before_question("plain", ""), "plain");
    }

    #[test]
    fn claude_permission_question() {
        let lines = v(&[
            "● Some earlier text",
            "1. not an option list",
            "╭──────────────────────────────────────────╮",
            "│ □ Permission                             │",
            "│                                          │",
            "│ May I run `sudo launchctl kickstart`?    │",
            "│                                          │",
            "│ ❯ 1. Allow                               │",
            "│      Go ahead.                           │",
            "│   2. Deny                                │",
            "│   3. Type something.                     │",
            "╰──────────────────────────────────────────╯",
            "  Enter to select · ↑/↓ to navigate · Esc to cancel",
        ]);
        let q = question(&lines).unwrap();
        assert_eq!(q.text, "May I run `sudo launchctl kickstart`?");
        assert_eq!(
            q.options,
            vec![(1, "Allow".into()), (2, "Deny".into()), (3, "Type something.".into())]
        );
        assert_eq!(choose(&q.options, "deny"), Some(2));
        assert_eq!(choose(&q.options, "2"), Some(2));
        assert_eq!(choose(&q.options, "9"), None);
        assert_eq!(choose(&q.options, "type"), Some(3));
        assert_eq!(q.text_choice().map(|c| c.key.as_str()), Some("3"));
        assert_eq!(q.selected(), Some("1"), "the cursor sits on Allow");
        assert!(!q.multi);
    }

    #[test]
    fn codex_and_grok_menus() {
        let codex = v(&[
            "Would you like to run the following command?",
            "  $ rm -rf build",
            "› 1. Yes, proceed (y)",
            "  2. Yes, and don't ask again for this command (a)",
            "  3. No, and tell Codex what to do differently (esc)",
            "  Press enter to confirm or esc to cancel",
        ]);
        let q = question(&codex).unwrap();
        assert_eq!(q.text, "Would you like to run the following command?\n$ rm -rf build");
        assert_eq!(q.options.len(), 3);
        // Two labels start with Yes: refused, never guessed.
        assert_eq!(pick(&q, "yes").map(|v| v.len()), Err(PickError::Ambiguous(vec!["1".into(), "2".into()])));
        assert_eq!(choose(&q.options, "y"), Some(1), "the (y) shortcut");
        assert_eq!(choose(&q.options, "a"), Some(2), "the (a) shortcut");
        assert_eq!(choose(&q.options, "yes, proceed"), Some(1));
        assert_eq!(choose(&q.options, "no"), Some(3));
        let grok = v(&[
            "◆ Waiting for answers: 3 questions…                 [stop]",
            "│ Which parts of this pane do you want to try?   │",
            "│ 1 [ ] Waiting detection                        │",
            "│ 2 [ ] Lifecycle keys                           │",
            "│ z [ ] Type your answer here                    │",
            " Tab:next answer | Esc:scrollback | Shift+x:dismiss",
        ]);
        let q = question(&grok).unwrap();
        assert_eq!(q.text, "Which parts of this pane do you want to try?");
        assert_eq!(q.options, vec![(1, "Waiting detection".into()), (2, "Lifecycle keys".into())]);
        assert!(q.multi, "checkboxes take several");
        assert_eq!(q.choices[2].key, "z");
        assert!(q.choices[2].text);
        assert_eq!(pick(&q, "1, 2").unwrap().len(), 2);
        assert_eq!(pick(&q, "z").err(), Some(PickError::NeedsText));
        assert_eq!(question(&v(&["just text", "> "])), None);
    }

    /// The real screen of a Grok agent asking a yes/no question.
    #[test]
    fn grok_radio_question_from_a_live_screen() {
        let screen: Vec<String> = include_str!("../tests/fixtures/grok-question.txt").lines().map(str::to_string).collect();
        let q = question(&screen).expect("a question");
        assert_eq!(q.text, "Did you hear the birdd sound?");
        assert_eq!(q.options, vec![(1, "Yes".into()), (2, "No".into())]);
        assert_eq!(q.choices.len(), 3);
        assert_eq!(q.choices[0].about, "Yes, I heard the birdd sound.");
        assert_eq!(q.choices[2].key, "z");
        assert!(q.choices[2].text && !q.choices[0].text);
        assert!(!q.multi);
        assert_eq!(q.selected(), None, "no radio is filled yet");
        assert_eq!(choose(&q.options, "yes"), Some(1));
        assert_eq!(choose(&q.options, "No"), Some(2));
        assert_eq!(q.text_choice().map(|c| c.key.as_str()), Some("z"));
        assert_eq!(pick(&q, "1,2").err(), Some(PickError::NotMulti));
        // The same question keeps its id; once a radio is filled it is
        // still the same question (the id ignores the selection).
        let id = q.id();
        assert_eq!(id.len(), 12);
        let filled: Vec<String> = screen.iter().map(|l| l.replace("1 (○) Yes", "1 (●) Yes")).collect();
        let q2 = question(&filled).unwrap();
        assert_eq!(q2.id(), id);
        assert_eq!(q2.selected(), Some("1"));
        let other: Vec<String> = screen.iter().map(|l| l.replace("birdd sound", "other sound")).collect();
        assert_ne!(question(&other).unwrap().id(), id);
    }
}
