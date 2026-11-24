//! Shared pieces of the psa invoker and the psagentd broker: where the broker
//! listens, where it keeps its files, how frames are read and written, endpoint
//! definitions, and the operating-system specifics (caller identity, handoff).

use interprocess::local_socket::{prelude::*, Name, Stream};
use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

pub mod endpoints;

#[cfg(windows)]
#[path = "os_windows.rs"]
pub mod os;

#[cfg(unix)]
#[path = "os_unix.rs"]
pub mod os;

pub const PROTOCOL_VERSION: u64 = 2;

/// The endpoint that always exists: run as the caller, full language.
pub const DEFAULT_ENDPOINT: &str = "self";

/// Who is on the other end of a connection, as the operating system reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    /// A SID on Windows, `uid:<n>` on Unix.
    pub id: String,
    /// A display name such as `DOMAIN\user` or `alice`.
    pub name: String,
    /// Group ids in the same form as `id` (`gid:<n>` on Unix).
    pub groups: Vec<String>,
}

/// The current user's name, reduced to characters that are safe in a socket name.
pub fn user_name() -> String {
    let raw = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_string());
    raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// Per-user directory for endpoint definitions, the worker script, state and the log.
pub fn data_dir() -> PathBuf {
    if let Ok(p) = std::env::var("PSAGENT_HOME") {
        return PathBuf::from(p);
    }
    if cfg!(windows) {
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(p).join("psagent");
        }
    }
    if let Ok(p) = std::env::var("XDG_STATE_HOME") {
        return PathBuf::from(p).join("psagent");
    }
    if let Ok(p) = std::env::var("HOME") {
        return PathBuf::from(p).join(".local").join("state").join("psagent");
    }
    std::env::temp_dir().join(format!("psagent-{}", user_name()))
}

/// Where the broker listens. A pipe name on Windows; a socket file inside the
/// (owner-only) data directory on Unix. `PSAGENT_SOCKET` overrides it, which is
/// how tests run a private broker.
pub fn socket_name() -> String {
    if let Ok(name) = std::env::var("PSAGENT_SOCKET") {
        return name;
    }
    if cfg!(windows) {
        format!("psagentd-{}.sock", user_name())
    } else {
        data_dir().join("psagentd.sock").to_string_lossy().into_owned()
    }
}

/// Where the system broker listens: the one that runs as a service and starts
/// workers under other identities. `PSAGENT_SYSTEM_SOCKET` overrides it for tests.
pub fn system_socket_name() -> String {
    if let Ok(name) = std::env::var("PSAGENT_SYSTEM_SOCKET") {
        return name;
    }
    if cfg!(windows) {
        "psagentd-system.sock".to_string()
    } else {
        "/run/psagent/psagentd.sock".to_string()
    }
}

/// The system broker's data directory: registrations, state, audit and logs,
/// readable by the system and administrators only.
pub fn system_data_dir() -> PathBuf {
    if let Ok(p) = std::env::var("PSAGENT_SYSTEM_HOME") {
        return PathBuf::from(p);
    }
    if cfg!(windows) {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string());
        PathBuf::from(base).join("psagent")
    } else {
        PathBuf::from("/var/lib/psagent")
    }
}

/// Connect to the system broker, if there is one. The connection lets the broker
/// identify the caller but not act as the caller, and is refused unless the
/// other end really is the system's.
pub fn connect_system() -> io::Result<Stream> {
    os::connect_system(&system_socket_name())
}

/// Turn `socket_name()` into the form the socket library wants on this platform.
pub fn to_socket_name(name: &str) -> io::Result<Name<'_>> {
    #[cfg(windows)]
    {
        use interprocess::local_socket::GenericNamespaced;
        name.to_ns_name::<GenericNamespaced>()
    }
    #[cfg(unix)]
    {
        use interprocess::local_socket::GenericFilePath;
        name.to_fs_name::<GenericFilePath>()
    }
}

/// Connect to the broker's local socket.
pub fn connect() -> io::Result<Stream> {
    let name = socket_name();
    Stream::connect(to_socket_name(&name)?)
}

/// Write one frame: compact JSON followed by a newline, then flush.
pub fn write_frame<W: Write>(w: &mut W, v: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(v)?;
    bytes.push(b'\n');
    w.write_all(&bytes)?;
    w.flush()
}

/// Read one frame. Blank lines are skipped. `Ok(None)` means the peer closed.
pub fn read_frame<R: BufRead>(r: &mut R) -> io::Result<Option<Value>> {
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        return Ok(Some(serde_json::from_str(text)?));
    }
}

/// A random 128-bit token in hex, from the operating system's generator.
pub fn random_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(format!("no random source: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
