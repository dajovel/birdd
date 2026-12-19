//! Remembered panes. This file does not store a screen, a live process,
//! or the pane's environment.
//!
//! Each record keeps the pane's stable id, its launch argv and cwd, the
//! agent's session id, and its status marks. A daemon start loads them and
//! shows those panes as exited, so they can be resumed, restarted, or
//! removed. Panes marked `relaunch` (by `bird daemon restart`) are started
//! again by the next daemon.

use crate::activity::{Activity, Source, Status};
use crate::error::{code, BirdError};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FILE_NAME: &str = "state.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub name: String,
    pub status: Status,
    pub last_pid: u32,
    pub start_sec: u64,
    /// Stable pane id. It survives stop, restart, resume, rename, and a
    /// daemon restart, and ends with `bird remove`.
    pub id: String,
    /// The argv and cwd the pane was launched with (not a resume argv).
    pub argv: Vec<String>,
    pub launch_cwd: String,
    /// Start this pane again when the next daemon starts.
    pub relaunch: bool,
}

impl Record {
    pub fn new(name: &str, status: Status) -> Self {
        Self {
            name: name.to_string(),
            status,
            last_pid: 0,
            start_sec: 0,
            id: String::new(),
            argv: Vec::new(),
            launch_cwd: String::new(),
            relaunch: false,
        }
    }
}

pub fn data_dir() -> Result<PathBuf, BirdError> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            let base = crate::runtime::absolute(Path::new(&xdg)).map_err(|_| {
                BirdError::new(code::UNAVAILABLE, "data directory is not usable")
            })?;
            return Ok(base.join("bird"));
        }
    }
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
    let Some(home) = home else {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "data directory is not available",
        ));
    };
    let home = crate::runtime::absolute(&PathBuf::from(home)).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "data directory is not usable")
    })?;
    Ok(home.join(".local").join("share").join("bird"))
}

pub fn load(dir: &Path) -> BTreeMap<String, Record> {
    let mut path = dir.join(FILE_NAME);
    // Bird was called Herd: until Bird writes its own state, read the old
    // one next to it (it is never written).
    if fs::symlink_metadata(&path).is_err() {
        if let Some(parent) = dir.parent() {
            let legacy = parent.join("herd").join(FILE_NAME);
            if fs::symlink_metadata(&legacy).is_ok() {
                path = legacy;
            }
        }
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    let Some(panes) = value.get("panes").and_then(|v| v.as_array()) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for pane in panes {
        let Some(name) = pane.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if !crate::name::validate(name) {
            continue;
        }
        let mut status = Status::new();
        status.activity = pane
            .get("activity")
            .and_then(|v| v.as_str())
            .and_then(Activity::parse)
            .unwrap_or(Activity::Unknown);
        status.source = pane
            .get("source")
            .and_then(|v| v.as_str())
            .map(Source::parse)
            .unwrap_or(Source::Unknown);
        status.completion_id = pane.get("completion_id").and_then(|v| v.as_u64()).unwrap_or(0);
        status.acked_id = pane.get("acked_id").and_then(|v| v.as_u64()).unwrap_or(0);
        status.session_id = pane
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        status.cwd = pane.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_string();
        status.session_ended = pane
            .get("session_ended")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if status.acked_id > status.completion_id {
            status.acked_id = status.completion_id;
        }
        out.insert(
            name.to_string(),
            Record {
                name: name.to_string(),
                status,
                last_pid: pane.get("last_pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                start_sec: pane.get("start_sec").and_then(|v| v.as_u64()).unwrap_or(0),
                id: pane
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|id| crate::name::validate(id))
                    .unwrap_or("")
                    .to_string(),
                argv: pane
                    .get("argv")
                    .and_then(|v| v.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                launch_cwd: pane
                    .get("launch_cwd")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                relaunch: pane.get("relaunch").and_then(|v| v.as_bool()).unwrap_or(false),
            },
        );
    }
    out
}

/// Whether the state file is there (it may still fail to parse).
pub fn state_file_exists(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(FILE_NAME)).is_ok()
}

pub fn store(dir: &Path, records: &BTreeMap<String, Record>) -> Result<(), BirdError> {
    ensure_data_dir(dir)?;
    let dest = dir.join(FILE_NAME);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{}.{nonce}.tmp", std::process::id()));
    let body = encode(records);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write state"))?;
        file.write_all(&body)
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write state"))?;
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(BirdError::new(code::UNAVAILABLE, "could not write state"));
        }
        file.sync_all()
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write state"))?;
        drop(file);
        fs::rename(&tmp, &dest)
            .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not write state"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn encode(records: &BTreeMap<String, Record>) -> Vec<u8> {
    let panes: Vec<Value> = records
        .values()
        .map(|rec| {
            json!({
                "name": rec.name,
                "session_id": rec.status.session_id,
                "cwd": rec.status.cwd,
                "activity": rec.status.activity.as_str(),
                "source": rec.status.source.as_str(),
                "confidence": rec.status.source.confidence(),
                "completion_id": rec.status.completion_id,
                "acked_id": rec.status.acked_id,
                "session_ended": rec.status.session_ended,
                "last_pid": rec.last_pid,
                "start_sec": rec.start_sec,
                "id": rec.id,
                "argv": rec.argv,
                "launch_cwd": rec.launch_cwd,
                "relaunch": rec.relaunch,
            })
        })
        .collect();
    let mut body = serde_json::to_vec(&json!({"version": 1, "panes": panes})).unwrap_or_default();
    body.push(b'\n');
    body
}

