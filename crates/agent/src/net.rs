//! The agent's side of the master connection: enrolling, then staying
//! connected and running jobs (`labagent run`, from labagent.service).
//!
//! The identity lives in /var/lib/labagent/identity on `@agent`, so a node
//! keeps it across system resets and image switches.

use crate::layout::STATE_DIR;
use crate::run::Runner;
use crate::{facts, reset};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use labproto::{AgentMsg, EnrollReply, EnrollRequest, Job, JobState, MasterMsg, MASTER_PORT, PROTOCOL_VERSION};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;

fn id_dir() -> PathBuf {
    PathBuf::from(STATE_DIR).join("identity")
}

#[derive(Serialize, Deserialize)]
struct NodeConfig {
    master: String,
    node_id: String,
    node_name: String,
}

#[derive(Serialize, Deserialize)]
struct PendingEnroll {
    master: String,
    request_id: String,
}

struct Identity {
    cfg: NodeConfig,
    key_pem: String,
    cert_pem: String,
    ca_pem: String,
}

fn read(name: &str) -> Result<String> {
    let p = id_dir().join(name);
    std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))
}

impl Identity {
    fn load() -> Result<Option<Identity>> {
        if !id_dir().join("node.json").exists() {
            return Ok(None);
        }
        Ok(Some(Identity {
            cfg: serde_json::from_str(&read("node.json")?)?,
            key_pem: read("key.pem")?,
            cert_pem: read("cert.pem")?,
            ca_pem: read("ca.pem")?,
        }))
    }
}

fn write_file(name: &str, content: &str, mode: u32) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let p = id_dir().join(name);
    let tmp = id_dir().join(format!(".{name}.tmp"));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// "10.0.0.1" or "master.lab" gets the default port.
fn host_port(master: &str) -> String {
    if master.contains(':') {
        master.to_string()
    } else {
        format!("{master}:{MASTER_PORT}")
    }
}

pub fn install_crypto() {
    // See the note in labmasterd: ring keeps the musl build simple.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn tls(ca_pem: &str, client: Option<(&str, &str)>) -> Result<Connector> {
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
        roots.add(c.context("CA certificate")?)?;
    }
    let b = rustls::ClientConfig::builder().with_root_certificates(roots);
    let cfg = match client {
        None => b.with_no_client_auth(),
        Some((cert, key)) => {
            let chain = CertificateDer::pem_slice_iter(cert.as_bytes()).collect::<Result<Vec<_>, _>>()?;
            let key = PrivateKeyDer::from_pem_slice(key.as_bytes())?;
            b.with_client_auth_cert(chain, key)?
        }
    };
    Ok(Connector::Rustls(Arc::new(cfg)))
}

// --------------------------------------------------------------- enrollment

