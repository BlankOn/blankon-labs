//! The `Node` gRPC service agents call.
//!
//! - `Pair`: a new node joins with the PIN (plain TCP on the pairing port;
//!   SPAKE2 protects it). It gets a certificate and its name and room.
//! - `Session`: an enrolled node, identified by its client certificate, keeps
//!   this stream open over TLS; jobs go down it and results come back.
//!
//! Also here: the UDP responder agents use to find the master.

use crate::app::{log, App, ToAgent};
use crate::pki::{node_id_from_cert, Pki};
use blankonlabs_proto::discovery;
use anyhow::{Context, Result};
use blankonlabs_proto::node_server::{Node, NodeServer};
use blankonlabs_proto::{
    agent_msg, event, master_msg, pair_msg, pair_reply, AgentMsg, JobState, MasterMsg, PairDone, PairMsg, PairReply,
    Welcome, PROTOCOL_VERSION,
};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_stream::Stream;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status, Streaming};

type Out<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

pub struct NodeService {
    app: Arc<App>,
}

pub async fn serve(app: Arc<App>, addr: std::net::SocketAddr) -> Result<()> {
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(
            format!("{}{}", app.pki.server_pem, app.pki.ca_pem),
            &app.pki.server_key_pem,
        ))
        .client_ca_root(Certificate::from_pem(&app.pki.ca_pem))
        .client_auth_optional(true);
    Server::builder()
        .tls_config(tls)?
        // Notice dead nodes (pulled cable, power cut) within about half a minute.
        .http2_keepalive_interval(Some(Duration::from_secs(15)))
        .http2_keepalive_timeout(Some(Duration::from_secs(20)))
        .add_service(NodeServer::new(NodeService { app }))
        .serve(addr)
        .await
        .context("node service")
}

/// Pairing: the same service without TLS (Session refuses calls without a
/// client certificate, so only Pair works here).
pub async fn serve_pairing(app: Arc<App>, addr: std::net::SocketAddr) -> Result<()> {
    Server::builder()
        .timeout(Duration::from_secs(30))
        .add_service(NodeServer::new(NodeService { app }))
        .serve(addr)
        .await
        .context("pairing service")
}

/// Answers agents looking for a master on the network.
pub async fn serve_discovery(app: Arc<App>, addr: std::net::SocketAddr) -> Result<()> {
    let sock = tokio::net::UdpSocket::bind(addr).await.with_context(|| format!("binding UDP {addr}"))?;
    let ca = blankonlabs_proto::pairing::ca_fingerprint(&app.pki.ca_pem);
    let name = crate::access::hostname();
    let mut buf = [0u8; 512];
    loop {
        let (n, from) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                log(format!("discovery: {e}"));
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if &buf[..n] != discovery::QUESTION {
            continue;
        }
        let answer = discovery::Answer {
            port: app.port,
            pair_port: addr.port(),
            pairing: app.current_pin().is_some(),
            ca: ca.clone(),
            name: name.clone(),
            admin_port: app.admin_port(),
        };
        let _ = sock.send_to(&answer.encode(), from).await;
    }
}

fn internal(e: anyhow::Error) -> Status {
    Status::internal(format!("{e:#}"))
}

/// A name for a new computer: its host name if that's usable and free, else
/// the next free "pc-NN" (also for generic names like "debian").
fn free_name(db: &crate::db::Db, hostname: &str) -> Result<String> {
    let host = hostname.split('.').next().unwrap_or("").to_ascii_lowercase();
    let generic = matches!(host.as_str(), "" | "localhost" | "debian" | "blankon" | "ubuntu");
    if !generic && crate::admin::valid_name(&host) && db.node_by_name(&host)?.is_none() {
        return Ok(host);
    }
    for i in 1..10_000 {
        let name = format!("pc-{i:02}");
        if db.node_by_name(&name)?.is_none() {
            return Ok(name);
        }
    }
    anyhow::bail!("no free name")
}

async fn next(inbound: &mut Streaming<PairMsg>) -> Result<pair_msg::Msg, Status> {
    match inbound.message().await? {
        Some(PairMsg { msg: Some(m) }) => Ok(m),
        _ => Err(Status::invalid_argument("pairing ended early")),
    }
}

