//! The TLS port agents connect to.
//!
//! - `/enroll`: a new node sends a token and a certificate request, and waits
//!   on the open WebSocket until an admin approves or rejects it.
//! - `/agent`: an enrolled node, identified by its client certificate, keeps
//!   this WebSocket open; jobs go down it and results come back.
//!
//! Client certificates are optional at the TLS level (so `/enroll` works) and
//! required by the `/agent` handler.

use crate::app::{log, App};
use crate::pki::{node_id_from_cert, Pki};
use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::service::TowerToHyperService;
use labproto::{AgentMsg, EnrollReply, EnrollRequest, Event, JobState, MasterMsg, PROTOCOL_VERSION};
use rustls::server::WebPkiClientVerifier;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Node id from the client certificate, if one was presented.
#[derive(Clone)]
struct Peer(Option<String>);

pub fn tls_config(pki: &Pki) -> Result<Arc<rustls::ServerConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(pki.ca_der.clone())?;
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
        .allow_unauthenticated()
        .build()?;
    let cfg = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![pki.server_cert.clone(), pki.ca_der.clone()], pki.server_key()?)?;
    Ok(Arc::new(cfg))
}

pub async fn serve(app: Arc<App>, listener: TcpListener) -> Result<()> {
    let acceptor = tokio_rustls::TlsAcceptor::from(tls_config(&app.pki)?);
    let router = Router::new()
        .route("/enroll", get(enroll))
        .route("/agent", get(agent))
        .with_state(app);
    loop {
        let (tcp, addr) = listener.accept().await?;
        let acceptor = acceptor.clone();
        let router = router.clone();
        tokio::spawn(async move {
            let tls = match acceptor.accept(tcp).await {
                Ok(t) => t,
                Err(e) => {
                    log(format!("TLS handshake with {addr} failed: {e}"));
                    return;
                }
            };
            let peer = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .and_then(|c| node_id_from_cert(c));
            let svc = TowerToHyperService::new(router.layer(Extension(Peer(peer))));
            let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(TokioIo::new(tls), svc)
                .await;
        });
    }
}

// -------------------------------------------------------------- enrollment

async fn enroll(State(app): State<Arc<App>>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| async move {
        if let Err(e) = enroll_session(app, socket).await {
            log(format!("enrollment session ended: {e:#}"));
        }
    })
}

async fn send_json<T: serde::Serialize>(ws: &mut WebSocket, v: &T) -> Result<()> {
    ws.send(Message::Text(serde_json::to_string(v)?.into())).await?;
    Ok(())
}

/// A short code shown on the node's screen and in the app, e.g. "K7-42".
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

async fn enroll_session(app: Arc<App>, mut ws: WebSocket) -> Result<()> {
    let req: EnrollRequest = match ws.recv().await {
        Some(Ok(Message::Text(t))) => serde_json::from_str(&t).context("bad enroll request")?,
        _ => return Ok(()),
    };

    // Resume an earlier request, or start a new one.
    let existing = match &req.request_id {
        Some(id) => app.db().enrollment(id)?,
        None => None,
    };
    let id = match existing {
        Some(e) => e.id,
        None => {
            if !app.db().token_valid(&req.token)? {
                return send_json(&mut ws, &EnrollReply::Rejected { reason: "invalid or expired token".into() }).await;
            }
            if let Err(e) = Pki::check_csr(&req.csr_pem) {
                return send_json(&mut ws, &EnrollReply::Rejected { reason: e.to_string() }).await;
            }
            let id = uuid::Uuid::new_v4().to_string();
            let code = new_code(&app)?;
            app.db().add_enrollment(&id, &code, &req.csr_pem, &req.facts)?;
            log(format!("enrollment request {code} from {}", req.facts.hostname));
            id
        }
    };

    app.enroll_waiting.lock().expect("waiting").insert(id.clone());
    app.emit(Event::EnrollmentsChanged);
    let result = wait_for_decision(&app, &mut ws, &id).await;
    app.enroll_waiting.lock().expect("waiting").remove(&id);
    app.emit(Event::EnrollmentsChanged);
    result
}

