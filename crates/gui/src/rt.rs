//! gRPC calls run on a tokio runtime in background threads; the GTK main
//! loop awaits their results without blocking.

use anyhow::{anyhow, Result};
use std::future::Future;
use std::sync::OnceLock;

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("starting the tokio runtime")
    })
}

/// Runs `f` on the tokio runtime; await the result from GTK code.
pub async fn run<F, T>(f: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    rt().spawn(f).await.map_err(|e| anyhow!("background task failed: {e}"))?
}

/// Starts `f` on the tokio runtime and returns at once.
pub fn spawn<F>(f: F) -> tokio::task::JoinHandle<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    rt().spawn(f)
}