/// A private directory (0700, owned by this user, not a symlink); created if missing.
pub fn ensure_data_dir(path: &Path) -> Result<(), BirdError> {
    match lstat_kind(path) {
        Ok(NodeKind::Symlink) => Err(BirdError::new(
            code::UNAVAILABLE,
            "data directory rejected: symlink",
        )),
        Ok(NodeKind::Other) => Err(BirdError::new(
            code::UNAVAILABLE,
            "data directory rejected: not a directory",
        )),
        Ok(NodeKind::Dir) => tighten_dir(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    fs::create_dir_all(parent).map_err(|_| {
                        BirdError::new(code::UNAVAILABLE, "could not create the data directory")
                    })?;
                }
            }
            let c = c_path(path).map_err(|_| {
                BirdError::new(code::UNAVAILABLE, "could not create the data directory")
            })?;
            let rc = unsafe { libc::mkdir(c.as_ptr(), 0o700) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
                return Err(BirdError::new(
                    code::UNAVAILABLE,
                    "could not create the data directory",
                ));
            }
            tighten_dir(path)
        }
        Err(_) => Err(BirdError::new(
            code::UNAVAILABLE,
            "data directory rejected: rejected",
        )),
    }
}

enum NodeKind {
    Dir,
    Symlink,
    Other,
}

fn lstat_kind(path: &Path) -> io::Result<NodeKind> {
    let c = c_path(path)?;
    let mut st: libc::stat = mem_zero_stat();
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let kind = st.st_mode & libc::S_IFMT;
    if kind == libc::S_IFLNK {
        Ok(NodeKind::Symlink)
    } else if kind == libc::S_IFDIR {
        Ok(NodeKind::Dir)
    } else {
        Ok(NodeKind::Other)
    }
}

fn mem_zero_stat() -> libc::stat {
    unsafe { std::mem::zeroed() }
}

fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("path contains an interior nul"))
}

fn tighten_dir(path: &Path) -> Result<(), BirdError> {
    let c = c_path(path).map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "data directory rejected: rejected")
    })?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "data directory rejected: rejected",
        ));
    }
    let _owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "data directory rejected: not a directory",
        ));
    }
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "data directory rejected: owner",
        ));
    }
    if (st.st_mode & 0o777) != 0o700 && unsafe { libc::fchmod(fd, 0o700) } != 0 {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "data directory rejected: mode",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{Activity, Source, Status};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn round_trip_keeps_marks_and_drops_prompt_text() {
        let dir = std::env::temp_dir().join(format!(
            "bird-state-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut status = Status::new();
        status.activity = Activity::Done;
        status.source = Source::Hook;
        status.completion_id = 2;
        status.acked_id = 1;
        status.session_id = "sess".into();
        status.cwd = "/tmp/work".into();
        let mut records = BTreeMap::new();
        records.insert(
            "agent".into(),
            Record {
                last_pid: 9,
                start_sec: 10,
                id: "a1b2c3d4e5f6".into(),
                argv: vec!["claude".into(), "--model".into(), "opus".into()],
                launch_cwd: "/tmp/work".into(),
                relaunch: true,
                ..Record::new("agent", status)
            },
        );
        store(&dir, &records).unwrap();
        let file = dir.join(FILE_NAME);
        let mode = fs::symlink_metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("CANARY"));
        assert!(!text.contains("prompt"));
        let loaded = load(&dir);
        let rec = loaded.get("agent").unwrap();
        assert_eq!(rec.status.activity, Activity::Done);
        assert_eq!(rec.status.completion_id, 2);
        assert_eq!(rec.status.acked_id, 1);
        assert_eq!(rec.status.session_id, "sess");
        assert_eq!(rec.last_pid, 9);
        assert_eq!(rec.id, "a1b2c3d4e5f6");
        assert_eq!(rec.argv, vec!["claude", "--model", "opus"]);
        assert_eq!(rec.launch_cwd, "/tmp/work");
        assert!(rec.relaunch);
        let _ = fs::remove_dir_all(&dir);
    }
}
