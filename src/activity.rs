//! Activity is separate from process lifecycle.
//!
//! Hooks are the high-confidence source of `working`, `idle`, `blocked`,
//! and `done`. Without hook evidence the daemon reads the pane's screen
//! (medium confidence): an agent's own "esc to interrupt" line or a moving
//! screen is `working`, an approval or yes/no prompt is `blocked` (waiting
//! for input), and a screen that stays still is `idle`. Silence, CPU,
//! screens, and process exit never create `done`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Unknown,
    Working,
    Idle,
    Blocked,
    Done,
}

impl Activity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Blocked => "blocked",
            Self::Done => "done",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "unknown" => Some(Self::Unknown),
            "working" => Some(Self::Working),
            "idle" => Some(Self::Idle),
            "blocked" => Some(Self::Blocked),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Unknown,
    Hint,
    Screen,
    Hook,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Hint => "hint",
            Self::Screen => "screen",
            Self::Hook => "hook",
        }
    }

    pub fn confidence(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Hint | Self::Screen => "medium",
            Self::Hook => "high",
        }
    }

    pub fn parse(text: &str) -> Self {
        match text {
            "hook" => Self::Hook,
            "hint" => Self::Hint,
            "screen" => Self::Screen,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub activity: Activity,
    pub source: Source,
    pub completion_id: u64,
    pub acked_id: u64,
    pub session_id: String,
    pub cwd: String,
    pub session_ended: bool,
}

impl Status {
    pub fn new() -> Self {
        Self {
            activity: Activity::Unknown,
            source: Source::Unknown,
            completion_id: 0,
            acked_id: 0,
            session_id: String::new(),
            cwd: String::new(),
            session_ended: false,
        }
    }
}

impl Default for Status {
    fn default() -> Self {
        Self::new()
    }
}

/// Abstract hook effects. Names here are ours, not a vendor manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    SessionStart { session_id: String, cwd: String },
    PromptSubmitted,
    ToolWorking,
    Blocked,
    TurnEnded,
    /// Idle that is not a completion: an interrupt or an inferred pause.
    IdleInferred,
    SessionEnd,
}

pub fn apply_hook(state: &mut Status, effect: Effect) {
    match effect {
        Effect::SessionStart { session_id, cwd } => {
            if !session_id.is_empty() {
                state.session_id = session_id;
            }
            if !cwd.is_empty() {
                state.cwd = cwd;
            }
            state.session_ended = false;
            if state.activity != Activity::Done {
                state.activity = Activity::Idle;
                state.source = Source::Hook;
            }
        }
        Effect::PromptSubmitted => {
            state.acked_id = state.completion_id;
            state.activity = Activity::Working;
            state.source = Source::Hook;
            state.session_ended = false;
        }
        Effect::ToolWorking => {
            state.activity = Activity::Working;
            state.source = Source::Hook;
            state.session_ended = false;
        }
        Effect::Blocked => {
            state.activity = Activity::Blocked;
            state.source = Source::Hook;
            state.session_ended = false;
        }
        Effect::TurnEnded => {
            let from_active = state.source == Source::Hook
                && matches!(state.activity, Activity::Working | Activity::Blocked);
            if from_active {
                state.completion_id = state.completion_id.saturating_add(1);
                state.activity = if state.acked_id < state.completion_id {
                    Activity::Done
                } else {
                    Activity::Idle
                };
                state.source = Source::Hook;
            } else if state.activity != Activity::Done {
                state.activity = Activity::Idle;
                state.source = Source::Hook;
            }
        }
        Effect::IdleInferred => {
            if state.activity == Activity::Done && state.source == Source::Hook {
                return;
            }
            state.activity = Activity::Idle;
            state.source = Source::Hook;
        }
        Effect::SessionEnd => {
            state.session_ended = true;
        }
    }
}

/// A medium-confidence hint. `Blocked` and `Done` are refused.
/// Hook evidence is left alone. A hint idle does not create a completion.
pub fn note_hint(state: &mut Status, requested: Activity) -> bool {
    let working = match requested {
        Activity::Working => true,
        Activity::Idle => false,
        Activity::Blocked | Activity::Done | Activity::Unknown => return false,
    };
    if state.source == Source::Hook {
        return false;
    }
    state.activity = if working { Activity::Working } else { Activity::Idle };
    state.source = Source::Hint;
    true
}

