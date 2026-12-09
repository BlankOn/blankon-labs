//! Client for the master's admin socket, used by `bblabsctl` and the desktop app.
//! Speaks the `Admin` gRPC service over a Unix socket.

use anyhow::{Context, Result};
use hyper_util::rt::TokioIo;
use bblabsproto::admin_client::AdminClient;
use bblabsproto::{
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
        Code::Unavailable => "The master isn’t answering. Is bblabsmasterd running?".to_string(),
        Code::PermissionDenied => "Your account isn’t allowed to manage the labs.".to_string(),
        Code::DeadlineExceeded => "The master took too long to answer.".to_string(),
        c => format!("The master refused ({c:?}) without saying why."),
    };
    anyhow::anyhow!("{why}")
}

/// `$BBLABSMASTER_SOCKET`, or the default socket path.
pub fn default_socket() -> PathBuf {
    std::env::var("BBLABSMASTER_SOCKET").unwrap_or_else(|_| bblabsproto::DEFAULT_SOCKET.into()).into()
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
        let channel = Endpoint::try_from("http://bblabsmaster")?
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move { Ok::<_, std::io::Error>(TokioIo::new(tokio::net::UnixStream::connect(path).await?)) }
            }))
            .await
            .with_context(|| format!("connecting to the master at {} (is bblabsmasterd running?)", socket.display()))?;
        Ok(Client { inner: AdminClient::new(channel) })
    }

    pub async fn nodes(&self) -> Result<Vec<NodeInfo>> {
        Ok(self.inner.clone().list_nodes(bblabsproto::Empty {}).await.map_err(status)?.into_inner().nodes)
    }

    pub async fn remove_node(&self, name: &str) -> Result<()> {
        self.inner.clone().remove_node(NodeName { name: name.into() }).await.map_err(status)?;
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
        let p = self.inner.clone().get_pin(bblabsproto::Empty {}).await.map_err(status)?.into_inner();
        Ok((!p.pin.is_empty()).then_some(p))
    }

    pub async fn stop_pin(&self) -> Result<()> {
        self.inner.clone().stop_pin(bblabsproto::Empty {}).await.map_err(status)?;
        Ok(())
    }

    pub async fn jobs(&self) -> Result<Vec<JobInfo>> {
        Ok(self.inner.clone().list_jobs(bblabsproto::Empty {}).await.map_err(status)?.into_inner().jobs)
    }

    pub async fn submit(&self, target: Target, job: Job) -> Result<Vec<JobInfo>> {
        let req = SubmitJobRequest { nodes: target.nodes, room: target.room.unwrap_or_default(), job: Some(job) };
        Ok(self.inner.clone().submit_job(req).await.map_err(status)?.into_inner().jobs)
    }

    // -------------------------------------------------------------- deploys

    pub async fn deploy(&self, req: bblabsproto::DeployRequest) -> Result<bblabsproto::DeployInfo> {
        Ok(self.inner.clone().deploy(req).await.map_err(status)?.into_inner())
    }

    /// Starts taking a named snapshot of a VM (it must be off): a copy of
    /// its disk and the next version to deploy.
    pub async fn save_version(&self, vm: &str, name: &str) -> Result<bblabsproto::VersionInfo> {
        let req = bblabsproto::SaveVersionRequest { vm: vm.into(), name: name.into() };
        Ok(self.inner.clone().save_version(req).await.map_err(status)?.into_inner())
    }

    pub async fn delete_version(&self, vm: &str, version: u32) -> Result<()> {
        let req = bblabsproto::VersionRef { vm: vm.into(), version };
        self.inner.clone().delete_version(req).await.map_err(status)?;
        Ok(())
    }

    /// Every VM's versions, newest first per VM.
    pub async fn versions(&self) -> Result<Vec<bblabsproto::VersionInfo>> {
        Ok(self.inner.clone().list_versions(bblabsproto::Empty {}).await.map_err(status)?.into_inner().versions)
    }

    /// Newest first.
    pub async fn deploys(&self) -> Result<Vec<bblabsproto::DeployInfo>> {
        Ok(self.inner.clone().list_deploys(bblabsproto::Empty {}).await.map_err(status)?.into_inner().deploys)
    }

    /// Stops a deploy that is still going on.
    pub async fn stop_deploy(&self, id: i64) -> Result<bblabsproto::DeployInfo> {
        Ok(self.inner.clone().stop_deploy(bblabsproto::DeployRef { id }).await.map_err(status)?.into_inner())
    }

    pub async fn check_deploy(&self, vm: &str) -> Result<bblabsproto::DeployCheck> {
        Ok(self.inner.clone().check_deploy(bblabsproto::VmName { name: vm.into() }).await.map_err(status)?.into_inner())
    }

    pub async fn go_back(&self, room: &str) -> Result<Vec<JobInfo>> {
        let req = bblabsproto::GoBackRequest { room: room.into() };
        Ok(self.inner.clone().go_back(req).await.map_err(status)?.into_inner().jobs)
    }

    // -------------------------------------------------------------- teachers

    /// A new teacher and their connection file (JSON with their private key).
    pub async fn add_teacher(&self, name: &str, account: &str) -> Result<bblabsproto::TeacherFile> {
        let req = bblabsproto::AddTeacherRequest { name: name.into(), account: account.into() };
        Ok(self.inner.clone().add_teacher(req).await.map_err(status)?.into_inner())
    }

    pub async fn teachers(&self) -> Result<Vec<bblabsproto::TeacherInfo>> {
        Ok(self.inner.clone().list_teachers(bblabsproto::Empty {}).await.map_err(status)?.into_inner().teachers)
    }

    pub async fn remove_teacher(&self, name: &str) -> Result<()> {
        self.inner.clone().remove_teacher(bblabsproto::TeacherName { name: name.into() }).await.map_err(status)?;
        Ok(())
    }

    // ------------------------------------------------------------------ VMs

    pub async fn vms(&self) -> Result<Vec<VmInfo>> {
        Ok(self.inner.clone().list_vms(bblabsproto::Empty {}).await.map_err(status)?.into_inner().vms)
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
        let req = bblabsproto::RenameVmRequest { name: name.into(), title: title.into() };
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
        Ok(self.inner.clone().watch(bblabsproto::Empty {}).await.map_err(status)?.into_inner())
    }
}
