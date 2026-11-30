//! Runtime directory and Unix-socket paths.
//!
//! The directory must be a real directory (not a symlink) owned by this user
//! and mode `0700`. The socket is `bird.sock`.

use crate::error::{code, BirdError};
use std::env;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const SOCKET_NAME: &str = "bird.sock";
pub const LOCK_NAME: &str = "birdd.lock";
pub const LOG_NAME: &str = "birdd.log";
pub const ERR_NAME: &str = "birdd.err";

pub fn absolute(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

/// Resolve the runtime directory. Does not create it.
pub fn runtime_dir() -> Result<PathBuf, BirdError> {
    if let Some(value) = env::var_os("BIRD_RUNTIME_DIR") {
        if value.is_empty() {
            return Err(BirdError::new(
                code::UNAVAILABLE,
                "BIRD_RUNTIME_DIR is empty",
            ));
        }
        return absolute(&PathBuf::from(value)).map_err(|_| {
            BirdError::new(code::UNAVAILABLE, "runtime directory is not usable")
        });
    }
    let base = darwin_user_temp().map_err(|_| {
        BirdError::new(
            code::UNAVAILABLE,
            "user temp directory is not available",
        )
    })?;
    Ok(base.join("bird"))
}

/// The socket of a herdd from before the rename to Bird, so its agents can
/// be moved over. Only with the default runtime directory (or an explicit
/// `HERD_RUNTIME_DIR`): a `BIRD_RUNTIME_DIR` override never reaches it.
pub fn legacy_socket() -> Option<PathBuf> {
    if let Some(value) = env::var_os("HERD_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return absolute(&PathBuf::from(value)).ok().map(|dir| dir.join("herd.sock"));
    }
    if env::var_os("BIRD_RUNTIME_DIR").is_some() {
        return None;
    }
    darwin_user_temp().ok().map(|base| base.join("herd").join("herd.sock"))
}

pub fn socket_path(runtime: &Path) -> PathBuf {
    runtime.join(SOCKET_NAME)
}

fn darwin_user_temp() -> io::Result<PathBuf> {
    let mut buf = vec![0u8; 1024];
    let n = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
        )
    };
    if n == 0 {
        return Err(io::Error::last_os_error());
    }
    if n > buf.len() {
        buf.resize(n, 0);
        let n2 = unsafe {
            libc::confstr(
                libc::_CS_DARWIN_USER_TEMP_DIR,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
            )
        };
        if n2 == 0 || n2 > buf.len() {
            return Err(io::Error::other("user temp directory path is too long"));
        }
    }
    // `confstr` counts the trailing NUL.
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    buf.truncate(end);
    let text = String::from_utf8(buf)
        .map_err(|_| io::Error::other("user temp directory is not utf-8"))?;
    if text.is_empty() {
        return Err(io::Error::other("user temp directory is empty"));
    }
    Ok(PathBuf::from(text))
}

fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("path contains an interior nul"))
}

/// Create or tighten the runtime directory. Rejects symlinks and other owners.
pub fn ensure_runtime_dir(path: &Path) -> Result<(), BirdError> {
    match lstat_kind(path) {
        Ok(NodeKind::Symlink) => Err(BirdError::new(
            code::UNAVAILABLE,
            "runtime directory rejected: symlink",
        )),
        Ok(NodeKind::Other) => Err(BirdError::new(
            code::UNAVAILABLE,
            "runtime directory rejected: not a directory",
        )),
        Ok(NodeKind::Dir) => {
            let fd = open_dir_nofollow(path).map_err(runtime_io)?;
            check_dir_fd(fd)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let c = c_path(path).map_err(runtime_io)?;
            let rc = unsafe { libc::mkdir(c.as_ptr(), 0o700) };
            if rc != 0 {
                return Err(runtime_io(io::Error::last_os_error()));
            }
            let fd = open_dir_nofollow(path).map_err(runtime_io)?;
            check_dir_fd(fd)
        }
        Err(err) => Err(runtime_io(err)),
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

fn runtime_io(err: io::Error) -> BirdError {
    let reason = match err.raw_os_error() {
        Some(libc::ELOOP) => "symlink",
        Some(libc::ENOTDIR) => "not a directory",
        Some(libc::EPERM) | Some(libc::EACCES) => "permission denied",
        _ => "rejected",
    };
    BirdError::new(
        code::UNAVAILABLE,
        format!("runtime directory rejected: {reason}"),
    )
}

struct DirFd(OwnedFd);

fn open_dir_nofollow(path: &Path) -> io::Result<DirFd> {
    let c = c_path(path)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(DirFd(unsafe { OwnedFd::from_raw_fd(fd) }))
}

fn check_dir_fd(dir: DirFd) -> Result<(), BirdError> {
    let fd = dir.0.as_raw_fd();
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc != 0 {
        return Err(runtime_io(io::Error::last_os_error()));
    }
    if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "runtime directory rejected: symlink",
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "runtime directory rejected: not a directory",
        ));
    }
    let uid = unsafe { libc::geteuid() };
    if st.st_uid != uid {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "runtime directory rejected: owner",
        ));
    }
    if (st.st_mode & 0o777) != 0o700 {
        let rc = unsafe { libc::fchmod(fd, 0o700) };
        if rc != 0 {
            return Err(runtime_io(io::Error::last_os_error()));
        }
        let mut st2: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st2) } != 0 || (st2.st_mode & 0o777) != 0o700 {
            return Err(BirdError::new(
                code::UNAVAILABLE,
                "runtime directory rejected: mode",
            ));
        }
    }
    // Keep `dir` open until the check finishes so the inode cannot be swapped
    // for a symlink between the stat and the chmod.
    drop(dir);
    Ok(())
}

