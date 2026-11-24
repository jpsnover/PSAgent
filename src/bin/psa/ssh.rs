//! The embedded SSH client: connect, check the host key against known_hosts,
//! authenticate with a key file, and open the `psagent` subsystem.
//!
//! The rest of psa is synchronous, so each connection runs on its own thread
//! with a small single-threaded async runtime, and hands bytes across through
//! two queues that look like an ordinary reader and writer.
//!
//! Not supported here (the system ssh client is the fallback for these):
//! ssh-agent, encrypted key files, certificates, GSSAPI/Kerberos, ssh_config.

use crate::transport::Target;
use russh::keys::{check_known_hosts_path, load_secret_key, PrivateKeyWithHashAlg};
use russh::{client, ChannelMsg, Disconnect};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const SUBSYSTEM: &str = "psagent";

fn home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from)
}

fn known_hosts_path() -> Option<PathBuf> {
    std::env::var_os("PSAGENT_KNOWN_HOSTS")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".ssh").join("known_hosts")))
}

/// Key files to try, in order. `PSAGENT_SSH_KEY` replaces the defaults.
fn key_candidates() -> Vec<PathBuf> {
    if let Some(path) = std::env::var_os("PSAGENT_SSH_KEY") {
        return vec![PathBuf::from(path)];
    }
    let Some(dir) = home().map(|h| h.join(".ssh")) else { return Vec::new() };
    ["id_ed25519", "id_ecdsa", "id_rsa"].iter().map(|n| dir.join(n)).filter(|p| p.exists()).collect()
}

struct Handler {
    host: String,
    port: u16,
    /// Why the host key was turned down, for the error message.
    problem: Arc<Mutex<Option<String>>>,
}

impl client::Handler for Handler {
    type Error = russh::Error;

    /// Accept only a host key that is already in known_hosts. An unknown host is
    /// refused rather than trusted on first use: nobody is watching to confirm it.
    async fn check_server_key(&mut self, key: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let verdict = match known_hosts_path() {
            None => Err("no known_hosts file could be located".to_string()),
            Some(path) => match check_known_hosts_path(&self.host, self.port, &key.public_key(), &path) {
                Ok(true) => Ok(()),
                Ok(false) => Err(format!(
                    "{}:{} is not in {}; connect to it once with ssh, or add its key",
                    self.host,
                    self.port,
                    path.display()
                )),
                Err(e) => Err(format!("the host key for {}:{} does not match {}: {e}", self.host, self.port, path.display())),
            },
        };
        match verdict {
            Ok(()) => Ok(true),
            Err(why) => {
                *self.problem.lock().unwrap() = Some(why);
                Ok(false)
            }
        }
    }
}

type Session = client::Handle<Handler>;

