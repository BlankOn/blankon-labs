//! Switching the system: put a fresh copy of an image in place of `@`, made
//! into this node's system, for the next boot (docs/design.md §7.2, §7.4).
//! Used by `system` resets and by image installs.

use crate::layout::{at_top, image_path, ROOT, SNAPSHOTS};
use crate::run::{output, Runner};
use crate::state::{Phase, State};
use crate::{adopt, system};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// Replaced systems kept in `@snapshots/pre-reset`.
pub const KEEP_PARKED: usize = 3;

/// Node-specific files copied from the current system into the new one,
/// replacing the image's (which come from the machine the image was made on).
const CARRY_FILES: &[&str] =
    &["etc/fstab", "etc/hostname", "etc/hosts", "etc/machine-id", "etc/network/interfaces"];
/// Node-specific directories, replaced as a whole when the node has them.
const CARRY_DIRS: &[&str] = &[
    "etc/network/interfaces.d",
    "etc/NetworkManager/system-connections",
    "etc/netplan",
    "etc/systemd/network",
    // Wi-Fi networks and passwords kept outside NetworkManager.
    "etc/wpa_supplicant",
    "var/lib/iwd",
    "var/lib/connman",
];
/// Only when it is a regular file (usually it is a symlink to /etc/machine-id).
const DBUS_MACHINE_ID: &str = "var/lib/dbus/machine-id";

pub fn list_images() -> Result<Vec<String>> {
    list_dir(&image_path(""))
}

/// Replaced systems kept by earlier switches, oldest first.
pub fn list_parked() -> Result<Vec<String>> {
    list_dir(&at_top(SNAPSHOTS).join("pre-reset"))
}

fn list_dir(dir: &Path) -> Result<Vec<String>> {
    let mut names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    Ok(names)
}

/// Fails unless / is `@`; mounts the btrfs top level.
pub fn require_adopted(r: &Runner) -> Result<()> {
    let root = system::root_mount()?;
    if !system::is_adopted() {
        bail!("this computer is not adopted (/ is {}); run `blankonlabs-agent adopt` first", root.root);
    }
    adopt::mount_top(r, &root.source)?;
    if !r.dry_run && !at_top(ROOT).is_dir() {
        bail!("there is no @ subvolume on {}", root.source);
    }
    Ok(())
}

/// Serializes everything that changes images or `@` (jobs and the CLI).
/// Held until the returned file is dropped.
pub fn lock() -> Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    std::fs::create_dir_all("/run/blankonlabs-agent")?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open("/run/blankonlabs-agent/system.lock")
        .context("opening /run/blankonlabs-agent/system.lock")?;
    // SAFETY: flock on a valid open descriptor.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        bail!("locking /run/blankonlabs-agent/system.lock: {}", std::io::Error::last_os_error());
    }
    Ok(f)
}

pub fn reset_system(r: &Runner, image: &str, reboot: bool) -> Result<()> {
    let _lock = if r.dry_run { None } else { Some(lock()?) };
    require_adopted(r)?;
    switch_to(r, image)?;
    if reboot {
        r.step(7, "reboot");
        r.run("systemctl", &["reboot", "-i"])?;
    } else {
        r.step(7, "done; reboot to boot the reset system");
    }
    Ok(())
}