async fn wait_for_decision(app: &App, ws: &mut WebSocket, id: &str) -> Result<()> {
    let mut events = app.events.subscribe();
    let mut told_pending = false;
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    loop {
        let e = app.db().enrollment(id)?.context("enrollment vanished")?;
        match e.state.as_str() {
            "approved" => {
                let node_id = e.node_id.context("approved without node")?;
                let (name, cert) = {
                    let db = app.db();
                    let node = db.node(&node_id)?.context("approved node vanished")?;
                    let cert = db.node_cert(&node_id)?;
                    (node.name, cert)
                };
                return send_json(
                    ws,
                    &EnrollReply::Approved { node_id, node_name: name, cert_pem: cert, ca_pem: app.pki.ca_pem.clone() },
                )
                .await;
            }
            "rejected" => {
                return send_json(ws, &EnrollReply::Rejected { reason: "rejected by an admin".into() }).await;
            }
            _ if !told_pending => {
                send_json(ws, &EnrollReply::Pending { request_id: e.id.clone(), code: e.code.clone() }).await?;
                told_pending = true;
            }
            _ => {}
        }
        tokio::select! {
            _ = events.recv() => {}
            _ = ping.tick() => ws.send(Message::Ping(Vec::new().into())).await?,
            msg = ws.recv() => match msg {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Ok(()),
                _ => {}
            },
        }
    }
}

// ------------------------------------------------------------ agent channel

async fn agent(
    State(app): State<Arc<App>>,
    Extension(Peer(peer)): Extension<Peer>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(node_id) = peer else {
        return (StatusCode::UNAUTHORIZED, "client certificate required").into_response();
    };
    match app.db().node(&node_id) {
        Ok(Some(_)) => {}
        _ => return (StatusCode::FORBIDDEN, "unknown or revoked node").into_response(),
    }
    ws.on_upgrade(move |socket| async move {
        if let Err(e) = agent_session(app, node_id.clone(), socket).await {
            log(format!("node {node_id}: {e:#}"));
        }
    })
}

async fn agent_session(app: Arc<App>, node_id: String, ws: WebSocket) -> Result<()> {
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
    });
    let serial = app.connect(&node_id, tx.clone());
    let name = app.db().node(&node_id)?.map(|n| n.name).unwrap_or_default();
    log(format!("{name} connected"));

    let mut ping = tokio::time::interval(Duration::from_secs(15));
    let result: Result<()> = async {
        loop {
            tokio::select! {
                _ = ping.tick() => { let _ = tx.send(Message::Ping(Vec::new().into())); }
                msg = tokio::time::timeout(Duration::from_secs(45), stream.next()) => {
                    let msg = match msg {
                        Err(_) => anyhow::bail!("no response for 45 seconds"),
                        Ok(None) | Ok(Some(Err(_))) => return Ok(()),
                        Ok(Some(Ok(m))) => m,
                    };
                    match msg {
                        Message::Text(t) => handle_agent_msg(&app, &node_id, &t)?,
                        Message::Close(_) => return Ok(()),
                        _ => {}
                    }
                }
            }
        }
    }
    .await;

    app.disconnect(&node_id, serial);
    writer.abort();
    let _ = app.db().node_seen(&node_id, None);
    app.emit(Event::NodesChanged);
    log(format!("{name} disconnected"));
    result
}

fn handle_agent_msg(app: &App, node_id: &str, text: &str) -> Result<()> {
    let msg: AgentMsg = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(e) => {
            log(format!("ignoring message from {node_id}: {e}"));
            return Ok(());
        }
    };
    match msg {
        AgentMsg::Hello { protocol, facts } => {
            if protocol != PROTOCOL_VERSION {
                log(format!("{node_id} speaks protocol {protocol}, we speak {PROTOCOL_VERSION}"));
            }
            let (name, room, stale) = {
                let db = app.db();
                db.node_seen(node_id, Some(&facts))?;
                let node = db.node(node_id)?.context("node vanished")?;
                (node.name, node.room, db.active_jobs(node_id)?)
            };
            // A job sent before the agent reconnected never reported back.
            for job in stale {
                app.db().set_job_state(job.id, JobState::Failed, "the node reconnected without reporting a result")?;
                app.emit(Event::JobsChanged);
            }
            app.send(node_id, &MasterMsg::Welcome { node_name: name, room });
            app.emit(Event::NodesChanged);
            app.dispatch(node_id)?;
        }
        AgentMsg::Facts { facts } => {
            app.db().node_seen(node_id, Some(&facts))?;
            app.emit(Event::NodesChanged);
        }
        AgentMsg::JobUpdate { job_id, state, message } => {
            let belongs = app.db().job(job_id)?.is_some_and(|j| j.node_id == node_id);
            if !belongs {
                log(format!("{node_id} reported on job {job_id}, which isn't its job"));
                return Ok(());
            }
            app.db().set_job_state(job_id, state, &message)?;
            log(format!("job {job_id}: {} {message}", state.as_str()));
            app.emit(Event::JobsChanged);
            if state.is_done() {
                app.dispatch(node_id)?;
            }
        }
    }
    Ok(())
}
