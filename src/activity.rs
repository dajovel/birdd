//! Activity is separate from process lifecycle.
//!
//! Hooks are the only source of `blocked` and of high-confidence
//! `working`, `idle`, and `done`. A hint may suggest working or idle.
//! Silence, CPU, and process exit do not create `done`.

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
    Hook,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Hint => "hint",
            Self::Hook => "hook",
        }
    }

    pub fn confidence(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Hint => "medium",
            Self::Hook => "high",
        }
    }

    pub fn parse(text: &str) -> Self {
        match text {
            "hook" => Self::Hook,
            "hint" => Self::Hint,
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

    fn run(effects: &[Effect]) -> Status {
        let mut state = Status::new();
        for effect in effects {
            apply_hook(&mut state, effect.clone());
        }
        state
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
