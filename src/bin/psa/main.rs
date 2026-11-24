//! psa, phase 3.
//!
//! A one-shot call hands its request to the resident mux (`psa --mux`, started on
//! first use) and prints the answer. The mux holds a channel per host and
//! endpoint, so a call pays for neither a broker handshake nor an SSH handshake.
//!
//!   psa 'Get-Date'                      this machine, through the mux
//!   psa -H server01 'Get-Date'          another machine, over SSH, through the mux
//!   psa --no-mux 'Get-Date'             open a channel just for this call
//!
//! `psa --stub` is what sshd starts for the `psagent` subsystem: it reads one
//! hello on standard input, gets a channel from the local broker, and copies
//! bytes both ways.
//!
//! Exit codes: 0 success, 1 the script reported errors, 124 the script timed out,
//! 2 psa could not do its job (including a refused endpoint).

mod mux;
#[cfg(feature = "ssh")]
mod ssh;
mod transport;

use psagent::{read_frame, write_frame, DEFAULT_ENDPOINT};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use transport::{Channel, Route};

const USAGE: &str = "\
psa - run PowerShell in a warm worker

usage:
  psa [options] <script...>     run a script (use - to read it from standard input)
  psa --sessions                list open sessions on the endpoint
  psa --close <session>         close a session
  psa --endpoints               list the endpoints the broker offers
  psa --status                  show broker and worker state
  psa --stop                    stop the mux, the broker and its workers
  psa --mux-status              show the mux and the channels it holds
  psa --mux-stop                stop the mux only

options:
  -H, --host <[user@]host[:port]>   run on another machine over SSH
  -s, --session <name>    session to run in; state persists per session
                          (default: ppid-<id of the process that started psa>)
  -e, --endpoint <name>   endpoint to connect to (default: self)
  -t, --timeout <sec>     stop the script after this many seconds (default: 120)
  -n, --max-rows <n>      rows of output to return, 0 for all (default: 50)
  -o, --objects           return the output as one line of JSON: objects as a schema
                          of the columns default formatting shows plus one array per
                          object; text and formatted output as lines
  -c, --csv               return objects as CSV: a header line, then a line per object,
                          with the columns default formatting shows; what was cut
                          is reported on standard error, so standard output is
                          only CSV
      --json              print the raw result frame
      --no-mux            open a channel for this call instead of using the mux
      --via-stub          go through a local `psa --stub`, as an SSH connection would
      --system            talk to this machine's system broker (endpoints that run as another identity)
  -h, -?, --help          show this text

internal:
      --mux               run as the resident mux
      --stub              serve one connection on standard input and output

environment (SSH):
  PSAGENT_SSH             auto (default), embedded, or system
  PSAGENT_SSH_KEY         private key file for the embedded client
  PSAGENT_KNOWN_HOSTS     known_hosts file for the embedded client
  PSAGENT_SSH_CONFIG      ssh_config file for the system client
";

#[derive(PartialEq)]
enum Action {
    Run(String),
    Sessions,
    Close(String),
    Endpoints,
    Status,
    Stop,
    MuxStatus,
    MuxStop,
}

impl Action {
    /// Requests the broker answers itself, as opposed to ones a worker answers.
    fn is_control(&self) -> bool {
        matches!(self, Action::Endpoints | Action::Status | Action::Stop)
    }
}

struct Options {
    action: Action,
    host: Option<String>,
    session: String,
    endpoint: String,
    timeout_ms: Option<u64>,
    max_rows: Option<u64>,
    objects: bool,
    csv: bool,
    json: bool,
    no_mux: bool,
}

fn fail(message: &str) -> ! {
    eprintln!("psa: {message}");
    std::process::exit(2);
}

/// The session used when `-s` is not given: one per process that started psa, so
/// two callers running as the same user do not share state by accident.
fn default_session() -> String {
    match psagent::os::parent_pid() {
        Some(pid) => format!("ppid-{pid}"),
        None => "default".into(),
    }
}