/// What the pane's screen says, as medium-confidence evidence. `Done` and
/// `Unknown` are refused, and hook evidence is left alone. Returns true when
/// the activity changed.
///
/// One exception: a waiting prompt on screen beats a hook that said working
/// or idle. Hooks fire when a tool starts, before the agent asks for
/// permission, so the screen is the newer evidence. A hook `blocked` or
/// `done` is still left alone.
pub fn note_screen(state: &mut Status, requested: Activity) -> bool {
    if matches!(requested, Activity::Done | Activity::Unknown) {
        return false;
    }
    if state.source == Source::Hook {
        let waiting_wins = requested == Activity::Blocked
            && matches!(state.activity, Activity::Working | Activity::Idle | Activity::Unknown);
        if !waiting_wins {
            return false;
        }
    }
    let changed = state.activity != requested;
    state.activity = requested;
    state.source = Source::Screen;
    changed
}

/// Lines near the bottom of the screen that are checked for markers.
const SCREEN_TAIL: usize = 16;

/// Prompts that wait for the user: approvals, yes/no questions.
const WAITING_MARKERS: &[&str] = &[
    "do you want to proceed",
    "do you want to make this edit",
    "do you want to create",
    "do you want to allow",
    "do you want to run",
    "would you like to run the following command",
    "would you like to make the following edits",
    "allow command?",
    "approve this",
    "waiting for your approval",
    "requires approval",
    "press enter to confirm",
    "enter to confirm",
    "enter to select",
    "↑/↓ to navigate",
    "awaiting approval",
    "awaiting confirmation",
    "approval required",
    "permission required",
    "(y/n)",
    "[y/n]",
    // Grok's question card: "◆ Waiting for answers: 3 questions…",
    // "z [ ] Type your answer here", "[3/3] ↑/↓ navigate · ←/→ question",
    // "Tab:next answer | Esc:scrollback | Shift+x:dismiss".
    "waiting for answers:",
    "type your answer here",
    "←/→ question",
    "tab:next answer",
];

/// Rows of Grok's permission card, from its prompter: "Yes, allow once",
/// "Yes, proceed", "No, reject (type to add feedback)", and so on. They
/// count only at the start of a line (after a cursor, border, or number),
/// so a sentence that quotes one is not a prompt.
const GROK_PERMISSION_ROWS: &[&str] = &[
    "yes, allow once",
    "yes, proceed",
    "yes, allow edits in",
    "yes, always allow",
    "yes, and don't ask again",
    "yes, run this subagent",
    "yes, send once",
    "no, reject (type to add feedback)",
    "no, and tell grok what to do differently",
    "always allow:",
    "never allow:",
];

/// True for a line that starts with one of Grok's permission rows.
fn grok_permission_row(line: &str) -> bool {
    let text = line.trim_start_matches(|c: char| !c.is_alphabetic());
    GROK_PERMISSION_ROWS.iter().any(|row| text.starts_with(row))
}

/// First words of a menu option that answers a permission question.
const CHOICE_WORDS: &[&str] = &[
    "allow", "deny", "yes", "no", "approve", "reject", "accept", "decline", "always", "never",
];

/// Lines an agent shows only while it works on a turn.
const WORKING_MARKERS: &[&str] = &[
    "esc to interrupt",
    "esc to cancel",
    "ctrl+c to interrupt",
    "ctrl-c to interrupt",
];

/// `Blocked` for an approval or yes/no prompt near the bottom of the
/// screen, `Working` for an agent's "esc to interrupt" line, else `None`.
/// Waiting is checked first: an approval dialog may also say "esc to cancel".
/// A numbered menu with at least two answer options ("1. Allow", "2. Deny",
/// "3. No, and tell Codex ...") is waiting too, whatever its title says.
pub fn classify_screen(lines: &[String]) -> Option<Activity> {
    let tail: Vec<String> = lines
        .iter()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(SCREEN_TAIL)
        .map(|line| line.to_lowercase())
        .collect();
    let has = |markers: &[&str]| tail.iter().any(|line| markers.iter().any(|m| line.contains(m)));
    if has(WAITING_MARKERS) || choice_menu(&tail) || tail.iter().any(|line| grok_permission_row(line)) {
        Some(Activity::Blocked)
    } else if has(WORKING_MARKERS) || tail.iter().any(|line| spinner_line(line)) {
        Some(Activity::Working)
    } else {
        None
    }
}

