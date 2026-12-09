//! blankonlabs-ctl: command-line tool for the BlankOn Labs master.

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use blankonlabs_client::{Client, Target};
use blankonlabs_proto::{Job, JobInfo, JobState};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(name = "blankonlabs-ctl", version, about = "Manage BlankOn Labs nodes")]
struct Cli {
    /// Master admin socket (default: $BLANKONLABS_MASTER_SOCKET or /run/blankonlabs-master/blankonlabs-master.sock).
    #[arg(long, global = true)]
    socket: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List nodes.
    Nodes,
    /// Start adding computers to a room: prints the PIN to enter on them.
    Add {
        #[arg(long)]
        room: String,
        /// How long the PIN works.
        #[arg(long, default_value_t = 60)]
        minutes: u32,
    },
    /// Show the running PIN, or stop it with --stop.
    Pin {
        #[arg(long)]
        stop: bool,
    },
    /// Rename a computer and/or move it to another room.
    Edit {
        name: String,
        #[arg(long = "name")]
        new_name: Option<String>,
        #[arg(long)]
        room: Option<String>,
    },
    /// Rename a room (lab); its computers and deploy history follow.
    RenameRoom { room: String, new_name: String },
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
    /// List virtual machines.
    Vms,
    /// Manage a virtual machine.
    Vm {
        #[command(subcommand)]
        cmd: VmCmd,
    },
    /// Save a VM as the next image version and send it to rooms. The VM
    /// must be off.
    /// Take a named snapshot of a VM (it must be off): a copy of its disk to
    /// restore, and the next version to deploy.
    Save {
        vm: String,
        /// The snapshot's name, e.g. "Added GIMP".
        name: String,
        /// Replace the VM's snapshot with this name, if it has one (deleted
        /// once the new one is saved).
        #[arg(long)]
        replace: bool,
        /// Wait until it is saved.
        #[arg(long)]
        wait: bool,
    },
    /// Delete a saved version from the master (computers keep theirs).
    DeleteVersion { vm: String, version: u32 },
    /// Saved versions of VMs.
    Versions {
        /// Only this VM's.
        vm: Option<String>,
    },
    /// Send a saved version of a VM to rooms; computers that have it only switch.
    Deploy {
        vm: String,
        /// Which version (default: the newest saved one).
        #[arg(long, default_value_t = 0)]
        version: u32,
        /// Room to deploy to (repeatable).
        #[arg(long = "room", required = true)]
        rooms: Vec<String>,
        /// Restart the computers now (default: they switch at their next restart).
        #[arg(long)]
        now: bool,
        /// Try it on one computer first; the rest once it is back.
        #[arg(long)]
        test_first: bool,
        /// Computers delete their older versions of the VM before receiving,
        /// to make room (going back then means receiving them again).
        #[arg(long)]
        remove_old: bool,
        /// Wait until every online computer has it.
        #[arg(long)]
        wait: bool,
    },
    /// Recent deploys.
    Deploys,
    /// Stop a deploy that is still going on (its number is in `deploys`).
    StopDeploy { id: i64 },
    /// Whether a VM can be deployed (it must be off).
    CheckDeploy { vm: String },
    /// Put a room back on the image it ran before its last deploy.
    GoBack {
        #[arg(long)]
        room: String,
    },
    /// Print changes as they happen.
    Watch,
    /// Teachers using the app from another computer (e.g. the Windows app).
    #[command(subcommand)]
    Teacher(TeacherCmd),
}

#[derive(Subcommand)]
enum TeacherCmd {
    /// Add a teacher and write their connection file, to import into the
    /// app. The file holds their key: hand it over like a password.
    Add {
        name: String,
        /// Where to write the connection file.
        #[arg(long)]
        out: PathBuf,
        /// Local account whose file permissions the teacher gets for ISO and
        /// disk paths on the master. Default: yours.
        #[arg(long, default_value = "")]
        account: String,
    },
    /// List teachers.
    List,
    /// Remove a teacher: their connection file stops working at once.
    Remove { name: String },
}

