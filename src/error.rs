use std::fmt;

/// CLI and socket error. `code` is one of the stable protocol codes.
#[derive(Debug)]
pub struct HerdError {
    pub code: &'static str,
    pub message: String,
}

impl HerdError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for HerdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for HerdError {}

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
}
