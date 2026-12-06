//! Facts about the running system: mounts, firmware, disks, OS release.

use crate::run::output;
use anyhow::{anyhow, bail, Context, Result};
use std::path::Path;

/// One line of /proc/self/mountinfo.
#[derive(Debug, Clone)]
pub struct Mount {
    /// Path inside the filesystem that is mounted; for btrfs, the subvolume path ("/@").
    pub root: String,
    pub mountpoint: String,
    pub fstype: String,
    pub source: String,
}

pub fn mounts() -> Result<Vec<Mount>> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").context("reading mountinfo")?;
    Ok(parse_mountinfo(&text))
}

fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let l: Vec<&str> = left.split(' ').collect();
            let r: Vec<&str> = right.split(' ').collect();
            Some(Mount {
                root: unescape(l.get(3)?),
                mountpoint: unescape(l.get(4)?),
                fstype: r.first()?.to_string(),
                source: unescape(r.get(1)?),
            })
        })
        .collect()
}

/// mountinfo escapes space, tab, newline and backslash as octal.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mount covering exactly `mountpoint` (the last one wins, as in the kernel).
pub fn mount_at(mountpoint: &str) -> Result<Option<Mount>> {
    Ok(mounts()?.into_iter().rfind(|m| m.mountpoint == mountpoint))
}

pub fn root_mount() -> Result<Mount> {
    mount_at("/")?.ok_or_else(|| anyhow!("no / mount in mountinfo"))
}

/// Subvolume path of a btrfs mount, without the leading slash ("@rootfs").
pub fn subvol_name(m: &Mount) -> String {
    m.root.trim_start_matches('/').to_string()
}

/// Whether this computer runs the node layout: / is a node root and the
/// agent's own subvolume is mounted. The root's name alone doesn't tell:
/// BlankOn's installer (Calamares) also calls its root subvolume "@".
pub fn is_adopted() -> bool {
    let root = root_mount().map(|m| subvol_name(&m)).unwrap_or_default();
    crate::layout::is_node_root(&root)
        && mount_at(crate::layout::STATE_DIR).ok().flatten().is_some_and(|m| subvol_name(&m) == "@agent")
}

pub fn is_uefi() -> bool {
    Path::new("/sys/firmware/efi").exists()
}

/// Whole-disk device that holds a partition, for BIOS grub-install.
pub fn parent_disk(partition: &str) -> Result<String> {
    let name = output("lsblk", &["-no", "PKNAME", partition])?;
    let name = name.lines().next().unwrap_or("").trim();
    if name.is_empty() {
        bail!("cannot find the disk that holds {partition}");
    }
    Ok(format!("/dev/{name}"))
}

/// Block device types from a partition down to the disk: "part", "crypt", "lvm", "disk"...
pub fn device_stack(dev: &str) -> Result<Vec<String>> {
    Ok(output("lsblk", &["-s", "-n", "-o", "TYPE", dev])?
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// Number of devices in the btrfs filesystem mounted at `path`.
pub fn btrfs_device_count(path: &str) -> Result<usize> {
    Ok(output("btrfs", &["filesystem", "show", path])?
        .lines()
        .filter(|l| l.trim_start().starts_with("devid"))
        .count())
}

/// (size, available) in bytes for the filesystem at `path`.
pub fn space(path: &str) -> Result<(u64, u64)> {
    let out = output("df", &["-B1", "--output=size,avail", path])?;
    let line = out.lines().nth(1).ok_or_else(|| anyhow!("unexpected df output"))?;
    let mut it = line.split_whitespace().map(|v| v.parse::<u64>());
    match (it.next(), it.next()) {
        (Some(Ok(size)), Some(Ok(avail))) => Ok((size, avail)),
        _ => bail!("unexpected df output: {line}"),
    }
}

/// VERSION_CODENAME and ID from /etc/os-release under `root`.
/// ID, VERSION_CODENAME, and whether it is Debian or made from it (BlankOn,
/// Ubuntu, ...: ID_LIKE names debian).
pub fn os_release(root: &Path) -> Result<(String, String, bool)> {
    let text = std::fs::read_to_string(root.join("etc/os-release"))
        .or_else(|_| std::fs::read_to_string(root.join("usr/lib/os-release")))
        .context("reading os-release")?;
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .map(|v| v.trim_matches('"').to_string())
            .unwrap_or_default()
    };
    let id = get("ID");
    let debian_family = id == "debian" || id == "blankon" || get("ID_LIKE").split_whitespace().any(|l| l == "debian");
    Ok((id, get("VERSION_CODENAME"), debian_family))
}

pub fn is_root_user() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Value of a shell-style `KEY="value"` line in a file like /etc/default/grub.
pub fn shell_var(text: &str, key: &str) -> Option<String> {
    text.lines().rev().find_map(|l| {
        let v = l.trim().strip_prefix(&format!("{key}="))?;
        Some(v.trim().trim_matches('"').trim_matches('\'').to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mountinfo() {
        let text = "29 1 0:26 /@rootfs / rw,relatime shared:1 - btrfs /dev/vda2 rw,space_cache=v2\n\
                    30 29 0:26 /@home /home rw - btrfs /dev/vda2 rw\n\
                    31 29 8:1 / /boot/efi rw - vfat /dev/vda1 rw\n\
                    32 29 0:40 / /mnt/with\\040space rw - tmpfs tmpfs rw\n";
        let m = parse_mountinfo(text);
        assert_eq!(m.len(), 4);
        assert_eq!(m[0].root, "/@rootfs");
        assert_eq!(m[0].mountpoint, "/");
        assert_eq!(m[0].fstype, "btrfs");
        assert_eq!(m[0].source, "/dev/vda2");
        assert_eq!(subvol_name(&m[1]), "@home");
        assert_eq!(m[3].mountpoint, "/mnt/with space");
    }

    #[test]
    fn reads_shell_vars() {
        let text = "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet\"\nGRUB_CMDLINE_LINUX=\"console=ttyS0\"\n";
        assert_eq!(shell_var(text, "GRUB_CMDLINE_LINUX_DEFAULT").as_deref(), Some("quiet"));
        assert_eq!(shell_var(text, "GRUB_CMDLINE_LINUX").as_deref(), Some("console=ttyS0"));
        assert_eq!(shell_var(text, "MISSING"), None);
    }
}
