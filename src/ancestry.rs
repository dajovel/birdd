//! Peer pid and parent walk for hook attribution.
//!
//! The daemon uses the socket peer and that process's parents. A pid inside
//! the hook JSON is never consulted.

use std::mem;

pub fn peer_pid(fd: i32) -> Option<i32> {
    let mut pid: libc::pid_t = 0;
    let mut len = mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            &mut pid as *mut libc::pid_t as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 && pid > 0 {
        Some(pid)
    } else {
        None
    }
}

pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub start_sec: u64,
}

pub fn proc_info(pid: i32) -> Option<ProcInfo> {
    if pid <= 0 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { mem::zeroed() };
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
        )
    };
    if n <= 0 {
        return None;
    }
    Some(ProcInfo {
        pid: info.pbi_pid,
        ppid: info.pbi_ppid,
        start_sec: info.pbi_start_tvsec,
    })
}

/// Self first, then parents, stopping at pid 1. At most 16 entries.
pub fn ancestors(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let mut cur = pid;
    for _ in 0..16 {
        if cur <= 1 {
            break;
        }
        out.push(cur);
        let Some(info) = proc_info(cur) else {
            break;
        };
        let parent = info.ppid as i32;
        if parent <= 0 || parent == cur {
            break;
        }
        cur = parent;
    }
    out
}

/// Self first, then parents, each with its process start time (seconds).
/// A spooled report stores these so a later drain can tell a recycled pid
/// from the original process.
pub fn ancestors_with_start(pid: i32) -> Vec<(i32, u64)> {
    ancestors(pid)
        .into_iter()
        .filter_map(|p| proc_info(p).map(|info| (p, info.start_sec)))
        .filter(|(_, start)| *start != 0)
        .collect()
}

/// Keep only pids that still name the same process (pid and start time).
pub fn still_same(entries: &[(i32, u64)]) -> Vec<i32> {
    entries
        .iter()
        .filter(|(pid, start)| {
            *start != 0 && proc_info(*pid).is_some_and(|info| info.start_sec == *start)
        })
        .map(|(pid, _)| *pid)
        .collect()
}

pub fn cpu_ns(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    let mut info: libc::proc_taskinfo = unsafe { mem::zeroed() };
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            &mut info as *mut libc::proc_taskinfo as *mut libc::c_void,
            mem::size_of::<libc::proc_taskinfo>() as libc::c_int,
        )
    };
    if n <= 0 {
        return None;
    }
    Some(info.pti_total_user.saturating_add(info.pti_total_system))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_has_a_parent() {
        let pid = std::process::id() as i32;
        let info = proc_info(pid).expect("proc info");
        assert_eq!(info.pid, pid as u32);
        assert!(info.ppid > 0);
        let chain = ancestors(pid);
        assert_eq!(chain.first().copied(), Some(pid));
        assert!(chain.len() >= 2);
    }

    #[test]
    fn still_same_drops_a_start_time_mismatch() {
        let pid = std::process::id() as i32;
        let start = proc_info(pid).unwrap().start_sec;
        let with = ancestors_with_start(pid);
        assert_eq!(with.first().copied(), Some((pid, start)));
        assert_eq!(still_same(&[(pid, start)]), vec![pid]);
        assert!(still_same(&[(pid, start + 1000)]).is_empty());
        assert!(still_same(&[(pid, 0)]).is_empty());
    }
}