async fn establish(target: &Target) -> Result<(Session, russh::Channel<client::Msg>), String> {
    let problem = Arc::new(Mutex::new(None));
    let handler = Handler { host: target.host.clone(), port: target.port, problem: problem.clone() };
    let config = Arc::new(client::Config {
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        ..Default::default()
    });

    let connecting = client::connect(config, (target.host.as_str(), target.port), handler);
    let mut session = match tokio::time::timeout(Duration::from_secs(15), connecting).await {
        Err(_) => return Err(format!("timed out connecting to {}:{}", target.host, target.port)),
        Ok(Err(e)) => {
            let why = problem.lock().unwrap().take();
            return Err(why.unwrap_or_else(|| format!("could not connect to {}:{}: {e}", target.host, target.port)));
        }
        Ok(Ok(session)) => session,
    };

    let user = target
        .user
        .clone()
        .or_else(|| std::env::var("USERNAME").ok())
        .or_else(|| std::env::var("USER").ok())
        .ok_or("no user name was given and none could be determined")?;

    let candidates = key_candidates();
    if candidates.is_empty() {
        return Err("no SSH key file was found (looked for id_ed25519, id_ecdsa, id_rsa in ~/.ssh)".into());
    }
    let mut notes = Vec::new();
    let mut authenticated = false;
    for path in candidates {
        let key = match load_secret_key(&path, None) {
            Ok(key) => key,
            Err(e) => {
                notes.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        let hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
        match session.authenticate_publickey(user.clone(), PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await {
            Ok(result) if result.success() => {
                authenticated = true;
                break;
            }
            Ok(_) => notes.push(format!("{}: not accepted", path.display())),
            Err(e) => notes.push(format!("{}: {e}", path.display())),
        }
    }
    if !authenticated {
        return Err(format!("{user}@{} did not accept any key ({})", target.host, notes.join("; ")));
    }

    let mut channel = session.channel_open_session().await.map_err(|e| format!("could not open a channel: {e}"))?;
    channel
        .request_subsystem(true, SUBSYSTEM)
        .await
        .map_err(|e| format!("could not ask for the {SUBSYSTEM} subsystem: {e}"))?;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => break,
            Some(ChannelMsg::Failure) => {
                return Err(format!("{} has no {SUBSYSTEM} subsystem configured in sshd", target.host))
            }
            None => return Err(format!("{} closed the channel", target.host)),
            Some(_) => continue,
        }
    }
    Ok((session, channel))
}

async fn run(
    target: Target,
    ready: mpsc::Sender<Result<(), String>>,
    inbound: mpsc::Sender<Vec<u8>>,
    mut outbound: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    let (session, channel) = match establish(&target).await {
        Ok(pair) => {
            let _ = ready.send(Ok(()));
            pair
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let (mut read_half, write_half) = channel.split();
    loop {
        tokio::select! {
            message = read_half.wait() => match message {
                Some(ChannelMsg::Data { data }) => {
                    if inbound.send(data.to_vec()).is_err() {
                        break; // nobody is reading any more
                    }
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            },
            bytes = outbound.recv() => match bytes {
                Some(bytes) => {
                    if write_half.data(&bytes[..]).await.is_err() {
                        break;
                    }
                }
                None => break, // the writer was dropped
            },
        }
    }
    let _ = write_half.eof().await;
    let _ = session.disconnect(Disconnect::ByApplication, "", "en").await;
}

/// Reads the bytes the connection thread received.
struct QueueReader {
    queue: mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    position: usize,
}

impl Read for QueueReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.current.len() {
            match self.queue.recv() {
                Ok(chunk) => {
                    self.current = chunk;
                    self.position = 0;
                }
                Err(_) => return Ok(0), // the connection ended
            }
        }
        let n = buf.len().min(self.current.len() - self.position);
        buf[..n].copy_from_slice(&self.current[self.position..self.position + n]);
        self.position += n;
        Ok(n)
    }
}

/// Queues bytes for the connection thread to send.
struct QueueWriter(tokio::sync::mpsc::UnboundedSender<Vec<u8>>);

impl Write for QueueWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .send(buf.to_vec())
            .map(|_| buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the SSH connection has closed"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Open the psagent subsystem on `target` and return its two byte streams.
pub fn connect(target: &Target) -> Result<(Box<dyn Read + Send>, Box<dyn Write + Send>), String> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (in_tx, in_rx) = mpsc::channel();
    let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
    let target = target.clone();
    std::thread::spawn(move || {
        match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime.block_on(run(target, ready_tx, in_tx, out_rx)),
            Err(e) => {
                let _ = ready_tx.send(Err(format!("could not start the SSH runtime: {e}")));
            }
        }
    });
    match ready_rx.recv_timeout(Duration::from_secs(45)) {
        Ok(Ok(())) => Ok((
            Box::new(QueueReader { queue: in_rx, current: Vec::new(), position: 0 }),
            Box::new(QueueWriter(out_tx)),
        )),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("the SSH connection did not become ready in time".into()),
    }
}
