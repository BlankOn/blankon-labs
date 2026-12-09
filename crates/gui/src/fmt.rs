//! Text shown in the app.

use gtk::glib;
use blankonlabs_proto::{job, Facts, Job, JobState, NodeInfo};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// "just now", "5 min ago", "3 h ago", "2 days ago". 0 means never.
pub fn ago(t: i64) -> String {
    if t == 0 {
        return "never".into();
    }
    match (now() - t).max(0) {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86400 => format!("{} h ago", s / 3600),
        s if s < 2 * 86400 => "yesterday".into(),
        s => format!("{} days ago", s / 86400),
    }
}

/// "Reset to local-baseline", "Reboot", "Power off".
pub fn job_title(job: Option<&Job>) -> String {
    match job.and_then(|j| j.kind.as_ref()) {
        Some(job::Kind::ResetSystem(r)) => format!("Reset to {}", crate::deploy::image_label(&r.image)),
        Some(job::Kind::Reboot(_)) => "Reboot".into(),
        Some(job::Kind::Poweroff(_)) => "Power off".into(),
        Some(job::Kind::InstallImage(i)) => format!("Install {}", crate::deploy::image_label(&i.image)),
        Some(job::Kind::UpdateAgent(_)) => "Update the agent".into(),
        None => "Unknown job".into(),
    }
}

/// What a node is busy with, for its row: "Resetting…", "Reboot waiting".
pub fn job_activity(job: Option<&Job>, state: JobState) -> String {
    let (doing, noun) = match job.and_then(|j| j.kind.as_ref()) {
        Some(job::Kind::ResetSystem(_)) => ("Resetting…", "Reset"),
        Some(job::Kind::Reboot(_)) => ("Rebooting…", "Reboot"),
        Some(job::Kind::Poweroff(_)) => ("Powering off…", "Power off"),
        Some(job::Kind::InstallImage(_)) => ("Receiving the new system…", "Install"),
        Some(job::Kind::UpdateAgent(_)) => ("Updating its agent…", "Agent update"),
        None => ("Working…", "Job"),
    };
    match state {
        JobState::Queued => format!("{noun} waiting"),
        _ => doing.into(),
    }
}

pub fn state_title(s: JobState) -> &'static str {
    match s {
        JobState::Queued => "Waiting for the computer",
        JobState::Dispatched => "Sent",
        JobState::Running => "Running",
        JobState::Succeeded => "Done",
        JobState::Failed => "Failed",
        JobState::Unspecified => "Unknown",
    }
}

pub fn users(f: &Facts) -> String {
    match f.users.len() {
        0 => "No one logged in".into(),
        _ => format!("In use by {}", f.users.join(", ")),
    }
}

pub fn node_subtitle(n: &NodeInfo) -> String {
    let f = n.facts.clone().unwrap_or_default();
    let mut s = if n.online { users(&f) } else { format!("Offline · last seen {}", ago(n.last_seen)) };
    if !f.address.is_empty() {
        s = format!("{} · {s}", f.address);
    }
    match n.agent() {
        blankonlabs_proto::AgentStatus::Updating => s += " · updating its agent",
        blankonlabs_proto::AgentStatus::TooOld => s += " · agent too old to update itself: copy blankonlabs-agent to it once",
        _ => {}
    }
    s
}

/// Details for a node's tooltip.
pub fn node_details(n: &NodeInfo) -> String {
    let f = n.facts.clone().unwrap_or_default();
    let mut lines = vec![
        format!("Host name: {}", f.hostname),
        format!("System: {}", f.os),
        format!("Kernel: {} ({})", f.kernel, f.firmware.to_uppercase()),
        format!("Root: {}  ·  {}", f.root_subvol, if f.phase.is_empty() { "not adopted" } else { &f.phase }),
        format!("Images: {}", if f.images.is_empty() { "none".into() } else { f.images.join(", ") }),
    ];
    for l in &f.links {
        let speed = if l.speed_mbps > 0 { format!(", {} Mb/s", l.speed_mbps) } else { String::new() };
        lines.push(format!("Network: {} {}{}", l.name, l.mac, speed));
    }
    let sum = if f.agent_sha256.is_empty() { "too old to update itself".to_string() } else { f.agent_sha256[..12.min(f.agent_sha256.len())].to_string() };
    lines.push(format!("Agent: {} ({sum})", f.agent_version));
    lines.join("\n")
}

/// "482 913": easier to read out loud.
pub fn pin(p: &str) -> String {
    if p.len() == 6 {
        format!("{} {}", &p[..3], &p[3..])
    } else {
        p.to_string()
    }
}

/// "13:05" for a unix time today.
pub fn clock(t: i64) -> String {
    glib::DateTime::from_unix_local(t)
        .and_then(|d| d.format("%H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_read_well() {
        assert_eq!(pin("482913"), "482 913");
    }

    #[test]
    fn ago_reads_well() {
        assert_eq!(ago(0), "never");
        assert_eq!(ago(now() - 5), "just now");
        assert_eq!(ago(now() - 600), "10 min ago");
        assert_eq!(ago(now() - 3 * 86400), "3 days ago");
    }
}