/// True when one of `hints` (lowercase) appears in the bottom lines of the
/// screen, where `classify_screen` looks for its own markers.
pub fn screen_has_hint(lines: &[String], hints: &[String]) -> bool {
    if hints.is_empty() {
        return false;
    }
    lines
        .iter()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(SCREEN_TAIL)
        .map(|line| line.to_lowercase())
        .any(|line| hints.iter().any(|h| !h.is_empty() && line.contains(h.as_str())))
}

/// Lines an agent shows while a shell it started keeps running in the
/// background and the agent itself is free (Claude Code's "Running in the
/// background" and "N background tasks", Codex's background terminals).
const BACKGROUND_MARKERS: &[&str] = &[
    "running in the background",
    "background task",
    "background shell",
    "background terminal",
    "shells running",
];

/// True when the bottom of the screen says a background task is running.
/// This is a note next to the activity, not an activity of its own.
pub fn background_screen(lines: &[String]) -> bool {
    lines
        .iter()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(SCREEN_TAIL)
        .any(|line| background_line(line))
}

/// True for a line that notes a background task.
pub fn background_line(line: &str) -> bool {
    let line = line.to_lowercase();
    BACKGROUND_MARKERS.iter().any(|m| line.contains(m)) || counted(&line, " shell") > 0
}

/// How many background tasks a line reports: Claude Code's footer counts
/// them ("1 shell", "2 shells", "3 background tasks"); a note without a
/// number ("Running in the background", a background terminal) is one.
pub fn background_tasks(line: &str) -> usize {
    let line = line.to_lowercase();
    let n: usize = [" shell", " background task", " background terminal"].iter().map(|word| counted(&line, word)).sum();
    if n > 0 {
        n
    } else {
        usize::from(BACKGROUND_MARKERS.iter().any(|m| line.contains(m)))
    }
}

/// The numbers written just before `word` in a lowercase line, summed:
/// Claude Code's "1 shell", "2 shells", "1 shell still running". A number
/// glued to other text ("v1 shell") does not count.
fn counted(line: &str, word: &str) -> usize {
    let mut total = 0;
    let mut rest = line;
    while let Some(at) = rest.find(word) {
        let before = &rest[..at];
        let digits = before.chars().rev().take_while(|c| c.is_ascii_digit()).count();
        let after = &rest[at + word.len()..];
        let ends = after.is_empty() || after.starts_with('s') || after.starts_with(' ') || after.starts_with('·');
        let starts = before.len() == digits
            || before[..before.len() - digits].ends_with(|c: char| c == ' ' || c == '·');
        if digits > 0 && ends && starts {
            total += before[before.len() - digits..].parse::<usize>().unwrap_or(1);
        }
        rest = &rest[at + 1..];
    }
    total
}

/// True for a line an agent shows only while it works: an "esc to
/// interrupt" line or a spinner line. It ticks on its own.
pub fn working_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    WORKING_MARKERS.iter().any(|m| lower.contains(m)) || spinner_line(line)
}

/// Glyphs Claude Code (and others) put in front of the verb while a turn runs.
const SPINNER_GLYPHS: &[char] = &['·', '✢', '✳', '✶', '✻', '✽', '*', '∗', '✺', '❋', '✱'];

