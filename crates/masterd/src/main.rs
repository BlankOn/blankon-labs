//! blankonlabs-masterd: the BlankOn Labs master daemon.
//!
//! Holds all state (SQLite), the lab CA, and the connections to every node.
//! Agents connect over gRPC + TLS on port 7443 and join (PIN pairing) and
//! find the master (UDP discovery) on port 7444; `blankonlabs-ctl` and the desktop app
//! use gRPC on a Unix socket, and teachers' apps on other computers use the
//! same service over TLS on port 7445. Images go by multicast, not over gRPC.

mod access;
mod admin;
mod agent_update;
mod app;
mod capture;
mod deploy;
mod db;
mod node;
mod pki;
mod version;
mod vm;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "blankonlabs-masterd", version, about = "BlankOn Labs master daemon")]
struct Cli {
    /// Where the database and the CA live.
    #[arg(long, global = true, default_value = "/var/lib/blankonlabs-master")]
    data_dir: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the lab CA and the master's certificate.
    Init {
        /// Extra DNS names or IP addresses for the master's certificate
        /// (agents use the name "blankonlabs-master", which is always included).
        #[arg(long = "name")]
        names: Vec<String>,
    },
    /// Set up this PC as the master: the lab CA (with this PC's addresses
    /// unless --name is given), the running service, and access for --user.
    /// Safe to run again.
    Setup {
        /// Account that may manage the labs (added to the blankonlabs-master group).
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
        /// Address for pairing (TCP) and discovery (UDP).
        #[arg(long, default_value = "0.0.0.0:7444")]
        pair_listen: std::net::SocketAddr,
        /// Admin socket for blankonlabs-ctl and the desktop app.
        #[arg(long, default_value = blankonlabs_proto::DEFAULT_SOCKET)]
        socket: PathBuf,
        /// Address of the Admin service over TLS for teachers' apps on other
        /// computers (`blankonlabs-ctl teacher add`). "off" to disable.
        #[arg(long, default_value = "0.0.0.0:7445")]
        admin_listen: String,
        /// The agent program to keep nodes updated to. Default: blankonlabs-agent
        /// next to blankonlabs-masterd.
        #[arg(long)]
        agent_binary: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("blankonlabs-masterd: {e:#}");
        std::process::exit(1);
    }
}

async fn real_main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init { names } => {
            pki::init(&cli.data_dir, &names)?;
            println!("Created the lab CA and master certificate in {}", cli.data_dir.display());
            Ok(())
        }
        Cmd::Setup { user, names } => access::setup(&cli.data_dir, user.as_deref(), names),
        Cmd::Serve { listen, pair_listen, socket, admin_listen, agent_binary } => {
            let admin_listen = match admin_listen.as_str() {
                "off" | "" => None,
                a => Some(a.parse().with_context(|| format!("--admin-listen {a}"))?),
            };
            serve(cli.data_dir, listen, pair_listen, socket, admin_listen, agent_binary).await
        }
    }
}

