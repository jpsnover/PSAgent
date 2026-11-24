//! Getting a channel to a worker: on this machine through the broker, on another
//! machine through SSH and the stub there. Everything here returns errors as
//! text; nothing exits the process, because the mux calls it too.

#[cfg(feature = "ssh")]
use crate::ssh;
use interprocess::local_socket::Stream;
use psagent::{connect, read_frame, write_frame, PROTOCOL_VERSION};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A two-way path to whoever will answer our requests.
pub struct Channel {
    pub rx: Box<dyn BufRead + Send>,
    pub tx: Box<dyn Write + Send>,
}

/// Where a request is going.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    /// `None` for this machine, `[user@]host[:port]` for another, `stub:` for a
    /// local stub (the SSH shape without SSH, used by tests), `system:` for this
    /// machine's system broker without asking the caller's own broker first.
    pub host: Option<String>,
    pub endpoint: String,
}

impl Route {
    pub fn key(&self) -> String {
        format!("{}|{}", self.host.as_deref().unwrap_or(""), self.endpoint)
    }
}

/// Stop this process's standard handles from being inherited, so a process started
/// from here does not keep our caller's output pipe open after we exit.
#[cfg(windows)]
fn isolate_std_handles() {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(n: u32) -> *mut c_void;
        fn SetHandleInformation(h: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    for n in [-10i32, -11, -12] {
        unsafe {
            let h = GetStdHandle(n as u32);
            if !h.is_null() && h as isize != -1 {
                SetHandleInformation(h, 1, 0); // clear HANDLE_FLAG_INHERIT
            }
        }
    }
}

/// Start a long-lived helper (the broker or the mux) that outlives this process.
pub fn spawn_detached(program: &Path, args: &[&str]) -> io::Result<()> {
    if !program.exists() {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("{} not found", program.display())));
    }
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        isolate_std_handles();
        cmd.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn().map(|_| ())
}

/// The path of a program that sits next to this executable.
pub fn sibling(name: &str) -> io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(exe.with_file_name(if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }))
}

/// Connect to the broker, starting it first when `autostart` allows.
fn connect_broker(autostart: bool) -> Result<Stream, String> {
    if let Ok(conn) = connect() {
        return Ok(conn);
    }
    if !autostart {
        return Err("psagentd is not running".into());
    }
    sibling("psagentd")
        .and_then(|path| spawn_detached(&path, &[]))
        .map_err(|e| format!("could not start psagentd: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(conn) = connect() {
            return Ok(conn);
        }
        if Instant::now() > deadline {
            return Err("psagentd did not start listening within 10 seconds".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Lets one socket be read by one owner and written by another.
struct Shared(Arc<Stream>);
impl Read for Shared {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}
impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

/// Send the hello and read the answer. A refusal becomes `Err` with its reason.
fn handshake(
    mut rx: Box<dyn BufRead + Send>,
    mut tx: Box<dyn Write + Send>,
    hello: &Value,
    peer: &str,
) -> Result<(Channel, Value), String> {
    write_frame(&mut tx, hello).map_err(|_| format!("{peer} closed the connection before the handshake"))?;
    let reply = match read_frame(&mut rx) {
        Ok(Some(reply)) => reply,
        _ => return Err(format!("{peer} closed the connection during the handshake")),
    };
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(reply.get("error").and_then(Value::as_str).unwrap_or("the connection was refused").to_string());
    }
    Ok((Channel { rx, tx }, reply))
}

/// This machine. Ask the caller's own broker first. If it has no such endpoint,
/// ask the system broker, which serves the endpoints that run as someone else.
fn open_local(hello: &Value, autostart: bool) -> Result<(Channel, Value), String> {
    let own = connect_broker(autostart).and_then(|conn| open_on(conn, hello, "psagentd"));
    match own {
        Err(not_here) if not_here.starts_with("NotFound:") => match psagent::connect_system() {
            Ok(conn) => match open_on(conn, hello, "the system broker") {
                Err(e) if e.starts_with("NotFound:") => Err(not_here),
                other => other,
            },
            Err(_) => Err(not_here),
        },
        other => other,
    }
}

/// The system broker only, without asking the caller's own broker first.
fn open_system(hello: &Value) -> Result<(Channel, Value), String> {
    let conn = psagent::connect_system().map_err(|e| format!("the system broker is not available: {e}"))?;
    open_on(conn, hello, "the system broker")
}

/// Say hello on a broker connection and turn the answer into a channel.
fn open_on(conn: Stream, hello: &Value, peer: &str) -> Result<(Channel, Value), String> {
    let conn = Arc::new(conn);
    let (channel, reply) =
        handshake(Box::new(BufReader::new(Shared(conn.clone()))), Box::new(Shared(conn.clone())), hello, peer)?;
    if reply.get("data_path").and_then(Value::as_str) == Some("direct") {
        #[cfg(windows)]
        {
            let handle = |key: &str| {
                reply.get(key).and_then(Value::as_u64).ok_or_else(|| "psagentd sent no channel handles".to_string())
            };
            let direct = Channel {
                rx: Box::new(BufReader::new(psagent::os::file_from_handle(handle("in")?))),
                tx: Box::new(psagent::os::file_from_handle(handle("out")?)),
            };
            // The broker connection closes here; from now on it is caller and worker only.
            return Ok((direct, reply));
        }
        #[cfg(not(windows))]
        return Err("psagentd offered a direct channel, which this platform cannot accept".into());
    }
    Ok((channel, reply))
}

/// A child `psa --stub` on this machine: the SSH shape without SSH.
fn open_stub(hello: &Value) -> Result<(Channel, Value), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find psa: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("--stub").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not start the stub: {e}"))?;
    let tx = child.stdin.take().expect("stub stdin is piped");
    let rx = BufReader::new(child.stdout.take().expect("stub stdout is piped"));
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    handshake(Box::new(rx), Box::new(tx), hello, "the stub")
}

/// `[user@]host[:port]`
#[derive(Clone, Debug)]
pub struct Target {
    pub user: Option<String>,
    pub host: String,
    pub port: u16,
}

pub fn parse_target(text: &str) -> Result<Target, String> {
    let (user, rest) = match text.split_once('@') {
        Some((u, r)) if !u.is_empty() => (Some(u.to_string()), r),
        _ => (None, text),
    };
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| format!("'{p}' is not a port number"))?),
        None => (rest, 22),
    };
    if host.is_empty() {
        return Err(format!("'{text}' has no host name"));
    }
    Ok(Target { user, host: host.to_string(), port })
}

