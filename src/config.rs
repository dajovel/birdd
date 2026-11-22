//! User on/off flag. Missing file, missing field, or false means disabled.
//!
//! The file is `$XDG_CONFIG_HOME/herd/config.json`, or `~/.config/herd/config.json`
//! when `XDG_CONFIG_HOME` is unset. It stores only `{ "enabled": true|false }`.

use crate::error::{code, HerdError};
use crate::runtime;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const FILE_NAME: &str = "config.json";

pub fn disabled_error() -> HerdError {
    HerdError::new(
        code::DISABLED,
        "Herd is disabled. Run herd enable before starting new work.",
    )
}

pub fn is_enabled() -> bool {
    config_dir()
        .ok()
        .map(|dir| flag_is_true(&dir.join(FILE_NAME)))
        .unwrap_or(false)
}

pub fn set_enabled(enabled: bool) -> Result<(), HerdError> {
    let dir = config_dir()?;
    write_flag(&dir, enabled)
}

fn config_dir() -> Result<PathBuf, HerdError> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            let base = runtime::absolute(Path::new(&xdg)).map_err(|_| {
                HerdError::new(code::UNAVAILABLE, "config directory is not usable")
            })?;
            return Ok(base.join("herd"));
        }
    }
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
    let Some(home) = home else {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory is not available",
        ));
    };
    let home = runtime::absolute(&PathBuf::from(home)).map_err(|_| {
        HerdError::new(code::UNAVAILABLE, "config directory is not usable")
    })?;
    Ok(home.join(".config").join("herd"))
}

fn flag_is_true(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() > 4096 {
        return false;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    value.get("enabled").and_then(Value::as_bool) == Some(true)
}

fn write_flag(dir: &Path, enabled: bool) -> Result<(), HerdError> {
    ensure_config_dir(dir)?;
    let dest = dir.join(FILE_NAME);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{}.{nonce}.tmp", std::process::id()));
    let body: &[u8] = if enabled {
        b"{\"enabled\":true}\n"
    } else {
        b"{\"enabled\":false}\n"
    };
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|_| HerdError::new(code::UNAVAILABLE, "could not write the config"))?;
        file.write_all(body)
            .map_err(|_| HerdError::new(code::UNAVAILABLE, "could not write the config"))?;
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(HerdError::new(
                code::UNAVAILABLE,
                "could not write the config",
            ));
        }
        file.sync_all()
            .map_err(|_| HerdError::new(code::UNAVAILABLE, "could not write the config"))?;
        drop(file);
        fs::rename(&tmp, &dest)
            .map_err(|_| HerdError::new(code::UNAVAILABLE, "could not write the config"))?;
        if !regular_mode(&dest, 0o600) {
            return Err(HerdError::new(
                code::UNAVAILABLE,
                "could not write the config",
            ));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn regular_mode(path: &Path, mode: u16) -> bool {
    let Ok(c) = c_path(path) else {
        return false;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return false;
    }
    (st.st_mode & libc::S_IFMT) == libc::S_IFREG && (st.st_mode & 0o777) == mode
}

fn ensure_config_dir(path: &Path) -> Result<(), HerdError> {
    match lstat_kind(path) {
        Ok(NodeKind::Symlink) => Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: symlink",
        )),
        Ok(NodeKind::Other) => Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: not a directory",
        )),
        Ok(NodeKind::Dir) => tighten_dir(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    fs::create_dir_all(parent).map_err(|_| {
                        HerdError::new(code::UNAVAILABLE, "could not create the config directory")
                    })?;
                }
            }
            let c = c_path(path).map_err(|_| {
                HerdError::new(code::UNAVAILABLE, "could not create the config directory")
            })?;
            let rc = unsafe { libc::mkdir(c.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(HerdError::new(
                        code::UNAVAILABLE,
                        "could not create the config directory",
                    ));
                }
            }
            match lstat_kind(path) {
                Ok(NodeKind::Dir) => tighten_dir(path),
                Ok(NodeKind::Symlink) => Err(HerdError::new(
                    code::UNAVAILABLE,
                    "config directory rejected: symlink",
                )),
                _ => Err(HerdError::new(
                    code::UNAVAILABLE,
                    "config directory rejected: not a directory",
                )),
            }
        }
        Err(_) => Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: rejected",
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
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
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

fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("path contains an interior nul"))
}

fn tighten_dir(path: &Path) -> Result<(), HerdError> {
    let c = c_path(path).map_err(|_| {
        HerdError::new(code::UNAVAILABLE, "config directory rejected: rejected")
    })?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: rejected",
        ));
    }
    let _owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: rejected",
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: not a directory",
        ));
    }
    let uid = unsafe { libc::geteuid() };
    if st.st_uid != uid {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: owner",
        ));
    }
    if (st.st_mode & 0o777) != 0o700 && unsafe { libc::fchmod(fd, 0o700) } != 0 {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: mode",
        ));
    }
    let mut st2: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st2) } != 0 || (st2.st_mode & 0o777) != 0o700 {
        return Err(HerdError::new(
            code::UNAVAILABLE,
            "config directory rejected: mode",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "herd-cfg-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn only_boolean_true_enables() {
        let dir = scratch();
        let file = dir.join(FILE_NAME);
        assert!(!flag_is_true(&file));
        fs::write(&file, b"{}\n").unwrap();
        assert!(!flag_is_true(&file));
        fs::write(&file, b"{\"enabled\":false}\n").unwrap();
        assert!(!flag_is_true(&file));
        fs::write(&file, b"{\"enabled\":\"true\"}\n").unwrap();
        assert!(!flag_is_true(&file));
        fs::write(&file, b"not json").unwrap();
        assert!(!flag_is_true(&file));
        fs::write(&file, b"{\"enabled\":true,\"other\":1}\n").unwrap();
        assert!(flag_is_true(&file));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrite_is_private_and_atomic() {
        let parent = scratch();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        let dir = parent.join("herd");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        write_flag(&dir, false).unwrap();
        assert_eq!(mode_of(&dir), 0o700);
        let file = dir.join(FILE_NAME);
        assert_eq!(mode_of(&file), 0o600);
        assert_eq!(fs::read(&file).unwrap(), b"{\"enabled\":false}\n");
        assert!(!flag_is_true(&file));
        write_flag(&dir, true).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"{\"enabled\":true}\n");
        assert!(flag_is_true(&file));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn rejects_a_symlink_directory() {
        let parent = scratch();
        let real = parent.join("real");
        fs::create_dir(&real).unwrap();
        let link = parent.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = write_flag(&link, true).unwrap_err();
        assert!(err.message.contains("symlink"), "{}", err.message);
        assert!(!real.join(FILE_NAME).exists());
        let _ = fs::remove_dir_all(&parent);
    }
}