/// The pid of the birdd holding the single-instance lock, when one does
/// (whether or not this process can reach its socket). `Some(0)` when the
/// lock is held but its pid is unreadable.
pub fn lock_holder(runtime: &Path) -> Option<u32> {
    let path = runtime.join(LOCK_NAME);
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if rc == 0 {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return None;
    }
    if io::Error::last_os_error().raw_os_error() != Some(libc::EWOULDBLOCK) {
        return None;
    }
    let mut text = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::Read::take(&file, 32), &mut text);
    Some(text.trim().parse().unwrap_or(0))
}

/// Advisory single-instance lock. The returned file must stay open.
pub fn try_lock(runtime: &Path) -> io::Result<Option<std::fs::File>> {
    let path = runtime.join(LOCK_NAME);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        return Err(err);
    }
    Ok(Some(file))
}

pub fn sibling_birdd() -> Result<PathBuf, BirdError> {
    let exe = env::current_exe().map_err(|_| {
        BirdError::new(code::UNAVAILABLE, "cannot locate the bird binary")
    })?;
    let dir = exe.parent().ok_or_else(|| {
        BirdError::new(code::UNAVAILABLE, "cannot locate the bird binary")
    })?;
    let path = dir.join("birdd");
    if !path.is_file() {
        return Err(BirdError::new(
            code::UNAVAILABLE,
            "sibling birdd is not next to bird",
        ));
    }
    Ok(path)
}

/// Spawn the sibling daemon. The parent process of `birdd` exits after detach;
/// this function does not wait for the socket.
pub fn spawn_sibling(runtime: &Path) -> Result<std::process::Child, BirdError> {
    let birdd = sibling_birdd()?;
    Command::new(birdd)
        .env("BIRD_RUNTIME_DIR", runtime)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|_| BirdError::new(code::UNAVAILABLE, "could not start birdd"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn creates_a_private_directory() {
        let tmp = std::env::temp_dir().join(format!(
            "bird-rt-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = fs::remove_dir_all(&tmp);
        ensure_runtime_dir(&tmp).unwrap();
        assert_eq!(mode_of(&tmp), 0o700);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tightens_a_loose_directory() {
        let tmp = std::env::temp_dir().join(format!(
            "bird-rt-loose-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir(&tmp).unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_runtime_dir(&tmp).unwrap();
        assert_eq!(mode_of(&tmp), 0o700);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rejects_a_symlink() {
        let base = std::env::temp_dir().join(format!(
            "bird-rt-link-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir(&base).unwrap();
        let real = base.join("real");
        fs::create_dir(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = ensure_runtime_dir(&link).unwrap_err();
        assert_eq!(err.code, code::UNAVAILABLE);
        assert!(err.message.contains("symlink"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_a_file() {
        let path = std::env::temp_dir().join(format!(
            "bird-rt-file-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = fs::remove_file(&path);
        fs::write(&path, b"x").unwrap();
        let err = ensure_runtime_dir(&path).unwrap_err();
        assert_eq!(err.code, code::UNAVAILABLE);
        let _ = fs::remove_file(&path);
    }

    fn unique() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    }
}
