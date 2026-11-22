//! Headless agent-pane supervisor.
//!
//! `herdd` owns each pane's PTY and screen. `herd` is the local client.
//! Milestone 1 is request/response over a same-uid Unix socket.

// `serde` is the framework `serde_json` uses for the socket messages.
#[allow(dead_code)]
fn _json_framework<T: serde::Serialize>(value: &T) -> Result<String, serde_json::Error> {
    serde_json::to_string(value)
}

pub mod cli;
pub mod client;
pub mod config;
pub mod daemon;
pub mod error;
pub mod keys;
pub mod logbuf;
pub mod name;
pub mod protocol;
pub mod pty;
pub mod runtime;
pub mod vt;

pub use error::HerdError;
