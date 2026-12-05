//! labctl: command-line tool for the BlankOn Labs master.

use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};
use labclient::{Client, Target};
use labproto::{Job, JobInfo, JobState};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(name = "labctl", version, about = "Manage BlankOn Labs nodes")]
struct Cli {
    /// Master admin socket (default: $LABMASTER_SOCKET or /run/labmaster/labmaster.sock).
    #[arg(long, global = true)]
    socket: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List nodes.
    Nodes,
    /// Create an enrollment token and print what a node needs to enroll.
    Token {
        /// How long the token stays valid.
        #[arg(long, default_value_t = 24)]
        hours: u32,
        /// Also write the CA certificate to this file.
        #[arg(long)]
        ca_out: Option<String>,
    },
    /// List nodes waiting for approval.
    Pending,
    /// Approve a waiting node.
    Approve {
        /// The code shown on the node.
        code: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        room: String,
    },
    /// Reject a waiting node.
    Reject { code: String },
    /// Remove a node; its certificate stops working.
    Remove { name: String },
    /// Reset nodes' systems to an image (they reboot).
    Reset {
        #[command(flatten)]
        target: TargetArgs,
        #[arg(long, default_value = "local-baseline")]
        image: String,
        /// Wait for the jobs to finish.
        #[arg(long)]
        wait: bool,
    },
    /// Reboot nodes.
    Reboot {
        #[command(flatten)]
        target: TargetArgs,
        #[arg(long)]
        wait: bool,
    },
    /// Power nodes off.
    Poweroff {
        #[command(flatten)]
        target: TargetArgs,
    },
    /// Recent jobs.
    Jobs,
    /// Print changes as they happen.
    Watch,
}

#[derive(Args)]
struct TargetArgs {
    /// Node names.
    nodes: Vec<String>,
    /// Every node in a room.
    #[arg(long)]
    room: Option<String>,
}

impl TargetArgs {
    fn into_target(self) -> Result<Target> {
        if self.nodes.is_empty() && self.room.is_none() {
            bail!("give node names or --room");
        }
        Ok(Target { nodes: self.nodes, room: self.room })
    }
}

#[tokio::main]
async fn main() {
    // Exit quietly when output goes to a closed pipe (`labctl jobs | head`).
    // SAFETY: setting a signal disposition at startup, before other threads.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if let Err(e) = run().await {
        eprintln!("labctl: {e:#}");
        std::process::exit(1);
    }
}

fn ago(t: i64) -> String {
    if t == 0 {
        return "never".into();
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    match now - t {
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let socket = cli.socket.map(PathBuf::from).unwrap_or_else(labclient::default_socket);
    let c = Client::connect(socket).await?;
    match cli.cmd {
        Cmd::Nodes => {
            let nodes = c.nodes().await?;
            if nodes.is_empty() {
                println!("No nodes yet. Create a token with `labctl token` and enroll one.");
            }
            println!("{:<10} {:<8} {:<8} {:<14} {:<10} {:<10} USERS", "NAME", "ROOM", "STATE", "HOST", "ROOT", "PHASE");
            for n in nodes {
                let f = n.facts.clone().unwrap_or_default();
                let state = if n.online { "online".to_string() } else { format!("off {}", ago(n.last_seen)) };
                println!(
                    "{:<10} {:<8} {:<8} {:<14} {:<10} {:<10} {}",
                    n.name,
                    n.room,
                    state,
                    f.hostname,
                    f.root_subvol,
                    f.phase,
                    f.users.join(",")
                );
            }
        }
        Cmd::Token { hours, ca_out } => {
            let t = c.create_token(hours).await?;
            println!("Token: {}  (valid {hours}h)", t.token);
            match ca_out {
                Some(path) => {
                    std::fs::write(&path, &t.ca_pem)?;
                    println!("CA certificate written to {path}");
                }
                None => println!("Write the CA certificate to a file with --ca-out, and copy it to the node."),
            }
            let mut master = t.master_addresses.first().cloned().unwrap_or_else(|| "<master-address>".into());
            if t.master_port != 0 && t.master_port != u32::from(labproto::MASTER_PORT) {
                master = format!("{master}:{}", t.master_port);
            }
            println!("On the node: sudo labagent enroll --master {master} --token {} --ca <ca file>", t.token);
        }
        Cmd::Pending => {
            let list = c.enrollments().await?;
            if list.is_empty() {
                println!("No nodes waiting.");
            }
            for e in list {
                let f = e.facts.clone().unwrap_or_default();
                let macs: Vec<_> = f.links.iter().map(|l| l.mac.as_str()).collect();
                println!(
                    "{}  {:<14} {}  {}{}",
                    e.code,
                    f.hostname,
                    macs.join(","),
                    ago(e.created_at),
                    if e.waiting { "" } else { "  (node not connected)" }
                );
            }
        }
        Cmd::Approve { code, name, room } => {
            let n = c.approve(&code, &name, &room).await?;
            println!("Approved {code} as {} in room {}.", n.name, n.room);
        }
        Cmd::Reject { code } => {
            c.reject(&code).await?;
            println!("Rejected {code}.");
        }
        Cmd::Remove { name } => {
            c.remove_node(&name).await?;
            println!("Removed {name}.");
        }
        Cmd::Reset { target, image, wait } => {
            submit(&c, target.into_target()?, Job::reset_system(image), wait).await?;
        }
        Cmd::Reboot { target, wait } => submit(&c, target.into_target()?, Job::reboot(), wait).await?,
        Cmd::Poweroff { target } => submit(&c, target.into_target()?, Job::poweroff(), false).await?,
        Cmd::Jobs => {
            println!("{:<5} {:<10} {:<26} {:<11} MESSAGE", "ID", "NODE", "JOB", "STATE");
            for j in c.jobs().await? {
                println!(
                    "{:<5} {:<10} {:<26} {:<11} {}",
                    j.id,
                    j.node_name,
                    describe(&j),
                    j.state().short(),
                    j.message
                );
            }
        }
        Cmd::Watch => {
            let mut events = c.watch().await?;
            println!("Watching (Ctrl+C to stop)...");
            while let Some(e) = events.message().await? {
                println!("{:?} changed", e.kind());
            }
        }
    }
    Ok(())
}

fn describe(j: &JobInfo) -> String {
    j.job.as_ref().map(Job::describe).unwrap_or_default()
}

async fn submit(c: &Client, target: Target, job: Job, wait: bool) -> Result<()> {
    let jobs = c.submit(target, job).await?;
    for j in &jobs {
        println!("job {} for {}: {}", j.id, j.node_name, j.state().short());
    }
    if !wait {
        return Ok(());
    }
    let ids: Vec<i64> = jobs.iter().map(|j| j.id).collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    loop {
        let all = c.jobs().await?;
        let mine: Vec<_> = all.iter().filter(|j| ids.contains(&j.id)).collect();
        if mine.iter().all(|j| j.state().is_done()) {
            let mut failed = false;
            for j in mine {
                println!("job {} for {}: {} {}", j.id, j.node_name, j.state().short(), j.message);
                failed |= j.state() == JobState::Failed;
            }
            if failed {
                bail!("some jobs failed");
            }
            return Ok(());
        }
        if tokio::time::Instant::now() > deadline {
            bail!("timed out waiting for jobs");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