/// An active spinner line: a spinner glyph, then a word ending in "…" (or
/// "..."), as in `* Shenaniganing…` or `✻ Brewing… (12s · ↑ 1.2k tokens)`.
/// Newer Claude Code (auto mode) shows no "esc to interrupt" text, so this
/// line is the sign. The finished line, `* Brewed for 8s · done 8:33 AM`,
/// has no ellipsis after its word and does not count.
pub fn spinner_line(line: &str) -> bool {
    let text = line.trim_start();
    let mut chars = text.chars();
    let Some(glyph) = chars.next() else {
        return false;
    };
    if !SPINNER_GLYPHS.contains(&glyph) {
        return false;
    }
    let rest = chars.as_str();
    if !rest.starts_with(' ') {
        return false;
    }
    let rest = rest.trim_start();
    let word: String = rest.chars().take_while(|c| c.is_alphabetic()).collect();
    if word.chars().count() < 3 {
        return false;
    }
    let after = &rest[word.len()..];
    if !(after.starts_with('…') || after.starts_with("...")) {
        return false;
    }
    let lower = text.to_lowercase();
    !(lower.contains("interrupted") || lower.contains(" done"))
}

/// A braille spinner frame at the start of the terminal title (`⠋ Claude
/// Code`): the agent is mid-turn.
pub fn spinner_title(title: &str) -> bool {
    title
        .trim_start()
        .chars()
        .next()
        .is_some_and(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
}

/// True when at least two lines of `tail` (lowercased) are numbered options
/// whose first word answers a question: `❯ 1. Allow`, `│ 2. Deny │`,
/// `› 1. Yes, proceed (y)`. Leading cursors and box borders are skipped.
fn choice_menu(tail: &[String]) -> bool {
    let answers = tail
        .iter()
        .filter(|line| {
            let text = line.trim_start_matches(|c: char| !c.is_alphanumeric());
            let digits = text.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits == 0 || digits > 2 {
                return false;
            }
            let rest = &text[digits..];
            let Some(rest) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')')) else {
                return false;
            };
            let word: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_alphanumeric())
                .collect();
            CHOICE_WORDS.contains(&word.as_str())
        })
        .count();
    answers >= 2
}

/// Acknowledge one completion id. An older id does not clear a newer one.
pub fn acknowledge(state: &mut Status, completion_id: u64) {
    if completion_id == 0 || completion_id > state.completion_id {
        return;
    }
    if completion_id > state.acked_id {
        state.acked_id = completion_id;
    }
    if state.activity == Activity::Done && state.acked_id >= state.completion_id {
        state.activity = Activity::Idle;
    }
}