/// Makes a fresh copy of image `image` this node's system from the next boot:
/// snapshot it to `@new`, carry the node's own files over, make sure the agent
/// is in it, swap it in for `@` (the old `@` is parked in
/// `@snapshots/pre-reset/<stamp>`), and rewrite grub.cfg with a "Previous
/// system" entry for the parked one. Needs the top level mounted.
/// Returns the parked subvolume's path relative to the top level.
pub fn switch_to(r: &Runner, image: &str) -> Result<String> {
    let src = image_path(image);
    if !r.dry_run && !src.is_dir() {
        bail!(
            "no image {image} in {}; available: {}",
            image_path("").display(),
            list_images()?.join(", ")
        );
    }
    let new = at_top("@new");
    let stamp = output("date", &["+%Y-%m-%dT%H%M%S"])?.trim().to_string();
    // Two switches in the same second get "<stamp>-1", which sorts after "<stamp>".
    let parked_rel = (0..)
        .map(|i| if i == 0 { stamp.clone() } else { format!("{stamp}-{i}") })
        .map(|name| format!("{SNAPSHOTS}/pre-reset/{name}"))
        .find(|rel| !at_top(rel).exists())
        .expect("unbounded");
    let parked = at_top(&parked_rel);
    // Kernel arguments and the fallback entry are the node's, not the image's.
    let cmdline = adopt::current_cmdline();
    let fallback = State::load()
        .ok()
        .filter(|s| s.phase == Phase::Adopted)
        .map(|s| s.original_subvol);

    r.step(1, &format!("make a writable copy of image {image}"));
    if new.exists() {
        r.run("btrfs", &["subvolume", "delete", s(&new)])?;
    }
    r.run("btrfs", &["subvolume", "snapshot", s(&src), s(&new)])?;

    r.step(2, "carry this computer's own files over (hostname, machine-id, ssh keys, fstab, network, firmware)");
    carry_over(r, &at_top(ROOT), &new)?;

    make_homes(r, &new, &at_top("@home"))?;
    carry_firmware(r, Path::new("/"), &new);

    r.step(3, "make sure the agent is installed in it, and that it can start on this computer");
    adopt::install_agent(r, &new)?;
    crate::boot::prepare(r, &new, &src)?;

    r.step(4, "swap it in for @ (the running system keeps going until reboot)");
    r.run("mv", &[s(&at_top(ROOT)), s(&parked)])?;
    r.run("mv", &[s(&new), s(&at_top(ROOT))])?;
    r.note(&format!("the replaced system is kept at {}", parked.display()));

    r.step(5, &format!("keep the newest {KEEP_PARKED} replaced systems"));
    // Never the running system (parked if a switch happened since this boot).
    let running = system::root_mount().map(|m| system::subvol_name(&m)).unwrap_or_default();
    let parked_all = list_parked()?;
    for old in parked_all.iter().take(parked_all.len().saturating_sub(KEEP_PARKED)) {
        if running == format!("{SNAPSHOTS}/pre-reset/{old}") {
            continue;
        }
        let p = at_top(SNAPSHOTS).join("pre-reset").join(old);
        // A system may hold nested subvolumes (e.g. /var/lib/machines).
        r.run_ok("btrfs", &["subvolume", "delete", "--recursive", s(&p)]);
    }

    r.step(6, "boot menu: the new system first, the replaced one as \"Previous system\"");
    adopt::write_grub_cfg(r, &cmdline, fallback.as_deref())?;
    Ok(parked_rel)
}

/// Copies node-specific files from the system at `from` into the one at `to`
/// (`cp -a`, replacing what `to` has).
fn carry_over(r: &Runner, from: &Path, to: &Path) -> Result<()> {
    let mut files: Vec<PathBuf> = CARRY_FILES.iter().map(PathBuf::from).collect();
    let dbus = from.join(DBUS_MACHINE_ID);
    if std::fs::symlink_metadata(&dbus).map(|m| m.file_type().is_file()).unwrap_or(false) {
        files.push(DBUS_MACHINE_ID.into());
    }
    // SSH host keys: the node's set replaces the image's set entirely.
    let keys = ssh_host_keys(&from.join("etc/ssh"));
    if !keys.is_empty() {
        for k in ssh_host_keys(&to.join("etc/ssh")) {
            r.run("rm", &["-f", s(&to.join("etc/ssh").join(k))])?;
        }
        files.extend(keys.iter().map(|k| Path::new("etc/ssh").join(k)));
    }
    for f in &files {
        let src = from.join(f);
        if std::fs::symlink_metadata(&src).is_err() {
            continue;
        }
        let dst = to.join(f);
        if let Some(dir) = dst.parent() {
            if !dir.is_dir() {
                r.mkdir(dir)?;
            }
        }
        r.run("cp", &["-a", "--remove-destination", s(&src), s(&dst)])?;
    }
    for d in CARRY_DIRS {
        let src = from.join(d);
        if !src.is_dir() {
            continue;
        }
        let dst = to.join(d);
        if std::fs::symlink_metadata(&dst).is_ok() {
            r.run("rm", &["-rf", s(&dst)])?;
        }
        if let Some(dir) = dst.parent() {
            if !dir.is_dir() {
                r.mkdir(dir)?;
            }
        }
        r.run("cp", &["-a", s(&src), s(&dst)])?;
    }
    Ok(())
}

