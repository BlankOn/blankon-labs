//! The agent's side of the master connection (gRPC `Node` service): enrolling,
//! then staying connected and running jobs (`labagent run`, from
//! labagent.service).
//!
//! The identity lives in /var/lib/labagent/identity on `@agent`, so a node
//! keeps it across system resets and image switches.

use crate::layout::STATE_DIR;
use crate::run::Runner;
use crate::{facts, reset};
use anyhow::{anyhow, bail, Context, Result};
use labproto::node_client::NodeClient;
use labproto::{
    agent_msg, enroll_reply, job, master_msg, AgentMsg, EnrollRequest, Hello, Job, JobState, JobUpdate, MASTER_PORT,
    PROTOCOL_VERSION,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity as TlsIdentity};
use tonic::Code;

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

/// A job result written before a reboot, sent again on the next connection
/// in case the master didn't get it before the network went down.
#[derive(Serialize, Deserialize)]
struct LastReport {
    job_id: i64,
    succeeded: bool,
    message: String,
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
/// "[fd00::1]:7543" and bare IPv6 addresses work too.
fn split_master(master: &str) -> (String, u16) {
    if let Some(rest) = master.strip_prefix('[') {
        if let Some((h, tail)) = rest.split_once(']') {
            let port = tail.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(MASTER_PORT);
            return (h.to_string(), port);
        }
    }
    match master.rsplit_once(':') {
        // More than one colon without brackets: a bare IPv6 address.
        Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
        _ => (master.to_string(), MASTER_PORT),
    }
}

pub fn install_crypto() {
    // ring, not aws-lc-rs: it builds for the static musl agent with the host
    // gcc. rustls deprecates it for lacking post-quantum key exchange;
    // revisit when packaging.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

async fn channel(master: &str, ca_pem: &str, client: Option<(&str, &str)>) -> Result<Channel> {
    let (host, port) = split_master(master);
    let mut tls = ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca_pem)).domain_name(host.clone());
    if let Some((cert, key)) = client {
        tls = tls.identity(TlsIdentity::from_pem(cert, key));
    }
    let url_host = if host.contains(':') { format!("[{host}]") } else { host.clone() };
    let ep = Endpoint::from_shared(format!("https://{url_host}:{port}"))?
        .tls_config(tls)?
        .connect_timeout(Duration::from_secs(10))
        .http2_keep_alive_interval(Duration::from_secs(15))
        .keep_alive_timeout(Duration::from_secs(20))
        .keep_alive_while_idle(true);
    ep.connect().await.with_context(|| format!("connecting to the master at {host}:{port}"))
}

// --------------------------------------------------------------- enrollment

