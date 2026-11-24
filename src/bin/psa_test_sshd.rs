//! A throwaway SSH server for tests. NOT part of the product and not secure
//! enough to be: it listens on loopback only, accepts exactly one public key
//! for any user name, and offers one thing, the `psagent` subsystem, which it
//! serves by starting `psa --stub` as the user running this program.
//!
//! It exists because the machines this is developed on have no sshd, and the
//! SSH path needs something real to connect to.
//!
//!   psa-test-sshd --port 2222 --host-key <private key> --authorized-key <public key> --stub <path to psa>

use russh::keys::{load_secret_key, PublicKey};
use russh::server::{self, Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

struct Settings {
    authorized: PublicKey,
    stub: PathBuf,
}

struct Listener {
    settings: Arc<Settings>,
}

impl server::Server for Listener {
    type Handler = Connection;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Connection {
        Connection { settings: self.settings.clone(), channels: HashMap::new() }
    }
}

struct Connection {
    settings: Arc<Settings>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl server::Handler for Connection {
    type Error = russh::Error;

    async fn auth_publickey(&mut self, _user: &str, key: server::VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        if key.public_key.key_data() == self.settings.authorized.key_data() {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(&mut self, id: ChannelId, name: &str, session: &mut Session) -> Result<(), Self::Error> {
        let channel = match (name, self.channels.remove(&id)) {
            ("psagent", Some(channel)) => channel,
            _ => {
                session.channel_failure(id)?;
                return Ok(());
            }
        };
        let child = tokio::process::Command::new(&self.settings.stub)
            .arg("--stub")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                eprintln!("psa-test-sshd: could not start the stub: {e}");
                session.channel_failure(id)?;
                return Ok(());
            }
        };
        session.channel_success(id)?;

        let mut to_stub = child.stdin.take().expect("stub stdin is piped");
        let mut from_stub = child.stdout.take().expect("stub stdout is piped");
        let (mut from_client, mut to_client) = tokio::io::split(channel.into_stream());
        tokio::spawn(async move {
            let upload = async {
                let _ = tokio::io::copy(&mut from_client, &mut to_stub).await;
                let _ = to_stub.shutdown().await;
            };
            let download = async {
                let _ = tokio::io::copy(&mut from_stub, &mut to_client).await;
                let _ = to_client.shutdown().await;
            };
            // Either side closing ends the session; dropping the child stops the stub.
            tokio::select! { _ = upload => {}, _ = download => {} }
            drop(child);
        });
        Ok(())
    }
}

fn argument(name: &str) -> String {
    let args: Vec<String> = std::env::args().collect();
    match args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)) {
        Some(value) => value.clone(),
        None => {
            eprintln!("psa-test-sshd: {name} is required");
            std::process::exit(2);
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let port: u16 = argument("--port").parse().expect("--port must be a number");
    let host_key = load_secret_key(argument("--host-key"), None).expect("could not read the host key");
    let authorized_text = std::fs::read_to_string(argument("--authorized-key")).expect("could not read the authorized key");
    let authorized = PublicKey::from_openssh(authorized_text.trim()).expect("the authorized key is not an OpenSSH public key");
    let settings = Arc::new(Settings { authorized, stub: PathBuf::from(argument("--stub")) });

    let config = Arc::new(server::Config {
        keys: vec![host_key],
        auth_rejection_time: std::time::Duration::from_millis(200),
        auth_rejection_time_initial: Some(std::time::Duration::from_millis(0)),
        ..Default::default()
    });
    // Loopback only: this server must never be reachable from another machine.
    let socket = TcpListener::bind(("127.0.0.1", port)).await.expect("could not listen on the port");
    println!("psa-test-sshd listening on 127.0.0.1:{port}");
    let mut listener = Listener { settings };
    if let Err(e) = listener.run_on_socket(config, &socket).await {
        eprintln!("psa-test-sshd: {e}");
    }
}
