//! What the agent reports about its machine.

use crate::layout::is_node_root;
use crate::run::{output, Runner};
use crate::{reset, state, system};
use blankonlabs_proto::{Facts, NetLink};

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

    let usage = measure_usage();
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
        usage: usage.is_some(),
        cpu_percent: usage.map_or(0, |u| u.0),
        mem_percent: usage.map_or(0, |u| u.1),
        address: String::new(),
    }
}

/// One look at the counters: (cpu time in total, cpu time idle, memory in use %).
type Sample = (u64, u64, u32);

/// The looks of the last five minutes (facts are gathered once a minute).
static SAMPLES: std::sync::Mutex<Vec<Sample>> = std::sync::Mutex::new(Vec::new());

fn sample() -> Option<Sample> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let (total, idle) = cpu_times(&stat)?;
    let mem = mem_used_percent(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
    Some((total, idle, mem))
}

/// (all, idle) ticks from the first line of /proc/stat.
fn cpu_times(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 5 {
        return None;
    }
    // user nice system idle iowait irq softirq steal (guest is part of user).
    let total: u64 = v.iter().take(8).sum();
    Some((total, v[3] + v[4]))
}

fn mem_used_percent(meminfo: &str) -> Option<u32> {
    let kb = |key: &str| {
        meminfo.lines().find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok())
    };
    let (total, avail) = (kb("MemTotal:")?, kb("MemAvailable:")?);
    (total > 0).then(|| (total.saturating_sub(avail) * 100 / total) as u32)
}

/// (cpu %, memory %) averaged over the looks kept: up to five minutes.
fn average(samples: &[Sample]) -> Option<(u32, u32)> {
    let (first, last) = (samples.first()?, samples.last()?);
    let total = last.0.checked_sub(first.0).filter(|t| *t > 0)?;
    let idle = last.1.saturating_sub(first.1).min(total);
    let cpu = ((total - idle) * 100 / total) as u32;
    let mem = samples.iter().map(|s| s.2).sum::<u32>() / samples.len() as u32;
    Some((cpu, mem))
}

fn measure_usage() -> Option<(u32, u32)> {
    let mut samples = SAMPLES.lock().ok()?;
    if samples.is_empty() {
        // Just started: a short look, so there is something to show.
        samples.push(sample()?);
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    samples.push(sample()?);
    // Six looks a minute apart span five minutes.
    let extra = samples.len().saturating_sub(6);
    samples.drain(..extra);
    average(&samples)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn averages_usage() {
        let stat = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 1 2 3 4 5\n";
        assert_eq!(cpu_times(stat), Some((1000, 850)));
        let mem = "MemTotal:       8000000 kB\nMemFree:  100 kB\nMemAvailable:   6000000 kB\n";
        assert_eq!(mem_used_percent(mem), Some(25));
        // 1000 ticks pass, 250 of them busy; memory 20, 30, 40.
        assert_eq!(average(&[(1000, 850, 20), (1500, 1200, 30), (2000, 1600, 40)]), Some((25, 30)));
        assert_eq!(average(&[(1000, 850, 20)]), None);
        assert_eq!(average(&[]), None);
    }
}