pub async fn enroll(master: &str, token: &str, ca_file: &str) -> Result<()> {
    if let Some(id) = Identity::load()? {
        bail!(
            "already enrolled as {} with {}; remove {} to enroll again",
            id.cfg.node_name,
            id.cfg.master,
            id_dir().display()
        );
    }
    let ca_pem = std::fs::read_to_string(ca_file).with_context(|| format!("reading {ca_file}"))?;
    std::fs::create_dir_all(id_dir())?;
    std::fs::set_permissions(id_dir(), std::os::unix::fs::PermissionsExt::from_mode(0o700))?;

    // The key is made once and kept, so a resumed request matches it.
    let key = match read("key.pem") {
        Ok(pem) => rcgen::KeyPair::from_pem(&pem)?,
        Err(_) => {
            let k = rcgen::KeyPair::generate()?;
            write_file("key.pem", &k.serialize_pem(), 0o600)?;
            k
        }
    };
    let csr = rcgen::CertificateParams::new(Vec::<String>::new())?.serialize_request(&key)?.pem()?;
    let mut request_id = read("pending.json")
        .ok()
        .and_then(|s| serde_json::from_str::<PendingEnroll>(&s).ok())
        .filter(|p| p.master == master)
        .map(|p| p.request_id);

    let url = format!("wss://{}/enroll", host_port(master));
    let facts = tokio::task::spawn_blocking(facts::gather).await?;
    let mut connected_once = false;
    loop {
        let conn = tokio_tungstenite::connect_async_tls_with_config(&url, None, false, Some(tls(&ca_pem, None)?)).await;
        let mut ws = match conn {
            Ok((ws, _)) => ws,
            Err(e) if connected_once => {
                eprintln!("lost the master ({e}); retrying in 5 seconds");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(e) => return Err(anyhow!(e)).with_context(|| format!("connecting to {url}")),
        };
        connected_once = true;
        let req = EnrollRequest {
            token: token.into(),
            csr_pem: csr.clone(),
            facts: facts.clone(),
            request_id: request_id.clone(),
        };
        ws.send(Message::Text(serde_json::to_string(&req)?.into())).await?;
        while let Some(msg) = ws.next().await {
            let Ok(Message::Text(t)) = msg else { continue };
            match serde_json::from_str::<EnrollReply>(&t)? {
                EnrollReply::Pending { request_id: id, code } => {
                    if request_id.as_deref() != Some(&id) {
                        write_file(
                            "pending.json",
                            &serde_json::to_string(&PendingEnroll { master: master.into(), request_id: id.clone() })?,
                            0o600,
                        )?;
                        request_id = Some(id);
                    }
                    println!("\nWaiting for approval. Code for the master:\n\n        {code}\n");
                    println!("On the master: labctl approve {code} --name <name> --room <room>");
                }
                EnrollReply::Approved { node_id, node_name, cert_pem, ca_pem } => {
                    write_file("cert.pem", &cert_pem, 0o644)?;
                    write_file("ca.pem", &ca_pem, 0o644)?;
                    let cfg = NodeConfig { master: master.into(), node_id, node_name: node_name.clone() };
                    write_file("node.json", &serde_json::to_string_pretty(&cfg)?, 0o644)?;
                    let _ = std::fs::remove_file(id_dir().join("pending.json"));
                    println!("Approved: this node is {node_name}. labagent.service connects to the master.");
                    return Ok(());
                }
                EnrollReply::Rejected { reason } => {
                    let _ = std::fs::remove_file(id_dir().join("pending.json"));
                    bail!("enrollment rejected: {reason}");
                }
            }
        }
    }
}

// ------------------------------------------------------------------ run loop

pub async fn run_forever() -> Result<()> {
    let mut backoff = 1u64;
    let mut said_waiting = false;
    loop {
        match Identity::load() {
            Ok(None) => {
                if !said_waiting {
                    eprintln!("not enrolled yet; run `labagent enroll`. Waiting.");
                    said_waiting = true;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(e) => eprintln!("identity: {e:#}"),
            Ok(Some(id)) => match session(&id).await {
                Ok(()) => {
                    eprintln!("connection to the master closed");
                    backoff = 1;
                }
                Err(e) => eprintln!("master connection: {e:#}"),
            },
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

/// A message for the writer task, with an optional "it has been sent" signal.
type Outgoing = (Message, Option<oneshot::Sender<()>>);

#[derive(Clone)]
struct Sender(mpsc::UnboundedSender<Outgoing>);

impl Sender {
    fn send(&self, m: &AgentMsg) {
        let _ = self.0.send((Message::Text(serde_json::to_string(m).expect("json").into()), None));
    }
    /// Sends and waits until the message is written to the socket.
    async fn send_flushed(&self, m: &AgentMsg) {
        let (tx, rx) = oneshot::channel();
        if self.0.send((Message::Text(serde_json::to_string(m).expect("json").into()), Some(tx))).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(5), rx).await;
        }
    }
    fn update(&self, job_id: i64, state: JobState, message: impl Into<String>) {
        self.send(&AgentMsg::JobUpdate { job_id, state, message: message.into() });
    }
}

async fn session(id: &Identity) -> Result<()> {
    let url = format!("wss://{}/agent", host_port(&id.cfg.master));
    let connector = tls(&id.ca_pem, Some((&id.cert_pem, &id.key_pem)))?;
    let (ws, _) = tokio_tungstenite::connect_async_tls_with_config(&url, None, false, Some(connector))
        .await
        .with_context(|| format!("connecting to {url}"))?;
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Outgoing>();
    let writer = tokio::spawn(async move {
        while let Some((m, done)) = rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
            if let Some(done) = done {
                let _ = done.send(());
            }
        }
    });
    let out = Sender(tx);

    let facts = tokio::task::spawn_blocking(facts::gather).await?;
    out.send(&AgentMsg::Hello { protocol: PROTOCOL_VERSION, facts });
    let mut facts_timer = tokio::time::interval(Duration::from_secs(60));
    facts_timer.tick().await;

    let result = loop {
        tokio::select! {
            _ = facts_timer.tick() => {
                let facts = tokio::task::spawn_blocking(facts::gather).await?;
                out.send(&AgentMsg::Facts { facts });
            }
            // The master pings every 15 seconds.
            msg = tokio::time::timeout(Duration::from_secs(60), stream.next()) => {
                let msg = match msg {
                    Err(_) => break Err(anyhow!("no word from the master for 60 seconds")),
                    Ok(None) => break Ok(()),
                    Ok(Some(Err(e))) => break Err(e.into()),
                    Ok(Some(Ok(m))) => m,
                };
                match msg {
                    Message::Text(t) => handle(&out, &t),
                    Message::Close(_) => break Ok(()),
                    _ => {}
                }
            }
        }
    };
    writer.abort();
    result
}

fn handle(out: &Sender, text: &str) {
    match serde_json::from_str::<MasterMsg>(text) {
        Ok(MasterMsg::Welcome { node_name, room }) => eprintln!("connected as {node_name} in room {room}"),
        Ok(MasterMsg::RunJob { job_id, job }) => {
            let out = out.clone();
            tokio::spawn(run_job(out, job_id, job));
        }
        Err(e) => {
            // A job type this (older) agent doesn't know: fail it, keep going.
            let v: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
            if let Some(job_id) = v.get("job_id").and_then(|j| j.as_i64()) {
                out.update(job_id, JobState::Failed, format!("this agent can't run it: {e}"));
            } else {
                eprintln!("ignoring message from the master: {e}");
            }
        }
    }
}

/// What to do once the result is reported.
enum After {
    Reboot,
    Poweroff,
}

fn execute(job: &Job) -> Result<(String, After)> {
    match job {
        Job::ResetSystem { image } => {
            reset::reset_system(&Runner { dry_run: false }, image, false)?;
            Ok((format!("reset to {image}; rebooting"), After::Reboot))
        }
        Job::Reboot => Ok(("rebooting".into(), After::Reboot)),
        Job::Poweroff => Ok(("powering off".into(), After::Poweroff)),
    }
}

async fn run_job(out: Sender, job_id: i64, job: Job) {
    eprintln!("job {job_id}: {}", job.describe());
    out.update(job_id, JobState::Running, "");
    let result = tokio::task::spawn_blocking(move || execute(&job)).await;
    let (msg, after) = match result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            eprintln!("job {job_id} failed: {e:#}");
            out.update(job_id, JobState::Failed, format!("{e:#}"));
            return;
        }
        Err(e) => {
            out.update(job_id, JobState::Failed, format!("job crashed: {e}"));
            return;
        }
    };
    out.send_flushed(&AgentMsg::JobUpdate { job_id, state: JobState::Succeeded, message: msg }).await;
    let verb = match after {
        After::Reboot => "reboot",
        After::Poweroff => "poweroff",
    };
    eprintln!("job {job_id}: {verb}");
    let _ = tokio::process::Command::new("systemctl").arg(verb).status().await;
}
