//! labmasterd: the BlankOn Labs master daemon.
//!
//! Holds all state (SQLite), the lab CA, and the connections to every node.
//! Agents connect over gRPC + TLS on port 7443; `labctl` and the desktop app
//! use gRPC on a Unix socket. Images go by multicast, not over gRPC.

mod access;
mod admin;
mod app;
mod db;
mod node;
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
    /// Set up this PC as the master: the lab CA (with this PC's addresses
    /// unless --name is given), the running service, and access for --user.
    /// Safe to run again.
    Setup {
        /// Account that may manage the labs (added to the labmaster group).
        #[arg(long)]
        user: Option<String>,
        /// Addresses for the CA, if it doesn't exist yet. Default: detected.
        #[arg(long = "name")]
        names: Vec<String>,
    },
    /// Run the daemon.
    Serve {
        /// Address for agent connections.
        #[arg(long, default_value = "0.0.0.0:7443")]
        listen: std::net::SocketAddr,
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
        Cmd::Setup { user, names } => access::setup(&cli.data_dir, user.as_deref(), names),
        Cmd::Serve { listen, socket } => serve(cli.data_dir, listen, socket).await,
    }
}

async fn serve(data_dir: PathBuf, listen: std::net::SocketAddr, socket: PathBuf) -> Result<()> {
    let pki = pki::load(&data_dir)?;
    let db = db::Db::open(&data_dir.join("master.db"))?;
    let app = Arc::new(app::App::new(db, pki, listen.port()));

    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&socket);
    let admin = tokio::net::UnixListener::bind(&socket)
        .with_context(|| format!("binding {}", socket.display()))?;
    // Any local user may connect; admin.rs refuses those not in the
    // labmaster group (checked per connection, so no re-login is needed).
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;

    app::log(format!("agents: {listen}; admin socket: {}", socket.display()));
    tokio::select! {
        r = node::serve(app.clone(), listen) => r,
        r = admin::serve(app.clone(), admin) => r,
        _ = tokio::signal::ctrl_c() => {
            app::log("shutting down");
            let _ = std::fs::remove_file(&socket);
            Ok(())
        }
    }
}