/// The system `ssh` client as a transport: it honours ssh_config, agents and
/// everything else a site has set up, at the cost of one more resident process.
fn system_ssh(target: &Target) -> Result<(Box<dyn Read + Send>, Box<dyn Write + Send>, Arc<Mutex<String>>), String> {
    let program = std::env::var("PSAGENT_SSH_EXE").unwrap_or_else(|_| "ssh".into());
    let mut cmd = Command::new(&program);
    cmd.args(["-T", "-o", "BatchMode=yes"]);
    if let Ok(config) = std::env::var("PSAGENT_SSH_CONFIG") {
        cmd.args(["-F", &config]);
    }
    if target.port != 22 {
        cmd.args(["-p", &target.port.to_string()]);
    }
    if let Some(user) = &target.user {
        cmd.args(["-l", user]);
    }
    cmd.args([target.host.as_str(), "-s", "psagent"]);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not start '{program}': {e}"))?;
    let tx = child.stdin.take().expect("ssh stdin is piped");
    let rx = child.stdout.take().expect("ssh stdout is piped");
    let mut err = child.stderr.take().expect("ssh stderr is piped");
    let said = Arc::new(Mutex::new(String::new()));
    let sink = said.clone();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = err.read_to_string(&mut text);
        *sink.lock().unwrap() = text;
        let _ = child.wait();
    });
    Ok((Box::new(rx), Box::new(tx), said))
}

/// Another machine: SSH to it, ask for the psagent subsystem, then the same hello.
fn open_remote(host: &str, hello: &Value) -> Result<(Channel, Value), String> {
    let target = parse_target(host)?;
    let mode = std::env::var("PSAGENT_SSH").unwrap_or_else(|_| "auto".into());

    #[cfg(feature = "ssh")]
    let embedded = |target: &Target| -> Result<(Channel, Value), String> {
        let (rx, tx) = ssh::connect(target)?;
        handshake(Box::new(BufReader::new(rx)), tx, hello, &target.host)
    };
    #[cfg(not(feature = "ssh"))]
    let embedded = |_: &Target| -> Result<(Channel, Value), String> {
        Err("this psa was built without the embedded SSH client".into())
    };
    let system = |target: &Target| -> Result<(Channel, Value), String> {
        let (rx, tx, said) = system_ssh(target)?;
        handshake(Box::new(BufReader::new(rx)), tx, hello, &target.host).map_err(|e| {
            std::thread::sleep(Duration::from_millis(50));
            let detail = said.lock().unwrap().trim().replace(['\r', '\n'], " ");
            if detail.is_empty() { e } else { format!("{e}: {detail}") }
        })
    };

    match mode.as_str() {
        "embedded" => embedded(&target),
        "system" => system(&target),
        _ => match embedded(&target) {
            Ok(opened) => Ok(opened),
            // A refusal by the broker is an answer, not a transport problem: do not retry it.
            Err(e) if is_refusal(&e) => Err(e),
            Err(first) => system(&target).map_err(|second| format!("{first}; the system ssh client also failed: {second}")),
        },
    }
}

/// Broker refusals start with a category word such as `AccessDenied:`.
fn is_refusal(error: &str) -> bool {
    ["AccessDenied:", "NotFound:", "NotSupported:", "WorkerUnavailable:", "HandoffFailed:"]
        .iter()
        .any(|prefix| error.starts_with(prefix))
}

/// Open a channel for `route`. With `control` the channel talks to the broker
/// itself (status, endpoint list, shutdown) instead of a worker.
pub fn open(route: &Route, control: bool, autostart: bool) -> Result<(Channel, Value), String> {
    let hello = if control {
        json!({"op": "hello", "v": PROTOCOL_VERSION, "control": true})
    } else {
        json!({"op": "hello", "v": PROTOCOL_VERSION, "endpoint": route.endpoint})
    };
    match route.host.as_deref() {
        None => open_local(&hello, autostart),
        Some("stub:") => open_stub(&hello),
        Some("system:") => open_system(&hello),
        Some(host) => open_remote(host, &hello),
    }
}

/// Serve a hello that arrived on standard input: the stub's half of `open`.
pub fn open_for_stub(hello: &Value) -> Result<(Channel, Value), String> {
    open_local(hello, true)
}