/// CPU samples are hints only. `Some(true)` is working, `Some(false)` is idle.
/// Values are nanoseconds of user+system time across `elapsed_ms`.
pub fn hint_from_cpu(prev_ns: u64, next_ns: u64, elapsed_ms: u64) -> Option<bool> {
    if elapsed_ms == 0 || next_ns < prev_ns {
        return None;
    }
    let delta = next_ns - prev_ns;
    if delta >= 50_000_000 {
        Some(true)
    } else if delta < 5_000_000 {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_hints_match_the_bottom_lines_case_insensitively() {
        let lines: Vec<String> = ["output", "", "Run this command? (y/n)"].iter().map(|s| s.to_string()).collect();
        assert!(screen_has_hint(&lines, &["run this command?".to_string()]));
        assert!(!screen_has_hint(&lines, &["allow edit".to_string()]));
        assert!(!screen_has_hint(&lines, &[]));
    }

    fn run(effects: &[Effect]) -> Status {
        let mut state = Status::new();
        for effect in effects {
            apply_hook(&mut state, effect.clone());
        }
        state
    }

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn screen_markers_name_working_and_waiting() {
        let working = lines(&["> fix the test", "", "✻ Thinking… (12s · esc to interrupt)", ""]);
        assert_eq!(classify_screen(&working), Some(Activity::Working));
        let codex = lines(&["• Working (3s • Esc to interrupt)", "", "▌ ask anything"]);
        assert_eq!(classify_screen(&codex), Some(Activity::Working));
        let approval = lines(&[
            "Bash command",
            "  cargo test",
            "Do you want to proceed?",
            "❯ 1. Yes",
            "  2. No, and tell Claude what to do differently (esc)",
            "Press enter to confirm or esc to cancel",
        ]);
        assert_eq!(classify_screen(&approval), Some(Activity::Blocked));
        assert_eq!(classify_screen(&lines(&["Overwrite file? [y/N]"])), Some(Activity::Blocked));
        assert_eq!(classify_screen(&lines(&["> ", "? for shortcuts"])), None);
        assert_eq!(classify_screen(&[]), None);
        // Only the bottom of the screen counts: an old prompt far above
        // the current one is scrolled-past text, not a question.
        let mut old = lines(&["Do you want to proceed?"]);
        old.extend((0..20).map(|i| format!("output line {i}")));
        assert_eq!(classify_screen(&old), None);
    }

    /// The Claude Code permission box from a real screen: before the fix it
    /// read `working` because of its "Esc to cancel" footer.
    fn claude_permission_box() -> Vec<String> {
        lines(&[
            "╭──────────────────────────────────────────────────────────────╮",
            "│ □ Permission                                                 │",
            "│                                                              │",
            "│ Test prompt: may I run `sudo launchctl kickstart -k system/x`?│",
            "│                                                              │",
            "│ ❯ 1. Allow                                                   │",
            "│   2. Deny                                                    │",
            "│   3. Ask again later                                         │",
            "│   4. Type something.                                         │",
            "│   5. Chat about this                                         │",
            "╰──────────────────────────────────────────────────────────────╯",
            "  Enter to select · ↑/↓ to navigate · Esc to cancel",
        ])
    }

    #[test]
    fn permission_prompts_are_waiting_not_working() {
        assert_eq!(classify_screen(&claude_permission_box()), Some(Activity::Blocked));
        // The same box without its footer is still a menu of answers.
        let mut bare = claude_permission_box();
        bare.pop();
        assert_eq!(classify_screen(&bare), Some(Activity::Blocked));
        // Older working text above the box does not win.
        let mut busy = lines(&["✻ Running… (8s · esc to interrupt)"]);
        busy.extend(claude_permission_box());
        assert_eq!(classify_screen(&busy), Some(Activity::Blocked));
        let codex = lines(&[
            "Would you like to run the following command?",
            "  $ sudo launchctl kickstart -k system/x",
            "› 1. Yes, proceed (y)",
            "  2. Yes, and don't ask again for this command (a)",
            "  3. No, and tell Codex what to do differently (esc)",
            "  Press enter to confirm or esc to cancel",
        ]);
        assert_eq!(classify_screen(&codex), Some(Activity::Blocked));
        let codex_menu_only = lines(&[
            "  $ rm -rf build",
            "› 1. Yes, proceed (y)",
            "  3. No, and tell Codex what to do differently (esc)",
            "• Working (4s • esc to interrupt)",
        ]);
        assert_eq!(classify_screen(&codex_menu_only), Some(Activity::Blocked));
        let grok = lines(&[
            "⏺ Bash(sudo launchctl kickstart -k system/x)",
            "Do you want to proceed with this operation?",
            "❯ 1. Yes",
            "  2. Yes, and don't ask again this session",
            "  3. No (esc)",
            "↑↓ navigate • enter select • esc cancel",
        ]);
        assert_eq!(classify_screen(&grok), Some(Activity::Blocked));
        let grok_awaiting = lines(&["⏺ Awaiting confirmation", "  allow edit to src/main.rs?"]);
        assert_eq!(classify_screen(&grok_awaiting), Some(Activity::Blocked));
        // A numbered summary the agent wrote is not a menu.
        let summary = lines(&[
            "Done. Changes:",
            "1. Added the parser",
            "2. Fixed the yes/no flag",
            "> ",
        ]);
        assert_eq!(classify_screen(&summary), None);
    }

    /// Grok's question card, as a live Grok pane drew it.
    fn grok_question_card() -> Vec<String> {
        lines(&[
            "◆ Waiting for answers: 3 questions…                                       [stop]",
            "╭──────────────────────────────────────────────────────────────────────────╮",
            "│ Which parts of this pane do you want to try?                             │",
            "│ 1 [ ] Waiting detection                                                  │",
            "│ 2 [ ] Lifecycle keys                                                     │",
            "│ 3 [ ] Click to type                                                      │",
            "│ z [ ] Type your answer here                                              │",
            "│ [3/3] ↑/↓ navigate · ←/→ question · y copy                  Enter:submit │",
            "╰──────────────────────────────────────────────────────────────────────────╯",
            " Tab:next answer | Esc:scrollback | Shift+x:dismiss",
        ])
    }

    /// Grok's permission card. The row labels are Grok's own (from its
    /// prompter); the layout around them is a guess, so the test also
    /// checks the rows with and without numbers.
    fn grok_permission_card() -> Vec<String> {
        lines(&[
            "◆ Bash sed -n '1,40p' init.lua",
            "╭──────────────────────────────────────────────────────────────────────────╮",
            "│ Run sed -n '1,40p' init.lua?                                             │",
            "│ ❯ 1 Yes, allow once                                                      │",
            "│   2 Yes, always allow `sed -n` for this project                          │",
            "│   3 No, reject (type to add feedback)                                    │",
            "│     Yes, and don't ask again for anything (always-approve mode)          │",
            "╰──────────────────────────────────────────────────────────────────────────╯",
        ])
    }

    #[test]
    fn grok_questions_and_permission_cards_are_waiting() {
        assert_eq!(classify_screen(&grok_question_card()), Some(Activity::Blocked));
        // Each part alone is enough: the header, the answer row, the footer.
        let header = lines(&["◆ Waiting for answers: 1 question…   [stop]", "│ Pick one │"]);
        assert_eq!(classify_screen(&header), Some(Activity::Blocked));
        let footer = lines(&[" Tab:next answer | Esc:scrollback | Shift+x:dismiss"]);
        assert_eq!(classify_screen(&footer), Some(Activity::Blocked));

        assert_eq!(classify_screen(&grok_permission_card()), Some(Activity::Blocked));
        for row in [
            "❯ Yes, allow once",
            "  1. Yes, proceed",
            "│ 2 No, and tell Grok what to do differently │",
            "  Always allow: cargo test",
            "  Yes, allow edits in ~/src for this session",
        ] {
            assert_eq!(classify_screen(&lines(&["Run cargo test?", row])), Some(Activity::Blocked), "{row}");
        }

        // Waiting beats working: a spinner or "esc to interrupt" above the card.
        let mut busy = lines(&["✶ Thinking… (3s · esc to interrupt)"]);
        busy.extend(grok_question_card());
        assert_eq!(classify_screen(&busy), Some(Activity::Blocked));
        let mut busy = lines(&["✶ Pondering…"]);
        busy.extend(grok_permission_card());
        assert_eq!(classify_screen(&busy), Some(Activity::Blocked));

        // Grok's idle screen, and prose that quotes a row, are not waiting.
        let idle = lines(&[
            "    The permission card was that shell call waiting for you. Rejecting",
            "    the card cancelled the turn; pick \"Yes, allow once\" next time.",
            "    ◆ Ask 3 questions",
            "    Turn cancelled by user in 26s.",
            " ╭──────────────────────────────────────────────────────╮",
            " │ ❯                                                    │",
            " ╰─────────────────────────────── Grok 4.7 (high) · plan ─╯",
            " Ctrl+x:shortcuts",
        ]);
        assert_eq!(classify_screen(&idle), None);
    }

    #[test]
    fn a_spinner_verb_line_is_working_and_the_finished_line_is_not() {
        // Exactly the two lines from the user's screen (Claude Code 2.1.331, auto mode).
        let working = lines(&[
            "* Shenaniganing…",
            "  Tip: Use /voice for push-to-talk dictation",
            "╭────────────────────────────────╮",
            "│ >                              │",
            "╰────────────────────────────────╯",
        ]);
        assert_eq!(classify_screen(&working), Some(Activity::Working));
        let done = lines(&[
            "* Brewed for 8s · done 8:33 AM",
            "╭────────────────────────────────╮",
            "│ >                              │",
            "╰────────────────────────────────╯",
        ]);
        assert_eq!(classify_screen(&done), None);
        assert!(spinner_line("✻ Brewing… (12s · ↑ 1.2k tokens)"));
        assert!(spinner_line("  ✶ Thinking..."));
        assert!(!spinner_line("* Brewed for 8s · done 8:33 AM"));
        assert!(!spinner_line("* a list item…"), "a short word is not a verb");
        assert!(!spinner_line("⏺ Reading…"), "a message bullet is not a spinner");
        assert!(!spinner_line("* Shenaniganing… (interrupted)"));
        // Waiting still wins over a spinner.
        let mut ask = working.clone();
        ask.extend(lines(&["❯ 1. Allow", "  2. Deny"]));
        assert_eq!(classify_screen(&ask), Some(Activity::Blocked));
        assert!(spinner_title("⠋ Claude Code"));
        assert!(!spinner_title("✳ Claude Code"));
        assert!(!spinner_title(""));
    }

    #[test]
    fn shell_footers_are_background_notes() {
        assert!(background_screen(&lines(&["> ", "  1 shell"])));
        assert!(background_screen(&lines(&["* Churned for 7s · done 8:35 AM · 1 shell still running"])));
        assert!(background_screen(&lines(&["  2 shells · ? for shortcuts"])));
        assert!(!background_screen(&lines(&["> open a shell for me", "the shell is zsh"])));
        assert!(!background_screen(&lines(&["v1 shell"])));
    }

    #[test]
    fn background_tasks_are_a_note_not_work() {
        let bg = lines(&[
            "> count to 20 in the background",
            "⏺ Bash(for i in $(seq 1 20); do echo $i; sleep 0.5; done)",
            "  ⎿  Running in the background (↓ to manage)",
            "⏺ The count is running in the background.",
            "> ",
            "  1 background task · ↓ to manage",
        ]);
        assert!(background_screen(&bg));
        assert_eq!(classify_screen(&bg), None, "no marker: the daemon decides");
        // The prompt text alone is not a background task.
        assert!(!background_screen(&lines(&["> count to 20 in the background", "> "])));
        let counting = lines(&[
            "⏺ Bash(for i in $(seq 1 20); do echo $i; sleep 0.5; done)",
            "  ⎿  7",
            "✻ Running… (4s · esc to interrupt)",
        ]);
        assert!(!background_screen(&counting));
        assert_eq!(classify_screen(&counting), Some(Activity::Working));
    }

    #[test]
    fn a_waiting_screen_beats_a_working_hook() {
        let mut hooked = run(&[Effect::PromptSubmitted]);
        assert_eq!(hooked.activity, Activity::Working);
        assert!(note_screen(&mut hooked, Activity::Blocked));
        assert_eq!(hooked.activity, Activity::Blocked);
        assert_eq!(hooked.source, Source::Screen);
        // Hook done is left alone.
        let mut done = run(&[Effect::PromptSubmitted, Effect::TurnEnded]);
        assert_eq!(done.activity, Activity::Done);
        assert!(!note_screen(&mut done, Activity::Blocked));
    }

    #[test]
    fn screen_evidence_never_overrides_hooks_or_makes_done() {
        let mut state = Status::new();
        assert!(note_screen(&mut state, Activity::Working));
        assert_eq!(state.source, Source::Screen);
        assert!(!note_screen(&mut state, Activity::Working), "no change");
        assert!(note_screen(&mut state, Activity::Blocked));
        assert!(!note_screen(&mut state, Activity::Done));
        assert!(!note_screen(&mut state, Activity::Unknown));
        assert_eq!(state.activity, Activity::Blocked);
        let mut hooked = run(&[Effect::PromptSubmitted]);
        assert!(!note_screen(&mut hooked, Activity::Idle));
        assert_eq!(hooked.activity, Activity::Working);
        assert_eq!(Source::parse("screen"), Source::Screen);
        assert_eq!(Source::Screen.confidence(), "medium");
    }

    fn prompt() -> Effect {
        Effect::PromptSubmitted
    }
    fn turn() -> Effect {
        Effect::TurnEnded
    }
    fn tool() -> Effect {
        Effect::ToolWorking
    }
    fn blocked() -> Effect {
        Effect::Blocked
    }

    #[test]
    fn transitions_match_the_completion_rules() {
        let cases: &[(&[_], Activity, bool)] = &[
            (&[Effect::SessionStart { session_id: "s".into(), cwd: "/tmp".into() }], Activity::Idle, false),
            (&[prompt(), turn()], Activity::Done, true),
            (&[tool(), turn()], Activity::Done, true),
            (&[blocked(), turn()], Activity::Done, true),
            (&[prompt(), Effect::IdleInferred], Activity::Idle, false),
            (&[Effect::SessionEnd], Activity::Unknown, false),
        ];
        for (effects, activity, done) in cases {
            let state = run(effects);
            assert_eq!(state.activity, *activity, "{effects:?}");
            assert_eq!(state.activity == Activity::Done, *done, "{effects:?}");
            if *done {
                assert!(state.completion_id > state.acked_id);
                assert_eq!(state.source, Source::Hook);
                assert_eq!(state.source.confidence(), "high");
            }
        }
    }

    #[test]
    fn initial_idle_and_inferred_idle_are_not_done() {
        let started = run(&[Effect::SessionStart { session_id: "s".into(), cwd: String::new() }]);
        assert_eq!(started.activity, Activity::Idle);
        assert_eq!(started.completion_id, 0);
        assert_eq!(started.source, Source::Hook);

        let interrupted = run(&[prompt(), Effect::IdleInferred]);
        assert_eq!(interrupted.activity, Activity::Idle);
        assert_eq!(interrupted.completion_id, 0);

        let mut hinted = Status::new();
        assert!(note_hint(&mut hinted, Activity::Working));
        assert!(note_hint(&mut hinted, Activity::Idle));
        assert_eq!(hinted.activity, Activity::Idle);
        assert_eq!(hinted.source, Source::Hint);
        assert_eq!(hinted.source.confidence(), "medium");
        assert_eq!(hinted.completion_id, 0);
    }

    #[test]
    fn late_seen_does_not_clear_a_newer_completion() {
        let mut state = run(&[prompt(), turn(), prompt(), turn()]);
        assert_eq!(state.completion_id, 2);
        assert_eq!(state.acked_id, 1);
        assert_eq!(state.activity, Activity::Done);

        acknowledge(&mut state, 1);
        assert_eq!(state.activity, Activity::Done);
        assert_eq!(state.acked_id, 1);

        let mut raced = run(&[prompt(), turn()]);
        assert_eq!(raced.completion_id, 1);
        acknowledge(&mut raced, 1);
        assert_eq!(raced.activity, Activity::Idle);
        apply_hook(&mut raced, prompt());
        apply_hook(&mut raced, turn());
        assert_eq!(raced.completion_id, 2);
        acknowledge(&mut raced, 1);
        assert_eq!(raced.activity, Activity::Done, "stale seen cleared a newer completion");
        acknowledge(&mut raced, 2);
        assert_eq!(raced.activity, Activity::Idle);
        assert_eq!(raced.acked_id, 2);
    }

    #[test]
    fn hints_cannot_yield_blocked_or_done() {
        let mut state = Status::new();
        assert!(!note_hint(&mut state, Activity::Blocked));
        assert!(!note_hint(&mut state, Activity::Done));
        assert_eq!(state.activity, Activity::Unknown);
        assert_eq!(state.source, Source::Unknown);

        note_hint(&mut state, Activity::Working);
        note_hint(&mut state, Activity::Idle);
        assert_ne!(state.activity, Activity::Blocked);
        assert_ne!(state.activity, Activity::Done);

        let mut hooked = run(&[blocked()]);
        assert!(!note_hint(&mut hooked, Activity::Idle));
        assert_eq!(hooked.activity, Activity::Blocked);
        assert_eq!(hooked.source, Source::Hook);
    }

    #[test]
    fn prompt_clears_done_and_session_end_does_not_invent_it() {
        let mut state = run(&[prompt(), turn()]);
        assert_eq!(state.activity, Activity::Done);
        apply_hook(&mut state, prompt());
        assert_eq!(state.activity, Activity::Working);
        assert_eq!(state.acked_id, state.completion_id);

        let mut busy = run(&[prompt()]);
        apply_hook(&mut busy, Effect::SessionEnd);
        assert_eq!(busy.activity, Activity::Working);
        assert!(busy.session_ended);
        assert_eq!(busy.completion_id, 0);
    }

    #[test]
    fn cpu_hint_thresholds() {
        assert_eq!(hint_from_cpu(0, 50_000_000, 1000), Some(true));
        assert_eq!(hint_from_cpu(0, 1_000, 1000), Some(false));
        assert_eq!(hint_from_cpu(0, 10_000_000, 1000), None);
        assert_eq!(hint_from_cpu(5, 4, 1000), None);
    }
}