#[derive(Subcommand)]
enum VmCmd {
    /// Change the name people see of a VM (its id stays).
    Rename { vm: String, name: String },
    /// Create a VM from an installer ISO, an existing disk image, or blank.
    /// The name may have spaces ("Lab Komputer 1"); its id is made from it.
    Create {
        name: String,
        /// The id (letters, digits, '.', '_', '-'), instead of one made from the name.
        #[arg(long)]
        id: Option<String>,
        #[arg(long, conflicts_with = "import")]
        iso: Option<PathBuf>,
        #[arg(long)]
        import: Option<PathBuf>,
        /// Memory in GB.
        #[arg(long, default_value_t = 4)]
        memory: u32,
        #[arg(long, default_value_t = 2)]
        cpus: u32,
        /// Disk size in GB.
        #[arg(long, default_value_t = 40)]
        disk: u32,
    },
    Start { name: String },
    /// ACPI shutdown, like pressing the power button.
    Shutdown { name: String },
    /// Like pulling the plug.
    Off { name: String },
    Delete { name: String },
    /// Attach an installer ISO (used at the next start); without --iso, eject.
    Iso {
        name: String,
        #[arg(long)]
        iso: Option<PathBuf>,
    },
    /// Save the disk as it is now.
    Snapshot { name: String, label: String },
    /// Go back to a snapshot (the VM must be off).
    Restore { name: String, id: String },
    /// Delete a snapshot.
    Forget { name: String, id: String },
}

