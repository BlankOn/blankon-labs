//! The agent's side of the master connection (gRPC `Node` service): joining
//! with a PIN, then staying connected and running jobs (`blankonlabs-agent run`, from
//! blankonlabs-agent.service).
//!
//! The identity lives in /var/lib/blankonlabs-agent/identity on `@agent`, so a node
//! keeps it across system resets and image switches.

use crate::layout::STATE_DIR;
use crate::run::Runner;
use crate::{facts, image, reset};
use anyhow::{anyhow, bail, Context, Result};
use blankonlabs_proto::node_client::NodeClient;
use blankonlabs_proto::{
    agent_msg, job, master_msg, pair_msg, pair_reply, pairing, AgentMsg, Hello, Job, JobState, JobUpdate, PairFinish,
    PairMsg, PairStart, MASTER_PORT, MASTER_TLS_NAME, PROTOCOL_VERSION,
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

/// "10.0.0.1" or "master.lab" gets `default_port`.
/// "[fd00::1]:7543" and bare IPv6 addresses work too.
fn split_master(master: &str, default_port: u16) -> (String, u16) {
    if let Some(rest) = master.strip_prefix('[') {
        if let Some((h, tail)) = rest.split_once(']') {
            let port = tail.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default_port);
            return (h.to_string(), port);
        }
    }
    match master.rsplit_once(':') {
        // More than one colon without brackets: a bare IPv6 address.
        Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
        _ => (master.to_string(), default_port),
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
    let (host, port) = split_master(master, MASTER_PORT);
    // The lab CA is private: the master's certificate carries the agreed
    // name, so it doesn't matter which address the master has today.
    let mut tls =
        ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca_pem)).domain_name(MASTER_TLS_NAME);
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

// ------------------------------------------------------------------ joining

fn url_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

