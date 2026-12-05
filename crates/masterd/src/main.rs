//! labmasterd: the BlankOn Labs master daemon.
//!
//! Holds all state (SQLite), the lab CA, and the connections to every node.
//! Agents connect over TLS on port 7443; `labctl` and the desktop app talk to
//! it over a Unix socket.

mod admin;
mod agents;
mod app;
mod db;
mod pki;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "labmasterd", version, about = "BlankOn Labs master daemon")]
struct Cli {
    /// Where the database and the CA live.
    #[arg(long, global = true, default_value = "/var/lib/labmaster")]
    data_dir: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the lab CA and the master's certificate.
    Init {
        /// DNS names and IP addresses nodes use to reach the master. Repeatable.
        #[arg(long = "name", required = true)]
        names: Vec<String>,
    },
    /// Run the daemon.
    Serve {
        /// Address for agent connections.
        #[arg(long, default_value = "0.0.0.0:7443")]
        listen: String,
        /// Admin socket for labctl and the desktop app.
        #[arg(long, default_value = labproto::DEFAULT_SOCKET)]
        socket: PathBuf,
    },
}

#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("labmasterd: {e:#}");
        std::process::exit(1);
    }
}

async fn real_main() -> Result<()> {
    // ring, not aws-lc-rs: it builds for the static musl agent without a
    // musl C toolchain. rustls deprecates it for lacking post-quantum key
    // exchange; revisit when packaging.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("installing the TLS crypto provider"))?;
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init { names } => {
            pki::init(&cli.data_dir, &names)?;
            println!(
                "Created the lab CA and master certificate in {} for: {}",
                cli.data_dir.display(),
                names.join(", ")
            );
            Ok(())
        }
        Cmd::Serve { listen, socket } => serve(cli.data_dir, listen, socket).await,
    }
}

async fn serve(data_dir: PathBuf, listen: String, socket: PathBuf) -> Result<()> {
    let pki = pki::load(&data_dir)?;
    let db = db::Db::open(&data_dir.join("master.db"))?;
    let app = Arc::new(app::App::new(db, pki));

    let agents = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;

    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&socket);
    let admin = tokio::net::UnixListener::bind(&socket)
        .with_context(|| format!("binding {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o660))?;

    app::log(format!("agents: {listen}; admin socket: {}", socket.display()));
    let admin_router = admin::router(app.clone());
    tokio::select! {
        r = agents::serve(app.clone(), agents) => r,
        r = async { axum::serve(admin, admin_router).await.map_err(anyhow::Error::from) } => r,
        _ = tokio::signal::ctrl_c() => {
            app::log("shutting down");
            let _ = std::fs::remove_file(&socket);
            Ok(())
        }
    }
}