async fn serve(
    data_dir: PathBuf,
    listen: std::net::SocketAddr,
    pair_listen: std::net::SocketAddr,
    socket: PathBuf,
    admin_listen: Option<std::net::SocketAddr>,
    agent_binary: Option<PathBuf>,
) -> Result<()> {
    let pki = pki::load(&data_dir)?;
    let db = db::Db::open(&data_dir.join("master.db"))?;
    let vms = vm::Vms::new(&data_dir)?;
    db.fail_unfinished_saves()?;
    db.prune_streams(&data_dir.join("images"))?;
    let mut app = app::App::new(db, pki, listen.port(), vms.clone(), data_dir.clone());
    if let Some(p) = agent_binary {
        app.agent_bin = p;
    }
    match agent_update::program(&app.agent_bin) {
        Some(p) => app::log(format!("agents are kept at {} ({})", p.path.display(), &p.hex[..12])),
        None => app::log(format!("no agent program at {}: agents aren't updated", app.agent_bin.display())),
    }
    let app = Arc::new(app);
    // VM changes (including a VM powering off by itself) go to Watch.
    {
        let (app, mut changes) = (app.clone(), vms.subscribe());
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            while !matches!(changes.recv().await, Err(RecvError::Closed)) {
                app.emit(blankonlabs_proto::event::Kind::Vms);
            }
        });
    }

    watchdog(app.clone());

    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&socket);
    let admin = tokio::net::UnixListener::bind(&socket)
        .with_context(|| format!("binding {}", socket.display()))?;
    // Any local user may connect; admin.rs refuses those not in the
    // blankonlabs-master group (checked per connection, so no re-login is needed).
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;

    if let Some(a) = admin_listen {
        app.set_admin_port(a.port());
    }
    let admin_tls = {
        let app = app.clone();
        async move {
            match admin_listen {
                Some(a) => admin::serve_tls(app, a).await,
                None => std::future::pending().await,
            }
        }
    };
    app::log(format!(
        "agents: {listen}; pairing and discovery: {pair_listen}; admin socket: {}; teachers' apps: {}",
        socket.display(),
        admin_listen.map_or("off".to_string(), |a| a.to_string())
    ));
    tokio::select! {
        r = node::serve(app.clone(), listen) => r,
        r = node::serve_pairing(app.clone(), pair_listen) => r,
        r = node::serve_discovery(app.clone(), pair_listen) => r,
        r = admin::serve(app.clone(), admin) => r,
        r = admin_tls => r,
        _ = tokio::signal::ctrl_c() => {
            app::log("shutting down");
            let _ = std::fs::remove_file(&socket);
            Ok(())
        }
    }
}

/// How long the database lock or the task runtime may be unreachable before
/// the daemon gives up and restarts itself.
const STUCK_AFTER: std::time::Duration = std::time::Duration::from_secs(6);

/// Self-healing: a thread of its own (so it runs even when every task worker
/// is blocked) asks every two seconds whether the database lock can be taken
/// and whether tasks still run. If not for `STUCK_AFTER`, the daemon exits
/// and systemd starts it again a second later (Restart=on-failure); VMs keep
/// running across that and agents reconnect. While all is well it also
/// reports alive to systemd (WatchdogSec=), which covers this thread itself.
fn watchdog(app: Arc<app::App>) {
    let notify_socket = std::env::var_os("NOTIFY_SOCKET");
    let notify = move |msg: &str| {
        use std::os::unix::net::UnixDatagram;
        let Some(path) = &notify_socket else { return };
        let Ok(sock) = UnixDatagram::unbound() else { return };
        let _ = match path.as_encoded_bytes().strip_prefix(b"@") {
            Some(name) => {
                use std::os::linux::net::SocketAddrExt;
                match std::os::unix::net::SocketAddr::from_abstract_name(name) {
                    Ok(addr) => sock.send_to_addr(msg.as_bytes(), &addr),
                    Err(e) => Err(e),
                }
            }
            None => sock.send_to(msg.as_bytes(), path),
        };
    };
    notify("READY=1");
    let runtime = tokio::runtime::Handle::current();
    let spawned = std::thread::Builder::new().name("watchdog".into()).spawn(move || loop {
        let (tx, rx) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            let _ = tx.send(());
        });
        let stuck = if rx.recv_timeout(STUCK_AFTER).is_err() {
            Some("its tasks stopped running")
        } else if !app.db_reachable(STUCK_AFTER) {
            Some("its database lock is held and not let go")
        } else {
            None
        };
        if let Some(why) = stuck {
            app::log(format!("watchdog: the daemon is stuck ({why}); restarting it"));
            std::process::exit(70);
        }
        notify("WATCHDOG=1");
        std::thread::sleep(std::time::Duration::from_secs(2));
    });
    if let Err(e) = spawned {
        app::log(format!("watchdog: couldn't start ({e}); the daemon won't restart itself when stuck"));
    }
}
