//! Computers adopted while the agent had an earlier name ("labagent", then
//! "bblabsagent"): its state was mounted at /var/lib/<name> and <name>.service
//! ran it. This moves such a computer to the present names, once, without a
//! restart of the computer. (The filesystem label stays: see `layout::fs_label`.)

use crate::layout::{AGENT_BIN, STATE_DIR};
use anyhow::{Context, Result};
use std::path::Path;
use std::process::{Command, Stdio};

/// The agent's place under one earlier name.
struct Old {
    state_dir: &'static str,
    unit: &'static str,
    finalize_unit: &'static str,
    bins: &'static [&'static str],
}

const OLD: &[Old] = &[
    Old {
        state_dir: "/var/lib/labagent",
        unit: "labagent.service",
        finalize_unit: "labagent-adopt-finalize.service",
        bins: &["/usr/local/sbin/labagent", "/usr/bin/labagent"],
    },
    Old {
        state_dir: "/var/lib/bblabsagent",
        unit: "bblabsagent.service",
        finalize_unit: "bblabsagent-adopt-finalize.service",
        bins: &["/usr/local/sbin/bblabsagent", "/usr/bin/bblabsagent"],
    },
];
const UNIT_DIR: &str = "/etc/systemd/system";

/// Moves this computer to the present names if it still has the old ones.
/// True when this process runs as the old service, which is being stopped:
/// the caller should end, the new service takes over.
pub fn migrate() -> Result<bool> {
    if !Path::new("/run/systemd/system").is_dir() {
        return Ok(false);
    }
    let mut inside = false;
    for old in OLD {
        move_state_dir(old)?;
        inside |= move_service(old)?;
    }
    Ok(inside)
}

/// In an fstab, mounts `@agent` at the present place. None if it already is.
fn fix_fstab(fstab: &str, old_dir: &str) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(fstab.len() + 8);
    for line in fstab.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if !line.trim_start().starts_with('#') && fields.get(1) == Some(&old_dir) {
            out += &line.replacen(old_dir, STATE_DIR, 1);
            changed = true;
        } else {
            out += line;
        }
        out.push('\n');
    }
    changed.then_some(out)
}

fn move_state_dir(old: &Old) -> Result<()> {
    let old_dir = old.state_dir;
    let fstab = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
    let Some(new) = fix_fstab(&fstab, old_dir) else {
        return Ok(());
    };
    eprintln!("blankonlabs-agent: moving the agent's state from {old_dir} to {STATE_DIR}");
    std::fs::create_dir_all(STATE_DIR)?;
    let tmp = "/etc/.fstab.blankonlabs-agent";
    std::fs::write(tmp, new)?;
    std::fs::rename(tmp, "/etc/fstab").context("rewriting /etc/fstab")?;
    quiet("systemctl", &["daemon-reload"]);
    let mounted = crate::system::mount_at(STATE_DIR).ok().flatten().is_some();
    if !mounted && !quiet("mount", &[STATE_DIR]) {
        anyhow::bail!("couldn't mount {STATE_DIR}; /etc/fstab names it now, so a restart of this computer fixes it");
    }
    quiet("umount", &["-l", old_dir]);
    let _ = std::fs::remove_dir(old_dir);
    Ok(())
}

fn move_service(old: &Old) -> Result<bool> {
    let (old_name, old_finalize) = (old.unit, old.finalize_unit);
    let old_unit = Path::new(UNIT_DIR).join(old_name);
    if !old_unit.exists() {
        return Ok(false);
    }
    eprintln!(
        "blankonlabs-agent: replacing {old_name} with {}",
        crate::adopt::AGENT_UNIT
    );
    let own = std::env::current_exe().context("finding own executable")?;
    if own != Path::new(AGENT_BIN) {
        // Through a temporary name: the service may be starting it.
        let tmp = format!("{AGENT_BIN}.new");
        std::fs::copy(&own, &tmp).with_context(|| format!("writing {tmp}"))?;
        std::fs::rename(&tmp, AGENT_BIN)?;
    }
    std::fs::write(
        Path::new(UNIT_DIR).join(crate::adopt::AGENT_UNIT),
        crate::adopt::agent_unit(),
    )?;
    quiet("systemctl", &["disable", old_name, old_finalize]);
    let _ = std::fs::remove_file(&old_unit);
    let _ = std::fs::remove_file(Path::new(UNIT_DIR).join(old_finalize));
    for bin in old.bins {
        let _ = std::fs::remove_file(bin);
    }
    quiet("systemctl", &["daemon-reload"]);
    quiet("systemctl", &["enable", crate::adopt::AGENT_UNIT]);
    let inside = std::fs::read_to_string("/proc/self/cgroup")
        .is_ok_and(|c| c.contains(&format!("/{old_name}")));
    quiet(
        "systemctl",
        &["--no-block", "start", crate::adopt::AGENT_UNIT],
    );
    quiet("systemctl", &["--no-block", "stop", old_name]);
    Ok(inside)
}

fn quiet(prog: &str, args: &[&str]) -> bool {
    Command::new(prog)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_the_state_mount() {
        let old = "LABEL=labroot  /  btrfs  subvol=@,noatime  0  0\n\
                   # /var/lib/labagent is the agent's\n\
                   LABEL=labroot  /var/lib/labagent  btrfs  subvol=@agent,noatime  0  0\n";
        let new = fix_fstab(old, OLD[0].state_dir).unwrap();
        assert!(new
            .contains("LABEL=labroot  /var/lib/blankonlabs-agent  btrfs  subvol=@agent,noatime  0  0\n"));
        assert!(new.contains("# /var/lib/labagent is the agent's\n"));
        assert!(new.contains("LABEL=labroot  /  btrfs"));
        assert_eq!(fix_fstab(&new, OLD[0].state_dir), None);
    }

    #[test]
    fn moves_the_bblabs_state_mount() {
        let old = "LABEL=bblabsroot  /var/lib/bblabsagent  btrfs  subvol=@agent,noatime  0  0\n";
        let new = fix_fstab(old, OLD[1].state_dir).unwrap();
        assert_eq!(new, "LABEL=bblabsroot  /var/lib/blankonlabs-agent  btrfs  subvol=@agent,noatime  0  0\n");
        assert_eq!(fix_fstab(old, OLD[0].state_dir), None);
    }
}
