use std::fmt;

/// CLI and socket error. `code` is one of the stable protocol codes.
#[derive(Debug)]
pub struct BirdError {
    pub code: &'static str,
    pub message: String,
}

impl BirdError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for BirdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for BirdError {}

pub mod code {
    pub const INVALID_NAME: &str = "invalid_name";
    pub const NOT_FOUND: &str = "not_found";
    pub const NAME_TAKEN: &str = "name_taken";
    pub const INVALID_REQUEST: &str = "invalid_request";
    pub const UNAVAILABLE: &str = "unavailable";
    pub const TIMEOUT: &str = "timeout";
    pub const SPAWN_FAILED: &str = "spawn_failed";
    pub const PEER_REJECTED: &str = "peer_rejected";
    pub const TOO_LARGE: &str = "too_large";
    pub const DISABLED: &str = "disabled";
    pub const ATTACH_BUSY: &str = "attach_busy";
    pub const PANE_RUNNING: &str = "pane_running";
    /// The agent is mid-turn; a prompt waits until it is idle.
    pub const BUSY: &str = "busy";
    /// The agent is waiting for an answer: use `bird answer`, not a prompt.
    pub const WAITING: &str = "waiting";
    /// `bird answer` on an agent that is not waiting for one.
    pub const NOT_WAITING: &str = "not_waiting";
    /// `bird new` with a harness that is disabled.
    pub const HARNESS_DISABLED: &str = "harness_disabled";
    /// `bird rename --self` outside a Bird pane.
    pub const NOT_IN_PANE: &str = "not_in_pane";
    /// `bird answer --question ID` when another question is open now.
    pub const STALE_QUESTION: &str = "stale_question";
    /// `bird answer` with a label that matches several options.
    pub const AMBIGUOUS: &str = "ambiguous";
    /// Another bot holds a claim on this pane (`bird claim`).
    pub const CLAIMED: &str = "claimed";
    /// An input guard refused it (`guard.block_esc`).
    pub const BLOCKED: &str = "blocked";
}
