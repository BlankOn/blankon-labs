//! The `Admin` gRPC service for `blankonlabs-ctl` and the desktop app.
//!
//! On a Unix socket: anyone may open it; each call is checked against the
//! caller's uid (root and the `blankonlabs-master` group). Over TCP + TLS (for the app
//! on other computers, e.g. Windows): only teachers' client certificates
//! from the lab CA that the master still knows (`AddTeacher`).

use crate::app::{ev, log, App};
use crate::db::{JobRow, Node};
use anyhow::Context;
use blankonlabs_proto::admin_server::{Admin, AdminServer};
use blankonlabs_proto::{
    event, Event, JobInfo, JobList, NodeInfo, NodeList, NodeName, PinInfo, PinRequest, SubmitJobRequest,
    UpdateNodeRequest,
};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

type Empty = blankonlabs_proto::Empty;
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

/// Who is calling, put into each request by the access checks.
#[derive(Debug, Clone)]
pub enum Caller {
    /// A local account on the admin socket.
    Local(u32),
    /// A teacher over TLS; `uid` is the local account they act as for file
    /// paths (None: that account no longer exists).
    Teacher { name: String, uid: Option<u32> },
}

/// Only root and the blankonlabs-master group, by the caller's uid.
fn check_access(mut req: tonic::Request<()>) -> Result<tonic::Request<()>, Status> {
    let uid = req
        .extensions()
        .get::<tonic::transport::server::UdsConnectInfo>()
        .and_then(|i| i.peer_cred)
        .map(|c| c.uid());
    match uid {
        Some(uid) if crate::access::allowed(uid) => {
            req.extensions_mut().insert(Caller::Local(uid));
            Ok(req)
        }
        _ => Err(Status::permission_denied(format!("this account isn't in the {} group", crate::access::GROUP))),
    }
}

/// Teachers over TLS: the certificate (already verified against the lab CA
/// by rustls) must be a teacher's, and that teacher not removed.
fn check_teacher(app: &App, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, Status> {
    let der = req
        .peer_certs()
        .and_then(|c| c.first().map(|c| c.as_ref().to_vec()))
        .ok_or_else(|| Status::unauthenticated("a teacher's certificate is needed (import the connection file)"))?;
    let name = crate::pki::teacher_from_cert(&der)
        .ok_or_else(|| Status::permission_denied("this certificate isn't a teacher's"))?;
    let db = app.db();
    let t = db
        .teacher_cert_ok(&name, &crate::pki::cert_fingerprint(&der))
        .map_err(internal)?
        .ok_or_else(|| {
            Status::permission_denied(format!(
                "the master no longer accepts this connection file for {name}; ask the lab admin for a new one"
            ))
        })?;
    let _ = db.touch_teacher(&name);
    drop(db);
    let uid = crate::access::uid_of(&t.account);
    req.extensions_mut().insert(Caller::Teacher { name, uid });
    Ok(req)
}

/// The Admin service over TCP + TLS for teachers' apps on other computers.
pub async fn serve_tls(app: Arc<App>, addr: std::net::SocketAddr) -> anyhow::Result<()> {
    use tonic::transport::{Certificate, Identity, ServerTlsConfig};
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(format!("{}{}", app.pki.server_pem, app.pki.ca_pem), &app.pki.server_key_pem))
        .client_ca_root(Certificate::from_pem(&app.pki.ca_pem));
    let check = {
        let app = app.clone();
        move |req| check_teacher(&app, req)
    };
    tonic::transport::Server::builder()
        .tls_config(tls)?
        .http2_keepalive_interval(Some(std::time::Duration::from_secs(15)))
        .http2_keepalive_timeout(Some(std::time::Duration::from_secs(20)))
        .add_service(AdminServer::with_interceptor(AdminService { app }, check))
        .serve(addr)
        .await
        .context("admin service (TLS)")
}

