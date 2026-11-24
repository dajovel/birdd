//! Find the conversation a live agent pane has open, from the agent's own
//! records, so `resume` works without hooks.
//!
//! - Claude writes `<config>/sessions/<pid>.json` with `sessionId`
//!   (`<config>` is `$CLAUDE_CONFIG_DIR`, else `~/.claude`).
//! - Grok lists `{session_id, pid}` rows in `<home>/active_sessions.json`
//!   (`<home>` is `$GROK_HOME`, else `~/.grok`).
//! - Codex keeps its transcript `.../sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`
//!   open while it runs; the id is the end of that file name.
//!
//! Only the pane's own process and its children are looked at, so two agents
//! in the same folder never get each other's conversation. The files are
//! read, never written.

use std::fs;
use std::path::PathBuf;

use crate::relaunch::{session_ok, Agent};

/// The pane's process, then its children and their children (breadth first,
/// at most 64 pids).
pub fn process_tree(pid: i32) -> Vec<i32> {
    let mut out = vec![pid];
    let mut index = 0;
    while index < out.len() && out.len() < 64 {
        let parent = out[index];
        index += 1;
        for child in child_pids(parent) {
            if !out.contains(&child) && out.len() < 64 {
                out.push(child);
            }
        }
    }
    out
}

fn child_pids(pid: i32) -> Vec<i32> {
    if pid <= 0 {
        return Vec::new();
    }
    let mut buf = vec![0 as libc::pid_t; 256];
    let bytes = (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    let n = unsafe { libc::proc_listchildpids(pid, buf.as_mut_ptr() as *mut libc::c_void, bytes) };
    if n <= 0 {
        return Vec::new();
    }
    // The count is in pids on current macOS; older releases returned bytes.
    let count = (n as usize).min(buf.len());
    buf.truncate(count);
    buf.into_iter().filter(|p| *p > 0).collect()
}

/// The session id `agent` has open in one of `pids`, if its records say so.
pub fn discover(agent: Agent, pids: &[i32]) -> Option<String> {
    let id = match agent {
        Agent::Claude => claude_session(pids),
        Agent::Grok => grok_session(pids),
        Agent::Codex => pids.iter().find_map(|pid| codex_session(&open_paths(*pid))),
    }?;
    session_ok(&id).then_some(id)
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

fn env_dir(var: &str, fallback: &str) -> Option<PathBuf> {
    match std::env::var_os(var).filter(|v| !v.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => home().map(|h| h.join(fallback)),
    }
}

fn claude_session(pids: &[i32]) -> Option<String> {
    let dir = env_dir("CLAUDE_CONFIG_DIR", ".claude")?.join("sessions");
    pids.iter().find_map(|pid| {
        let text = fs::read_to_string(dir.join(format!("{pid}.json"))).ok()?;
        claude_record(&text, *pid)
    })
}

/// `sessionId` from a Claude session record, when its `pid` (if any) matches.
pub fn claude_record(text: &str, pid: i32) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if let Some(owner) = value.get("pid").and_then(|v| v.as_i64()) {
        if owner != pid as i64 {
            return None;
        }
    }
    value.get("sessionId")?.as_str().map(str::to_string)
}

fn grok_session(pids: &[i32]) -> Option<String> {
    let path = env_dir("GROK_HOME", ".grok")?.join("active_sessions.json");
    grok_record(&fs::read_to_string(path).ok()?, pids)
}

/// The `session_id` of the newest row in Grok's active sessions list whose
/// `pid` is one of `pids`.
pub fn grok_record(text: &str, pids: &[i32]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    value
        .as_array()?
        .iter()
        .rev()
        .filter(|row| {
            row.get("pid")
                .and_then(|v| v.as_i64())
                .is_some_and(|p| pids.iter().any(|q| *q as i64 == p))
        })
        .find_map(|row| row.get("session_id")?.as_str().map(str::to_string))
}

/// The id from an open Codex transcript, `.../sessions/.../rollout-<time>-<id>.jsonl`,
/// where `<id>` is a 36-character UUID.
pub fn codex_session(paths: &[String]) -> Option<String> {
    paths.iter().rev().find_map(|path| {
        if !path.contains("/sessions/") {
            return None;
        }
        let name = path.rsplit('/').next()?;
        let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
        if stem.len() < 37 || !stem.is_char_boundary(stem.len() - 36) {
            return None;
        }
        let (rest, id) = stem.split_at(stem.len() - 36);
        let uuid = id.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        });
        (uuid && rest.ends_with('-')).then(|| id.to_string())
    })
}

