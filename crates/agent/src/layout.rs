//! The node's btrfs layout (docs/design.md §7.1).

use std::path::{Path, PathBuf};

/// Label every node's btrfs filesystem carries. Images mount by label, never by
/// UUID, because an image is built on a different filesystem than the node's.
pub const FS_LABEL: &str = "bblabsroot";

/// What it was before the programs were renamed to bblabs*. A computer
/// adopted back then keeps it: every system on it mounts by this label.
pub const OLD_FS_LABEL: &str = "labroot";

/// The label of this computer's filesystem as the boot menu must name it:
/// the old one where it is still in use.
pub fn fs_label() -> &'static str {
    let now = crate::run::output("btrfs", &["filesystem", "label", "/"]).unwrap_or_default();
    if now.trim() == OLD_FS_LABEL {
        OLD_FS_LABEL
    } else {
        FS_LABEL
    }
}

/// Root subvolume name.
pub const ROOT: &str = "@";

/// Where the agent mounts the btrfs top level (subvolid=5) to work on subvolumes.
pub const TOP_MOUNT: &str = "/run/bblabsagent/top";

/// Agent state, on the `@agent` subvolume so it survives resets and rollbacks.
pub const STATE_DIR: &str = "/var/lib/bblabsagent";

/// Where the agent binary lives on a node (also what the bblabsagent package
/// installs). Computers adopted earlier run it from /usr/local/sbin until
/// their next image.
pub const AGENT_BIN: &str = "/usr/bin/bblabsagent";

/// A subvolume outside `@`, mounted somewhere in the running system.
pub struct Subvol {
    pub name: &'static str,
    pub mountpoint: &'static str,
    /// Existing data at `mountpoint` is copied into the subvolume on adoption.
    pub copy_existing: bool,
}

/// Subvolumes mounted in the running system, besides `@` itself.
pub const MOUNTED: &[Subvol] = &[
    Subvol { name: "@home", mountpoint: "/home", copy_existing: true },
    Subvol { name: "@log", mountpoint: "/var/log", copy_existing: true },
    Subvol { name: "@agent", mountpoint: STATE_DIR, copy_existing: false },
    Subvol { name: "@cache", mountpoint: "/var/cache/apt", copy_existing: true },
    Subvol { name: "@grub", mountpoint: "/boot/grub", copy_existing: true },
];

/// Holds snapshots; never mounted in the running system.
pub const SNAPSHOTS: &str = "@snapshots";
pub const SNAP_DIRS: &[&str] = &["images", "pre-apt", "pre-reset"];

/// Read-only snapshot taken when a stock install is adopted.
pub const BASELINE_IMAGE: &str = "local-baseline";

/// Whether a root subvolume belongs to an adopted node: `@`, or a system
/// parked in `@snapshots/pre-reset/` — what / shows after a switch until the
/// reboot (the running system was renamed), or when the node was started from
/// the "Previous system" boot entry.
pub fn is_node_root(subvol: &str) -> bool {
    subvol == ROOT || subvol.strip_prefix("@snapshots/pre-reset/").is_some_and(|s| !s.is_empty() && !s.contains('/'))
}

pub fn top() -> PathBuf {
    PathBuf::from(TOP_MOUNT)
}

/// Path of a subvolume (or anything) relative to the top level mount.
pub fn at_top(rel: impl AsRef<Path>) -> PathBuf {
    top().join(rel)
}

/// `/run/bblabsagent/top/@snapshots/images/<name>`.
pub fn image_path(name: &str) -> PathBuf {
    at_top(SNAPSHOTS).join("images").join(name)
}

/// Strips the leading slash from a mountpoint so it can be joined under a subvolume.
pub fn rel(mountpoint: &str) -> &str {
    mountpoint.trim_start_matches('/')
}

#[cfg(test)]
mod tests {
    #[test]
    fn node_roots() {
        assert!(super::is_node_root("@"));
        assert!(super::is_node_root("@snapshots/pre-reset/2026-12-06T134910"));
        assert!(!super::is_node_root("@rootfs"));
        assert!(!super::is_node_root("@snapshots/pre-reset/"));
        assert!(!super::is_node_root("@snapshots/images/x"));
        assert!(!super::is_node_root(""));
    }
}
