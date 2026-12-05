//! Client for the master's admin socket, used by `labctl` and the desktop app.
//! Speaks the `Admin` gRPC service over a Unix socket.

use anyhow::{Context, Result};
use hyper_util::rt::TokioIo;
use labproto::admin_client::AdminClient;
use labproto::{
    ApproveRequest, EnrollCode, EnrollmentInfo, Event, Job, JobInfo, NodeInfo, NodeName, SubmitJobRequest, Token,
    TokenRequest,
};
use std::path::PathBuf;
use tonic::transport::{Channel, Endpoint};

pub use tonic::Streaming;

#[derive(Clone)]
pub struct Client {
    inner: AdminClient<Channel>,
}

fn status(s: tonic::Status) -> anyhow::Error {
    anyhow::anyhow!("{}", s.message())
}

/// `$LABMASTER_SOCKET`, or the default socket path.
pub fn default_socket() -> PathBuf {
    std::env::var("LABMASTER_SOCKET").unwrap_or_else(|_| labproto::DEFAULT_SOCKET.into()).into()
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
        let channel = Endpoint::try_from("http://labmaster")?
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move { Ok::<_, std::io::Error>(TokioIo::new(tokio::net::UnixStream::connect(path).await?)) }
            }))
            .await
            .with_context(|| format!("connecting to the master at {} (is labmasterd running?)", socket.display()))?;
        Ok(Client { inner: AdminClient::new(channel) })
    }

    pub async fn nodes(&self) -> Result<Vec<NodeInfo>> {
        Ok(self.inner.clone().list_nodes(labproto::Empty {}).await.map_err(status)?.into_inner().nodes)
    }

    pub async fn remove_node(&self, name: &str) -> Result<()> {
        self.inner.clone().remove_node(NodeName { name: name.into() }).await.map_err(status)?;
        Ok(())
    }

    pub async fn enrollments(&self) -> Result<Vec<EnrollmentInfo>> {
        Ok(self.inner.clone().list_enrollments(labproto::Empty {}).await.map_err(status)?.into_inner().enrollments)
    }

    pub async fn approve(&self, code: &str, name: &str, room: &str) -> Result<NodeInfo> {
        let req = ApproveRequest { code: code.into(), name: name.into(), room: room.into() };
        Ok(self.inner.clone().approve(req).await.map_err(status)?.into_inner())
    }

    pub async fn reject(&self, code: &str) -> Result<()> {
        self.inner.clone().reject(EnrollCode { code: code.into() }).await.map_err(status)?;
        Ok(())
    }

    pub async fn create_token(&self, hours: u32) -> Result<Token> {
        Ok(self.inner.clone().create_token(TokenRequest { hours }).await.map_err(status)?.into_inner())
    }

    pub async fn jobs(&self) -> Result<Vec<JobInfo>> {
        Ok(self.inner.clone().list_jobs(labproto::Empty {}).await.map_err(status)?.into_inner().jobs)
    }

    pub async fn submit(&self, target: Target, job: Job) -> Result<Vec<JobInfo>> {
        let req = SubmitJobRequest { nodes: target.nodes, room: target.room.unwrap_or_default(), job: Some(job) };
        Ok(self.inner.clone().submit_job(req).await.map_err(status)?.into_inner().jobs)
    }

    /// Change notifications. The stream ends when the master goes away.
    pub async fn watch(&self) -> Result<Streaming<Event>> {
        Ok(self.inner.clone().watch(labproto::Empty {}).await.map_err(status)?.into_inner())
    }
}