fn abs(p: Option<PathBuf>) -> Result<String> {
    Ok(match p {
        Some(p) => std::path::absolute(&p)?.to_string_lossy().into_owned(),
        None => String::new(),
    })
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
    // Exit quietly when output goes to a closed pipe (`blankonlabs-ctl jobs | head`).
    // SAFETY: setting a signal disposition at startup, before other threads.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if let Err(e) = run().await {
        eprintln!("blankonlabs-ctl: {e:#}");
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

fn print_pin(p: &blankonlabs_proto::PinInfo) {
    let left = (p.expires_at - SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)) / 60;
    println!("Adding computers to {}: PIN {}  ({} added, {left} min left)", p.room, p.pin, p.added);
    println!("On each computer: sudo blankonlabs-agent enroll --pin {}", p.pin);
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let socket = cli.socket.map(PathBuf::from).unwrap_or_else(blankonlabs_client::default_socket);
    let c = Client::connect(socket).await?;
    match cli.cmd {
        Cmd::Nodes => {
            let nodes = c.nodes().await?;
            if nodes.is_empty() {
                println!("No nodes yet. Start adding computers with `blankonlabs-ctl add --room <room>`.");
            }
            println!(
                "{:<10} {:<8} {:<8} {:<14} {:<10} {:<10} {:<14} {:<9} USERS",
                "NAME", "ROOM", "STATE", "HOST", "ROOT", "PHASE", "IMAGE", "AGENT"
            );
            for n in nodes {
                let f = n.facts.clone().unwrap_or_default();
                let state = if n.online { "online".to_string() } else { format!("off {}", ago(n.last_seen)) };
                let agent = match n.agent() {
                    blankonlabs_proto::AgentStatus::Current => "current",
                    blankonlabs_proto::AgentStatus::Updating => "updating",
                    blankonlabs_proto::AgentStatus::Outdated => "outdated",
                    blankonlabs_proto::AgentStatus::TooOld => "too old",
                    blankonlabs_proto::AgentStatus::Unspecified => "-",
                };
                println!(
                    "{:<10} {:<8} {:<8} {:<14} {:<10} {:<10} {:<14} {:<9} {}",
                    n.name,
                    n.room,
                    state,
                    f.hostname,
                    f.root_subvol,
                    f.phase,
                    if f.system_image.is_empty() { "-" } else { &f.system_image },
                    agent,
                    f.users.join(",")
                );
            }
        }
        Cmd::Add { room, minutes } => {
            let p = c.start_pin(&room, minutes).await?;
            print_pin(&p);
        }
        Cmd::Pin { stop: true } => {
            c.stop_pin().await?;
            println!("Stopped adding computers.");
        }
        Cmd::Pin { stop: false } => match c.pin().await? {
            Some(p) => print_pin(&p),
            None => println!("Not adding computers. Start with `blankonlabs-ctl add --room <room>`."),
        },
        Cmd::RenameRoom { room, new_name } => {
            c.rename_room(&room, &new_name).await?;
            println!("{room} is now {new_name}.");
        }
        Cmd::Edit { name, new_name, room } => {
            if new_name.is_none() && room.is_none() {
                bail!("give --name and/or --room");
            }
            let n = c.update_node(&name, new_name.as_deref().unwrap_or(""), room.as_deref().unwrap_or("")).await?;
            println!("{name} is now {} in {}.", n.name, n.room);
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
        Cmd::Vms => {
            let vms = c.vms().await?;
            if vms.is_empty() {
                println!("No virtual machines. Create one with `blankonlabs-ctl vm create`.");
            }
            for v in vms {
                println!(
                    "{:<16} {:<9} {} MB, {} CPU, {} GB disk ({:.1} GB used){}",
                    v.name,
                    format!("{:?}", v.state()).to_lowercase(),
                    v.memory_mb,
                    v.cpus,
                    v.disk_gb,
                    v.disk_used_bytes as f64 / 1e9,
                    if v.iso.is_empty() { String::new() } else { format!(", ISO {}", v.iso) }
                );
                for s in v.snapshots {
                    println!("    {}  {}  ({})", s.id, s.label, ago(s.created));
                }
            }
        }
        Cmd::Vm { cmd } => {
            use blankonlabs_proto::vm_action_request::Action;
            match cmd {
                VmCmd::Create { name, id, iso, import, memory, cpus, disk } => {
                    let req = blankonlabs_proto::CreateVmRequest {
                        name: id.unwrap_or_default(),
                        title: name,
                        memory_mb: memory * 1024,
                        cpus,
                        disk_gb: disk,
                        iso: abs(iso)?,
                        import_path: abs(import)?,
                    };
                    let v = c.create_vm(req).await?;
                    println!("Created “{}” (id {}, {} GB disk).", v.title, v.name, v.disk_gb);
                }
                VmCmd::Rename { vm, name } => c.rename_vm(&vm, &name).await?,
                VmCmd::Start { name } => c.vm_action(&name, Action::Start).await?,
                VmCmd::Shutdown { name } => c.vm_action(&name, Action::Shutdown).await?,
                VmCmd::Off { name } => c.vm_action(&name, Action::ForceOff).await?,
                VmCmd::Delete { name } => c.vm_action(&name, Action::Delete).await?,
                VmCmd::Iso { name, iso } => c.set_vm_iso(&name, &abs(iso)?).await?,
                VmCmd::Snapshot { name, label } => {
                    let s = c.take_snapshot(&name, &label).await?;
                    println!("Snapshot {} \"{}\" saved.", s.id, s.label);
                }
                VmCmd::Restore { name, id } => c.restore_snapshot(&name, &id).await?,
                VmCmd::Forget { name, id } => c.delete_snapshot(&name, &id).await?,
            }
        }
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
        Cmd::Save { vm, name, replace, wait } => {
            let v = c.save_version(&vm, &name, replace).await?;
            println!("Taking snapshot “{}” of {} ({}).", v.name, v.vm, v.image);
            if wait {
                let mut last = String::new();
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let v = c
                        .versions()
                        .await?
                        .into_iter()
                        .find(|x| x.vm == v.vm && x.version == v.version)
                        .context("the version vanished")?;
                    match v.state() {
                        blankonlabs_proto::VersionState::Ready => {
                            println!("Saved {}: {} whole, {} changes.", v.image, mb(v.full_bytes), mb(v.delta_bytes));
                            break;
                        }
                        blankonlabs_proto::VersionState::Failed => bail!("{}", v.message),
                        _ => {
                            let line = format!("  {}% {}", v.percent, v.message);
                            if line != last {
                                println!("{line}");
                                last = line;
                            }
                        }
                    }
                }
            }
        }
        Cmd::DeleteVersion { vm, version } => {
            c.delete_version(&vm, version).await?;
            println!("Deleted {vm}-v{version}.");
        }
        Cmd::Versions { vm } => {
            println!("{:<16} {:<10} {:<18} {:>9} {:>9} {:>5} {:>8}  NOTE / ROOMS RUNNING IT", "IMAGE", "STATE", "SAVED", "WHOLE", "CHANGES", "HAVE", "RUNNING");
            for v in c
                .versions()
                .await?
                .into_iter()
                .filter(|v| vm.as_ref().is_none_or(|m| m == &v.vm) && v.state() != blankonlabs_proto::VersionState::Deleted)
            {
                let state = match v.state() {
                    blankonlabs_proto::VersionState::Saving => format!("{}%", v.percent),
                    blankonlabs_proto::VersionState::Ready if v.available => "ready".into(),
                    blankonlabs_proto::VersionState::Ready => "not kept".into(),
                    _ => "failed".into(),
                };
                let mut extra = v.name.clone();
                if !v.rooms_running.is_empty() {
                    if !extra.is_empty() {
                        extra.push_str(" · ");
                    }
                    extra.push_str(&v.rooms_running.join(", "));
                }
                if v.state() == blankonlabs_proto::VersionState::Failed {
                    extra = v.message.clone();
                }
                println!(
                    "{:<16} {:<10} {:<18} {:>9} {:>9} {:>5} {:>8}  {}",
                    v.image, state, ago(v.created_at), mb(v.full_bytes), mb(v.delta_bytes), v.computers_have, v.computers_running, extra
                );
            }
        }
        Cmd::Deploy { vm, version, rooms, now, test_first, remove_old, wait } => {
            let d = c.deploy(blankonlabs_proto::DeployRequest { vm, version, rooms, reboot_now: now, test_first, remove_old }).await?;
            let had = if d.already_had > 0 { format!(" ({} already have it and only switch)", d.already_had) } else { String::new() };
            println!("Deploy {}: sending {} to {}{had}.", d.id, d.image, d.rooms.join(", "));
            if wait {
                let mut last = String::new();
                let d = loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let d = c.deploys().await?.into_iter().find(|x| x.id == d.id).context("the deploy vanished")?;
                    let line = format!("{}: {}", deploy_state(&d), d.message);
                    if line != last {
                        println!("  {line}");
                        last = line;
                    }
                    if matches!(d.state(), blankonlabs_proto::DeployState::Done | blankonlabs_proto::DeployState::Failed) {
                        break d;
                    }
                };
                if d.state() == blankonlabs_proto::DeployState::Failed {
                    bail!("deploy failed");
                }
                let failed = c.jobs().await?.into_iter().any(|j| d.job_ids.contains(&j.id) && j.state() == JobState::Failed);
                if failed {
                    bail!("some computers failed");
                }
            }
        }
        Cmd::StopDeploy { id } => {
            let d = c.stop_deploy(id).await?;
            println!("Deploy {}: {}", d.id, d.message);
        }
        Cmd::Deploys => {
            println!("{:<4} {:<16} {:<18} {:<8} {:>9} {:>9}  ROOMS / MESSAGE", "ID", "IMAGE", "WHEN", "STATE", "WHOLE", "CHANGES");
            for d in c.deploys().await? {
                println!(
                    "{:<4} {:<16} {:<18} {:<8} {:>9} {:>9}  {}: {}",
                    d.id,
                    d.image,
                    ago(d.created_at),
                    deploy_state(&d),
                    mb(d.full_bytes),
                    if d.delta_bytes > 0 { mb(d.delta_bytes) } else { "-".into() },
                    d.rooms.join(", "),
                    d.message
                );
            }
        }
        Cmd::CheckDeploy { vm } => {
            let r = c.check_deploy(&vm).await?;
            if r.ok {
                println!("{vm} can be deployed: {} in {}.", r.os, r.subvolume);
            } else {
                bail!("{}", r.problem);
            }
        }
        Cmd::Teacher(TeacherCmd::Add { name, out, account }) => {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            // Refuse before the master issues anything if the file exists.
            if out.exists() {
                anyhow::bail!("{} already exists", out.display());
            }
            let f = c.add_teacher(&name, &account).await?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&out)
                .with_context(|| format!("writing {}", out.display()))?;
            file.write_all(f.json.as_bytes())?;
            println!("Added teacher {}. Give them {} (it holds their key; keep it private).", f.name, out.display());
            println!("They open it with \"Import Connection File…\" in the BlankOn Labs app.");
        }
        Cmd::Teacher(TeacherCmd::List) => {
            println!("{:<20} {:<16} {:<18} LAST SEEN", "NAME", "ACCOUNT", "ADDED");
            for t in c.teachers().await? {
                let seen = if t.last_seen == 0 { "never".to_string() } else { ago(t.last_seen) };
                println!("{:<20} {:<16} {:<18} {}", t.name, t.account, ago(t.created_at), seen);
            }
        }
        Cmd::Teacher(TeacherCmd::Remove { name }) => {
            c.remove_teacher(&name).await?;
            println!("Removed teacher {name}; their connection file no longer works.");
        }
        Cmd::GoBack { room } => {
            for j in c.go_back(&room).await? {
                println!("job {} for {}: {}", j.id, j.node_name, describe(&j));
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

fn deploy_state(d: &blankonlabs_proto::DeployInfo) -> &'static str {
    match d.state() {
        blankonlabs_proto::DeployState::Saving => "saving",
        blankonlabs_proto::DeployState::Testing => "testing",
        blankonlabs_proto::DeployState::Sending => "sending",
        blankonlabs_proto::DeployState::Done => "done",
        blankonlabs_proto::DeployState::Failed => "failed",
        blankonlabs_proto::DeployState::Unspecified => "?",
    }
}

fn mb(b: u64) -> String {
    format!("{} MB", b.div_ceil(1 << 20))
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
