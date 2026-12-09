//! blankonlabs-agent: the BlankOn Labs node agent.
//!
//! Adopts a stock Debian install into the node layout, resets the system to
//! an image, and keeps a connection to the master to run its jobs.

mod adopt;
mod boot;
mod discover;
mod facts;
mod grub;
mod image;
mod layout;
mod legacy;
mod net;
mod reset;
mod run;
mod state;
mod system;
mod update;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use run::Runner;

#[derive(Parser)]
#[command(name = "blankonlabs-agent", version, about = "BlankOn Labs node agent")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Turn this stock Debian install into a node.
    Adopt {
        #[command(subcommand)]
        action: Option<AdoptCmd>,
        /// Only check the requirements.
        #[arg(long)]
        check: bool,
        /// Print every step without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Don't ask for confirmation.
        #[arg(long, short)]
        yes: bool,
        /// Don't reboot at the end.
        #[arg(long)]
        no_reboot: bool,
    },
    /// Show the node's layout, images and state.
    Status,
    /// Reset this node.
    Reset {
        #[command(subcommand)]
        scope: ResetCmd,
    },
    /// Join the lab with the PIN shown in the BlankOn Labs app. A computer
    /// that isn't a lab computer yet is also made one (see `adopt`): its
    /// disk is restructured and it restarts once.
    Enroll {
        /// The 6-digit PIN. Asked for when left out.
        #[arg(long)]
        pin: Option<String>,
        /// The master's address, when it can't be found by broadcast (e.g. on
        /// another network): host[:pairing port].
        #[arg(long)]
        master: Option<String>,
        /// Join again even though this computer already joined, e.g. after it
        /// was removed in the app.
        #[arg(long)]
        force: bool,
        /// Don't ask before adopting.
        #[arg(long)]
        yes: bool,
    },
    /// List the lab masters that answer on this network.
    Discover,
    /// Stay connected to the master and run its jobs (blankonlabs-agent.service).
    Run,
    /// Print the facts reported to the master.
    Facts,
    /// Install or pack image streams locally (for tests and manual installs).
    #[command(hide = true)]
    Image {
        #[command(subcommand)]
        action: ImageCmd,
    },
}

#[derive(Subcommand)]
enum ImageCmd {
    /// Install an image stream from a file, as the InstallImage job does.
    Install {
        /// The stream: btrfs send | zstd | ChaCha20 (see `image pack`).
        #[arg(long, required_unless_present = "multicast")]
        file: Option<std::path::PathBuf>,
        /// Receive it from a udpcast session of this sender instead (needs --size).
        #[arg(long, requires = "size", conflicts_with = "file")]
        multicast: Option<String>,
        #[arg(long, default_value_t = 9000)]
        portbase: u32,
        /// Size of the stream in bytes (default: the file's).
        #[arg(long)]
        size: Option<u64>,
        /// Name of the subvolume in the stream; becomes @snapshots/images/<image>.
        #[arg(long)]
        image: String,
        /// The image the stream is relative to.
        #[arg(long)]
        parent: Option<String>,
        /// Key, nonce and sha256 of the file, in hex.
        #[arg(long)]
        key: String,
        #[arg(long)]
        nonce: String,
        #[arg(long)]
        sha256: String,
        /// Switch to it: next-boot, or now (reboots). Default: only receive.
        #[arg(long, value_parser = ["next-boot", "now"])]
        switch: Option<String>,
        /// Delete older images named <prefix><number>, keeping the newest --keep.
        #[arg(long, default_value = "")]
        prune_prefix: String,
        #[arg(long, default_value_t = 2)]
        keep: u32,
    },
    /// Make an image stream from a read-only snapshot, with a new key.
    Pack {
        #[arg(long)]
        snapshot: std::path::PathBuf,
        /// Make a stream of the changes since this read-only snapshot.
        #[arg(long)]
        parent: Option<std::path::PathBuf>,
        #[arg(long)]
        out: std::path::PathBuf,
    },
}