/// Files (vnodes) process `pid` has open, by path.
fn open_paths(pid: i32) -> Vec<String> {
    // struct vnode_fdinfowithpath: proc_fileinfo (24 bytes) and vnode_info
    // (152 bytes), then the path (MAXPATHLEN). libc does not define it.
    const PATH_INFO: libc::c_int = 2; // PROC_PIDFDVNODEPATHINFO
    const PATH_INFO_SIZE: usize = 1200;
    const PATH_AT: usize = 176;
    if pid <= 0 {
        return Vec::new();
    }
    let size = std::mem::size_of::<libc::proc_fdinfo>();
    let mut fds = vec![unsafe { std::mem::zeroed::<libc::proc_fdinfo>() }; 512];
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr() as *mut libc::c_void,
            (fds.len() * size) as libc::c_int,
        )
    };
    if n <= 0 {
        return Vec::new();
    }
    fds.truncate((n as usize / size).min(fds.len()));
    let mut out = Vec::new();
    for fd in fds {
        if fd.proc_fdtype as libc::c_int != libc::PROX_FDTYPE_VNODE {
            continue;
        }
        let mut buf = [0u8; PATH_INFO_SIZE];
        let got = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PATH_INFO,
                buf.as_mut_ptr() as *mut libc::c_void,
                PATH_INFO_SIZE as libc::c_int,
            )
        };
        if got as usize != PATH_INFO_SIZE {
            continue;
        }
        let raw = &buf[PATH_AT..];
        let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
        if let Ok(path) = std::str::from_utf8(&raw[..end]) {
            if !path.is_empty() {
                out.push(path.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_records_name_their_session() {
        let text = r#"{"pid":4242,"sessionId":"1a4a3e0f-8c72-4814-b09e-63b12a23a87c","cwd":"/tmp"}"#;
        assert_eq!(claude_record(text, 4242).as_deref(), Some("1a4a3e0f-8c72-4814-b09e-63b12a23a87c"));
        assert_eq!(claude_record(text, 4243), None, "another process's record");
        assert_eq!(claude_record("not json", 4242), None);
    }

    #[test]
    fn grok_rows_match_by_pid() {
        let text = r#"[{"session_id":"01a20c66-aaaa","pid":10},{"session_id":"01a206fb-bbbb","pid":20},{"session_id":"01a206fb-cccc","pid":20}]"#;
        assert_eq!(grok_record(text, &[5, 20]).as_deref(), Some("01a206fb-cccc"), "newest row wins");
        assert_eq!(grok_record(text, &[10]).as_deref(), Some("01a20c66-aaaa"));
        assert_eq!(grok_record(text, &[30]), None);
    }

    #[test]
    fn codex_ids_come_from_the_open_transcript() {
        let paths = vec![
            "/dev/ttys004".to_string(),
            "/Users/x/.codex/log/codex-tui.log".to_string(),
            "/Users/x/.codex/sessions/2026/11/24/rollout-2026-11-24T08-36-17-01a20c7b-ebd0-70b3-9686-e9d2491e4ede.jsonl".to_string(),
        ];
        assert_eq!(codex_session(&paths).as_deref(), Some("01a20c7b-ebd0-70b3-9686-e9d2491e4ede"));
        assert_eq!(codex_session(&["/tmp/rollout-x.jsonl".to_string()]), None);
        assert_eq!(
            codex_session(&["/h/.codex/sessions/rollout-2026-11-24T08-36-17-not-a-uuid-at-all-xxxxxxxxxxxxxxxx.jsonl".to_string()]),
            None
        );
    }

    #[test]
    fn this_process_sees_its_own_open_files() {
        let dir = std::env::temp_dir().join(format!("bird-sessions-{}", std::process::id()));
        fs::create_dir_all(dir.join("sessions")).unwrap();
        let path = dir.join("sessions/rollout-2026-11-24T08-36-17-01a20c7b-ebd0-70b3-9686-e9d2491e4ede.jsonl");
        let _file = fs::File::create(&path).unwrap();
        let open = open_paths(std::process::id() as i32);
        assert!(open.iter().any(|p| p.ends_with("e9d2491e4ede.jsonl")), "{open:?}");
        assert_eq!(
            discover(Agent::Codex, &[std::process::id() as i32]).as_deref(),
            Some("01a20c7b-ebd0-70b3-9686-e9d2491e4ede")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
