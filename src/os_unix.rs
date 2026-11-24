//! Unix specifics. UNTESTED: written for phase 2 and only type-checked.
//!
//! Caller identity comes from the socket's peer credentials. Direct channel
//! handoff (descriptor passing) is not implemented yet, so every endpoint uses
//! the relayed data path on Unix.

use crate::Identity;
use interprocess::local_socket::{prelude::*, Stream};
use std::ffi::{CStr, CString};
use std::io;

/// Direct channel handoff is not implemented on this platform yet.
pub const DIRECT_SUPPORTED: bool = false;

fn user_name(uid: libc::uid_t) -> Option<String> {
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut entry, buf.as_mut_ptr(), buf.len(), &mut found) };
    if rc != 0 || found.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(entry.pw_name) }.to_string_lossy().into_owned())
}

fn identity(uid: libc::uid_t, gid: Option<libc::gid_t>) -> Identity {
    let id = format!("uid:{uid}");
    Identity {
        name: user_name(uid).unwrap_or_else(|| id.clone()),
        id,
        // Only the primary group is known from peer credentials.
        groups: gid.map(|g| vec![format!("gid:{g}")]).unwrap_or_default(),
    }
}

/// The user this process runs as.
pub fn own_identity() -> io::Result<Identity> {
    Ok(identity(unsafe { libc::geteuid() }, Some(unsafe { libc::getegid() })))
}

/// The user on the other end of a socket, as the kernel reports it.
pub fn peer_identity(conn: &Stream) -> io::Result<Identity> {
    let creds = conn.peer_creds()?;
    let uid = creds
        .euid()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "peer user id is not available on this system"))?;
    Ok(identity(uid, creds.egid()))
}

/// The process id on the other end of a connection.
pub fn peer_pid(conn: &Stream) -> Option<u32> {
    conn.peer_creds().ok().and_then(|c| c.pid()).map(|p| p as u32)
}

/// The system broker (run-as) is not implemented on this platform yet.
pub const SYSTEM_SUPPORTED: bool = false;

pub fn connect_system(_name: &str) -> io::Result<Stream> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "the system broker is not implemented on this platform"))
}

/// Resource limits (cgroups) are not implemented on this platform yet.
pub const LIMITS_SUPPORTED: bool = false;

/// Not implemented: an endpoint that asks for limits is refused rather than run without them.
pub fn apply_limits(_pid: u32, memory_mb: Option<u64>, max_processes: Option<u32>) -> io::Result<()> {
    if memory_mb.is_none() && max_processes.is_none() {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::Unsupported, "resource limits are not implemented on this platform"))
}

/// Executable names of a process's ancestors, nearest first. Linux only; elsewhere
/// the answer is empty, which callers must treat as "unknown".
pub fn ancestor_names(pid: u32) -> Vec<String> {
    let mut names = Vec::new();
    if !cfg!(target_os = "linux") {
        return names;
    }
    let mut current = pid;
    for _ in 0..8 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{current}/stat")) else { break };
        // The parent id is the second field after the parenthesised command name.
        let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { break };
        let Some(parent) = rest.split_whitespace().nth(1).and_then(|p| p.parse::<u32>().ok()) else { break };
        if parent == 0 {
            break;
        }
        let Ok(name) = std::fs::read_to_string(format!("/proc/{parent}/comm")) else { break };
        names.push(name.trim().to_lowercase());
        current = parent;
    }
    names
}

/// The process id of this process's parent.
pub fn parent_pid() -> Option<u32> {
    Some(std::os::unix::process::parent_id()).filter(|p| *p != 0)
}

/// Turn a user or group name into `uid:<n>` or `gid:<n>`.
pub fn resolve_principal(name: &str) -> Option<String> {
    let cname = CString::new(name).ok()?;
    let mut buf = vec![0 as libc::c_char; 4096];
    unsafe {
        let mut user: libc::passwd = std::mem::zeroed();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        if libc::getpwnam_r(cname.as_ptr(), &mut user, buf.as_mut_ptr(), buf.len(), &mut found) == 0 && !found.is_null() {
            return Some(format!("uid:{}", user.pw_uid));
        }
        let mut group: libc::group = std::mem::zeroed();
        let mut found: *mut libc::group = std::ptr::null_mut();
        if libc::getgrnam_r(cname.as_ptr(), &mut group, buf.as_mut_ptr(), buf.len(), &mut found) == 0 && !found.is_null() {
            return Some(format!("gid:{}", group.gr_gid));
        }
    }
    None
}