/// Firmware names a set of drivers may ask for (`modinfo -F firmware`).
fn firmware_wanted(modules: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    for chunk in modules.chunks(64) {
        let mut args = vec!["-F", "firmware"];
        args.extend(chunk.iter().map(String::as_str));
        // Fails for a driver built into the kernel: the rest still answer.
        let out = std::process::Command::new("modinfo").args(&args).output().map(|o| o.stdout).unwrap_or_default();
        names.extend(String::from_utf8_lossy(&out).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()));
    }
    names.sort();
    names.dedup();
    names
}

/// A firmware file as a system has it: plain or compressed.
fn firmware_file(dir: &Path, name: &str) -> Option<PathBuf> {
    ["", ".xz", ".zst"].iter().map(|ext| dir.join(format!("{name}{ext}"))).find(|p| p.is_file())
}

/// An image made in a virtual machine has no firmware for this computer's
/// own devices (Wi-Fi above all): without it the new system has no network
/// and the computer is lost to the master. What the drivers loaded right
/// now may ask for, and the running system has, is copied where the new
/// system lacks it. Best effort: a problem here doesn't stop the switch.
fn carry_firmware(r: &Runner, running: &Path, new: &Path) {
    use blankonlabs_proto::sysroot::resolve_dir_in;
    let (Some(from), Some(to)) = (resolve_dir_in(running, "lib/firmware"), resolve_dir_in(new, "lib/firmware")) else {
        return;
    };
    let modules: Vec<String> = std::fs::read_to_string("/proc/modules")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect();
    let mut copied = 0;
    for name in firmware_wanted(&modules) {
        if name.split('/').any(|c| c == "..") || firmware_file(&to, &name).is_some() {
            continue;
        }
        let Some(src) = firmware_file(&from, &name) else { continue };
        let Some(file) = src.file_name() else { continue };
        let dst = to.join(&name).with_file_name(file);
        if r.dry_run {
            copied += 1;
            continue;
        }
        let made = dst.parent().is_none_or(|d| std::fs::create_dir_all(d).is_ok());
        // Follows links: firmware trees are full of them.
        if made && std::fs::copy(&src, &dst).is_ok() {
            copied += 1;
        }
    }
    if copied > 0 {
        r.note(&format!("{copied} firmware files this computer's devices use, which the new system doesn't have"));
    }
}

/// People of a system who log in and live under /home: (name, uid, gid,
/// home relative to /home), from its /etc/passwd.
fn people(passwd: &str) -> Vec<(String, u32, u32, String)> {
    passwd
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            if f.len() < 7 || f[6].ends_with("nologin") || f[6].ends_with("/false") {
                return None;
            }
            let (uid, gid) = (f[2].parse::<u32>().ok()?, f[3].parse::<u32>().ok()?);
            let rel = f[5].strip_prefix("/home/")?;
            let plain = !rel.is_empty() && rel.split('/').all(|c| !c.is_empty() && c != "." && c != "..");
            ((1000..60000).contains(&uid) && plain).then(|| (f[0].to_string(), uid, gid, rel.to_string()))
        })
        .collect()
}

/// /home is the computer's own and outlives every system. People of the
/// new system who have no home there yet get one (from its /etc/skel):
/// without it they are logged out again right after logging in.
fn make_homes(r: &Runner, new: &Path, homes: &Path) -> Result<()> {
    let passwd = std::fs::read_to_string(new.join("etc/passwd")).unwrap_or_default();
    for (name, uid, gid, rel) in people(&passwd) {
        let home = homes.join(&rel);
        if std::fs::symlink_metadata(&home).is_ok() {
            continue;
        }
        r.note(&format!("a home directory for {name}"));
        if let Some(dir) = home.parent() {
            if !dir.is_dir() {
                r.mkdir(dir)?;
            }
        }
        let skel = new.join("etc/skel");
        if skel.is_dir() {
            r.run("cp", &["-a", s(&skel), s(&home)])?;
        } else {
            r.mkdir(&home)?;
        }
        r.run("chown", &["-R", &format!("{uid}:{gid}"), s(&home)])?;
        r.run("chmod", &["700", s(&home)])?;
    }
    Ok(())
}