/// Only local accounts may manage teachers (a teacher can't make more).
fn local_only<T>(req: &Request<T>) -> Result<u32, Status> {
    match req.extensions().get::<Caller>() {
        Some(Caller::Local(uid)) => Ok(*uid),
        _ => Err(Status::permission_denied("only an account on the master can manage teachers")),
    }
}

/// The connection file a teacher imports into the app (JSON; see
/// windows/README.md). Holds the teacher's private key: hand it over like a
/// password.
fn connection_file(app: &App, teacher: &str, cert_pem: &str, key_pem: &str) -> String {
    let port = app.admin_port();
    let host = crate::access::hostname();
    let mut addresses: Vec<String> = app
        .pki
        .server_names()
        .into_iter()
        .filter(|n| n != blankonlabs_proto::MASTER_TLS_NAME && n != "localhost" && n != "127.0.0.1" && n != "::1")
        .map(|n| if n.contains(':') { format!("[{n}]:{port}") } else { format!("{n}:{port}") })
        .collect();
    addresses.push(format!("{host}.local:{port}"));
    serde_json::to_string_pretty(&serde_json::json!({
        "format": "blankonlabs-connection",
        "version": 1,
        "teacher": teacher,
        "master_name": host,
        "addresses": addresses,
        "admin_port": port,
        "ca_pem": app.pki.ca_pem,
        "cert_pem": cert_pem,
        "key_pem": key_pem,
    }))
    .unwrap_or_default()
}

/// A deleted VM's versions can't be sent any more: delete their stream files.
fn retire_versions(app: &App, vm: &str) {
    let images = match app.db().retire_versions(vm) {
        Ok(i) => i,
        Err(e) => return log(format!("retiring versions of {vm}: {e:#}")),
    };
    for image in images {
        for s in app.db().streams_of(&image).unwrap_or_default() {
            let _ = std::fs::remove_file(&s.path);
        }
    }
    let _ = app.db().prune_streams(&crate::deploy::images_dir(app));
    app.emit(blankonlabs_proto::event::Kind::Versions);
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

fn check_name(name: &str) -> Result<(), Status> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(Status::invalid_argument(
            "a name has 1-32 letters, digits, '.', '-' or '_', and starts with a letter or digit",
        ))
    }
}

fn check_room(room: &str) -> Result<(), Status> {
    if valid_room(room) {
        Ok(())
    } else {
        Err(Status::invalid_argument("a room has 1-40 letters, digits, spaces, '.', '-' or '_'"))
    }
}

/// The uid of the process on the other end of the admin socket.
fn caller<T>(req: &Request<T>) -> Option<u32> {
    match req.extensions().get::<Caller>()? {
        Caller::Local(uid) => Some(*uid),
        Caller::Teacher { uid, .. } => *uid,
    }
}

/// A file named by the caller, checked to be one they may read (empty: none).
fn user_file(uid: Option<u32>, path: &str) -> Result<Option<std::path::PathBuf>, Status> {
    if path.is_empty() {
        return Ok(None);
    }
    let p = std::path::PathBuf::from(path);
    if !p.is_absolute() {
        return Err(Status::invalid_argument(format!("{path}: give the full path")));
    }
    match uid {
        Some(uid) if crate::access::readable_by(uid, &p) => Ok(Some(p)),
        _ => Err(Status::permission_denied(format!("{path}: your account can't read this file"))),
    }
}

fn vm_err(e: anyhow::Error) -> Status {
    let msg = format!("{e:#}");
    if msg.contains("no VM named") {
        Status::not_found(msg)
    } else {
        Status::failed_precondition(msg)
    }
}

fn snapshot_info(s: crate::vm::SnapshotInfo) -> blankonlabs_proto::SnapshotInfo {
    blankonlabs_proto::SnapshotInfo {
        id: s.id,
        label: s.label,
        created: s.created,
        size_bytes: s.size_bytes,
        consistent: s.consistent,
    }
}

