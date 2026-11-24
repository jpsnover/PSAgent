//! psagentd, phase 4: endpoints, caller identity, channel handoff, limits and audit.
//!
//! The broker listens on a local socket. A caller names an endpoint; the broker
//! reads the caller's identity from the operating system, checks the endpoint's
//! access list, and finds or starts the worker for that endpoint and caller.
//!
//! Then one of two things happens, depending on the endpoint's data path:
//!   direct  The broker creates a private channel, gives one end to the caller
//!           and the other to the worker, and steps out. (Windows only so far.)
//!   relay   The broker forwards every frame between caller and worker.
//!
//! Workers connect back to the broker for their control channel and present a
//! token they were started with. If the broker restarts, running workers
//! reconnect with the same token and are adopted, so their sessions survive.
//!
//! Not here yet (see IMPLEMENTATION.md): SSH, run-as identities, session
//! configuration files, resource limits.

use interprocess::local_socket::{prelude::*, ListenerOptions, Stream};
use psagent::endpoints::{self, DataPath, Endpoint, WorkerScope};
use psagent::{
    data_dir, os, random_token, read_frame, socket_name, to_socket_name, write_frame, Identity, PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The worker script is compiled into the broker and written to the data directory
/// at startup, so the two cannot drift apart.
const WORKER_PS1: &str = include_str!("../../worker/worker.ps1");

/// How long a newly started worker has to connect back.
const SPAWN_GRACE: Duration = Duration::from_secs(30);
/// How long a worker from before a broker restart has to reconnect.
const ADOPT_GRACE: Duration = Duration::from_secs(5);
/// How long a worker has to acknowledge a new channel.
const ATTACH_GRACE: Duration = Duration::from_secs(10);

/// One connection, shared between the thread that reads it and whoever writes
/// to it. The mutex keeps frames from interleaving.
struct Conn {
    stream: Stream,
    write_lock: Mutex<()>,
}

impl Conn {
    fn send(&self, frame: &Value) -> bool {
        let _guard = self.write_lock.lock().unwrap();
        write_frame(&mut &self.stream, frame).is_ok()
    }
}

struct WorkerRec {
    endpoint: String,
    caller: String,
    token: String,
    pid: u32,
    /// The worker's control connection; `None` until it connects (or reconnects).
    control: Option<Arc<Conn>>,
    #[cfg(windows)]
    process: Option<Arc<os::ProcessHandle>>,
    /// When to stop waiting for it to connect.
    deadline: Instant,
    /// Set when the process exited before it ever connected.
    died: bool,
}

/// A worker that is connected and ready to take channels.
struct LiveWorker {
    control: Arc<Conn>,
    #[cfg(windows)]
    process: Option<Arc<os::ProcessHandle>>,
}

struct Chan {
    worker_key: String,
    /// Relay channels only: where to send what the worker says.
    client: Option<Arc<Conn>>,
    /// Signalled when the worker acknowledges the channel.
    attached: Option<Sender<()>>,
    endpoint: String,
    caller: String,
    /// Record this channel's requests and results in full.
    transcript: bool,
}

struct Broker {
    owner: Identity,
    /// Running as LocalSystem and serving run-as endpoints, not the owner's own.
    system: bool,
    /// Started by the service manager, which must be told when we stop.
    service: bool,
    dir: PathBuf,
    log_path: PathBuf,
    worker_script: PathBuf,
    started: Instant,
    workers: Mutex<HashMap<String, WorkerRec>>,
    workers_changed: Condvar,
    chans: Mutex<HashMap<u64, Chan>>,
    next_chan: AtomicU64,
    endpoints: Mutex<(Instant, Vec<Endpoint>)>,
    direct_handoffs: AtomicU64,
    relay_channels: AtomicU64,
    relayed_frames: AtomicU64,
    refused: AtomicU64,
}

fn refusal(error: &str) -> Value {
    json!({"op": "hello", "v": PROTOCOL_VERSION, "ok": false, "error": error})
}

fn result(id: &Value, ok: bool, output: String, errors: Vec<String>) -> Value {
    json!({
        "op": "result", "id": id, "ok": ok, "output": output,
        "errors": errors, "warnings": [], "rows": 0, "shown": 0, "timed_out": false
    })
}

impl Broker {
    /// Append one JSON object as a line to a file under the data directory.
    fn append_json(&self, file: &str, value: &Value) {
        let path = self.dir.join(file);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{value}");
        }
    }

    /// The audit log: who connected to what and was it allowed, and what was run.
    fn audit(&self, mut event: Value) {
        event["t"] = json!(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        self.append_json("audit.jsonl", &event);
    }

    /// What the broker itself sees on a relayed channel. Unlike the worker's own
    /// report, the worker cannot alter or withhold this.
    fn observe(&self, chan: u64, endpoint: &str, caller: &str, transcript: bool, direction: &str, frame: &Value) {
        let op = frame.get("op").and_then(Value::as_str).unwrap_or("");
        if direction == "request" && op == "run" {
            self.audit(json!({
                "event": "request", "source": "broker", "chan": chan, "endpoint": endpoint, "caller": caller,
                "session": frame.get("session"), "id": frame.get("id"),
                "script_len": frame.get("script").and_then(Value::as_str).map(|s| s.chars().count())
            }));
        } else if direction == "result" && op == "result" {
            self.audit(json!({
                "event": "result", "source": "broker", "chan": chan, "endpoint": endpoint, "caller": caller,
                "id": frame.get("id"), "ok": frame.get("ok"), "ms": frame.get("ms"), "rows": frame.get("rows")
            }));
        }
        if transcript {
            let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            self.append_json(
                &format!("transcripts/{endpoint}.jsonl"),
                &json!({"t": t, "chan": chan, "caller": caller, "direction": direction, "frame": frame}),
            );
        }
    }

    fn log(&self, msg: &str) {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.log_path) {
            let _ = writeln!(f, "{secs} psagentd[{}] {msg}", std::process::id());
        }
    }

    // --- endpoints --------------------------------------------------------------

    /// The current endpoint definitions, re-read from disk at most once a second.
    fn endpoints(&self) -> Vec<Endpoint> {
        let mut cache = self.endpoints.lock().unwrap();
        if cache.0.elapsed() >= Duration::from_secs(1) || cache.1.is_empty() {
            let (list, problems) = endpoints::load_dir(&self.dir.join("endpoints.d"));
            if list != cache.1 {
                for p in &problems {
                    self.log(&format!("endpoint file skipped: {p}"));
                }
                let names: Vec<&str> = list.iter().map(|e| e.name.as_str()).collect();
                self.log(&format!("endpoints: {}", names.join(", ")));
            }
            // The system broker serves endpoints that run as someone else. Ones
            // that run as the caller belong to that caller's own broker.
            let list: Vec<Endpoint> =
                if self.system { list.into_iter().filter(|e| e.run_as != "caller").collect() } else { list };
            *cache = (Instant::now(), list);
        }
        cache.1.clone()
    }

    // --- workers ----------------------------------------------------------------

    /// Save what is needed to recognise our workers after a restart.
    fn persist(&self, workers: &HashMap<String, WorkerRec>) {
        let list: Vec<Value> = workers
            .iter()
            .map(|(key, w)| {
                json!({"key": key, "endpoint": w.endpoint, "caller": w.caller, "token": w.token, "pid": w.pid})
            })
            .collect();
        let path = self.dir.join("workers.json");
        let tmp = self.dir.join("workers.json.tmp");
        if fs::write(&tmp, Value::Array(list).to_string()).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }

    /// Load the workers a previous broker left running. They have a short time to reconnect.
    fn restore(&self) {
        let Ok(text) = fs::read_to_string(self.dir.join("workers.json")) else { return };
        let Ok(Value::Array(list)) = serde_json::from_str::<Value>(&text) else { return };
        let mut workers = self.workers.lock().unwrap();
        for item in list {
            let field = |name: &str| item.get(name).and_then(Value::as_str).unwrap_or("").to_string();
            let (key, token) = (field("key"), field("token"));
            if key.is_empty() || token.is_empty() {
                continue;
            }
            workers.insert(
                key,
                WorkerRec {
                    endpoint: field("endpoint"),
                    caller: field("caller"),
                    token,
                    pid: item.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
                    control: None,
                    #[cfg(windows)]
                    process: None,
                    deadline: Instant::now() + ADOPT_GRACE,
                    died: false,
                },
            );
        }
        if !workers.is_empty() {
            self.log(&format!("waiting for {} worker(s) from the previous broker to reconnect", workers.len()));
        }
    }

    fn spawn_worker(self: &Arc<Self>, endpoint: &Endpoint, token: &str) -> io::Result<u32> {
        let pwsh = find_pwsh();
        let mut args: Vec<String> =
            ["-NoLogo", "-NoProfile", "-NonInteractive", "-File"].iter().map(|s| s.to_string()).collect();
        args.push(self.worker_script.to_string_lossy().into_owned());
        for (flag, value) in [
            ("-Socket", socket_name()),
            ("-IdleTimeoutSec", endpoint.idle_timeout_s.to_string()),
            ("-MaxSessions", endpoint.max_sessions.to_string()),
            ("-WarmRunspaces", endpoint.warm_runspaces.to_string()),
        ] {
            args.push(flag.to_string());
            args.push(value);
        }
        if let Some(path) = &endpoint.session_configuration {
            args.push("-SessionConfiguration".to_string());
            args.push(path.clone());
            args.push("-ConfigurationHash".to_string());
            args.push(endpoint.configuration_hash.clone().unwrap_or_default());
        }

        // .NET settings for a small, steady worker: workstation, non-concurrent
        // collection that gives memory back. The worker removes these from its
        // environment at startup so the programs it runs do not inherit them.
        let mut envs: Vec<(String, String)> = [
            ("PSAGENT_WORKER_TOKEN", token),
            ("DOTNET_gcServer", "0"),
            ("DOTNET_gcConcurrent", "0"),
            ("DOTNET_GCConserveMemory", "5"),
            ("DOTNET_TieredPGO", "0"),
            (
                "PSAGENT_CLEAR_ENV",
                "DOTNET_gcServer,DOTNET_gcConcurrent,DOTNET_GCConserveMemory,DOTNET_TieredPGO,DOTNET_GCHeapHardLimit",
            ),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        if let Some(mb) = endpoint.memory_limit_mb {
            // The managed heap gets three quarters; the limit on the whole process
            // tree is applied below, once the process exists.
            envs.push(("DOTNET_GCHeapHardLimit".to_string(), format!("{:x}", mb * 1024 * 1024 / 4 * 3)));
        }

        let started = if endpoint.run_as == "caller" {
            // The worker runs as this broker's own user.
            let log = OpenOptions::new().create(true).append(true).open(&self.log_path)?;
            let mut cmd = Command::new(&pwsh);
            cmd.args(&args)
                .envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .stdin(Stdio::null())
                .stdout(Stdio::from(log.try_clone()?))
                .stderr(Stdio::from(log));
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            Started::Child(
                cmd.spawn().map_err(|e| io::Error::new(e.kind(), format!("could not start worker '{pwsh}': {e}")))?,
            )
        } else {
            // The worker runs as the endpoint's run-as identity. Only the system broker gets here.
            #[cfg(windows)]
            {
                Started::AsAccount(os::launch_as(&endpoint.run_as, &endpoint.name, &pwsh, &args, &envs, &self.log_path)?)
            }
            #[cfg(not(windows))]
            {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "run-as is not implemented on this platform"));
            }
        };
        let pid = started.pid();
        if let Err(e) = os::apply_limits(pid, endpoint.memory_limit_mb, endpoint.max_processes) {
            // A limit that cannot be applied must not quietly become no limit.
            started.kill();
            return Err(io::Error::other(format!("could not apply the endpoint's resource limits: {e}")));
        }
        // Reap it when it exits. If it never connected, say so to whoever is waiting.
        let (broker, token) = (self.clone(), token.to_string());
        thread::spawn(move || {
            started.wait();
            let mut workers = broker.workers.lock().unwrap();
            if let Some(rec) = workers.values_mut().find(|w| w.token == token && w.control.is_none()) {
                rec.died = true;
                broker.workers_changed.notify_all();
            }
        });
        Ok(pid)
    }
    /// Find the connected worker for `key`, starting one if there is none.
    fn ensure_worker(self: &Arc<Self>, key: &str, endpoint: &Endpoint, caller: &Identity) -> io::Result<LiveWorker> {
        let mut workers = self.workers.lock().unwrap();
        loop {
            let deadline = match workers.get(key) {
                Some(rec) => match &rec.control {
                    Some(control) => {
                        return Ok(LiveWorker {
                            control: control.clone(),
                            #[cfg(windows)]
                            process: rec.process.clone(),
                        })
                    }
                    None if rec.died => {
                        workers.remove(key);
                        self.persist(&workers);
                        return Err(io::Error::other(format!(
                            "the worker exited while starting; see {}",
                            self.log_path.display()
                        )));
                    }
                    None => Some(rec.deadline),
                },
                None => None,
            };
            match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        self.log(&format!("worker for '{key}' did not connect in time; starting another"));
                        workers.remove(key);
                        self.persist(&workers);
                        continue;
                    }
                    workers = self.workers_changed.wait_timeout(workers, deadline - now).unwrap().0;
                }
                None => {
                    let token = random_token()?;
                    let pid = self.spawn_worker(endpoint, &token)?;
                    self.log(&format!("started worker pid {pid} for '{key}'"));
                    workers.insert(
                        key.to_string(),
                        WorkerRec {
                            endpoint: endpoint.name.clone(),
                            caller: caller.name.clone(),
                            token,
                            pid,
                            control: None,
                            #[cfg(windows)]
                            process: None,
                            deadline: Instant::now() + SPAWN_GRACE,
                            died: false,
                        },
                    );
                    self.persist(&workers);
                }
            }
        }
    }

    /// A worker's control connection: check its token, then listen to it until it goes.
    fn handle_worker(self: &Arc<Self>, conn: Arc<Conn>, mut rx: BufReader<&Stream>, hello: Value) {
        let token = hello.get("token").and_then(Value::as_str).unwrap_or("");
        let pid = os::peer_pid(&conn.stream).unwrap_or(0);
        let key = {
            let mut workers = self.workers.lock().unwrap();
            let found = workers
                .iter()
                .find(|(_, w)| !token.is_empty() && w.token == token && w.control.is_none())
                .map(|(k, _)| k.clone());
            if let Some(key) = &found {
                let rec = workers.get_mut(key).unwrap();
                rec.control = Some(conn.clone());
                rec.pid = pid;
                #[cfg(windows)]
                {
                    rec.process = os::ProcessHandle::open(pid).ok().map(Arc::new);
                }
                self.persist(&workers);
                self.workers_changed.notify_all();
            }
            found
        };
        let Some(key) = key else {
            self.log(&format!("refused a worker connection from pid {pid}: unknown token"));
            conn.send(&json!({"op": "worker", "ok": false, "error": "unknown token"}));
            return;
        };
        conn.send(&json!({"op": "worker", "ok": true}));
        self.log(&format!("worker pid {pid} connected for '{key}'"));

        while let Ok(Some(frame)) = read_frame(&mut rx) {
            let chan = frame.get("chan").and_then(Value::as_u64).unwrap_or(0);
            match frame.get("op").and_then(Value::as_str).unwrap_or("") {
                "attached" => {
                    if let Some(tx) = self.chans.lock().unwrap().get_mut(&chan).and_then(|c| c.attached.take()) {
                        let _ = tx.send(());
                    }
                }
                "data" => {
                    let found = self
                        .chans
                        .lock()
                        .unwrap()
                        .get(&chan)
                        .map(|c| (c.client.clone(), c.endpoint.clone(), c.caller.clone(), c.transcript));
                    if let (Some((Some(client), endpoint, caller, transcript)), Some(inner)) = (found, frame.get("frame")) {
                        self.relayed_frames.fetch_add(1, Ordering::Relaxed);
                        self.observe(chan, &endpoint, &caller, transcript, "result", inner);
                        client.send(inner);
                    }
                }
                "audit" => {
                    // The worker's own account of what it ran, on any data path.
                    let mut event = frame.clone();
                    if let Some(map) = event.as_object_mut() {
                        map.remove("op");
                    }
                    event["event"] = json!("run");
                    event["source"] = json!("worker");
                    event["worker_pid"] = json!(pid);
                    self.audit(event);
                }
                _ => {}
            }
        }

        // The worker is gone. Forget it, and tell the callers it was relaying for.
        self.log(&format!("worker pid {pid} for '{key}' disconnected"));
        {
            let mut workers = self.workers.lock().unwrap();
            let ours = workers.get(&key).and_then(|w| w.control.as_ref()).map(|c| Arc::ptr_eq(c, &conn));
            if ours == Some(true) {
                workers.remove(&key);
                self.persist(&workers);
            }
        }
        let orphaned: Vec<Arc<Conn>> = {
            let mut chans = self.chans.lock().unwrap();
            let ids: Vec<u64> = chans.iter().filter(|(_, c)| c.worker_key == key).map(|(id, _)| *id).collect();
            ids.iter().filter_map(|id| chans.remove(id)).filter_map(|c| c.client).collect()
        };
        for client in orphaned {
            client.send(&json!({"op": "gone", "error": "WorkerExited: the worker process exited"}));
        }
    }

    // --- callers ----------------------------------------------------------------

    fn handle_caller(self: &Arc<Self>, conn: Arc<Conn>, mut rx: BufReader<&Stream>, hello: Value) {
        if hello.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
            conn.send(&refusal(&format!("unsupported protocol version; this broker speaks v{PROTOCOL_VERSION}")));
            return;
        }
        let caller = match os::peer_identity(&conn.stream) {
            Ok(who) => who,
            Err(e) => {
                self.log(&format!("refused a caller whose identity could not be read: {e}"));
                conn.send(&refusal("AccessDenied: the caller's identity could not be determined"));
                return;
            }
        };

        if hello.get("control").and_then(Value::as_bool) == Some(true) {
            let may_control =
                if self.system { is_administrator(&caller) } else { caller.id.eq_ignore_ascii_case(&self.owner.id) };
            if !may_control {
                let who = if self.system { "only administrators may control the system broker" } else { "only the broker's owner may control it" };
                self.refuse(&conn, &caller, "broker control", who);
                return;
            }
            conn.send(&json!({"op": "hello", "v": PROTOCOL_VERSION, "ok": true, "control": true}));
            self.serve_control(&conn, &mut rx);
            return;
        }

        let name = hello.get("endpoint").and_then(Value::as_str).unwrap_or(psagent::DEFAULT_ENDPOINT);
        let Some(endpoint) = self.endpoints().into_iter().find(|e| e.name == name) else {
            conn.send(&refusal(&format!("NotFound: unknown endpoint '{name}'")));
            return;
        };
        if !endpoint.allows(&caller, &self.owner, &os::resolve_principal) {
            self.refuse(&conn, &caller, name, "the endpoint's access list does not include this caller");
            return;
        }
        if endpoint.require_ssh && !self.came_through_sshd(&conn) {
            self.refuse(&conn, &caller, name, "this endpoint only accepts callers that arrive through SSH");
            return;
        }
        if endpoint.run_as != "caller" {
            let problem = if !self.system {
                Some(format!(
                    "NotSupported: endpoint '{name}' runs as '{}'. Only the system broker can start a worker as another identity: register it with Register-PSAgentEndpoint -System",
                    endpoint.run_as
                ))
            } else if !run_as_supported(&endpoint.run_as) {
                Some(format!(
                    "NotSupported: endpoint '{name}' runs as '{}', which is not a user account this machine knows. It can be virtual, LocalService, NetworkService or an existing user",
                    endpoint.run_as
                ))
            } else {
                None
            };
            if let Some(problem) = problem {
                self.audit(json!({
                    "event": "connect", "decision": "denied", "endpoint": name, "caller": caller.name,
                    "caller_id": caller.id, "reason": "run-as is not available"
                }));
                conn.send(&refusal(&problem));
                return;
            }
        }
        if endpoint.session_configuration.is_some() && endpoint.configuration_hash.as_deref().unwrap_or("").is_empty() {
            conn.send(&refusal(&format!(
                "NotSupported: endpoint '{name}' has a session configuration but no recorded hash; register it again"
            )));
            return;
        }
        if (endpoint.memory_limit_mb.is_some() || endpoint.max_processes.is_some()) && !os::LIMITS_SUPPORTED {
            conn.send(&refusal(&format!(
                "NotSupported: endpoint '{name}' sets resource limits, which this platform cannot enforce yet"
            )));
            return;
        }
        if !self.system && !caller.id.eq_ignore_ascii_case(&self.owner.id) {
            // A user's own broker runs workers as that user, so serving anyone
            // else would quietly hand them the owner's identity.
            self.refuse(&conn, &caller, name, "this broker can only run workers as its own user");
            return;
        }

        let key = match endpoint.worker {
            WorkerScope::PerCaller => format!("{}|{}|{}", endpoint.name, caller.id, endpoint.configuration_hash.as_deref().unwrap_or("")),
            WorkerScope::Shared => endpoint.name.clone(),
        };
        let worker = match self.ensure_worker(&key, &endpoint, &caller) {
            Ok(w) => w,
            Err(e) => {
                conn.send(&refusal(&format!("WorkerUnavailable: {e}")));
                return;
            }
        };

        let chan = self.next_chan.fetch_add(1, Ordering::Relaxed);
        if endpoint.data_path == DataPath::Direct && os::DIRECT_SUPPORTED {
            self.hand_off(&conn, &worker, chan, &key, &endpoint, &caller);
        } else {
            self.relay(&conn, &mut rx, &worker, chan, &key, &endpoint, &caller);
        }
    }

    /// Did this connection come from a stub that sshd started? Decided from the
    /// caller's process ancestry, never from anything the caller says. An ancestry
    /// that cannot be read counts as "no".
    ///
    /// This is only as strong as the names it looks for. A user-mode broker serves
    /// its own user, who could run a program called sshd; the check becomes a real
    /// boundary when the broker is a system service and sshd is the system's.
    fn came_through_sshd(&self, conn: &Conn) -> bool {
        let Some(pid) = os::peer_pid(&conn.stream) else { return false };
        let mut accepted: Vec<String> =
            ["sshd", "sshd.exe", "sshd-session", "sshd-session.exe"].iter().map(|s| s.to_string()).collect();
        if let Ok(extra) = std::env::var("PSAGENT_SSHD_NAMES") {
            accepted.extend(extra.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()));
        }
        os::ancestor_names(pid).iter().any(|name| accepted.contains(name))
    }

    fn refuse(&self, conn: &Conn, caller: &Identity, target: &str, why: &str) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        self.audit(json!({
            "event": "connect", "decision": "denied", "endpoint": target, "caller": caller.name, "caller_id": caller.id,
            "reason": why
        }));
        self.log(&format!("DENIED {} ({}) -> {target}: {why}", caller.name, caller.id));
        conn.send(&refusal(&format!("AccessDenied: {} may not use {target}: {why}", caller.name)));
    }

    /// Register a channel, tell the worker about it, and wait for the worker to confirm.
    #[allow(clippy::too_many_arguments)]
    fn open_on_worker(
        &self,
        worker: &LiveWorker,
        chan: u64,
        key: &str,
        client: Option<Arc<Conn>>,
        endpoint: &Endpoint,
        caller: &Identity,
        notice: Value,
    ) -> bool {
        let (tx, rx) = mpsc::channel();
        self.chans.lock().unwrap().insert(
            chan,
            Chan {
                worker_key: key.to_string(),
                client,
                attached: Some(tx),
                endpoint: endpoint.name.clone(),
                caller: caller.name.clone(),
                transcript: endpoint.transcript,
            },
        );
        let ok = worker.control.send(&notice) && rx.recv_timeout(ATTACH_GRACE).is_ok();
        if !ok {
            self.chans.lock().unwrap().remove(&chan);
        }
        ok
    }

    /// Direct data path: give the caller and the worker the two ends of a private
    /// channel. After the reply is sent this connection has nothing more to do.
    #[cfg(windows)]
    fn hand_off(&self, conn: &Conn, worker: &LiveWorker, chan: u64, key: &str, endpoint: &Endpoint, caller: &Identity) {
        let attempt = || -> io::Result<os::ChannelHandles> {
            let worker_process =
                worker.process.as_ref().ok_or_else(|| io::Error::other("the worker process could not be opened"))?;
            let pid = os::peer_pid(&conn.stream).ok_or_else(|| io::Error::other("the caller's process id is unknown"))?;
            let caller_process = os::ProcessHandle::open(pid)?;
            os::create_channel(&caller_process, worker_process)
        };
        let handles = match attempt() {
            Ok(h) => h,
            Err(e) => {
                conn.send(&refusal(&format!("HandoffFailed: {e}")));
                return;
            }
        };
        let notice = json!({
            "op": "attach", "chan": chan, "in": handles.worker_in, "out": handles.worker_out,
            "endpoint": endpoint.name, "caller": caller.name,
            "roles": endpoint.roles_for(caller, &self.owner, &os::resolve_principal)
        });
        if !self.open_on_worker(worker, chan, key, None, endpoint, caller, notice) {
            conn.send(&refusal("HandoffFailed: the worker did not accept the channel"));
            return;
        }
        self.chans.lock().unwrap().remove(&chan); // nothing left for the broker to do on it
        self.direct_handoffs.fetch_add(1, Ordering::Relaxed);
        self.audit(json!({
            "event": "connect", "decision": "allowed", "endpoint": endpoint.name, "caller": caller.name,
            "caller_id": caller.id, "data_path": "direct", "chan": chan, "run_as": endpoint.run_as
        }));
        conn.send(&json!({
            "op": "hello", "v": PROTOCOL_VERSION, "ok": true, "endpoint": endpoint.name,
            "data_path": "direct", "in": handles.client_in, "out": handles.client_out
        }));
    }

    #[cfg(not(windows))]
    fn hand_off(&self, _: &Conn, _: &LiveWorker, _: u64, _: &str, _: &Endpoint, _: &Identity) {
        unreachable!("direct handoff is not available on this platform");
    }

    /// Relayed data path: forward frames in both directions until the caller leaves.
    #[allow(clippy::too_many_arguments)]
    fn relay(
        &self,
        conn: &Arc<Conn>,
        rx: &mut BufReader<&Stream>,
        worker: &LiveWorker,
        chan: u64,
        key: &str,
        endpoint: &Endpoint,
        caller: &Identity,
    ) {
        let notice = json!({
            "op": "open", "chan": chan, "endpoint": endpoint.name, "caller": caller.name,
            "roles": endpoint.roles_for(caller, &self.owner, &os::resolve_principal)
        });
        if !self.open_on_worker(worker, chan, key, Some(conn.clone()), endpoint, caller, notice) {
            conn.send(&refusal("WorkerUnavailable: the worker did not accept the channel"));
            return;
        }
        self.relay_channels.fetch_add(1, Ordering::Relaxed);
        self.audit(json!({
            "event": "connect", "decision": "allowed", "endpoint": endpoint.name, "caller": caller.name,
            "caller_id": caller.id, "data_path": "relay", "chan": chan, "run_as": endpoint.run_as
        }));
        conn.send(&json!({
            "op": "hello", "v": PROTOCOL_VERSION, "ok": true, "endpoint": endpoint.name, "data_path": "relay"
        }));
        while let Ok(Some(frame)) = read_frame(rx) {
            self.relayed_frames.fetch_add(1, Ordering::Relaxed);
            self.observe(chan, &endpoint.name, &caller.name, endpoint.transcript, "request", &frame);
            if !worker.control.send(&json!({"op": "data", "chan": chan, "frame": frame})) {
                break;
            }
        }
        if self.chans.lock().unwrap().remove(&chan).is_some() {
            worker.control.send(&json!({"op": "close_chan", "chan": chan}));
        }
    }

    /// Tell every worker to exit and forget them. Used when the broker is stopped
    /// on purpose; a broker that merely dies leaves its workers running.
    fn stop_workers(&self) {
        let controls: Vec<Arc<Conn>> =
            self.workers.lock().unwrap().values().filter_map(|w| w.control.clone()).collect();
        for control in controls {
            control.send(&json!({"op": "exit"}));
        }
        let _ = fs::remove_file(self.dir.join("workers.json"));
        #[cfg(windows)]
        if self.system {
            // Virtual accounts exist only while this broker runs, and cannot be
            // removed while a worker still runs as one. Wait for the workers to go.
            let deadline = Instant::now() + Duration::from_secs(3);
            while !self.workers.lock().unwrap().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
            for problem in os::remove_virtual_accounts() {
                self.log(&format!("virtual account cleanup: {problem}"));
            }
        }
    }

    /// Requests the broker answers itself: status, endpoint list, shutdown.
    fn serve_control(&self, conn: &Conn, rx: &mut BufReader<&Stream>) {
        while let Ok(Some(frame)) = read_frame(rx) {
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            match frame.get("op").and_then(Value::as_str).unwrap_or("") {
                "status" => {
                    let mut lines = vec![
                        format!("broker_pid: {}", std::process::id()),
                        format!("owner: {}", self.owner.name),
                        format!("mode: {}", if self.system { "system" } else { "user" }),
                        format!("uptime_s: {}", self.started.elapsed().as_secs()),
                        format!("socket: {}", socket_name()),
                        format!("log: {}", self.log_path.display()),
                        format!("direct_handoffs: {}", self.direct_handoffs.load(Ordering::Relaxed)),
                        format!("relay_channels: {}", self.relay_channels.load(Ordering::Relaxed)),
                        format!("relayed_frames: {}", self.relayed_frames.load(Ordering::Relaxed)),
                        format!("refused: {}", self.refused.load(Ordering::Relaxed)),
                    ];
                    let workers = self.workers.lock().unwrap();
                    let mut keys: Vec<&String> = workers.keys().collect();
                    keys.sort();
                    for key in keys {
                        let w = &workers[key];
                        let state = if w.control.is_some() { "connected" } else { "starting" };
                        lines.push(format!("worker: {}\tpid {}\t{state}\t{}", w.endpoint, w.pid, w.caller));
                    }
                    conn.send(&result(&id, true, lines.join("\n"), vec![]));
                }
                "endpoints" => {
                    let mut lines = vec!["name\tallow\trun_as\tdata_path\tworker\tsession".to_string()];
                    for e in self.endpoints() {
                        let path = match e.data_path {
                            DataPath::Direct if os::DIRECT_SUPPORTED => "direct",
                            DataPath::Direct => "relay (direct is not available on this platform)",
                            DataPath::Relay => "relay",
                        };
                        let scope = if e.worker == WorkerScope::Shared { "shared" } else { "per-caller" };
                        let path = if e.require_ssh { format!("{path}, ssh only") } else { path.to_string() };
                        let session = match (&e.session_configuration, &e.language_mode) {
                            (Some(_), Some(mode)) => mode.clone(),
                            (Some(_), None) => "configured".to_string(),
                            (None, _) => "unconstrained".to_string(),
                        };
                        lines.push(format!("{}\t{}\t{}\t{path}\t{scope}\t{session}", e.name, e.allow.join(","), e.run_as));
                    }
                    conn.send(&result(&id, true, lines.join("\n"), vec![]));
                }
                "shutdown" => {
                    self.log("shutdown requested");
                    self.stop_workers();
                    conn.send(&result(&id, true, "stopped".into(), vec![]));
                    thread::sleep(Duration::from_millis(150));
                    #[cfg(windows)]
                    if self.service {
                        os::service_stopped();
                    }
                    std::process::exit(0);
                }
                other => {
                    conn.send(&result(&id, false, String::new(), vec![format!("BadRequest: unknown op '{other}'")]));
                }
            }
        }
    }

    fn handle_connection(self: Arc<Self>, stream: Stream) {
        let conn = Arc::new(Conn { stream, write_lock: Mutex::new(()) });
        let mut rx = BufReader::new(&conn.stream);
        let Ok(Some(first)) = read_frame(&mut rx) else { return };
        match first.get("op").and_then(Value::as_str) {
            Some("worker") => self.handle_worker(conn.clone(), rx, first),
            Some("hello") => self.handle_caller(conn.clone(), rx, first),
            _ => {
                conn.send(&refusal("expected a hello frame"));
            }
        }
    }
}