fn ssh_host_keys(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("ssh_host_"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn s(p: &Path) -> &str {
    p.to_str().expect("non-UTF-8 path")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_firmware() {
        let d = tmpdir("firmware");
        put(&d, "a/iwlwifi-1.ucode", "x");
        put(&d, "a/sub/b.bin.zst", "x");
        assert_eq!(firmware_file(&d.join("a"), "iwlwifi-1.ucode"), Some(d.join("a/iwlwifi-1.ucode")));
        assert_eq!(firmware_file(&d.join("a"), "sub/b.bin"), Some(d.join("a/sub/b.bin.zst")));
        assert_eq!(firmware_file(&d.join("a"), "none.bin"), None);
    }

    #[test]
    fn finds_people() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n\
                      guru:x:1000:100:Guru:/home/guru:/bin/bash\n\
                      svc:x:1001:1001::/home/svc:/usr/sbin/nologin\n\
                      odd:x:1002:100::/home/../etc:/bin/sh\n\
                      nobody:x:65534:65534::/var/lib/nobody:/bin/bash\n";
        assert_eq!(people(passwd), vec![("guru".to_string(), 1000, 100, "guru".to_string())]);
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("blankonlabs-agent-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn carries_node_files_over() {
        let base = tmpdir("carry");
        let (node, img) = (base.join("node"), base.join("img"));
        for (rel, who) in [
            ("etc/fstab", "fstab"),
            ("etc/hostname", "host"),
            ("etc/hosts", "hosts"),
            ("etc/machine-id", "mid"),
            ("etc/ssh/ssh_host_ed25519_key", "key"),
            ("etc/ssh/ssh_host_ed25519_key.pub", "pub"),
            ("etc/network/interfaces.d/lab", "lab"),
        ] {
            put(&node, rel, &format!("node {who}"));
        }
        put(&img, "etc/hostname", "vm host");
        put(&img, "etc/fstab", "vm fstab");
        put(&img, "etc/ssh/ssh_host_rsa_key", "vm rsa");
        put(&img, "etc/ssh/sshd_config", "config");
        put(&img, "etc/network/interfaces.d/vm", "vm");
        put(&img, "etc/network/interfaces", "vm interfaces");
        std::fs::create_dir_all(img.join("var/lib/dbus")).unwrap();
        std::os::unix::fs::symlink("/etc/machine-id", img.join(DBUS_MACHINE_ID)).unwrap();
        std::fs::create_dir_all(node.join("var/lib/dbus")).unwrap();
        std::os::unix::fs::symlink("/etc/machine-id", node.join(DBUS_MACHINE_ID)).unwrap();

        carry_over(&Runner { dry_run: false }, &node, &img).unwrap();
        let read = |rel: &str| std::fs::read_to_string(img.join(rel)).unwrap();
        assert_eq!(read("etc/hostname"), "node host");
        assert_eq!(read("etc/fstab"), "node fstab");
        assert_eq!(read("etc/machine-id"), "node mid");
        assert_eq!(read("etc/ssh/ssh_host_ed25519_key"), "node key");
        assert!(!img.join("etc/ssh/ssh_host_rsa_key").exists(), "the image's host keys go");
        assert_eq!(read("etc/ssh/sshd_config"), "config");
        assert_eq!(read("etc/network/interfaces.d/lab"), "node lab");
        assert!(!img.join("etc/network/interfaces.d/vm").exists(), "interfaces.d is replaced whole");
        // The node has no /etc/network/interfaces: the image's stays.
        assert_eq!(read("etc/network/interfaces"), "vm interfaces");
        assert!(std::fs::symlink_metadata(img.join(DBUS_MACHINE_ID)).unwrap().file_type().is_symlink());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
