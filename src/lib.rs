//! Headless agent-pane supervisor.
//!
//! `birdd` owns each pane's PTY and screen. `bird` is the local client.
//! Request/response over a same-uid Unix socket.

// `serde` is the framework `serde_json` uses for the socket messages.
#[allow(dead_code)]
fn _json_framework<T: serde::Serialize>(value: &T) -> Result<String, serde_json::Error> {
    serde_json::to_string(value)
}

pub mod activity;
pub mod agentapi;
pub mod alert;
pub mod attach;
pub mod ancestry;
pub mod cli;
pub mod client;
pub mod config;
pub mod daemon;
pub mod hook;
pub mod hookcfg;
pub mod hooks;
pub mod inbox;
pub mod error;
pub mod harness;
pub mod keys;
pub mod logbuf;
pub mod name;
pub mod notify;
pub mod outbox;
pub mod persist;
pub mod protocol;
pub mod pty;
pub mod relaunch;
pub mod runtime;
pub mod sessions;
pub mod spool;
pub mod tui;
pub mod vt;
pub mod width;

pub use error::BirdError;
