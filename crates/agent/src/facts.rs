//! What the agent reports about its machine.

use crate::layout::is_node_root;
use crate::run::{output, Runner};
use crate::{reset, state, system};
use labproto::{Facts, NetLink};

fn read_trim(path: &str) -> String {
    std::fs::read_to_string(path).map(|s| s.trim().to_string()).unwrap_or_default()
}

pub fn gather() -> Facts {
    let pretty = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| system::shell_var(&t, "PRETTY_NAME"))
        .unwrap_or_default();
    let root = system::root_mount().ok();
    let root_subvol = root.as_ref().map(system::subvol_name).unwrap_or_default();
    let phase = state::State::load()
        .ok()
        .and_then(|s| serde_json::to_value(s.phase).ok())
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();

    // Images live on the btrfs top level; mount it if this is an adopted node.
    let mut images = Vec::new();
    if let Some(root) = root.as_ref().filter(|_| is_node_root(&root_subvol) && system::is_root_user()) {
        let quiet = Runner { dry_run: false };
        if crate::adopt::mount_top(&quiet, &root.source).is_ok() {
            images = reset::list_images().unwrap_or_default();
        }
    }

    Facts {
        hostname: read_trim("/proc/sys/kernel/hostname"),
        os: pretty,
        kernel: read_trim("/proc/sys/kernel/osrelease"),
        agent_version: env!("CARGO_PKG_VERSION").into(),
        firmware: if system::is_uefi() { "uefi" } else { "bios" }.into(),
        root_subvol,
        phase,
        images,
        links: links(),
        users: users(),
        system_image: crate::image::running_image(),
        agent_sha256: crate::update::own_sha256(),
    }
}

fn links() -> Vec<NetLink> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/sys/class/net") else { return out };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // Physical NICs only: they have a backing device.
        if name == "lo" || !e.path().join("device").exists() {
            continue;
        }
        let base = format!("/sys/class/net/{name}");
        let speed = read_trim(&format!("{base}/speed")).parse::<i64>().ok().filter(|s| *s > 0);
        out.push(NetLink {
            mac: read_trim(&format!("{base}/address")),
            speed_mbps: speed.map(|s| s as u32).unwrap_or(0),
            name,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn users() -> Vec<String> {
    let mut v: Vec<String> = output("who", &[])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect();
    v.sort();
    v.dedup();
    v
}
