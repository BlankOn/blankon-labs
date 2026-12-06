//! The `Admin` gRPC service for `labctl` and the desktop app, on a Unix socket.
//!
//! Access is controlled by the socket's file permissions (root and the
//! `labmaster` group). Per-teacher accounts and roles come later.

use crate::app::{ev, log, App};
use crate::db::{JobRow, Node};
use anyhow::Context;
use labproto::admin_server::{Admin, AdminServer};
use labproto::{
    event, ApproveRequest, EnrollCode, EnrollmentInfo, EnrollmentList, Event, JobInfo, JobList, NodeInfo, NodeList,
    NodeName, SubmitJobRequest, Token, TokenRequest,
};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

type Empty = labproto::Empty;
type Res<T> = Result<Response<T>, Status>;

pub struct AdminService {
    app: Arc<App>,
}

pub async fn serve(app: Arc<App>, listener: tokio::net::UnixListener) -> anyhow::Result<()> {
    tonic::transport::Server::builder()
        .add_service(AdminServer::with_interceptor(AdminService { app }, check_access))
        .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener))
        .await
        .context("admin service")
}

/// Only root and the labmaster group, by the caller's uid.
fn check_access(req: tonic::Request<()>) -> Result<tonic::Request<()>, Status> {
    let uid = req
        .extensions()
        .get::<tonic::transport::server::UdsConnectInfo>()
        .and_then(|i| i.peer_cred)
        .map(|c| c.uid());
    match uid {
        Some(uid) if crate::access::allowed(uid) => Ok(req),
        _ => Err(Status::permission_denied(format!("this account isn't in the {} group", crate::access::GROUP))),
    }
}

fn internal(e: anyhow::Error) -> Status {
    Status::internal(format!("{e:#}"))
}

pub fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
        && s.len() <= 32
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

pub fn valid_room(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= 40 && s.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_'))
}

fn node_info(app: &App, n: Node) -> NodeInfo {
    NodeInfo {
        online: app.is_online(&n.id),
        id: n.id,
        name: n.name,
        room: n.room,
        last_seen: n.last_seen.unwrap_or(0),
        facts: Some(n.facts),
    }
}

fn job_info(j: JobRow) -> JobInfo {
    JobInfo {
        id: j.id,
        node_id: j.node_id,
        node_name: j.node_name,
        job: Some(j.job),
        state: j.state as i32,
        message: j.message,
        created_at: j.created_at,
        updated_at: j.updated_at,
    }
}

#[tonic::async_trait]
impl Admin for AdminService {
    async fn list_nodes(&self, _: Request<Empty>) -> Res<NodeList> {
        let nodes = self.app.db().nodes().map_err(internal)?;
        Ok(Response::new(NodeList { nodes: nodes.into_iter().map(|n| node_info(&self.app, n)).collect() }))
    }