fn vm_info(v: crate::vm::VmInfo) -> blankonlabs_proto::VmInfo {
    use crate::vm::VmState as S;
    let state = match v.state {
        S::Off => blankonlabs_proto::VmState::Off,
        S::Starting => blankonlabs_proto::VmState::Starting,
        S::Running => blankonlabs_proto::VmState::Running,
        S::Paused => blankonlabs_proto::VmState::Paused,
        S::Stopping => blankonlabs_proto::VmState::Stopping,
    };
    blankonlabs_proto::VmInfo {
        name: v.name,
        title: v.title,
        state: state as i32,
        memory_mb: v.memory_mb,
        cpus: v.cpus,
        disk_gb: v.disk_gb,
        disk_used_bytes: v.disk_used_bytes,
        iso: v.iso.unwrap_or_default(),
        uefi: v.uefi,
        created: v.created,
        snapshots: v.snapshots.into_iter().map(snapshot_info).collect(),
        guest_agent: v.guest_agent,
        busy: v.busy,
    }
}

fn pin_info(p: Option<crate::app::Pin>) -> PinInfo {
    match p {
        Some(p) => PinInfo { pin: p.pin, room: p.room, expires_at: p.expires_at, added: p.added },
        None => PinInfo::default(),
    }
}

fn node_info(app: &App, n: Node) -> NodeInfo {
    NodeInfo {
        agent: crate::agent_update::status(app, &n) as i32,
        online: app.is_online(&n.id),
        id: n.id,
        name: n.name,
        room: n.room,
        last_seen: n.last_seen.unwrap_or(0),
        facts: Some(n.facts),
    }
}

fn deploy_info(d: crate::db::DeployRow) -> blankonlabs_proto::DeployInfo {
    use crate::db::DeployState as S;
    let state = match d.state {
        S::Saving => blankonlabs_proto::DeployState::Saving,
        S::Testing => blankonlabs_proto::DeployState::Testing,
        S::Sending => blankonlabs_proto::DeployState::Sending,
        S::Done => blankonlabs_proto::DeployState::Done,
        S::Failed => blankonlabs_proto::DeployState::Failed,
    };
    blankonlabs_proto::DeployInfo {
        id: d.id,
        vm: d.vm,
        version: d.version,
        image: d.image,
        rooms: d.rooms,
        state: state as i32,
        message: d.message,
        created_at: d.created_at,
        updated_at: d.updated_at,
        full_bytes: d.full_bytes,
        delta_bytes: d.delta_bytes,
        job_ids: d.job_ids,
        reboot_now: d.reboot_now,
        percent: d.percent,
        test_first: d.test_first,
        already_had: d.already_had,
    }
}

