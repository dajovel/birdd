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

/// "✻ Brewed for 8s · done", "Worked for 1m22s", "◆ Thought for 16.9s".
fn is_timing(line: &str) -> bool {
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

/// A question an agent is waiting on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// The prompt text above the options (a few lines at most).
    pub text: String,
    /// Numbered options, as `(number, label)`, in screen order.
    pub options: Vec<(u32, String)>,
}

/// `(number, label)` for a menu line: `❯ 1. Allow`, `│ 2. Deny │`,
/// `› 1. Yes, proceed (y)`, Grok's `1 [ ] Lifecycle keys` or `2 No, reject`.
fn option_line(line: &str) -> Option<(u32, String)> {
    let t = unboxed(line).trim_start_matches(|c: char| " \t❯›>▶►●○◯*".contains(c));
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 2 {
        return None;
    }
    let rest = &t[digits.len()..];
    let rest = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')')).unwrap_or(rest);
    if !rest.starts_with(' ') {
        return None;
    }
    let mut label = rest.trim();
    for box_mark in ["[ ] ", "[x] ", "[X] ", "[✓] ", "[✔] "] {
        if let Some(stripped) = label.strip_prefix(box_mark) {
            label = stripped.trim_start();
        }
    }
    let label = strip_right_marks(label);
    if label.is_empty() || !label.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '`') {
        return None;
    }
    Some((digits.parse().ok()?, label))
}

/// The question at the bottom of a waiting agent's screen: the last run of
/// numbered options (numbers rising), and the text just above it.
pub fn question(lines: &[String]) -> Option<Question> {
    let tail: Vec<&String> = {
        let mut kept: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
        let skip = kept.len().saturating_sub(30);
        kept.drain(..skip);
        kept
    };
    let mut run: Vec<(usize, u32, String)> = Vec::new();
    for (i, line) in tail.iter().enumerate() {
        if let Some((n, label)) = option_line(line) {
            if run.last().is_some_and(|(_, last, _)| n <= *last) {
                run.clear();
            }
            run.push((i, n, label));
        }
    }
    if run.len() < 2 {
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
    Some(Question {
        text: text.join("\n"),
        options: run.into_iter().map(|(_, n, label)| (n, label)).collect(),
    })
}

/// The option `choice` names: its number, or a label (exact, then the first
/// label that starts with it), case-insensitive.
pub fn choose(options: &[(u32, String)], choice: &str) -> Option<u32> {
    let choice = choice.trim();
    if let Ok(n) = choice.parse::<u32>() {
        return options.iter().any(|(m, _)| *m == n).then_some(n);
    }
    let want = choice.to_lowercase();
    if want.is_empty() {
        return None;
    }
    let lower: Vec<(u32, String)> = options.iter().map(|(n, l)| (*n, l.to_lowercase())).collect();
    if let Some((n, _)) = lower.iter().find(|(_, l)| *l == want) {
        return Some(*n);
    }
    lower
        .iter()
        .find(|(_, l)| {
            l.starts_with(&want)
                && l[want.len()..].chars().next().is_none_or(|c| !c.is_alphanumeric())
        })
        .map(|(n, _)| *n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|s| s.to_string()).collect()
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
        assert_eq!(choose(&q.options, "yes"), Some(1), "Yes, not Yes and don't ask again");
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
        assert_eq!(question(&v(&["just text", "> "])), None);
    }
}
