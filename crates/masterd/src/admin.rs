//! Admin API for `labctl` and the desktop app, on a Unix socket.
//!
//! Access is controlled by the socket's file permissions (root and the
//! `labmaster` group). Per-teacher accounts and roles come later.

use crate::app::{log, App};
use crate::db::{JobRow, Node};
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use labproto::{
    ApiError, ApproveRequest, EnrollmentView, Event, JobRequest, JobView, NodeView, TokenRequest, TokenView,
};
use std::sync::Arc;

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/nodes", get(list_nodes))
        .route("/nodes/{name}", delete(delete_node))
        .route("/enrollments", get(list_enrollments))
        .route("/enrollments/{code}/approve", post(approve))
        .route("/enrollments/{code}/reject", post(reject))
        .route("/tokens", post(create_token))
        .route("/jobs", get(list_jobs).post(create_jobs))
        .route("/events", get(events))
        .with_state(app)
}

struct ApiErr(StatusCode, String);

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

impl From<anyhow::Error> for ApiErr {
    fn from(e: anyhow::Error) -> Self {
        ApiErr(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

fn bad(msg: impl Into<String>) -> ApiErr {
    ApiErr(StatusCode::BAD_REQUEST, msg.into())
}

fn not_found(msg: impl Into<String>) -> ApiErr {
    ApiErr(StatusCode::NOT_FOUND, msg.into())
}

type ApiResult<T> = Result<Json<T>, ApiErr>;

fn node_view(app: &App, n: Node) -> NodeView {
    NodeView {
        online: app.is_online(&n.id),
        id: n.id,
        name: n.name,
        room: n.room,
        last_seen: n.last_seen,
        facts: n.facts,
    }
}

fn job_view(j: JobRow) -> JobView {
    JobView {
        id: j.id,
        node_id: j.node_id,
        node_name: j.node_name,
        job: j.job,
        state: j.state,
        message: j.message,
        created_at: j.created_at,
        updated_at: j.updated_at,
    }
}

async fn list_nodes(State(app): State<Arc<App>>) -> ApiResult<Vec<NodeView>> {
    let nodes = app.db().nodes()?;
    Ok(Json(nodes.into_iter().map(|n| node_view(&app, n)).collect()))
}

async fn delete_node(State(app): State<Arc<App>>, Path(name): Path<String>) -> ApiResult<()> {
    let node = app.db().node_by_name(&name)?.ok_or_else(|| not_found(format!("no node {name}")))?;
    app.db().delete_node(&node.id)?;
    app.kick(&node.id);
    log(format!("node {name} deleted; its certificate is no longer accepted"));
    app.emit(Event::NodesChanged);
    Ok(Json(()))
}

async fn list_enrollments(State(app): State<Arc<App>>) -> ApiResult<Vec<EnrollmentView>> {
    let pending = app.db().pending_enrollments()?;
    let waiting = app.enroll_waiting.lock().expect("waiting").clone();
    Ok(Json(
        pending
            .into_iter()
            .map(|e| EnrollmentView {
                waiting: waiting.contains(&e.id),
                id: e.id,
                code: e.code,
                facts: e.facts,
                created_at: e.created_at,
            })
            .collect(),
    ))
}

async fn approve(
    State(app): State<Arc<App>>,
    Path(code): Path<String>,
    Json(req): Json<ApproveRequest>,
) -> ApiResult<NodeView> {
    let name = req.name.trim();
    let room = req.room.trim();
    if name.is_empty() || room.is_empty() {
        return Err(bad("name and room are required"));
    }
    let e = app
        .db()
        .enrollment_by_code(&code)?
        .filter(|e| e.state == "pending")
        .ok_or_else(|| not_found(format!("no pending enrollment {code}")))?;
    let node_id = uuid::Uuid::new_v4().to_string();
    let cert = app.pki.sign_node(&e.csr_pem, &node_id)?;
    {
        let db = app.db();
        db.add_node(&node_id, name, room, &cert, &e.facts).map_err(|e| bad(e.to_string()))?;
        db.finish_enrollment(&e.id, "approved", Some(&node_id))?;
    }
    log(format!("enrollment {} approved as {name} in {room}", e.code));
    app.emit(Event::EnrollmentsChanged);
    app.emit(Event::NodesChanged);
    let node = app.db().node(&node_id)?.ok_or_else(|| not_found("node vanished"))?;
    Ok(Json(node_view(&app, node)))
}

async fn reject(State(app): State<Arc<App>>, Path(code): Path<String>) -> ApiResult<()> {
    let e = app
        .db()
        .enrollment_by_code(&code)?
        .filter(|e| e.state == "pending")
        .ok_or_else(|| not_found(format!("no pending enrollment {code}")))?;
    app.db().finish_enrollment(&e.id, "rejected", None)?;
    log(format!("enrollment {} rejected", e.code));
    app.emit(Event::EnrollmentsChanged);
    Ok(Json(()))
}

async fn create_token(State(app): State<Arc<App>>, Json(req): Json<TokenRequest>) -> ApiResult<TokenView> {
    if req.hours == 0 || req.hours > 24 * 30 {
        return Err(bad("hours must be between 1 and 720"));
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    let expires_at = app.db().add_token(&token, req.hours)?;
    Ok(Json(TokenView { token, expires_at, ca_pem: app.pki.ca_pem.clone() }))
}

async fn list_jobs(State(app): State<Arc<App>>) -> ApiResult<Vec<JobView>> {
    Ok(Json(app.db().recent_jobs(200)?.into_iter().map(job_view).collect()))
}

async fn create_jobs(State(app): State<Arc<App>>, Json(req): Json<JobRequest>) -> ApiResult<Vec<JobView>> {
    let mut targets: Vec<Node> = Vec::new();
    {
        let db = app.db();
        for name in &req.target.nodes {
            let n = db.node_by_name(name)?.ok_or_else(|| not_found(format!("no node {name}")))?;
            targets.push(n);
        }
        if let Some(room) = &req.target.room {
            let in_room: Vec<Node> =
                db.nodes()?.into_iter().filter(|n| n.room.eq_ignore_ascii_case(room)).collect();
            if in_room.is_empty() {
                return Err(not_found(format!("no nodes in room {room}")));
            }
            targets.extend(in_room);
        }
    }
    targets.sort_by(|a, b| a.id.cmp(&b.id));
    targets.dedup_by(|a, b| a.id == b.id);
    if targets.is_empty() {
        return Err(bad("no target: give node names or a room"));
    }

    let mut ids = Vec::new();
    for n in &targets {
        ids.push(app.db().add_job(&n.id, &req.job)?);
        log(format!("job queued for {}: {}", n.name, req.job.describe()));
    }
    app.emit(Event::JobsChanged);
    for n in &targets {
        app.dispatch(&n.id)?;
    }
    let mut views = Vec::new();
    for id in ids {
        if let Some(j) = app.db().job(id)? {
            views.push(job_view(j));
        }
    }
    Ok(Json(views))
}

async fn events(State(app): State<Arc<App>>, ws: WebSocketUpgrade) -> Response {
    let mut rx = app.events.subscribe();
    ws.on_upgrade(move |mut socket| async move {
        loop {
            tokio::select! {
                ev = rx.recv() => {
                    let ev = match ev {
                        Ok(ev) => ev,
                        // Fell behind: tell the client to reload everything.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Event::NodesChanged,
                        Err(_) => return,
                    };
                    let text = serde_json::to_string(&ev).expect("serializable");
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
                msg = socket.recv() => match msg {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                    _ => {}
                }
            }
        }
    })
}