pub async fn enroll(master: &str, token: &str, ca_file: &str, force: bool) -> Result<()> {
    if let Some(id) = Identity::load()? {
        if !force {
            bail!(
                "already enrolled as {} with {}; use --force to replace that identity (e.g. after it was removed on the master)",
                id.cfg.node_name,
                id.cfg.master
            );
        }
        // Keep the old identity aside instead of deleting it.
        let old = PathBuf::from(STATE_DIR).join(format!("identity.old-{}", crate::adopt::now()));
        std::fs::rename(id_dir(), &old)?;
        eprintln!("moved the old identity ({}) to {}", id.cfg.node_name, old.display());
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
        .map(|p| p.request_id)
        .unwrap_or_default();

    let facts = tokio::task::spawn_blocking(facts::gather).await?;
    let mut connected_once = false;
    loop {
        let ch = match channel(master, &ca_pem, None).await {
            Ok(c) => c,
            Err(e) if connected_once => {
                eprintln!("{e:#}; retrying in 5 seconds");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(e) => return Err(e),
        };
        connected_once = true;
        let req = EnrollRequest {
            token: token.into(),
            csr_pem: csr.clone(),
            facts: Some(facts.clone()),
            request_id: request_id.clone(),
        };
        let mut replies = match NodeClient::new(ch).enroll(req).await {
            Ok(r) => r.into_inner(),
            Err(s) if matches!(s.code(), Code::PermissionDenied | Code::InvalidArgument) => {
                bail!("enrollment refused: {}", s.message())
            }
            Err(s) => {
                eprintln!("enroll: {}; retrying in 5 seconds", s.message());
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        loop {
            let reply = match replies.message().await {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(s) => {
                    eprintln!("lost the master ({}); resuming", s.message());
                    break;
                }
            };
            match reply.reply {
                Some(enroll_reply::Reply::Pending(p)) => {
                    if request_id != p.request_id {
                        let pending = PendingEnroll { master: master.into(), request_id: p.request_id.clone() };
                        write_file("pending.json", &serde_json::to_string(&pending)?, 0o600)?;
                        request_id = p.request_id;
                    }
                    println!("\nWaiting for approval. Code for the master:\n\n        {}\n", p.code);
                    println!("On the master: labctl approve {} --name <name> --room <room>", p.code);
                }
                Some(enroll_reply::Reply::Approved(a)) => {
                    write_file("cert.pem", &a.cert_pem, 0o644)?;
                    write_file("ca.pem", &a.ca_pem, 0o644)?;
                    let cfg = NodeConfig { master: master.into(), node_id: a.node_id, node_name: a.node_name.clone() };
                    write_file("node.json", &serde_json::to_string_pretty(&cfg)?, 0o644)?;
                    let _ = std::fs::remove_file(id_dir().join("pending.json"));
                    println!("Approved: this node is {}. labagent.service connects to the master.", a.node_name);
                    return Ok(());
                }
                Some(enroll_reply::Reply::Rejected(r)) => {
                    let _ = std::fs::remove_file(id_dir().join("pending.json"));
                    bail!("enrollment rejected: {}", r.reason);
                }
                None => {}
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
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
                    eprintln!("the master closed the connection");
                    backoff = 1;
                }
                Err(e) => eprintln!("master connection: {e:#}"),
            },
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

type Out = mpsc::UnboundedSender<AgentMsg>;

fn send(out: &Out, msg: agent_msg::Msg) {
    let _ = out.send(AgentMsg { msg: Some(msg) });
}

fn update(out: &Out, job_id: i64, state: JobState, message: impl Into<String>) {
    send(out, agent_msg::Msg::JobUpdate(JobUpdate { job_id, state: state as i32, message: message.into() }));
}

async fn session(id: &Identity) -> Result<()> {
    let ch = channel(&id.cfg.master, &id.ca_pem, Some((&id.cert_pem, &id.key_pem))).await?;
    let (out, rx) = mpsc::unbounded_channel();

    // A result from before the last reboot goes first.
    if let Some(r) = read("last-report.json").ok().and_then(|s| serde_json::from_str::<LastReport>(&s).ok()) {
        let state = if r.succeeded { JobState::Succeeded } else { JobState::Failed };
        update(&out, r.job_id, state, r.message);
        let _ = std::fs::remove_file(id_dir().join("last-report.json"));
    }
    let facts = tokio::task::spawn_blocking(facts::gather).await?;
    send(&out, agent_msg::Msg::Hello(Hello { protocol: PROTOCOL_VERSION, facts: Some(facts) }));

    let mut inbound = match NodeClient::new(ch).session(UnboundedReceiverStream::new(rx)).await {
        Ok(r) => r.into_inner(),
        Err(s) => return Err(anyhow!("{} ({:?})", s.message(), s.code())),
    };
    let mut facts_timer = tokio::time::interval(Duration::from_secs(60));
    facts_timer.tick().await;
    loop {
        tokio::select! {
            _ = facts_timer.tick() => {
                let facts = tokio::task::spawn_blocking(facts::gather).await?;
                send(&out, agent_msg::Msg::Facts(facts));
            }
            m = inbound.message() => match m {
                Ok(Some(m)) => handle(&out, m.msg),
                Ok(None) => return Ok(()),
                Err(s) => return Err(anyhow!("{} ({:?})", s.message(), s.code())),
            }
        }
    }
}

fn handle(out: &Out, msg: Option<master_msg::Msg>) {
    match msg {
        Some(master_msg::Msg::Welcome(w)) => eprintln!("connected as {} in room {}", w.node_name, w.room),
        Some(master_msg::Msg::RunJob(r)) => {
            let out = out.clone();
            tokio::spawn(run_job(out, r.job_id, r.job.unwrap_or_default()));
        }
        None => {}
    }
}

/// What to do once the result is reported.
enum After {
    Reboot,
    Poweroff,
}

fn execute(job: &Job) -> Result<(String, After)> {
    match &job.kind {
        Some(job::Kind::ResetSystem(r)) => {
            reset::reset_system(&Runner { dry_run: false }, &r.image, false)?;
            Ok((format!("reset to {}; rebooting", r.image), After::Reboot))
        }
        Some(job::Kind::Reboot(_)) => Ok(("rebooting".into(), After::Reboot)),
        Some(job::Kind::Poweroff(_)) => Ok(("powering off".into(), After::Poweroff)),
        // Sent by a newer master; this agent (from an older image) can't run it.
        None => bail!("this agent ({}) doesn't know this job; update the node's image", env!("CARGO_PKG_VERSION")),
    }
}

async fn run_job(out: Out, job_id: i64, job: Job) {
    eprintln!("job {job_id}: {}", job.describe());
    update(&out, job_id, JobState::Running, "");
    let result = tokio::task::spawn_blocking(move || execute(&job)).await;
    let (msg, after) = match result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            eprintln!("job {job_id} failed: {e:#}");
            update(&out, job_id, JobState::Failed, format!("{e:#}"));
            return;
        }
        Err(e) => {
            update(&out, job_id, JobState::Failed, format!("job crashed: {e}"));
            return;
        }
    };
    // Keep the result on disk too: if it doesn't reach the master before the
    // reboot, it goes out again on the next connection.
    let report = LastReport { job_id, succeeded: true, message: msg.clone() };
    if let Ok(s) = serde_json::to_string(&report) {
        let _ = write_file("last-report.json", &s, 0o600);
    }
    update(&out, job_id, JobState::Succeeded, msg);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let verb = match after {
        After::Reboot => "reboot",
        After::Poweroff => "poweroff",
    };
    eprintln!("job {job_id}: {verb}");
    let _ = tokio::process::Command::new("systemctl").arg(verb).status().await;
}

#[cfg(test)]
mod tests {
    use super::split_master;

    #[test]
    fn master_addresses() {
        assert_eq!(split_master("10.0.0.1"), ("10.0.0.1".into(), 7443));
        assert_eq!(split_master("master.lab:7543"), ("master.lab".into(), 7543));
        assert_eq!(split_master("[fd00::1]:7543"), ("fd00::1".into(), 7543));
        assert_eq!(split_master("fd00::1"), ("fd00::1".into(), 7443));
    }
}