fn job_info(j: JobRow) -> JobInfo {
    JobInfo {
        id: j.id,
        node_id: j.node_id,
        node_name: j.node_name,
        job: Some(j.job),
        state: j.state as i32,
        message: blankonlabs_proto::settled_message(j.state, &j.message),
        created_at: j.created_at,
        updated_at: j.updated_at,
        percent: j.percent,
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

    async fn update_node(&self, req: Request<UpdateNodeRequest>) -> Res<NodeInfo> {
        let app = &self.app;
        let req = req.into_inner();
        let node = app
            .db()
            .node_by_name(&req.name)
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("no computer named {}", req.name)))?;
        let name = if req.new_name.trim().is_empty() { node.name.clone() } else { req.new_name.trim().to_string() };
        let room = if req.room.trim().is_empty() { node.room.clone() } else { req.room.trim().to_string() };
        check_name(&name)?;
        check_room(&room)?;
        app.db().update_node(&node.id, &name, &room).map_err(|e| Status::already_exists(e.to_string()))?;
        if name != node.name || room != node.room {
            log(format!("{} is now {name} in {room}", node.name));
            // The agent learns its new name and room when it reconnects.
            app.kick_quietly(&node.id);
        }
        app.emit(event::Kind::Nodes);
        let n = app.db().node(&node.id).map_err(internal)?.ok_or_else(|| Status::not_found("computer vanished"))?;
        Ok(Response::new(node_info(app, n)))
    }

    async fn rename_room(&self, req: Request<blankonlabs_proto::RenameRoomRequest>) -> Res<Empty> {
        let app = &self.app;
        let req = req.into_inner();
        let (room, new_name) = (req.room.trim().to_string(), req.new_name.trim().to_string());
        check_room(&new_name)?;
        let nodes = app.db().nodes().map_err(internal)?;
        if !nodes.iter().any(|n| n.room.eq_ignore_ascii_case(&room)) {
            return Err(Status::not_found(format!("there is no room named {room}")));
        }
        // Another room's name: refused, not merged (move computers one by one).
        if !new_name.eq_ignore_ascii_case(&room) && nodes.iter().any(|n| n.room.eq_ignore_ascii_case(&new_name)) {
            return Err(Status::already_exists(format!(
                "there is already a room named {new_name}; to put computers together, move them with Edit"
            )));
        }
        app.db().rename_room(&room, &new_name).map_err(internal)?;
        app.rename_pin_room(&room, &new_name);
        log(format!("room {room} is now {new_name}"));
        // The agents learn their new room when they reconnect.
        for n in nodes.iter().filter(|n| n.room.eq_ignore_ascii_case(&room)) {
            app.kick_quietly(&n.id);
        }
        app.emit(event::Kind::Nodes);
        app.emit(event::Kind::Pin);
        app.emit(event::Kind::Deploys);
        Ok(Response::new(Empty {}))
    }

    async fn start_pin(&self, req: Request<PinRequest>) -> Res<PinInfo> {
        let req = req.into_inner();
        let room = req.room.trim();
        check_room(room)?;
        let minutes = if req.minutes == 0 { 60 } else { req.minutes.min(24 * 60) };
        let pin = self.app.start_pin(room, minutes);
        log(format!("adding computers to {room} for {minutes} min"));
        Ok(Response::new(pin_info(Some(pin))))
    }

    async fn get_pin(&self, _: Request<Empty>) -> Res<PinInfo> {
        Ok(Response::new(pin_info(self.app.current_pin())))
    }

    async fn stop_pin(&self, _: Request<Empty>) -> Res<Empty> {
        self.app.stop_pin();
        Ok(Response::new(Empty {}))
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

    async fn deploy(&self, req: Request<blankonlabs_proto::DeployRequest>) -> Res<blankonlabs_proto::DeployInfo> {
        let r = req.into_inner();
        let d = crate::deploy::start(
            &self.app,
            crate::deploy::Request {
                vm: r.vm,
                version: r.version,
                rooms: r.rooms,
                reboot_now: r.reboot_now,
                test_first: r.test_first,
                remove_old: r.remove_old,
            },
        )
        .map_err(|e| Status::failed_precondition(format!("{e:#}")))?;
        Ok(Response::new(deploy_info(d)))
    }

    async fn list_deploys(&self, _req: Request<blankonlabs_proto::Empty>) -> Res<blankonlabs_proto::DeployList> {
        let rows = self.app.db().recent_deploys(50).map_err(internal)?;
        let mut deploys = Vec::new();
        for d in rows {
            deploys.push(deploy_info(crate::deploy::view(&self.app, d).map_err(internal)?));
        }
        Ok(Response::new(blankonlabs_proto::DeployList { deploys }))
    }

    async fn stop_deploy(&self, req: Request<blankonlabs_proto::DeployRef>) -> Res<blankonlabs_proto::DeployInfo> {
        let id = req.into_inner().id;
        let d = crate::deploy::stop(&self.app, id).map_err(|e| Status::failed_precondition(format!("{e:#}")))?;
        Ok(Response::new(deploy_info(d)))
    }

    async fn check_deploy(&self, req: Request<blankonlabs_proto::VmName>) -> Res<blankonlabs_proto::DeployCheck> {
        let name = req.into_inner().name;
        let hold = self
            .app
            .vms
            .hold(&name, "Checking its disk")
            .map_err(|e| Status::failed_precondition(format!("{e:#}")))?;
        let r = tokio::task::spawn_blocking(move || crate::capture::check(&hold.disk()))
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(match r {
            Ok(c) => blankonlabs_proto::DeployCheck { ok: true, problem: String::new(), subvolume: c.subvolume, os: c.os },
            Err(e) => blankonlabs_proto::DeployCheck { ok: false, problem: format!("{e:#}"), ..Default::default() },
        }))
    }

    async fn save_version(&self, req: Request<blankonlabs_proto::SaveVersionRequest>) -> Res<blankonlabs_proto::VersionInfo> {
        let r = req.into_inner();
        let v = crate::version::start(&self.app, &r.vm, &r.name, r.replace).map_err(|e| Status::failed_precondition(format!("{e:#}")))?;
        let nodes = self.app.db().nodes().map_err(internal)?;
        Ok(Response::new(crate::version::info(&self.app, v, &nodes)))
    }

    async fn delete_version(&self, req: Request<blankonlabs_proto::VersionRef>) -> Res<Empty> {
        let r = req.into_inner();
        crate::version::delete(&self.app, &r.vm, r.version)
            .await
            .map_err(|e| Status::failed_precondition(format!("{e:#}")))?;
        Ok(Response::new(Empty {}))
    }

    async fn list_versions(&self, _req: Request<Empty>) -> Res<blankonlabs_proto::VersionList> {
        let (rows, nodes) = {
            let db = self.app.db();
            (db.versions().map_err(internal)?, db.nodes().map_err(internal)?)
        };
        let versions = rows.into_iter().map(|v| crate::version::info(&self.app, v, &nodes)).collect();
        Ok(Response::new(blankonlabs_proto::VersionList { versions }))
    }

    async fn go_back(&self, req: Request<blankonlabs_proto::GoBackRequest>) -> Res<JobList> {
        let room = req.into_inner().room;
        let app = &self.app;
        let image = crate::deploy::previous_image(app, &room).map_err(|e| Status::failed_precondition(format!("{e:#}")))?;
        // A saved version: deploy it (computers that still have it only
        // switch). The computers' own baseline: reset to it.
        if let Some((vm, version)) = crate::deploy::version_of_image(app, &image).map_err(internal)? {
            let d = crate::deploy::start(
                app,
                crate::deploy::Request {
                    vm,
                    version,
                    rooms: vec![room.clone()],
                    reboot_now: true,
                    test_first: false,
                    remove_old: false,
                },
            )
            .map_err(|e| Status::failed_precondition(format!("{e:#}")))?;
            log(format!("{room}: going back to {image} (deploy {})", d.id));
            return Ok(Response::new(JobList { jobs: Vec::new() }));
        }
        let job = blankonlabs_proto::Job::reset_system(&image);
        let nodes: Vec<Node> = app
            .db()
            .nodes()
            .map_err(internal)?
            .into_iter()
            .filter(|n| n.room.eq_ignore_ascii_case(&room))
            .collect();
        let mut ids = Vec::new();
        for n in &nodes {
            ids.push(app.db().add_job(&n.id, &job).map_err(internal)?);
        }
        log(format!("{room}: going back to {image} on {} computers", nodes.len()));
        for n in &nodes {
            app.dispatch(&n.id).map_err(internal)?;
        }
        app.emit(blankonlabs_proto::event::Kind::Jobs);
        let db = app.db();
        let jobs = ids
            .into_iter()
            .filter_map(|id| db.job(id).ok().flatten())
            .map(job_info)
            .collect();
        Ok(Response::new(JobList { jobs }))
    }

    async fn add_teacher(&self, req: Request<blankonlabs_proto::AddTeacherRequest>) -> Res<blankonlabs_proto::TeacherFile> {
        let uid = local_only(&req)?;
        let r = req.into_inner();
        check_name(&r.name)?;
        let account = if r.account.is_empty() {
            crate::access::name_of(uid).ok_or_else(|| Status::internal("can't find your account's name"))?
        } else {
            crate::access::uid_of(&r.account)
                .ok_or_else(|| Status::invalid_argument(format!("there's no account named {} on the master", r.account)))?;
            r.account.clone()
        };
        let (cert_pem, key_pem) = self.app.pki.issue_teacher(&r.name).map_err(internal)?;
        let der = {
            use rustls_pki_types::pem::PemObject;
            rustls_pki_types::CertificateDer::from_pem_slice(cert_pem.as_bytes())
                .map_err(|e| Status::internal(e.to_string()))?
        };
        self.app
            .db()
            .add_teacher(&r.name, &account, &crate::pki::cert_fingerprint(&der))
            .map_err(|e| Status::already_exists(e.to_string()))?;
        let json = connection_file(&self.app, &r.name, &cert_pem, &key_pem);
        log(format!("teacher {} added (acts as {account})", r.name));
        Ok(Response::new(blankonlabs_proto::TeacherFile { name: r.name, json }))
    }

    async fn list_teachers(&self, req: Request<Empty>) -> Res<blankonlabs_proto::TeacherList> {
        local_only(&req)?;
        let teachers = self
            .app
            .db()
            .teachers()
            .map_err(internal)?
            .into_iter()
            .map(|t| blankonlabs_proto::TeacherInfo { name: t.name, account: t.account, created_at: t.created_at, last_seen: t.last_seen })
            .collect();
        Ok(Response::new(blankonlabs_proto::TeacherList { teachers }))
    }

    async fn remove_teacher(&self, req: Request<blankonlabs_proto::TeacherName>) -> Res<Empty> {
        local_only(&req)?;
        let name = req.into_inner().name;
        if !self.app.db().remove_teacher(&name).map_err(internal)? {
            return Err(Status::not_found(format!("no teacher named {name}")));
        }
        log(format!("teacher {name} removed"));
        Ok(Response::new(Empty {}))
    }

    async fn who_am_i(&self, req: Request<Empty>) -> Res<blankonlabs_proto::WhoAmIReply> {
        let who = match req.extensions().get::<Caller>() {
            Some(Caller::Local(uid)) => format!("local user {}", crate::access::name_of(*uid).unwrap_or_else(|| uid.to_string())),
            Some(Caller::Teacher { name, .. }) => format!("teacher {name}"),
            None => "unknown".into(),
        };
        Ok(Response::new(blankonlabs_proto::WhoAmIReply { who, master_name: crate::access::hostname() }))
    }

    type VmDisplayStream = Pin<Box<dyn Stream<Item = Result<blankonlabs_proto::DisplayData, Status>> + Send>>;

    async fn list_vms(&self, _: Request<Empty>) -> Res<blankonlabs_proto::VmList> {
        let vms = self.app.vms.list().map_err(vm_err)?;
        Ok(Response::new(blankonlabs_proto::VmList { vms: vms.into_iter().map(vm_info).collect() }))
    }

    async fn create_vm(&self, req: Request<blankonlabs_proto::CreateVmRequest>) -> Res<blankonlabs_proto::VmInfo> {
        let uid = caller(&req);
        let r = req.into_inner();
        let iso = user_file(uid, &r.iso)?;
        let import = user_file(uid, &r.import_path)?;
        let spec = crate::vm::NewVm {
            name: r.name.trim().to_string(),
            title: r.title.clone(),
            memory_mb: if r.memory_mb == 0 { 4096 } else { r.memory_mb },
            cpus: if r.cpus == 0 { 2 } else { r.cpus },
            disk_gb: if r.disk_gb == 0 { 40 } else { r.disk_gb },
            iso,
            import,
        };
        let v = self.app.vms.create(spec).await.map_err(vm_err)?;
        log(format!("VM {} ({}) created", v.title, v.name));
        Ok(Response::new(vm_info(v)))
    }

    async fn vm_action(&self, req: Request<blankonlabs_proto::VmActionRequest>) -> Res<Empty> {
        use blankonlabs_proto::vm_action_request::Action;
        let r = req.into_inner();
        let vms = &self.app.vms;
        match r.action() {
            Action::Start => vms.start(&r.name).await,
            Action::Shutdown => vms.shutdown(&r.name).await,
            Action::ForceOff => vms.force_off(&r.name).await,
            Action::Delete => vms.delete(&r.name).await,
            Action::Unspecified => return Err(Status::invalid_argument("no action")),
        }
        .map_err(vm_err)?;
        if r.action() == Action::Delete {
            retire_versions(&self.app, &r.name);
        }
        log(format!("VM {}: {:?}", r.name, r.action()));
        Ok(Response::new(Empty {}))
    }

    async fn set_vm_iso(&self, req: Request<blankonlabs_proto::SetVmIsoRequest>) -> Res<Empty> {
        let uid = caller(&req);
        let r = req.into_inner();
        let iso = user_file(uid, &r.iso)?;
        self.app.vms.set_iso(&r.name, iso).await.map_err(vm_err)?;
        Ok(Response::new(Empty {}))
    }

    async fn rename_vm(&self, req: Request<blankonlabs_proto::RenameVmRequest>) -> Res<Empty> {
        let r = req.into_inner();
        self.app.vms.rename(&r.name, &r.title).await.map_err(vm_err)?;
        log(format!("VM {} renamed to “{}”", r.name, r.title.trim()));
        Ok(Response::new(Empty {}))
    }

    async fn take_snapshot(&self, req: Request<blankonlabs_proto::TakeSnapshotRequest>) -> Res<blankonlabs_proto::SnapshotInfo> {
        let r = req.into_inner();
        let s = self.app.vms.snapshot(&r.vm, &r.label).await.map_err(vm_err)?;
        log(format!("VM {}: snapshot \"{}\"", r.vm, s.label));
        Ok(Response::new(snapshot_info(s)))
    }

    async fn restore_snapshot(&self, req: Request<blankonlabs_proto::SnapshotRef>) -> Res<Empty> {
        let r = req.into_inner();
        self.app.vms.restore(&r.vm, &r.id).await.map_err(vm_err)?;
        log(format!("VM {}: restored snapshot {}", r.vm, r.id));
        Ok(Response::new(Empty {}))
    }

    async fn delete_snapshot(&self, req: Request<blankonlabs_proto::SnapshotRef>) -> Res<Empty> {
        let r = req.into_inner();
        self.app.vms.delete_snapshot(&r.vm, &r.id).await.map_err(vm_err)?;
        Ok(Response::new(Empty {}))
    }

    async fn vm_display(&self, req: Request<tonic::Streaming<blankonlabs_proto::DisplayData>>) -> Res<Self::VmDisplayStream> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut inbound = req.into_inner();
        let first = inbound.message().await?.ok_or_else(|| Status::invalid_argument("name the VM first"))?;
        let sock = self.app.vms.display(&first.vm).await.map_err(vm_err)?;
        let (mut rd, mut wr) = sock.into_split();
        if !first.data.is_empty() {
            wr.write_all(&first.data).await.map_err(|e| Status::unavailable(e.to_string()))?;
        }
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<blankonlabs_proto::DisplayData, Status>>(64);
        // App -> VNC server.
        tokio::spawn(async move {
            while let Ok(Some(m)) = inbound.message().await {
                if wr.write_all(&m.data).await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
        });
        // VNC server -> app.
        tokio::spawn(async move {
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let m = blankonlabs_proto::DisplayData { vm: String::new(), data: buf[..n].to_vec() };
                        if tx.send(Ok(m)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Response::new(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))))
    }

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
