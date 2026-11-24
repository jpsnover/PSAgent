//! The mux: one resident `psa` per user that holds channels open.
//!
//! A one-shot `psa` call connects here, hands over its request and exits. The
//! mux keeps one channel per host and endpoint (the broker's socket locally, SSH
//! remotely), sends every request down it under an id of its own, and routes
//! each result back to the call that asked. No call pays for a broker handshake
//! or an SSH handshake after the first.

use crate::transport::{self, Channel, Route};
use interprocess::local_socket::{prelude::*, ListenerOptions, Stream};
use psagent::{data_dir, os, read_frame, to_socket_name, user_name, write_frame};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufReader, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Where the mux listens. `PSAGENT_MUX_SOCKET` overrides it for tests.
pub fn socket_name() -> String {
    if let Ok(name) = std::env::var("PSAGENT_MUX_SOCKET") {
        return name;
    }
    if cfg!(windows) {
        format!("psa-mux-{}.sock", user_name())
    } else {
        data_dir().join("psa-mux.sock").to_string_lossy().into_owned()
    }
}

fn dial() -> std::io::Result<Stream> {
    let name = socket_name();
    Stream::connect(to_socket_name(&name)?)
}

/// Connect to the mux, starting it first when `autostart` allows.
pub fn connect(autostart: bool) -> Result<Stream, String> {
    if let Ok(conn) = dial() {
        return Ok(conn);
    }
    if !autostart {
        return Err("the psa mux is not running".into());
    }
    std::env::current_exe()
        .and_then(|exe| transport::spawn_detached(&exe, &["--mux"]))
        .map_err(|e| format!("could not start the psa mux: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(conn) = dial() {
            return Ok(conn);
        }
        if Instant::now() > deadline {
            return Err("the psa mux did not start listening within 10 seconds".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// One connected one-shot call.
struct Client {
    id: u64,
    stream: Stream,
    write_lock: Mutex<()>,
}

impl Client {
    fn send(&self, frame: &Value) {
        let _guard = self.write_lock.lock().unwrap();
        let _ = write_frame(&mut &self.stream, frame);
    }
}

struct Pending {
    client: Arc<Client>,
    orig_id: Value,
}

/// One held channel to a worker.
struct Upstream {
    tx: Mutex<Box<dyn Write + Send>>,
    pending: Mutex<HashMap<String, Pending>>,
    dead: AtomicBool,
    opened: Instant,
    calls: AtomicU64,
    data_path: String,
}

/// The place for one route's channel. Its lock is held while connecting, so two
/// calls for the same route share one connection attempt.
struct Slot {
    upstream: Mutex<Option<Arc<Upstream>>>,
}

struct Mux {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    seq: AtomicU64,
    last_activity: Mutex<Instant>,
    started: Instant,
    connects: AtomicU64,
    calls: AtomicU64,
}

fn failure(id: &Value, message: &str, transport: bool) -> Value {
    json!({
        "op": "result", "id": id, "ok": false, "output": "", "errors": [message], "warnings": [],
        "rows": 0, "shown": 0, "timed_out": false, "transport": transport
    })
}

fn log(message: &str) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(data_dir().join("psa-mux.log")) {
        let _ = writeln!(f, "{secs} psa-mux[{}] {message}", std::process::id());
    }
}

impl Mux {
    fn slot(&self, key: &str) -> Arc<Slot> {
        self.slots
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Slot { upstream: Mutex::new(None) }))
            .clone()
    }

    /// The live channel for a route, opening it if there is none.
    fn upstream(self: &Arc<Self>, route: &Route) -> Result<Arc<Upstream>, String> {
        let key = route.key();
        let slot = self.slot(&key);
        let mut held = slot.upstream.lock().unwrap();
        if let Some(up) = held.as_ref() {
            if !up.dead.load(Ordering::Relaxed) {
                return Ok(up.clone());
            }
        }
        let began = Instant::now();
        let (Channel { rx, tx }, reply) = transport::open(route, false, true)?;
        let data_path = reply.get("data_path").and_then(Value::as_str).unwrap_or("?").to_string();
        self.connects.fetch_add(1, Ordering::Relaxed);
        log(&format!("opened '{key}' ({data_path}) in {} ms", began.elapsed().as_millis()));
        let up = Arc::new(Upstream {
            tx: Mutex::new(tx),
            pending: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
            opened: Instant::now(),
            calls: AtomicU64::new(0),
            data_path,
        });
        *held = Some(up.clone());
        let (reader, slot_for_reader) = (up.clone(), slot.clone());
        thread::spawn(move || pump_results(reader, slot_for_reader, rx, key));
        Ok(up)
    }

    /// Send a request down its route's channel. If the held channel turns out to
    /// be dead (its worker went away while idle), open a new one and try once more.
    fn forward(self: &Arc<Self>, client: &Arc<Client>, route: &Route, mut frame: Value) {
        let orig_id = frame.get("id").cloned().unwrap_or(Value::Null);
        for _ in 0..2 {
            let up = match self.upstream(route) {
                Ok(up) => up,
                Err(e) => {
                    client.send(&failure(&orig_id, &e, true));
                    return;
                }
            };
            let gid = format!("m{}", self.seq.fetch_add(1, Ordering::Relaxed));
            up.pending.lock().unwrap().insert(gid.clone(), Pending { client: client.clone(), orig_id: orig_id.clone() });
            frame["id"] = Value::String(gid.clone());
            let sent = write_frame(&mut *up.tx.lock().unwrap(), &frame).is_ok();
            if sent && !up.dead.load(Ordering::Relaxed) {
                up.calls.fetch_add(1, Ordering::Relaxed);
                self.calls.fetch_add(1, Ordering::Relaxed);
                return;
            }
            up.dead.store(true, Ordering::Relaxed);
            if up.pending.lock().unwrap().remove(&gid).is_none() {
                return; // the reader already answered it with a failure
            }
        }
        client.send(&failure(&orig_id, "WorkerExited: the channel closed before the request could be sent", false));
    }

    /// A request for the broker itself. Uses a channel of its own, closed afterwards.
    fn control(&self, client: &Client, route: &Route, autostart: bool, frame: Value) {
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let (Channel { mut rx, mut tx }, _) = match transport::open(route, true, autostart) {
            Ok(opened) => opened,
            Err(e) => {
                client.send(&failure(&id, &e, true));
                return;
            }
        };
        if write_frame(&mut tx, &frame).is_err() {
            client.send(&failure(&id, "the connection closed before the request was sent", true));
            return;
        }
        loop {
            match read_frame(&mut rx) {
                Ok(Some(reply)) if reply.get("op").and_then(Value::as_str) == Some("result") => {
                    client.send(&reply);
                    return;
                }
                Ok(Some(_)) => continue,
                _ => {
                    // A broker that was asked to stop closes without a further word.
                    let stopping = frame.get("op").and_then(Value::as_str) == Some("shutdown");
                    client.send(&if stopping {
                        json!({"op": "result", "id": id, "ok": true, "output": "stopped", "errors": [], "warnings": []})
                    } else {
                        failure(&id, "the connection closed before a reply arrived", true)
                    });
                    return;
                }
            }
        }
    }

    fn status(&self) -> String {
        let mut lines = vec![
            format!("mux_pid: {}", std::process::id()),
            format!("uptime_s: {}", self.started.elapsed().as_secs()),
            format!("socket: {}", socket_name()),
            format!("channels_opened: {}", self.connects.load(Ordering::Relaxed)),
            format!("calls: {}", self.calls.load(Ordering::Relaxed)),
        ];
        let slots = self.slots.lock().unwrap();
        let mut keys: Vec<&String> = slots.keys().collect();
        keys.sort();
        for key in keys {
            if let Ok(held) = slots[key].upstream.try_lock() {
                if let Some(up) = held.as_ref().filter(|u| !u.dead.load(Ordering::Relaxed)) {
                    let (host, endpoint) = key.split_once('|').unwrap_or(("", key));
                    lines.push(format!(
                        "channel: {}\t{endpoint}\t{}\t{} calls\topen {} s",
                        if host.is_empty() { "(local)" } else { host },
                        up.data_path,
                        up.calls.load(Ordering::Relaxed),
                        up.opened.elapsed().as_secs()
                    ));
                }
            }
        }
        lines.join("\n")
    }

    fn handle_client(self: Arc<Self>, client: Arc<Client>, owner: psagent::Identity) {
        let mut rx = BufReader::new(&client.stream);
        let mut checked = false;
        while let Ok(Some(mut frame)) = read_frame(&mut rx) {
            // Only this user may use this mux: it holds this user's connections. The
            // check waits for the first frame because a pipe client cannot be
            // identified until it has sent something.
            if !checked {
                match os::peer_identity(&client.stream) {
                    Ok(who) if who.id.eq_ignore_ascii_case(&owner.id) => checked = true,
                    Ok(who) => {
                        log(&format!("DENIED {} ({}): not this mux's owner", who.name, who.id));
                        return;
                    }
                    Err(e) => {
                        log(&format!("refused a caller whose identity could not be read: {e}"));
                        return;
                    }
                }
            }
            *self.last_activity.lock().unwrap() = Instant::now();
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            match frame.get("op").and_then(Value::as_str).unwrap_or("") {
                "mux-status" => {
                    client.send(&json!({"op": "result", "id": id, "ok": true, "output": self.status(), "errors": [], "warnings": []}));
                    continue;
                }
                "mux-stop" => {
                    client.send(&json!({"op": "result", "id": id, "ok": true, "output": "stopped", "errors": [], "warnings": []}));
                    log("stop requested");
                    thread::sleep(Duration::from_millis(50));
                    std::process::exit(0);
                }
                _ => {}
            }
            let spec = frame.as_object_mut().and_then(|o| o.remove("route")).unwrap_or(Value::Null);
            let route = Route {
                host: spec.get("host").and_then(Value::as_str).map(str::to_owned),
                endpoint: spec.get("endpoint").and_then(Value::as_str).unwrap_or(psagent::DEFAULT_ENDPOINT).to_owned(),
            };
            if spec.get("control").and_then(Value::as_bool) == Some(true) {
                let autostart = spec.get("autostart").and_then(Value::as_bool) == Some(true);
                self.control(&client, &route, autostart, frame);
            } else {
                self.forward(&client, &route, frame);
            }
        }

        // The call went away (finished, or interrupted): cancel what it left running.
        let slots: Vec<Arc<Slot>> = self.slots.lock().unwrap().values().cloned().collect();
        for slot in slots {
            let Some(up) = slot.upstream.lock().unwrap().clone() else { continue };
            let abandoned: Vec<String> = {
                let mut pending = up.pending.lock().unwrap();
                let ids: Vec<String> =
                    pending.iter().filter(|(_, p)| p.client.id == client.id).map(|(id, _)| id.clone()).collect();
                for id in &ids {
                    pending.remove(id);
                }
                ids
            };
            for gid in abandoned {
                let _ = write_frame(&mut *up.tx.lock().unwrap(), &json!({"op": "cancel", "id": gid}));
            }
        }
    }
}

/// Read results from a held channel and hand each to the call that asked.
fn pump_results(up: Arc<Upstream>, slot: Arc<Slot>, mut rx: Box<dyn std::io::BufRead + Send>, key: String) {
    let mut reason = "WorkerExited: the channel closed before a reply arrived".to_string();
    while let Ok(Some(mut frame)) = read_frame(&mut rx) {
        match frame.get("op").and_then(Value::as_str) {
            Some("result") => {
                let Some(id) = frame.get("id").and_then(Value::as_str).map(str::to_owned) else { continue };
                if let Some(waiting) = up.pending.lock().unwrap().remove(&id) {
                    frame["id"] = waiting.orig_id;
                    waiting.client.send(&frame);
                }
            }
            Some("gone") => {
                if let Some(error) = frame.get("error").and_then(Value::as_str) {
                    reason = error.to_string();
                }
                break;
            }
            _ => {}
        }
    }
    up.dead.store(true, Ordering::Relaxed);
    log(&format!("channel '{key}' closed"));
    let orphans: Vec<Pending> = up.pending.lock().unwrap().drain().map(|(_, p)| p).collect();
    for waiting in orphans {
        waiting.client.send(&failure(&waiting.orig_id, &reason, false));
    }
    // Free the slot unless a newer channel has already taken it.
    if let Ok(mut held) = slot.upstream.try_lock() {
        if held.as_ref().map(|current| Arc::ptr_eq(current, &up)) == Some(true) {
            *held = None;
        }
    }
}

/// Run as the resident mux until stopped or idle for too long.
pub fn run() -> ! {
    let _ = std::fs::create_dir_all(data_dir());
    let owner = match os::own_identity() {
        Ok(who) => who,
        Err(e) => {
            eprintln!("psa: cannot determine which user this is: {e}");
            std::process::exit(1);
        }
    };
    let name = socket_name();
    let options = match to_socket_name(&name) {
        Ok(n) => ListenerOptions::new().name(n),
        Err(e) => {
            eprintln!("psa: bad mux socket name {name}: {e}");
            std::process::exit(1);
        }
    };
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        match os::pipe_security(&owner.id) {
            Ok(sd) => options.security_descriptor(sd),
            Err(e) => {
                eprintln!("psa: cannot build the mux pipe's access control: {e}");
                std::process::exit(1);
            }
        }
    };
    #[cfg(unix)]
    {
        if std::path::Path::new(&name).exists() && dial().is_err() {
            let _ = std::fs::remove_file(&name);
        }
    }
    let listener = match options.create_sync() {
        Ok(l) => l,
        Err(_) => std::process::exit(0), // another mux for this user already has the socket
    };

    let idle_limit = std::env::var("PSAGENT_MUX_IDLE_S").ok().and_then(|v| v.parse().ok()).unwrap_or(1800u64);
    let mux = Arc::new(Mux {
        slots: Mutex::new(HashMap::new()),
        seq: AtomicU64::new(1),
        last_activity: Mutex::new(Instant::now()),
        started: Instant::now(),
        connects: AtomicU64::new(0),
        calls: AtomicU64::new(0),
    });
    log(&format!("listening on {name}"));

    // Leave when nobody has called for a while and nothing is in flight.
    let watched = mux.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(5));
        let quiet_for = watched.last_activity.lock().unwrap().elapsed().as_secs();
        let in_flight = watched.slots.lock().unwrap().values().any(|slot| {
            slot.upstream.try_lock().map(|u| u.as_ref().is_some_and(|u| !u.pending.lock().unwrap().is_empty())).unwrap_or(true)
        });
        if quiet_for >= idle_limit && !in_flight {
            log(&format!("idle for {quiet_for} s, exiting"));
            std::process::exit(0);
        }
    });

    let mut next_id = 1u64;
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let client = Arc::new(Client { id: next_id, stream, write_lock: Mutex::new(()) });
        next_id += 1;
        let (mux, owner) = (mux.clone(), owner.clone());
        thread::spawn(move || mux.handle_client(client, owner));
    }
    std::process::exit(0);
}
