//! Client for the master's admin socket, used by `blankonlabs-ctl` and the desktop app.
//! Speaks the `Admin` gRPC service over a Unix socket.

use anyhow::{Context, Result};
use hyper_util::rt::TokioIo;
use blankonlabs_proto::admin_client::AdminClient;
use blankonlabs_proto::{
    vm_action_request, CreateVmRequest, DisplayData, Event, Job, JobInfo, NodeInfo, NodeName, PinInfo, PinRequest,
    SetVmIsoRequest, SnapshotInfo, SnapshotRef, SubmitJobRequest, TakeSnapshotRequest, UpdateNodeRequest,
    VmActionRequest, VmInfo,
};
use std::path::PathBuf;
use tonic::transport::{Channel, Endpoint};

pub use tonic::Streaming;

#[derive(Clone)]
pub struct Client {
    inner: AdminClient<Channel>,
}

/// The master's message, or, when it gave none, what the code means.
fn status(s: tonic::Status) -> anyhow::Error {
    use tonic::Code;
    if !s.message().is_empty() && s.code() != Code::Unimplemented {
        return anyhow::anyhow!("{}", s.message());
    }
    let why = match s.code() {
        Code::Unimplemented => "The master is older than this program and can’t do this yet. \
                                Update BlankOn Labs on the master (sudo make install)."
            .to_string(),
        Code::Unavailable => "The master isn’t answering. Is blankonlabs-masterd running?".to_string(),
        Code::PermissionDenied => "Your account isn’t allowed to manage the labs.".to_string(),
        Code::DeadlineExceeded => "The master took too long to answer.".to_string(),
        c => format!("The master refused ({c:?}) without saying why."),
    };
    anyhow::anyhow!("{why}")
}

/// `$BLANKONLABS_MASTER_SOCKET`, or the default socket path.
pub fn default_socket() -> PathBuf {
    std::env::var("BLANKONLABS_MASTER_SOCKET").unwrap_or_else(|_| blankonlabs_proto::DEFAULT_SOCKET.into()).into()
}

/// Which nodes: names, a room, or both.
#[derive(Debug, Clone, Default)]
pub struct Target {
    pub nodes: Vec<String>,
    pub room: Option<String>,
}