    async fn remove_node(&self, req: Request<NodeName>) -> Res<Empty> {
        let app = &self.app;
        let name = req.into_inner().name;
        let node = app
            .db()
            .node_by_name(&name)
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("no node {name}")))?;
        app.db().delete_node(&node.id).map_err(internal)?;
        app.kick(&node.id);
        log(format!("node {name} removed; its certificate is no longer accepted"));
        app.emit(event::Kind::Nodes);
        Ok(Response::new(Empty {}))
    }

    async fn list_enrollments(&self, _: Request<Empty>) -> Res<EnrollmentList> {
        let pending = self.app.db().pending_enrollments().map_err(internal)?;
        let waiting = self.app.enroll_waiting.lock().expect("waiting").clone();
        let enrollments = pending
            .into_iter()
            .map(|e| EnrollmentInfo {
                waiting: waiting.contains(&e.id),
                id: e.id,
                code: e.code,
                facts: Some(e.facts),
                created_at: e.created_at,
            })
            .collect();
        Ok(Response::new(EnrollmentList { enrollments }))
    }

    async fn approve(&self, req: Request<ApproveRequest>) -> Res<NodeInfo> {
        let app = &self.app;
        let req = req.into_inner();
        let (name, room) = (req.name.trim(), req.room.trim());
        if !valid_name(name) {
            return Err(Status::invalid_argument(
                "a name has 1-32 letters, digits, '.', '-' or '_', and starts with a letter or digit",
            ));
        }
        if !valid_room(room) {
            return Err(Status::invalid_argument("a room has 1-40 letters, digits, spaces, '.', '-' or '_'"));
        }
        let e = app
            .db()
            .enrollment_by_code(&req.code)
            .map_err(internal)?
            .filter(|e| e.state == "pending")
            .ok_or_else(|| Status::not_found(format!("no pending enrollment {}", req.code)))?;
        let node_id = uuid::Uuid::new_v4().to_string();
        let cert = app.pki.sign_node(&e.csr_pem, &node_id).map_err(internal)?;
        {
            let db = app.db();
            db.add_node(&node_id, name, room, &cert, &e.facts)
                .map_err(|e| Status::already_exists(e.to_string()))?;
            db.finish_enrollment(&e.id, "approved", Some(&node_id)).map_err(internal)?;
        }
        log(format!("enrollment {} approved as {name} in {room}", e.code));
        app.emit(event::Kind::Enrollments);
        app.emit(event::Kind::Nodes);
        let node = app.db().node(&node_id).map_err(internal)?.ok_or_else(|| Status::internal("node vanished"))?;
        Ok(Response::new(node_info(app, node)))
    }

    async fn reject(&self, req: Request<EnrollCode>) -> Res<Empty> {
        let code = req.into_inner().code;
        let e = self
            .app
            .db()
            .enrollment_by_code(&code)
            .map_err(internal)?
            .filter(|e| e.state == "pending")
            .ok_or_else(|| Status::not_found(format!("no pending enrollment {code}")))?;
        self.app.db().finish_enrollment(&e.id, "rejected", None).map_err(internal)?;
        log(format!("enrollment {} rejected", e.code));
        self.app.emit(event::Kind::Enrollments);
        Ok(Response::new(Empty {}))
    }

    async fn create_token(&self, req: Request<TokenRequest>) -> Res<Token> {
        let hours = req.into_inner().hours;
        if hours == 0 || hours > 24 * 30 {
            return Err(Status::invalid_argument("hours must be between 1 and 720"));
        }
        let token = uuid::Uuid::new_v4().simple().to_string();
        let expires_at = self.app.db().add_token(&token, hours).map_err(internal)?;
        Ok(Response::new(Token {
            token,
            expires_at,
            ca_pem: self.app.pki.ca_pem.clone(),
            master_addresses: self.app.pki.server_names(),
            master_port: u32::from(self.app.port),
        }))
    }

    async fn list_jobs(&self, _: Request<Empty>) -> Res<JobList> {
        let jobs = self.app.db().recent_jobs(200).map_err(internal)?;
        Ok(Response::new(JobList { jobs: jobs.into_iter().map(job_info).collect() }))
    }

    async fn submit_job(&self, req: Request<SubmitJobRequest>) -> Res<JobList> {
        let app = &self.app;
        let req = req.into_inner();
        let job = req
            .job
            .filter(|j| j.kind.is_some())
            .ok_or_else(|| Status::invalid_argument("no job given"))?;
        let mut targets: Vec<Node> = Vec::new();
        {
            let db = app.db();
            for name in &req.nodes {
                let n = db
                    .node_by_name(name)
                    .map_err(internal)?
                    .ok_or_else(|| Status::not_found(format!("no node {name}")))?;
                targets.push(n);
            }
            if !req.room.is_empty() {
                let in_room: Vec<Node> = db
                    .nodes()
                    .map_err(internal)?
                    .into_iter()
                    .filter(|n| n.room.eq_ignore_ascii_case(&req.room))
                    .collect();
                if in_room.is_empty() {
                    return Err(Status::not_found(format!("no nodes in room {}", req.room)));
                }
                targets.extend(in_room);
            }
        }
        targets.sort_by(|a, b| a.id.cmp(&b.id));
        targets.dedup_by(|a, b| a.id == b.id);
        if targets.is_empty() {
            return Err(Status::invalid_argument("no target: give node names or a room"));
        }

        let mut ids = Vec::new();
        for n in &targets {
            ids.push(app.db().add_job(&n.id, &job).map_err(internal)?);
            log(format!("job queued for {}: {}", n.name, job.describe()));
        }
        app.emit(event::Kind::Jobs);
        for n in &targets {
            app.dispatch(&n.id).map_err(internal)?;
        }
        let mut jobs = Vec::new();
        for id in ids {
            if let Some(j) = app.db().job(id).map_err(internal)? {
                jobs.push(job_info(j));
            }
        }
        Ok(Response::new(JobList { jobs }))
    }

    type WatchStream = Pin<Box<dyn Stream<Item = Result<Event, Status>> + Send>>;

    async fn watch(&self, _: Request<Empty>) -> Res<Self::WatchStream> {
        let mut rx = self.app.events.subscribe();
        let (tx, out) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let kind = match rx.recv().await {
                    Ok(k) => k,
                    // Fell behind: tell the client to reload everything.
                    Err(RecvError::Lagged(_)) => event::Kind::Unspecified,
                    Err(RecvError::Closed) => return,
                };
                if tx.send(Ok(ev(kind))).is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(out))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_rooms() {
        assert!(valid_name("pc-01") && valid_name("PC_2.a"));
        assert!(!valid_name("") && !valid_name("-pc") && !valid_name("pc 1") && !valid_name("a&b"));
        assert!(valid_room("Lab 1") && valid_room("ruang-2"));
        assert!(!valid_room("") && !valid_room("a<b>"));
    }
}