enum PairError {
    WrongPin,
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for PairError {
    fn from(e: E) -> Self {
        PairError::Other(e.into())
    }
}

struct Joined {
    master: String,
    node_id: String,
    node_name: String,
    room: String,
    key_pem: String,
    cert_pem: String,
    ca_pem: String,
}

/// One pairing attempt with the master at host:pair_port.
async fn pair(host: &str, pair_port: u16, pin: &str, facts: blankonlabs_proto::Facts) -> Result<Joined, PairError> {
    let ch = Endpoint::from_shared(format!("http://{}:{pair_port}", url_host(host)))?
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .connect()
        .await
        .with_context(|| format!("connecting to {host}:{pair_port}"))?;
    let key = rcgen::KeyPair::generate()?;
    let csr = rcgen::CertificateParams::new(Vec::<String>::new())?.serialize_request(&key)?.pem()?;

    let (exchange, spake) = pairing::start(pin);
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = tx.send(PairMsg { msg: Some(pair_msg::Msg::Start(PairStart { spake, facts: Some(facts) })) });
    let status = |s: tonic::Status| match s.code() {
        Code::PermissionDenied => PairError::WrongPin,
        _ => PairError::Other(anyhow!("{}", s.message())),
    };
    let mut replies = NodeClient::new(ch).pair(UnboundedReceiverStream::new(rx)).await.map_err(status)?.into_inner();

    let Some(pair_reply::Reply::Spake(peer)) = replies.message().await.map_err(status)?.and_then(|r| r.reply) else {
        return Err(anyhow!("the master ended pairing early").into());
    };
    let shared = exchange.finish(&peer).map_err(|e| anyhow!(e))?;
    let mac = shared.mac("agent", &[csr.as_bytes()]);
    let _ = tx.send(PairMsg { msg: Some(pair_msg::Msg::Finish(PairFinish { csr_pem: csr.clone(), mac })) });

    let Some(pair_reply::Reply::Done(d)) = replies.message().await.map_err(status)?.and_then(|r| r.reply) else {
        return Err(anyhow!("the master ended pairing early").into());
    };
    let parts: [&[u8]; 5] =
        [d.node_id.as_bytes(), d.node_name.as_bytes(), d.room.as_bytes(), d.cert_pem.as_bytes(), d.ca_pem.as_bytes()];
    if !shared.verify("master", &parts, &d.mac) {
        return Err(anyhow!("the answer from {host} doesn't match the PIN; not trusting it").into());
    }
    let port = u16::try_from(d.master_port).ok().filter(|p| *p != 0).unwrap_or(MASTER_PORT);
    Ok(Joined {
        master: format!("{}:{port}", url_host(host)),
        node_id: d.node_id,
        node_name: d.node_name,
        room: d.room,
        key_pem: key.serialize_pem(),
        cert_pem: d.cert_pem,
        ca_pem: d.ca_pem,
    })
}

/// Joins the lab with the PIN shown in the master's app. Finds the master by
/// broadcast unless `master` (host[:pairing port]) is given.
/// The name this computer joined the lab with, if it did.
pub fn joined_as() -> Option<String> {
    Identity::load().ok().flatten().map(|id| id.cfg.node_name)
}

pub async fn enroll(pin: &str, master: Option<&str>, force: bool) -> Result<()> {
    if !pairing::valid_pin(pin) {
        bail!("the PIN has 6 digits");
    }
    if let Some(id) = Identity::load()? {
        if !force {
            bail!(
                "this computer already joined as {}; use --force to join again (e.g. after it was removed in the app)",
                id.cfg.node_name
            );
        }
    }

    let candidates: Vec<(String, u16, String)> = match master {
        Some(m) => {
            let (h, p) = split_master(m, crate::discover::port());
            vec![(h.clone(), p, h)]
        }
        None => {
            println!("Looking for the lab master on the network…");
            let found = crate::discover::discover(Duration::from_millis(1500)).await?;
            // A master on several networks answers on each: same lab CA,
            // same master. Ask it once, so a wrong PIN counts once.
            let mut seen = std::collections::HashSet::new();
            let open: Vec<_> = found
                .iter()
                .filter(|(_, a)| a.pairing && seen.insert(a.ca.clone()))
                .map(|(ip, a)| (ip.to_string(), a.pair_port, format!("{} ({ip})", a.name)))
                .collect();
            if open.is_empty() {
                match found.first() {
                    Some((ip, a)) => bail!(
                        "found the master {} ({ip}), but it isn't adding computers right now: click Add Computers in the BlankOn Labs app first",
                        a.name
                    ),
                    None => bail!(
                        "no lab master answered. Is this computer on the lab network, and is UDP port {} open on the master? If the master is on another network, add --master <its address>",
                        crate::discover::port()
                    ),
                }
            }
            open
        }
    };

    let facts = tokio::task::spawn_blocking(facts::gather).await?;
    let mut wrong_pin = false;
    for (host, port, label) in candidates {
        println!("Joining {label}…");
        match pair(&host, port, pin, facts.clone()).await {
            Ok(j) => {
                save_identity(&j)?;
                println!("This computer joined {} as {}. blankonlabs-agent.service connects to the master.", j.room, j.node_name);
                return Ok(());
            }
            Err(PairError::WrongPin) => wrong_pin = true,
            Err(PairError::Other(e)) => eprintln!("{label}: {e:#}"),
        }
    }
    if wrong_pin {
        bail!("wrong PIN: check the PIN shown in the BlankOn Labs app");
    }
    bail!("couldn't join the lab")
}

fn save_identity(j: &Joined) -> Result<()> {
    if id_dir().exists() {
        // Keep an old identity aside instead of deleting it.
        let old = PathBuf::from(STATE_DIR).join(format!("identity.old-{}", crate::adopt::now()));
        std::fs::rename(id_dir(), &old)?;
        eprintln!("moved the old identity to {}", old.display());
    }
    std::fs::create_dir_all(id_dir())?;
    std::fs::set_permissions(id_dir(), std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    write_file("key.pem", &j.key_pem, 0o600)?;
    write_file("cert.pem", &j.cert_pem, 0o644)?;
    write_file("ca.pem", &j.ca_pem, 0o644)?;
    let cfg = NodeConfig { master: j.master.clone(), node_id: j.node_id.clone(), node_name: j.node_name.clone() };
    write_file("node.json", &serde_json::to_string_pretty(&cfg)?, 0o644)?;
    Ok(())
}

/// If the master moved (new address), finds it again by its lab CA and
/// updates node.json. Returns whether the address changed.
async fn rediscover(id: &mut Identity) -> bool {
    let want = pairing::ca_fingerprint(&id.ca_pem);
    let Ok(found) = crate::discover::discover(Duration::from_millis(1500)).await else { return false };
    let Some((ip, a)) = found.into_iter().find(|(_, a)| a.ca == want) else { return false };
    let master = format!("{}:{}", url_host(&ip.to_string()), a.port);
    if master == id.cfg.master {
        return false;
    }
    eprintln!("the master is now at {master}");
    id.cfg.master = master;
    if let Ok(s) = serde_json::to_string_pretty(&id.cfg) {
        let _ = write_file("node.json", &s, 0o644);
    }
    true
}

// ------------------------------------------------------------------ run loop

pub async fn run_forever() -> Result<()> {
    let mut backoff = 1u64;
    let mut said_waiting = false;
    let mut failures = 0u32;
    loop {
        match Identity::load() {
            Ok(None) => {
                if !said_waiting {
                    eprintln!("not enrolled yet; run `blankonlabs-agent enroll`. Waiting.");
                    said_waiting = true;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(e) => eprintln!("identity: {e:#}"),
            Ok(Some(mut id)) => match session(&id).await {
                Ok(()) => {
                    eprintln!("the master closed the connection");
                    backoff = 1;
                    failures = 0;
                }
                Err(e) => {
                    eprintln!("master connection: {e:#}");
                    failures += 1;
                    // Maybe the master got a new address: look for it.
                    if failures.is_multiple_of(3) && rediscover(&mut id).await {
                        backoff = 1;
                        continue;
                    }
                }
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
    progress(out, job_id, state, message, 0);
}

fn progress(out: &Out, job_id: i64, state: JobState, message: impl Into<String>, percent: u32) {
    send(out, agent_msg::Msg::JobUpdate(JobUpdate { job_id, state: state as i32, message: message.into(), percent }));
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

    let mut inbound = match NodeClient::new(ch.clone()).session(UnboundedReceiverStream::new(rx)).await {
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
                Ok(Some(m)) => handle(&out, &ch, m.msg),
                Ok(None) => return Ok(()),
                Err(s) => return Err(anyhow!("{} ({:?})", s.message(), s.code())),
            }
        }
    }
}

fn handle(out: &Out, ch: &Channel, msg: Option<master_msg::Msg>) {
    match msg {
        Some(master_msg::Msg::Welcome(w)) => eprintln!("connected as {} in room {}", w.node_name, w.room),
        Some(master_msg::Msg::RunJob(r)) => {
            tokio::spawn(run_job(out.clone(), ch.clone(), r.job_id, r.job.unwrap_or_default()));
        }
        None => {}
    }
}

/// What to do once the result is reported.
enum After {
    Nothing,
    Reboot,
    Poweroff,
    /// Exit; systemd starts the new program.
    Restart,
}

/// Runs a job on a blocking thread. `report(percent, message)` sends progress.
fn execute(job: &Job, ch: Channel, handle: tokio::runtime::Handle, report: &dyn Fn(u32, &str)) -> Result<(String, After)> {
    let r = Runner { dry_run: false };
    match &job.kind {
        Some(job::Kind::ResetSystem(rs)) => {
            reset::reset_system(&r, &rs.image, false)?;
            Ok((format!("reset to {}; rebooting", rs.image), After::Reboot))
        }
        Some(job::Kind::Reboot(_)) => Ok(("rebooting".into(), After::Reboot)),
        Some(job::Kind::Poweroff(_)) => Ok(("powering off".into(), After::Poweroff)),
        Some(job::Kind::InstallImage(i)) => {
            let done = image::install(&r, i, image::Source::Network { unicast: Some((handle, ch)) }, report)?;
            Ok((done.message, if done.reboot { After::Reboot } else { After::Nothing }))
        }
        Some(job::Kind::UpdateAgent(u)) => {
            let msg = crate::update::update(u, &handle, ch, report)?;
            Ok((msg, After::Restart))
        }
        // Sent by a newer master; this agent (from an older image) can't run it.
        None => bail!("this agent ({}) doesn't know this job; update the node's image", env!("CARGO_PKG_VERSION")),
    }
}

async fn run_job(out: Out, ch: Channel, job_id: i64, job: Job) {
    eprintln!("job {job_id}: {}", job.describe());
    update(&out, job_id, JobState::Running, "");
    let handle = tokio::runtime::Handle::current();
    let out2 = out.clone();
    let result = tokio::task::spawn_blocking(move || {
        let report = |pct: u32, msg: &str| progress(&out2, job_id, JobState::Running, msg, pct);
        execute(&job, ch, handle, &report)
    })
    .await;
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
    let verb = match after {
        After::Nothing => {
            eprintln!("job {job_id}: {msg}");
            progress(&out, job_id, JobState::Succeeded, msg, 100);
            return;
        }
        After::Reboot => "reboot",
        After::Poweroff => "poweroff",
        After::Restart => "restart",
    };
    // Keep the result on disk too: if it doesn't reach the master before the
    // reboot, it goes out again on the next connection.
    let report = LastReport { job_id, succeeded: true, message: msg.clone() };
    if let Ok(s) = serde_json::to_string(&report) {
        let _ = write_file("last-report.json", &s, 0o600);
    }
    progress(&out, job_id, JobState::Succeeded, msg, 100);
    tokio::time::sleep(Duration::from_secs(1)).await;
    eprintln!("job {job_id}: {verb}");
    if verb == "restart" {
        // The unit has Restart=always: it starts the new program.
        std::process::exit(0);
    }
    // -i: someone logged in at the desktop doesn't hold it up.
    let _ = tokio::process::Command::new("systemctl").args([verb, "-i"]).status().await;
}

#[cfg(test)]
mod tests {
    use super::split_master;

    #[test]
    fn master_addresses() {
        assert_eq!(split_master("10.0.0.1", 7443), ("10.0.0.1".into(), 7443));
        assert_eq!(split_master("master.lab:7543", 7443), ("master.lab".into(), 7543));
        assert_eq!(split_master("[fd00::1]:7543", 7443), ("fd00::1".into(), 7543));
        assert_eq!(split_master("fd00::1", 7444), ("fd00::1".into(), 7444));
    }
}