fn parse_args() -> Options {
    let mut args = std::env::args().skip(1).peekable();
    let mut opts = Options {
        action: Action::Status,
        host: None,
        session: default_session(),
        endpoint: DEFAULT_ENDPOINT.into(),
        timeout_ms: None,
        max_rows: None,
        objects: false,
        csv: false,
        json: false,
        no_mux: false,
    };
    let mut action: Option<Action> = None;
    let mut script: Vec<String> = Vec::new();

    let need = |args: &mut std::iter::Peekable<std::iter::Skip<std::env::Args>>, flag: &str| -> String {
        args.next().unwrap_or_else(|| fail(&format!("{flag} needs a value")))
    };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "-?" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-H" | "--host" => opts.host = Some(need(&mut args, "--host")),
            "-s" | "--session" => opts.session = need(&mut args, "--session"),
            "-e" | "--endpoint" => opts.endpoint = need(&mut args, "--endpoint"),
            "-t" | "--timeout" => {
                let secs: f64 = need(&mut args, "--timeout")
                    .parse()
                    .unwrap_or_else(|_| fail("--timeout needs a number of seconds"));
                opts.timeout_ms = Some((secs * 1000.0) as u64);
            }
            "-n" | "--max-rows" => {
                opts.max_rows = Some(
                    need(&mut args, "--max-rows")
                        .parse()
                        .unwrap_or_else(|_| fail("--max-rows needs a whole number")),
                );
            }
            "-o" | "--objects" => opts.objects = true,
            "-c" | "--csv" => opts.csv = true,
            "--json" => opts.json = true,
            "--no-mux" => opts.no_mux = true,
            "--via-stub" => opts.host = Some("stub:".into()),
            "--system" => opts.host = Some("system:".into()),
            "--stub" => run_stub(),
            "--mux" => mux::run(),
            "--sessions" => action = Some(Action::Sessions),
            "--close" => action = Some(Action::Close(need(&mut args, "--close"))),
            "--endpoints" => action = Some(Action::Endpoints),
            "--status" => action = Some(Action::Status),
            "--stop" => action = Some(Action::Stop),
            "--mux-status" => action = Some(Action::MuxStatus),
            "--mux-stop" => action = Some(Action::MuxStop),
            "--" => {
                script.extend(args.by_ref());
            }
            "-" => {
                let mut text = String::new();
                if io::stdin().read_to_string(&mut text).is_err() {
                    fail("could not read the script from standard input");
                }
                script.push(text);
            }
            _ => {
                // The first word that is not an option starts the script; everything
                // after it belongs to the script, including words that start with '-'.
                script.push(arg);
                script.extend(args.by_ref());
            }
        }
    }

    if opts.objects && opts.csv {
        fail("--objects and --csv cannot be used together");
    }

    opts.action = match action {
        Some(a) => a,
        None => {
            let text = script.join(" ");
            if text.trim().is_empty() {
                eprint!("{USAGE}");
                std::process::exit(2);
            }
            Action::Run(text)
        }
    };
    opts
}

/// Server-side half of a remote connection: one hello in, then bytes both ways.
fn run_stub() -> ! {
    let stdin = io::stdin();
    let mut input = BufReader::new(stdin.lock());
    let hello = match read_frame(&mut input) {
        Ok(Some(frame)) => frame,
        _ => std::process::exit(2),
    };
    let stdout = io::stdout();
    let (channel, mut reply) = match transport::open_for_stub(&hello) {
        Ok(pair) => pair,
        Err(error) => {
            let refusal = json!({"op": "hello", "v": psagent::PROTOCOL_VERSION, "ok": false, "error": error});
            let _ = write_frame(&mut stdout.lock(), &refusal);
            std::process::exit(2);
        }
    };
    // The handle values mean nothing outside this process.
    if let Some(map) = reply.as_object_mut() {
        map.remove("in");
        map.remove("out");
    }
    if write_frame(&mut stdout.lock(), &reply).is_err() {
        std::process::exit(2);
    }

    let Channel { mut rx, mut tx } = channel;
    std::thread::spawn(move || {
        let mut out = io::stdout();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match rx.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.write_all(&buf[..n]).is_err() || out.flush().is_err() {
                        break;
                    }
                }
            }
        }
        std::process::exit(0); // the worker side closed
    });
    let _ = io::copy(&mut input, &mut tx);
    std::process::exit(0); // the caller side closed
}

/// Send one request and wait for its result. `Err` means the other end went away.
fn exchange(rx: &mut dyn BufRead, tx: &mut dyn Write, request: &Value) -> Result<Value, String> {
    let mut tx = tx;
    let mut rx = rx;
    write_frame(&mut tx, request).map_err(|_| "the connection closed before the request was sent".to_string())?;
    loop {
        match read_frame(&mut rx) {
            Ok(Some(frame)) => match frame.get("op").and_then(Value::as_str) {
                Some("result") => return Ok(frame),
                Some("gone") => {
                    return Err(frame
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("WorkerExited: the worker process exited")
                        .to_string())
                }
                _ => continue,
            },
            _ => return Err("WorkerExited: the channel closed before a reply arrived".to_string()),
        }
    }
}

/// Talk to the mux itself (not through it).
fn mux_command(op: &str) -> ! {
    let conn = mux::connect(false).unwrap_or_else(|e| fail(&e));
    let result = exchange(&mut BufReader::new(&conn), &mut &conn, &json!({"op": op, "id": "1"}))
        .unwrap_or_else(|_| json!({"output": "stopped"}));
    println!("{}", result.get("output").and_then(Value::as_str).unwrap_or(""));
    std::process::exit(0);
}

