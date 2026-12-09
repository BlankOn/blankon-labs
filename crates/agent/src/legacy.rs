//! Computers adopted while the agent was still called "labagent": its state
//! was mounted at /var/lib/labagent and labagent.service ran it. This moves
//! such a computer to the present names, once, without a restart of the
//! computer. (The filesystem label stays: see `layout::fs_label`.)

use crate::layout::{AGENT_BIN, STATE_DIR};
use anyhow::{Context, Result};
use std::path::Path;
use std::process::{Command, Stdio};

const OLD_STATE_DIR: &str = "/var/lib/labagent";
const OLD_UNIT: &str = "labagent.service";
const OLD_FINALIZE_UNIT: &str = "labagent-adopt-finalize.service";
const OLD_BINS: &[&str] = &["/usr/local/sbin/labagent", "/usr/bin/labagent"];
const UNIT_DIR: &str = "/etc/systemd/system";

/// Moves this computer to the present names if it still has the old ones.
/// True when this process runs as the old service, which is being stopped:
/// the caller should end, the new service takes over.
pub fn migrate() -> Result<bool> {
    if !Path::new("/run/systemd/system").is_dir() {
        return Ok(false);
    }
    move_state_dir()?;
    move_service()
}

/// In an fstab, mounts `@agent` at the present place. None if it already is.
fn fix_fstab(fstab: &str) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(fstab.len() + 8);
    for line in fstab.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if !line.trim_start().starts_with('#') && fields.get(1) == Some(&OLD_STATE_DIR) {
            out += &line.replacen(OLD_STATE_DIR, STATE_DIR, 1);
            changed = true;
        } else {
            out += line;
        }
        out.push('\n');
    }
    changed.then_some(out)
}

fn move_state_dir() -> Result<()> {
    let fstab = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
    let Some(new) = fix_fstab(&fstab) else {
        return Ok(());
    };
    eprintln!("bblabsagent: moving the agent's state from {OLD_STATE_DIR} to {STATE_DIR}");
    std::fs::create_dir_all(STATE_DIR)?;
    let tmp = "/etc/.fstab.bblabsagent";
    std::fs::write(tmp, new)?;
    std::fs::rename(tmp, "/etc/fstab").context("rewriting /etc/fstab")?;
    quiet("systemctl", &["daemon-reload"]);
    let mounted = crate::system::mount_at(STATE_DIR).ok().flatten().is_some();
    if !mounted && !quiet("mount", &[STATE_DIR]) {
        anyhow::bail!("couldn't mount {STATE_DIR}; /etc/fstab names it now, so a restart of this computer fixes it");
    }
    quiet("umount", &["-l", OLD_STATE_DIR]);
    let _ = std::fs::remove_dir(OLD_STATE_DIR);
    Ok(())
}

fn move_service() -> Result<bool> {
    let old_unit = Path::new(UNIT_DIR).join(OLD_UNIT);
    if !old_unit.exists() {
        return Ok(false);
    }
    eprintln!(
        "bblabsagent: replacing {OLD_UNIT} with {}",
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
    quiet("systemctl", &["disable", OLD_UNIT, OLD_FINALIZE_UNIT]);
    let _ = std::fs::remove_file(&old_unit);
    let _ = std::fs::remove_file(Path::new(UNIT_DIR).join(OLD_FINALIZE_UNIT));
    for bin in OLD_BINS {
        let _ = std::fs::remove_file(bin);
    }
    quiet("systemctl", &["daemon-reload"]);
    quiet("systemctl", &["enable", crate::adopt::AGENT_UNIT]);
    let inside = std::fs::read_to_string("/proc/self/cgroup")
        .is_ok_and(|c| c.contains(&format!("/{OLD_UNIT}")));
    quiet(
        "systemctl",
        &["--no-block", "start", crate::adopt::AGENT_UNIT],
    );
    quiet("systemctl", &["--no-block", "stop", OLD_UNIT]);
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
        let new = fix_fstab(old).unwrap();
        assert!(new
            .contains("LABEL=labroot  /var/lib/bblabsagent  btrfs  subvol=@agent,noatime  0  0\n"));
        assert!(new.contains("# /var/lib/labagent is the agent's\n"));
        assert!(new.contains("LABEL=labroot  /  btrfs"));
        assert_eq!(fix_fstab(&new), None);
    }
}
