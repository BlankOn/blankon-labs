//! labagent: the BlankOn Labs node agent.
//!
//! Adopts a stock Debian install into the node layout, resets the system to
//! an image, and keeps a connection to the master to run its jobs.

mod adopt;
mod discover;
mod facts;
mod grub;
mod layout;
mod net;
mod reset;
mod run;
mod state;
mod system;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use run::Runner;

#[derive(Parser)]
#[command(name = "labagent", version, about = "BlankOn Labs node agent")]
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
    /// Join the lab with the PIN shown in the BlankOn Labs app.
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
    },
    /// List the lab masters that answer on this network.
    Discover,
    /// Stay connected to the master and run its jobs (labagent.service).
    Run,
    /// Print the facts reported to the master.
    Facts,
}

#[derive(Subcommand)]
enum AdoptCmd {
    /// Finish adoption on the first boot (run by labagent-adopt-finalize.service).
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
        eprintln!("labagent: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    match Cli::parse().cmd {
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
        Cmd::Enroll { pin, master, force } => {
            require_root()?;
            net::install_crypto();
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
            tokio_main(net::enroll(&pin, master.as_deref(), force))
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
    println!("images:    {}", list(reset::list_images()?));
    println!("pre-reset: {}", list(reset::list_parked()?));
    Ok(())
}