#[derive(Subcommand)]
enum AdoptCmd {
    /// Finish adoption on the first boot (run by blankonlabs-agent-adopt-finalize.service).
    Finalize,
    /// Retire the original system once the adopted one works.
    Confirm {
        #[arg(long, short)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ResetCmd {
    /// Replace the whole system with a fresh copy of an image, then reboot.
    System {
        /// Image to reset to.
        #[arg(long, default_value = layout::BASELINE_IMAGE)]
        image: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short)]
        yes: bool,
        #[arg(long)]
        no_reboot: bool,
    },
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("blankonlabs-agent: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cmd = Cli::parse().cmd;
    // A computer adopted under earlier names (labagent, bblabsagent) moves to the present ones.
    if system::is_root_user() {
        match legacy::migrate() {
            Ok(true) => {
                // This is the old service; the new one has been started.
                std::thread::sleep(std::time::Duration::from_secs(30));
                return Ok(());
            }
            Ok(false) => {}
            Err(e) => eprintln!("blankonlabs-agent: moving from the old names failed: {e:#}"),
        }
    }
    match cmd {
        Cmd::Adopt { action: Some(AdoptCmd::Finalize), .. } => {
            require_root()?;
            adopt::finalize(&Runner { dry_run: false })
        }
        Cmd::Adopt { action: Some(AdoptCmd::Confirm { yes }), .. } => {
            require_root()?;
            confirm_or_abort(yes, "This removes the fallback boot entry and retires the original system.")?;
            adopt::confirm(&Runner { dry_run: false })
        }
        Cmd::Adopt { action: None, check, dry_run, yes, no_reboot } => {
            let Some(facts) = adopt::check()? else {
                std::process::exit(2);
            };
            if check {
                return Ok(());
            }
            if !dry_run {
                confirm_or_abort(yes, "Adopt this machine now?")?;
            }
            adopt::adopt(&Runner { dry_run }, &facts, !no_reboot && !dry_run)
        }
        Cmd::Status => status(),
        Cmd::Enroll { pin, master, force, yes } => {
            require_root()?;
            net::install_crypto();
            // Not a lab computer yet: check it can become one before using
            // the PIN, join, then adopt (the identity goes along).
            let to_adopt = if system::is_adopted() {
                None
            } else {
                println!("This computer isn't a lab computer yet. Joining also makes it one:\n");
                let Some(facts) = adopt::check()? else {
                    std::process::exit(2);
                };
                confirm_or_abort(yes, "Join the lab and adopt this computer now?")?;
                Some(facts)
            };
            // An earlier attempt joined but didn't finish adopting: only
            // the adoption is left.
            if let (Some(facts), Some(name), false) = (&to_adopt, net::joined_as(), force) {
                println!("This computer joined the lab already, as {name}.");
                return adopt::adopt(&Runner { dry_run: false }, facts, true);
            }
            let pin = match pin {
                Some(p) => p,
                None => {
                    use std::io::Write;
                    print!("PIN shown in the BlankOn Labs app: ");
                    std::io::stdout().flush()?;
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            let pin: String = pin.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
            tokio_main(net::enroll(&pin, master.as_deref(), force))?;
            match to_adopt {
                Some(facts) => adopt::adopt(&Runner { dry_run: false }, &facts, true),
                None => Ok(()),
            }
        }
        Cmd::Discover => tokio_main(async {
            let found = discover::discover(std::time::Duration::from_millis(1500)).await?;
            if found.is_empty() {
                println!("No lab master answered on UDP port {}.", discover::port());
            }
            for (ip, a) in found {
                let state = if a.pairing { "adding computers now" } else { "not adding computers" };
                println!("{}  {ip}  port {}  ({state})", a.name, a.port);
            }
            Ok(())
        }),
        Cmd::Run => {
            require_root()?;
            net::install_crypto();
            tokio_main(net::run_forever())
        }
        Cmd::Facts => {
            println!("{:#?}", facts::gather());
            Ok(())
        }
        Cmd::Reset { scope: ResetCmd::System { image, dry_run, yes, no_reboot } } => {
            require_root()?;
            if !dry_run {
                confirm_or_abort(
                    yes,
                    &format!("Reset the whole system to image {image}? Everything changed since is discarded."),
                )?;
            }
            reset::reset_system(&Runner { dry_run }, &image, !no_reboot && !dry_run)
        }
        Cmd::Image { action } => {
            require_root()?;
            image_cmd(action)
        }
    }
}

fn image_cmd(action: ImageCmd) -> Result<()> {
    use blankonlabs_proto::install_image::Switch;
    match action {
        ImageCmd::Install {
            file,
            multicast,
            portbase,
            size,
            image,
            parent,
            key,
            nonce,
            sha256,
            switch,
            prune_prefix,
            keep,
        } => {
            let size = match (size, &file) {
                (Some(s), _) => s,
                (None, Some(f)) => std::fs::metadata(f).map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?.len(),
                (None, None) => bail!("--size is needed"),
            };
            let switch = match switch.as_deref() {
                Some("next-boot") => Switch::NextBoot,
                Some("now") => Switch::Now,
                _ => Switch::Unspecified,
            };
            let job = blankonlabs_proto::InstallImage {
                image,
                parent: parent.unwrap_or_default(),
                size,
                sha256: image::unhex(&sha256)?,
                key: image::unhex(&key)?,
                nonce: image::unhex(&nonce)?,
                switch: switch as i32,
                prune_prefix,
                keep,
                multicast: multicast.map(|sender| blankonlabs_proto::Multicast { sender, portbase }),
                ..Default::default()
            };
            let source = match file {
                Some(f) => image::Source::File(f),
                None => image::Source::Network { unicast: None },
            };
            let progress = |pct: u32, msg: &str| eprintln!("[{pct:>3}%] {msg}");
            let done = image::install(&Runner { dry_run: false }, &job, source, &progress)?;
            println!("{}", done.message);
            if done.reboot {
                run::output("systemctl", &["reboot", "-i"])?;
            }
            Ok(())
        }
        ImageCmd::Pack { snapshot, parent, out } => {
            let name = snapshot
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .ok_or_else(|| anyhow::anyhow!("--snapshot needs a subvolume path"))?;
            let p = image::pack(&snapshot, parent.as_deref(), &out)?;
            println!("image={name}");
            println!("size={}", p.size);
            println!("key={}", image::hex(&p.key));
            println!("nonce={}", image::hex(&p.nonce));
            println!("sha256={}", image::hex(&p.sha256));
            Ok(())
        }
    }
}

fn tokio_main<F: std::future::Future<Output = Result<()>>>(f: F) -> Result<()> {
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(f)
}

fn require_root() -> Result<()> {
    if !system::is_root_user() {
        bail!("must run as root");
    }
    Ok(())
}

fn confirm_or_abort(yes: bool, question: &str) -> Result<()> {
    if yes {
        return Ok(());
    }
    use std::io::Write;
    print!("\n{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        bail!("aborted");
    }
    Ok(())
}

fn status() -> Result<()> {
    let root = system::root_mount()?;
    println!("root:      {} on {} ({})", root.root, root.source, root.fstype);
    match state::State::load() {
        Ok(s) => {
            println!("phase:     {:?}", s.phase);
            println!("adopted:   {} (from {}, {})", s.adopted_at, s.original_subvol, s.firmware);
        }
        Err(_) => println!("phase:     not adopted"),
    }
    for sv in layout::MOUNTED {
        let found = system::mount_at(sv.mountpoint)?
            .map(|m| system::subvol_name(&m))
            .unwrap_or_else(|| "-".into());
        println!("{:<10} {:<20} {}", sv.name, sv.mountpoint, found);
    }
    // Images live under the btrfs top level, which isn't mounted after a reboot.
    if system::is_root_user() && system::mount_at(layout::TOP_MOUNT)?.is_none() {
        std::fs::create_dir_all(layout::TOP_MOUNT)?;
        run::output("mount", &["-o", "subvolid=5", &root.source, layout::TOP_MOUNT])?;
    }
    let list = |v: Vec<String>| if v.is_empty() { "-".to_string() } else { v.join(", ") };
    let running = image::running_image();
    println!("system:    {}", if running.is_empty() { "this computer's own install" } else { &running });
    let images: Vec<String> = reset::list_images()?
        .into_iter()
        .map(|i| if i == running { format!("{i} (running)") } else { i })
        .collect();
    println!("images:    {}", list(images));
    println!("pre-reset: {}", list(reset::list_parked()?));
    Ok(())
}