fn main() {
    let opts = parse_args();
    match opts.action {
        Action::MuxStatus => mux_command("mux-status"),
        Action::MuxStop => mux_command("mux-stop"),
        _ => {}
    }

    let control = opts.action.is_control();
    let route = Route { host: opts.host.clone(), endpoint: opts.endpoint.clone() };
    let mut request = match &opts.action {
        Action::Run(script) => {
            // A remote session should not start in a directory that only exists here.
            let cwd = if opts.host.is_none() {
                std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            };
            json!({"op": "run", "script": script, "session": opts.session, "cwd": cwd})
        }
        Action::Sessions => json!({"op": "sessions"}),
        Action::Close(name) => json!({"op": "close", "session": name}),
        Action::Endpoints => json!({"op": "endpoints"}),
        Action::Status => json!({"op": "status"}),
        Action::Stop => json!({"op": "shutdown"}),
        Action::MuxStatus | Action::MuxStop => unreachable!(),
    };
    request["id"] = json!("1");
    if let Some(ms) = opts.timeout_ms {
        request["timeout_ms"] = json!(ms);
    }
    if let Some(n) = opts.max_rows {
        request["max_rows"] = json!(n);
    }
    if opts.objects && matches!(opts.action, Action::Run(_)) {
        request["objects"] = json!(true);
    }
    let csv = opts.csv && matches!(opts.action, Action::Run(_));
    if csv {
        request["csv"] = json!(true);
    }

    // Stopping everything on this machine starts with the mux, which would
    // otherwise sit holding channels to workers that are about to go.
    let local_stop = opts.action == Action::Stop && opts.host.is_none();
    if local_stop {
        if let Ok(conn) = mux::connect(false) {
            let _ = exchange(&mut BufReader::new(&conn), &mut &conn, &json!({"op": "mux-stop", "id": "0"}));
        }
    }

    // Asking a broker that is not running for its status, or to stop, should say
    // so rather than start one.
    let autostart = !matches!(opts.action, Action::Status | Action::Stop);
    // Local control requests go straight to the broker; there is nothing to hold open.
    let direct = opts.no_mux || (control && matches!(opts.host.as_deref(), None | Some("system:")));

    let outcome: Result<Value, String> = if direct {
        match transport::open(&route, control, autostart) {
            Ok((Channel { mut rx, mut tx }, _)) => match exchange(&mut rx, &mut tx, &request) {
                Ok(result) => Ok(result),
                Err(_) if opts.action == Action::Stop => Ok(json!({"ok": true, "output": "stopped"})),
                Err(e) => Ok(json!({"ok": false, "output": "", "errors": [e], "warnings": []})),
            },
            Err(e) => Err(e),
        }
    } else {
        request["route"] = json!({
            "host": route.host, "endpoint": route.endpoint, "control": control, "autostart": autostart
        });
        match mux::connect(true) {
            Ok(conn) => exchange(&mut BufReader::new(&conn), &mut &conn, &request)
                .map_err(|_| "the psa mux closed the connection before replying".to_string()),
            Err(e) => Err(e),
        }
    };

    let result = outcome.unwrap_or_else(|e| fail(&e));
    // The mux reports a failure to reach or be admitted by the other end this way.
    if result.get("transport").and_then(Value::as_bool) == Some(true) {
        let why = result.get("errors").and_then(|e| e.get(0)).and_then(Value::as_str).unwrap_or("the request could not be delivered");
        fail(why);
    }

    let stdout = io::stdout();
    let mut out = stdout.lock();
    if opts.json {
        let _ = writeln!(out, "{result}");
    } else {
        let text = result.get("output").and_then(Value::as_str).unwrap_or("");
        if !text.is_empty() {
            let _ = writeln!(out, "{text}");
        }
        let _ = out.flush();
        let stderr = io::stderr();
        let mut err = stderr.lock();
        if csv {
            // Standard output is only CSV, so what a person would read goes here:
            // Write-Host lines, and how many rows were cut.
            if let Some(lines) = result.get("host").and_then(Value::as_array) {
                for line in lines.iter().filter_map(Value::as_str) {
                    let _ = writeln!(err, "{line}");
                }
            }
            let rows = result.get("rows").and_then(Value::as_u64).unwrap_or(0);
            let shown = result.get("shown").and_then(Value::as_u64).unwrap_or(0);
            if shown < rows {
                match result.get("handle").and_then(Value::as_str) {
                    Some(handle) => {
                        let _ = writeln!(err, "# {shown} of {rows} rows; all rows in ${handle}");
                    }
                    None => {
                        let _ = writeln!(err, "# {shown} of {rows} rows");
                    }
                }
            }
        }
        for (key, prefix) in [("warnings", "WARNING: "), ("errors", "")] {
            if let Some(lines) = result.get(key).and_then(Value::as_array) {
                for line in lines.iter().filter_map(Value::as_str) {
                    let _ = writeln!(err, "{prefix}{line}");
                }
            }
        }
    }
    let _ = out.flush();

    let code = if result.get("timed_out").and_then(Value::as_bool) == Some(true) {
        124
    } else if result.get("ok").and_then(Value::as_bool) == Some(true) {
        0
    } else {
        1
    };
    std::process::exit(code);
}