async fn pair(app: Arc<App>, mut inbound: Streaming<PairMsg>, tx: mpsc::UnboundedSender<Result<PairReply, Status>>) -> Result<(), Status> {
    let pair_msg::Msg::Start(start) = next(&mut inbound).await? else {
        return Err(Status::invalid_argument("pairing must begin with start"));
    };
    let Some(pin) = app.current_pin() else {
        return Err(Status::failed_precondition(
            "no computers are being added right now: start adding computers in the BlankOn Labs app",
        ));
    };
    let (exchange, msg) = blankonlabs_proto::pairing::start(&pin.pin);
    let key = exchange.finish(&start.spake).map_err(Status::invalid_argument)?;
    let _ = tx.send(Ok(PairReply { reply: Some(pair_reply::Reply::Spake(msg)) }));

    let pair_msg::Msg::Finish(finish) = next(&mut inbound).await? else {
        return Err(Status::invalid_argument("expected finish"));
    };
    if !key.verify("agent", &[finish.csr_pem.as_bytes()], &finish.mac) {
        app.wrong_pin(&pin.pin);
        log(format!("wrong PIN from {}", start.facts.as_ref().map(|f| f.hostname.as_str()).unwrap_or("?")));
        return Err(Status::permission_denied("wrong PIN"));
    }
    Pki::check_csr(&finish.csr_pem).map_err(|e| Status::invalid_argument(e.to_string()))?;
    let facts = start.facts.unwrap_or_default();
    let node_id = uuid::Uuid::new_v4().to_string();
    let cert_pem = app.pki.sign_node(&finish.csr_pem, &node_id).map_err(internal)?;
    let name = {
        // Name and insert under one lock, so two computers can't take one name.
        let db = app.db();
        let name = free_name(&db, &facts.hostname).map_err(internal)?;
        db.add_node(&node_id, &name, &pin.room, &cert_pem, &facts).map_err(internal)?;
        name
    };
    app.joined_with_pin(&pin.pin);
    app.emit(event::Kind::Nodes);
    log(format!("{name} joined {} (host {})", pin.room, facts.hostname));
    let ca_pem = app.pki.ca_pem.clone();
    let mac = key.mac("master", &[node_id.as_bytes(), name.as_bytes(), pin.room.as_bytes(), cert_pem.as_bytes(), ca_pem.as_bytes()]);
    let done = PairDone { node_id, node_name: name, room: pin.room, cert_pem, ca_pem, master_port: u32::from(app.port), mac };
    let _ = tx.send(Ok(PairReply { reply: Some(pair_reply::Reply::Done(done)) }));
    Ok(())
}

#[tonic::async_trait]
impl Node for NodeService {
    type PairStream = Out<PairReply>;
    type SessionStream = Out<MasterMsg>;
    type FetchImageStream = Out<blankonlabs_proto::ImageChunk>;
    type FetchAgentStream = Out<blankonlabs_proto::ImageChunk>;

    /// An image stream file, from an offset, for nodes with a certificate.
    async fn fetch_agent(
        &self,
        req: Request<blankonlabs_proto::FetchAgentRequest>,
    ) -> Result<Response<Self::FetchAgentStream>, Status> {
        let node_id = req
            .peer_certs()
            .and_then(|certs| certs.first().and_then(|c| node_id_from_cert(c.as_ref())))
            .ok_or_else(|| Status::unauthenticated("client certificate required"))?;
        let name = match self.app.db().node(&node_id).map_err(internal)? {
            Some(n) => n.name,
            None => return Err(Status::permission_denied("unknown or revoked node")),
        };
        let prog = crate::agent_update::program(&self.app.agent_bin)
            .ok_or_else(|| Status::not_found("the master has no agent program"))?;
        if req.get_ref().sha256 != prog.sha256 {
            return Err(Status::failed_precondition("the master's agent changed meanwhile; it will send a new job"));
        }
        let data = std::fs::read(&prog.path).map_err(|e| Status::internal(e.to_string()))?;
        // The file may have changed between hashing and reading.
        let mut h = blankonlabs_proto::stream::Hasher::default();
        h.update(&data);
        if h.finish() != prog.sha256 {
            return Err(Status::unavailable("the master's agent is being replaced; try again"));
        }
        log(format!("{name} fetches the agent ({} bytes)", data.len()));
        let chunks: Vec<Result<blankonlabs_proto::ImageChunk, Status>> =
            data.chunks(256 * 1024).map(|c| Ok(blankonlabs_proto::ImageChunk { data: c.to_vec() })).collect();
        Ok(Response::new(Box::pin(tokio_stream::iter(chunks))))
    }