impl Client {
    pub async fn connect(socket: impl Into<PathBuf>) -> Result<Client> {
        let socket: PathBuf = socket.into();
        let path = socket.clone();
        // The URI is unused; every connection goes to the socket.
        let channel = Endpoint::try_from("http://blankonlabs-master")?
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move { Ok::<_, std::io::Error>(TokioIo::new(tokio::net::UnixStream::connect(path).await?)) }
            }))
            .await
            .with_context(|| format!("connecting to the master at {} (is blankonlabs-masterd running?)", socket.display()))?;
        Ok(Client { inner: AdminClient::new(channel) })
    }

    pub async fn nodes(&self) -> Result<Vec<NodeInfo>> {
        Ok(self.inner.clone().list_nodes(blankonlabs_proto::Empty {}).await.map_err(status)?.into_inner().nodes)
    }

    pub async fn remove_node(&self, name: &str) -> Result<()> {
        self.inner.clone().remove_node(NodeName { name: name.into() }).await.map_err(status)?;
        Ok(())
    }

    /// Renames a room (lab) and everything that names it.
    pub async fn rename_room(&self, room: &str, new_name: &str) -> Result<()> {
        let req = blankonlabs_proto::RenameRoomRequest { room: room.into(), new_name: new_name.into() };
        self.inner.clone().rename_room(req).await.map_err(status)?;
        Ok(())
    }

    /// Renames a node and/or moves it; empty strings keep the current value.
    pub async fn update_node(&self, name: &str, new_name: &str, room: &str) -> Result<NodeInfo> {
        let req = UpdateNodeRequest { name: name.into(), new_name: new_name.into(), room: room.into() };
        Ok(self.inner.clone().update_node(req).await.map_err(status)?.into_inner())
    }

    /// Starts adding computers to `room` (replacing a running PIN).
    pub async fn start_pin(&self, room: &str, minutes: u32) -> Result<PinInfo> {
        Ok(self.inner.clone().start_pin(PinRequest { room: room.into(), minutes }).await.map_err(status)?.into_inner())
    }

    /// The running PIN, if any.
    pub async fn pin(&self) -> Result<Option<PinInfo>> {
        let p = self.inner.clone().get_pin(blankonlabs_proto::Empty {}).await.map_err(status)?.into_inner();
        Ok((!p.pin.is_empty()).then_some(p))
    }

    pub async fn stop_pin(&self) -> Result<()> {
        self.inner.clone().stop_pin(blankonlabs_proto::Empty {}).await.map_err(status)?;
        Ok(())
    }

    pub async fn jobs(&self) -> Result<Vec<JobInfo>> {
        Ok(self.inner.clone().list_jobs(blankonlabs_proto::Empty {}).await.map_err(status)?.into_inner().jobs)
    }

    pub async fn submit(&self, target: Target, job: Job) -> Result<Vec<JobInfo>> {
        let req = SubmitJobRequest { nodes: target.nodes, room: target.room.unwrap_or_default(), job: Some(job) };
        Ok(self.inner.clone().submit_job(req).await.map_err(status)?.into_inner().jobs)
    }

    // -------------------------------------------------------------- deploys

    pub async fn deploy(&self, req: blankonlabs_proto::DeployRequest) -> Result<blankonlabs_proto::DeployInfo> {
        Ok(self.inner.clone().deploy(req).await.map_err(status)?.into_inner())
    }

    /// Starts taking a named snapshot of a VM (it must be off): a copy of
    /// its disk and the next version to deploy.
    pub async fn save_version(&self, vm: &str, name: &str, replace: bool) -> Result<blankonlabs_proto::VersionInfo> {
        let req = blankonlabs_proto::SaveVersionRequest { vm: vm.into(), name: name.into(), replace };
        Ok(self.inner.clone().save_version(req).await.map_err(status)?.into_inner())
    }

    pub async fn delete_version(&self, vm: &str, version: u32) -> Result<()> {
        let req = blankonlabs_proto::VersionRef { vm: vm.into(), version };
        self.inner.clone().delete_version(req).await.map_err(status)?;
        Ok(())
    }

    /// Every VM's versions, newest first per VM.
    pub async fn versions(&self) -> Result<Vec<blankonlabs_proto::VersionInfo>> {
        Ok(self.inner.clone().list_versions(blankonlabs_proto::Empty {}).await.map_err(status)?.into_inner().versions)
    }

    /// Newest first.
    pub async fn deploys(&self) -> Result<Vec<blankonlabs_proto::DeployInfo>> {
        Ok(self.inner.clone().list_deploys(blankonlabs_proto::Empty {}).await.map_err(status)?.into_inner().deploys)
    }

    /// Stops a deploy that is still going on.
    pub async fn stop_deploy(&self, id: i64) -> Result<blankonlabs_proto::DeployInfo> {
        Ok(self.inner.clone().stop_deploy(blankonlabs_proto::DeployRef { id }).await.map_err(status)?.into_inner())
    }

    pub async fn check_deploy(&self, vm: &str) -> Result<blankonlabs_proto::DeployCheck> {
        Ok(self.inner.clone().check_deploy(blankonlabs_proto::VmName { name: vm.into() }).await.map_err(status)?.into_inner())
    }

    pub async fn go_back(&self, room: &str) -> Result<Vec<JobInfo>> {
        let req = blankonlabs_proto::GoBackRequest { room: room.into() };
        Ok(self.inner.clone().go_back(req).await.map_err(status)?.into_inner().jobs)
    }

    // -------------------------------------------------------------- teachers

    /// A new teacher and their connection file (JSON with their private key).
    pub async fn add_teacher(&self, name: &str, account: &str) -> Result<blankonlabs_proto::TeacherFile> {
        let req = blankonlabs_proto::AddTeacherRequest { name: name.into(), account: account.into() };
        Ok(self.inner.clone().add_teacher(req).await.map_err(status)?.into_inner())
    }

    pub async fn teachers(&self) -> Result<Vec<blankonlabs_proto::TeacherInfo>> {
        Ok(self.inner.clone().list_teachers(blankonlabs_proto::Empty {}).await.map_err(status)?.into_inner().teachers)
    }

    pub async fn remove_teacher(&self, name: &str) -> Result<()> {
        self.inner.clone().remove_teacher(blankonlabs_proto::TeacherName { name: name.into() }).await.map_err(status)?;
        Ok(())
    }

    // ------------------------------------------------------------------ VMs

    pub async fn vms(&self) -> Result<Vec<VmInfo>> {
        Ok(self.inner.clone().list_vms(blankonlabs_proto::Empty {}).await.map_err(status)?.into_inner().vms)
    }

    pub async fn create_vm(&self, req: CreateVmRequest) -> Result<VmInfo> {
        Ok(self.inner.clone().create_vm(req).await.map_err(status)?.into_inner())
    }

    pub async fn vm_action(&self, name: &str, action: vm_action_request::Action) -> Result<()> {
        let req = VmActionRequest { name: name.into(), action: action as i32 };
        self.inner.clone().vm_action(req).await.map_err(status)?;
        Ok(())
    }

    /// Attaches an install medium (empty path: ejects it); used at next start.
    pub async fn rename_vm(&self, name: &str, title: &str) -> Result<()> {
        let req = blankonlabs_proto::RenameVmRequest { name: name.into(), title: title.into() };
        self.inner.clone().rename_vm(req).await.map_err(status)?;
        Ok(())
    }

    pub async fn set_vm_iso(&self, name: &str, iso: &str) -> Result<()> {
        self.inner.clone().set_vm_iso(SetVmIsoRequest { name: name.into(), iso: iso.into() }).await.map_err(status)?;
        Ok(())
    }

    pub async fn take_snapshot(&self, vm: &str, label: &str) -> Result<SnapshotInfo> {
        let req = TakeSnapshotRequest { vm: vm.into(), label: label.into() };
        Ok(self.inner.clone().take_snapshot(req).await.map_err(status)?.into_inner())
    }

    pub async fn restore_snapshot(&self, vm: &str, id: &str) -> Result<()> {
        self.inner.clone().restore_snapshot(SnapshotRef { vm: vm.into(), id: id.into() }).await.map_err(status)?;
        Ok(())
    }

    pub async fn delete_snapshot(&self, vm: &str, id: &str) -> Result<()> {
        self.inner.clone().delete_snapshot(SnapshotRef { vm: vm.into(), id: id.into() }).await.map_err(status)?;
        Ok(())
    }

    /// The VM's screen as a VNC byte stream: returns one end of an in-memory
    /// pipe, pumped to and from the master by a background task.
    pub async fn vm_display(&self, vm: &str) -> Result<tokio::io::DuplexStream> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (ours, theirs) = tokio::io::duplex(256 * 1024);
        let (mut rd, mut wr) = tokio::io::split(ours);
        let (tx, rx) = tokio::sync::mpsc::channel::<DisplayData>(64);
        tx.send(DisplayData { vm: vm.into(), data: Vec::new() }).await.ok();
        let mut inbound = self
            .inner
            .clone()
            .vm_display(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .map_err(status)?
            .into_inner();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(DisplayData { vm: String::new(), data: buf[..n].to_vec() }).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        tokio::spawn(async move {
            while let Ok(Some(m)) = inbound.message().await {
                if wr.write_all(&m.data).await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
        });
        Ok(theirs)
    }

    /// Change notifications. The stream ends when the master goes away.
    pub async fn watch(&self) -> Result<Streaming<Event>> {
        Ok(self.inner.clone().watch(blankonlabs_proto::Empty {}).await.map_err(status)?.into_inner())
    }
}
