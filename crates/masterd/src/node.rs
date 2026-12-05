//! The `Node` gRPC service agents call, over TLS on port 7443.
//!
//! - `Enroll`: a new node sends a token and a certificate request; the reply
//!   stream says Pending (with a code), then Approved or Rejected.
//! - `Session`: an enrolled node, identified by its client certificate, keeps
//!   this stream open; jobs go down it and results come back.
//!
//! Client certificates are optional at the TLS level (so `Enroll` works) and
//! required by `Session`.

use crate::app::{log, App, ToAgent};
use crate::pki::{node_id_from_cert, Pki};
use anyhow::{Context, Result};
use labproto::node_server::{Node, NodeServer};
use labproto::{
    agent_msg, enroll_reply, event, master_msg, AgentMsg, Approved, EnrollReply, EnrollRequest, JobState,
    MasterMsg, Pending, Rejected, Welcome, PROTOCOL_VERSION,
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

fn internal(e: anyhow::Error) -> Status {
    Status::internal(format!("{e:#}"))
}

/// A short code shown on the node's screen and in the app, e.g. "K7-4M".
fn new_code(app: &App) -> Result<String> {
    const ALPHABET: &[u8] = b"ACDEFHJKLMNPQRTUVWXY3479";
    loop {
        let bytes = uuid::Uuid::new_v4().into_bytes();
        let pick = |i: usize| ALPHABET[bytes[i] as usize % ALPHABET.len()] as char;
        let code = format!("{}{}-{}{}", pick(0), pick(1), pick(2), pick(3));
        if !app.db().code_taken(&code)? {
            return Ok(code);
        }
    }
}

fn reply(r: enroll_reply::Reply) -> Result<EnrollReply, Status> {
    Ok(EnrollReply { reply: Some(r) })
}

#[tonic::async_trait]
impl Node for NodeService {
    type EnrollStream = Out<EnrollReply>;
    type SessionStream = Out<MasterMsg>;

    async fn enroll(&self, req: Request<EnrollRequest>) -> Result<Response<Self::EnrollStream>, Status> {
        let app = self.app.clone();
        let req = req.into_inner();

        // Resume an earlier request, or start a new one.
        let existing = if req.request_id.is_empty() {
            None
        } else {
            app.db().enrollment(&req.request_id).map_err(internal)?
        };
        let id = match existing {
            Some(e) => e.id,
            None => {
                if !app.db().token_valid(&req.token).map_err(internal)? {
                    return Err(Status::permission_denied("invalid or expired token"));
                }
                Pki::check_csr(&req.csr_pem).map_err(|e| Status::invalid_argument(e.to_string()))?;
                let id = uuid::Uuid::new_v4().to_string();
                let code = new_code(&app).map_err(internal)?;
                let facts = req.facts.unwrap_or_default();
                app.db().add_enrollment(&id, &code, &req.csr_pem, &facts).map_err(internal)?;
                log(format!("enrollment request {code} from {}", facts.hostname));
                id
            }
        };

        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            app.enroll_waiting.lock().expect("waiting").insert(id.clone());
            app.emit(event::Kind::Enrollments);
            if let Err(e) = wait_for_decision(&app, &tx, &id).await {
                log(format!("enrollment {id}: {e:#}"));
                let _ = tx.send(Err(internal(e)));
            }
            app.enroll_waiting.lock().expect("waiting").remove(&id);
            app.emit(event::Kind::Enrollments);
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
        let (serial, mut killed) = app.connect(&node_id, tx.clone());
        log(format!("{name} connected"));
        let mut inbound = req.into_inner();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut killed => break,
                    m = inbound.message() => match m {
                        Ok(Some(m)) => {
                            if let Err(e) = handle(&app, &node_id, &tx, m) {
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

async fn wait_for_decision(
    app: &App,
    tx: &mpsc::UnboundedSender<Result<EnrollReply, Status>>,
    id: &str,
) -> Result<()> {
    let mut events = app.events.subscribe();
    let mut told_pending = false;
    loop {
        let e = app.db().enrollment(id)?.context("enrollment vanished")?;
        match e.state.as_str() {
            "approved" => {
                let node_id = e.node_id.context("approved without node")?;
                let (node_name, cert_pem) = {
                    let db = app.db();
                    let node = db.node(&node_id)?.context("approved node vanished")?;
                    (node.name, db.node_cert(&node_id)?)
                };
                let ca_pem = app.pki.ca_pem.clone();
                let _ = tx.send(reply(enroll_reply::Reply::Approved(Approved { node_id, node_name, cert_pem, ca_pem })));
                return Ok(());
            }
            "rejected" => {
                let reason = "rejected by an admin".to_string();
                let _ = tx.send(reply(enroll_reply::Reply::Rejected(Rejected { reason })));
                return Ok(());
            }
            _ if !told_pending => {
                let p = Pending { request_id: e.id.clone(), code: e.code.clone() };
                if tx.send(reply(enroll_reply::Reply::Pending(p))).is_err() {
                    return Ok(());
                }
                told_pending = true;
            }
            _ => {}
        }
        tokio::select! {
            _ = events.recv() => {}
            // The node went away; it can resume with its request id.
            _ = tx.closed() => return Ok(()),
        }
    }
}

fn handle(app: &App, node_id: &str, tx: &ToAgent, m: AgentMsg) -> Result<()> {
    match m.msg {
        Some(agent_msg::Msg::Hello(h)) => {
            if h.protocol != PROTOCOL_VERSION {
                log(format!("{node_id} speaks protocol {}, we speak {PROTOCOL_VERSION}", h.protocol));
            }
            let facts = h.facts.unwrap_or_default();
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
            app.dispatch(node_id)?;
        }
        Some(agent_msg::Msg::Facts(facts)) => {
            app.db().node_seen(node_id, Some(&facts))?;
            app.emit(event::Kind::Nodes);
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
            app.db().set_job_state(u.job_id, state, &u.message)?;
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
