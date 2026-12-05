//! Client for the master's admin socket, used by `labctl` and the desktop app.

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use labproto::{
    ApiError, ApproveRequest, EnrollmentView, Event, Job, JobRequest, JobView, NodeView, Target, TokenRequest,
    TokenView,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::PathBuf;
use tokio::net::UnixStream;

#[derive(Clone)]
pub struct Client {
    socket: PathBuf,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Client {
        Client { socket: socket.into() }
    }

    /// `$LABMASTER_SOCKET`, or the default socket path.
    pub fn from_env() -> Client {
        Client::new(std::env::var("LABMASTER_SOCKET").unwrap_or_else(|_| labproto::DEFAULT_SOCKET.into()))
    }

    async fn connect(&self) -> Result<UnixStream> {
        UnixStream::connect(&self.socket)
            .await
            .with_context(|| format!("connecting to the master at {} (is labmasterd running?)", self.socket.display()))
    }

    async fn request<T: DeserializeOwned>(&self, method: Method, path: &str, body: Option<Vec<u8>>) -> Result<T> {
        let stream = self.connect().await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut req = Request::builder().method(method).uri(path).header("host", "labmaster");
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let req = req.body(Full::new(Bytes::from(body.unwrap_or_default())))?;
        let res = sender.send_request(req).await?;
        let status = res.status();
        let bytes = res.into_body().collect().await?.to_bytes();
        if !status.is_success() {
            match serde_json::from_slice::<ApiError>(&bytes) {
                Ok(e) => bail!("{}", e.error),
                Err(_) => bail!("{status}: {}", String::from_utf8_lossy(&bytes)),
            }
        }
        serde_json::from_slice(&bytes).with_context(|| format!("parsing the reply to {path}"))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(Method::GET, path, None).await
    }

    async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        self.request(Method::POST, path, Some(serde_json::to_vec(body)?)).await
    }

    pub async fn nodes(&self) -> Result<Vec<NodeView>> {
        self.get("/nodes").await
    }

    pub async fn delete_node(&self, name: &str) -> Result<()> {
        self.request(Method::DELETE, &format!("/nodes/{name}"), None).await
    }

    pub async fn enrollments(&self) -> Result<Vec<EnrollmentView>> {
        self.get("/enrollments").await
    }

    pub async fn approve(&self, code: &str, name: &str, room: &str) -> Result<NodeView> {
        self.post(
            &format!("/enrollments/{code}/approve"),
            &ApproveRequest { name: name.into(), room: room.into() },
        )
        .await
    }

    pub async fn reject(&self, code: &str) -> Result<()> {
        self.post(&format!("/enrollments/{code}/reject"), &()).await
    }

    pub async fn create_token(&self, hours: u32) -> Result<TokenView> {
        self.post("/tokens", &TokenRequest { hours }).await
    }

    pub async fn jobs(&self) -> Result<Vec<JobView>> {
        self.get("/jobs").await
    }

    pub async fn run_job(&self, target: Target, job: Job) -> Result<Vec<JobView>> {
        self.post("/jobs", &JobRequest { target, job }).await
    }

    /// Change notifications. The stream ends when the master goes away.
    pub async fn events(&self) -> Result<impl Stream<Item = Event>> {
        let stream = self.connect().await?;
        let (ws, _) = tokio_tungstenite::client_async("ws://labmaster/events", stream).await?;
        Ok(ws.filter_map(|m| async move {
            match m {
                Ok(tokio_tungstenite::tungstenite::Message::Text(t)) => serde_json::from_str(&t).ok(),
                _ => None,
            }
        }))
    }
}