/// A worker process, however it was started.
enum Started {
    Child(std::process::Child),
    #[cfg(windows)]
    AsAccount(os::StartedProcess),
}

impl Started {
    fn pid(&self) -> u32 {
        match self {
            Started::Child(child) => child.id(),
            #[cfg(windows)]
            Started::AsAccount(process) => process.pid,
        }
    }

    fn kill(mut self) {
        match &mut self {
            Started::Child(child) => {
                let _ = child.kill();
            }
            #[cfg(windows)]
            Started::AsAccount(process) => process.kill(),
        }
    }

    fn wait(self) {
        match self {
            Started::Child(mut child) => {
                let _ = child.wait();
            }
            #[cfg(windows)]
            Started::AsAccount(process) => process.wait(),
        }
    }
}

/// The full path of PowerShell. A process started under another identity is
/// given a path, not a name to look up, so the search happens here.
fn find_pwsh() -> String {
    if let Ok(path) = std::env::var("PSAGENT_PWSH") {
        return path;
    }
    let name = if cfg!(windows) { "pwsh.exe" } else { "pwsh" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    "pwsh".to_string()
}

/// May this caller ask the system broker about itself and stop it?
fn is_administrator(_caller: &Identity) -> bool {
    #[cfg(windows)]
    {
        _caller.id == os::SYSTEM_SID || _caller.groups.iter().any(|g| g == os::ADMINISTRATORS_SID)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Can a worker be started as this identity on this platform yet?
fn run_as_supported(_name: &str) -> bool {
    #[cfg(windows)]
    {
        os::run_as_supported(_name)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Write the embedded worker script where workers can read it, unless it is already current.
fn install_worker_script(dir: &Path, system: bool) -> io::Result<PathBuf> {
    let home = if system {
        // Workers under other identities must be able to read the script, and
        // nothing else in the data directory. It gets a directory of its own.
        let bin = dir.join("bin");
        fs::create_dir_all(&bin)?;
        #[cfg(windows)]
        os::protect_directory(&bin, true)?;
        bin
    } else {
        if let Ok(path) = std::env::var("PSAGENT_WORKER") {
            return Ok(PathBuf::from(path));
        }
        dir.to_path_buf()
    };
    let path = home.join("worker.ps1");
    if fs::read_to_string(&path).map(|s| s != WORKER_PS1).unwrap_or(true) {
        fs::write(&path, WORKER_PS1)?;
    }
    Ok(path)
}

fn create_dirs(dir: &Path, _system: bool) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700); // the socket file lives here; only the owner may reach it
    }
    builder.create(dir.join("endpoints.d"))?;
    #[cfg(windows)]
    if _system {
        // Registrations decide who may run as whom. Only the system and
        // administrators may read or change anything here, whatever the parent allows.
        os::protect_directory(dir, false)?;
    }
    Ok(())
}

fn listen(name: &str, _owner: &Identity, _system: bool) -> io::Result<interprocess::local_socket::Listener> {
    let options = ListenerOptions::new().name(to_socket_name(name)?);
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        let security = if _system { os::pipe_security_system()? } else { os::pipe_security(&_owner.id)? };
        options.security_descriptor(security)
    };
    #[cfg(unix)]
    {
        // A socket file left by a broker that died would block us; remove it if nobody answers.
        if std::path::Path::new(name).exists() && psagent::connect().is_err() {
            let _ = fs::remove_file(name);
        }
    }
    options.create_sync()
}

/// The running broker, for the service's stop handler.
static BROKER: std::sync::OnceLock<Arc<Broker>> = std::sync::OnceLock::new();

/// Run the broker. Does not return while the broker is serving.
fn run(system: bool, service: bool) {
    let dir = data_dir();
    if let Err(e) = create_dirs(&dir, system) {
        eprintln!("psagentd: cannot prepare {}: {e}", dir.display());
        std::process::exit(1);
    }
    let worker_script = match install_worker_script(&dir, system) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("psagentd: cannot write the worker script: {e}");
            std::process::exit(1);
        }
    };
    let owner = match os::own_identity() {
        Ok(who) => who,
        Err(e) => {
            eprintln!("psagentd: cannot determine which user this is: {e}");
            std::process::exit(1);
        }
    };

    let name = socket_name();
    let listener = match listen(&name, &owner, system) {
        Ok(l) => l,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse || e.kind() == io::ErrorKind::PermissionDenied => {
            eprintln!("psagentd: already running on {name}");
            return;
        }
        Err(e) => {
            eprintln!("psagentd: cannot listen on {name}: {e}");
            std::process::exit(1);
        }
    };

    let broker = Arc::new(Broker {
        owner,
        system,
        service,
        log_path: dir.join("psagentd.log"),
        dir,
        worker_script,
        started: Instant::now(),
        workers: Mutex::new(HashMap::new()),
        workers_changed: Condvar::new(),
        chans: Mutex::new(HashMap::new()),
        // Channel numbers must stay unique across broker restarts, because workers
        // (and the channels they hold) outlive the broker. Start from the clock.
        next_chan: AtomicU64::new(
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(1) * 1_000_000,
        ),
        endpoints: Mutex::new((Instant::now(), Vec::new())),
        direct_handoffs: AtomicU64::new(0),
        relay_channels: AtomicU64::new(0),
        relayed_frames: AtomicU64::new(0),
        refused: AtomicU64::new(0),
    });
    let _ = BROKER.set(broker.clone());
    broker.log(&format!(
        "listening on {name} as {} ({}){}",
        broker.owner.name,
        broker.owner.id,
        if system { ", system mode" } else { "" }
    ));
    broker.restore();

    // Start the workers that are wanted before anyone asks, so a first call pays
    // for a runspace and not for a process. The system broker starts nothing
    // until a caller it has admitted asks.
    for endpoint in broker.endpoints() {
        let wanted = !system && endpoint.prewarm.unwrap_or(false) && endpoint.run_as == "caller" && !endpoint.require_ssh;
        if !wanted || std::env::var("PSAGENT_NO_PREWARM").is_ok() {
            continue;
        }
        let broker = broker.clone();
        thread::spawn(move || {
            let owner = broker.owner.clone();
            let key = match endpoint.worker {
                WorkerScope::PerCaller => format!("{}|{}|{}", endpoint.name, owner.id, endpoint.configuration_hash.as_deref().unwrap_or("")),
                WorkerScope::Shared => endpoint.name.clone(),
            };
            if let Err(e) = broker.ensure_worker(&key, &endpoint, &owner) {
                broker.log(&format!("prewarm of '{}' failed: {e}", endpoint.name));
            }
        });
    }

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let broker = broker.clone();
                thread::spawn(move || broker.handle_connection(stream));
            }
            Err(e) => broker.log(&format!("accept failed: {e}")),
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let value = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();

    // --service: started by the Windows service manager. --system: the same broker
    // in the foreground, for diagnosis. Both run as LocalSystem and serve run-as endpoints.
    let service = has("--service");
    let system = service || has("--system");
    if system && !os::SYSTEM_SUPPORTED {
        eprintln!("psagentd: the system broker is not implemented on this platform");
        std::process::exit(1);
    }
    match value("--home") {
        Some(home) => std::env::set_var("PSAGENT_HOME", home),
        None if system => std::env::set_var("PSAGENT_HOME", psagent::system_data_dir()),
        None => {}
    }
    match value("--socket") {
        Some(socket) => std::env::set_var("PSAGENT_SOCKET", socket),
        None if system => std::env::set_var("PSAGENT_SOCKET", psagent::system_socket_name()),
        None => {}
    }

    for (flag, variable) in [("--virtual-domain", "PSAGENT_VIRTUAL_DOMAIN"), ("--virtual-rid", "PSAGENT_VIRTUAL_RID")] {
        if let Some(setting) = value(flag) {
            std::env::set_var(variable, setting);
        }
    }

    #[cfg(windows)]
    if system {
        if !os::is_system() {
            eprintln!("psagentd: the system broker must run as LocalSystem; install it as a service");
            std::process::exit(1);
        }
        if service {
            let name = value("--service-name").unwrap_or_else(|| "psagentd".to_string());
            let stopping = || {
                if let Some(broker) = BROKER.get() {
                    broker.stop_workers();
                }
            };
            if let Err(e) = os::run_service(&name, || run(true, true), stopping) {
                eprintln!("psagentd: could not run as the service '{name}': {e}");
                std::process::exit(1);
            }
            return;
        }
    }
    run(system, false);
}