    async fn fetch_image(
        &self,
        req: Request<blankonlabs_proto::FetchImageRequest>,
    ) -> Result<Response<Self::FetchImageStream>, Status> {
        let node_id = req
            .peer_certs()
            .and_then(|certs| certs.first().and_then(|c| node_id_from_cert(c.as_ref())))
            .ok_or_else(|| Status::unauthenticated("client certificate required"))?;
        let name = match self.app.db().node(&node_id).map_err(internal)? {
            Some(n) => n.name,
            None => return Err(Status::permission_denied("unknown or revoked node")),
        };
        let r = req.into_inner();
        let stream = self
            .app
            .db()
            .stream(&r.stream)
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("no image stream {}", r.stream)))?;
        if r.offset > stream.size {
            return Err(Status::out_of_range("offset past the end"));
        }
        let mut file = std::fs::File::open(&stream.path)
            .map_err(|e| Status::not_found(format!("{}: {e}", stream.path)))?;
        log(format!("{name} fetches {} from byte {}", r.stream, r.offset));
        let (tx, rx) = mpsc::channel(8);
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek, SeekFrom};
            if let Err(e) = file.seek(SeekFrom::Start(r.offset)) {
                let _ = tx.blocking_send(Err(Status::internal(e.to_string())));
                return;
            }
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = blankonlabs_proto::ImageChunk { data: buf[..n].to_vec() };
                        if tx.blocking_send(Ok(chunk)).is_err() {
                            break; // the node went away
                        }
                    }
                    Err(e) => {
                        let _ = tx.blocking_send(Err(Status::internal(e.to_string())));
                        break;
                    }
                }
            }
        });
        Ok(Response::new(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))))
    }

    async fn pair(&self, req: Request<Streaming<PairMsg>>) -> Result<Response<Self::PairStream>, Status> {
        let app = self.app.clone();
        let inbound = req.into_inner();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            if let Err(st) = pair(app, inbound, tx.clone()).await {
                let _ = tx.send(Err(st));
            }
        });
        Ok(Response::new(Box::pin(UnboundedReceiverStream::new(rx))))
    }

    async fn session(
        &self,
        req: Request<Streaming<AgentMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let node_id = req
            .peer_certs()
            .and_then(|certs| certs.first().and_then(|c| node_id_from_cert(c.as_ref())))
            .ok_or_else(|| Status::unauthenticated("client certificate required"))?;
        let app = self.app.clone();
        let name = match app.db().node(&node_id).map_err(internal)? {
            Some(n) => n.name,
            None => return Err(Status::permission_denied("unknown or revoked node")),
        };

        let (tx, rx) = mpsc::unbounded_channel();
        let (serial, mut killed) = app.connect(&node_id, tx.clone(), req.local_addr());
        let from = req.remote_addr().map(|a| a.ip().to_canonical().to_string()).unwrap_or_default();
        log(format!("{name} connected"));
        let mut inbound = req.into_inner();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut killed => break,
                    m = inbound.message() => match m {
                        Ok(Some(m)) => {
                            if let Err(e) = handle(&app, &node_id, &tx, &from, m) {
                                log(format!("{name}: {e:#}"));
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            log(format!("{name}: {}", e.message()));
                            break;
                        }
                    }
                }
            }
            app.disconnect(&node_id, serial);
            let _ = app.db().node_seen(&node_id, None);
            app.emit(event::Kind::Nodes);
            log(format!("{name} disconnected"));
        });
        Ok(Response::new(Box::pin(UnboundedReceiverStream::new(rx))))
    }
}

/// `from`: the address the computer connected from.
fn handle(app: &App, node_id: &str, tx: &ToAgent, from: &str, m: AgentMsg) -> Result<()> {
    match m.msg {
        Some(agent_msg::Msg::Hello(h)) => {
            if h.protocol != PROTOCOL_VERSION {
                log(format!("{node_id} speaks protocol {}, we speak {PROTOCOL_VERSION}", h.protocol));
            }
            let mut facts = h.facts.unwrap_or_default();
            facts.address = from.to_string();
            let (name, room, stale) = {
                let db = app.db();
                db.node_seen(node_id, Some(&facts))?;
                let node = db.node(node_id)?.context("node vanished")?;
                (node.name, node.room, db.active_jobs(node_id)?)
            };
            // A job sent before the agent reconnected never reported back.
            for job in stale {
                app.db().set_job_state(job.id, JobState::Failed, "the node reconnected without reporting a result")?;
                app.emit(event::Kind::Jobs);
            }
            let welcome = master_msg::Msg::Welcome(Welcome { node_name: name, room });
            let _ = tx.send(Ok(MasterMsg { msg: Some(welcome) }));
            app.emit(event::Kind::Nodes);
            crate::agent_update::check(app, node_id)?;
            app.dispatch(node_id)?;
        }
        Some(agent_msg::Msg::Facts(mut facts)) => {
            facts.address = from.to_string();
            app.db().node_seen(node_id, Some(&facts))?;
            app.emit(event::Kind::Nodes);
            crate::agent_update::check(app, node_id)?;
            app.dispatch(node_id)?;
        }
        Some(agent_msg::Msg::JobUpdate(u)) => {
            let Some(job) = app.db().job(u.job_id)?.filter(|j| j.node_id == node_id) else {
                log(format!("{node_id} reported on job {}, which isn't its job", u.job_id));
                return Ok(());
            };
            // The agent repeats its last result after a reboot, in case it was
            // lost; a finished job keeps its first result.
            if job.state.is_done() {
                return Ok(());
            }
            let state = u.state();
            app.db().set_job_progress(u.job_id, state, &u.message, u.percent)?;
            log(format!("job {}: {} {}", u.job_id, state.short(), u.message));
            app.emit(event::Kind::Jobs);
            if state.is_done() {
                app.dispatch(node_id)?;
            }
        }
        None => {}
    }
    Ok(())
}
