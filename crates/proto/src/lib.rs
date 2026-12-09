//! The BlankOn Labs gRPC protocol (proto/lab.proto), shared by the master
//! (`blankonlabs-masterd`), the node agent (`blankonlabs-agent`), and the tools (`blankonlabs-ctl`, the
//! desktop app).
//!
//! - `Node` service: agents -> master: `Session` over TLS on [`MASTER_PORT`],
//!   `Pair` over plain TCP on [`PAIR_PORT`] (protected by [`pairing`]).
//! - `Admin` service: tools -> master on the Unix socket [`DEFAULT_SOCKET`].
//!
//! Images are not sent over gRPC; they go by multicast (docs/image-transfer.md).

#[allow(clippy::all)]
mod pb {
    tonic::include_proto!("blankonlabs.v1");
}
pub use pb::*;

pub use prost::Message;

pub mod discovery;
pub mod pairing;
pub mod stream;
pub mod sysroot;

/// Bumped only for changes old agents can't cope with.
pub const PROTOCOL_VERSION: u32 = 1;

/// TLS port for agents.
pub const MASTER_PORT: u16 = 7443;

/// UDP discovery and TCP pairing.
pub const PAIR_PORT: u16 = 7444;

/// Name agents check in the master's TLS certificate, whatever address they
/// reach it at (the lab CA is private, so the name only has to be agreed on).
pub const MASTER_TLS_NAME: &str = "blankonlabs-master";

/// Default path of the master's admin socket.
pub const DEFAULT_SOCKET: &str = "/run/blankonlabs-master/blankonlabs-master.sock";

impl Job {
    pub fn reset_system(image: impl Into<String>) -> Job {
        Job { kind: Some(job::Kind::ResetSystem(ResetSystem { image: image.into() })) }
    }
    pub fn reboot() -> Job {
        Job { kind: Some(job::Kind::Reboot(Reboot {})) }
    }
    pub fn poweroff() -> Job {
        Job { kind: Some(job::Kind::Poweroff(Poweroff {})) }
    }

    pub fn describe(&self) -> String {
        match &self.kind {
            Some(job::Kind::ResetSystem(r)) => format!("reset system to {}", r.image),
            Some(job::Kind::Reboot(_)) => "reboot".into(),
            Some(job::Kind::Poweroff(_)) => "power off".into(),
            Some(job::Kind::InstallImage(i)) => {
                let how = if i.parent.is_empty() { "whole system".to_string() } else { format!("changes since {}", i.parent) };
                format!("install {} ({how})", i.image)
            }
            Some(job::Kind::UpdateAgent(_)) => "update the agent".into(),
            None => "unknown job".into(),
        }
    }
}

/// A finished job's message as it reads later: the agent reports "installed
/// X; restarting now" just before it restarts, which is past by the time
/// anyone reads it.
pub fn settled_message(state: JobState, msg: &str) -> String {
    if state != JobState::Succeeded {
        return msg.to_string();
    }
    // The job's state already says it is done: drop what was about to happen.
    for now in ["; restarting now", "; rebooting", "; restarting it"] {
        if let Some(head) = msg.strip_suffix(now) {
            return head.to_string();
        }
    }
    match msg {
        "rebooting" | "powering off" => String::new(),
        _ => msg.to_string(),
    }
}

impl JobState {
    pub fn is_done(self) -> bool {
        matches!(self, JobState::Succeeded | JobState::Failed)
    }

    /// Short lowercase name, e.g. "running".
    pub fn short(self) -> &'static str {
        match self {
            JobState::Unspecified => "unknown",
            JobState::Queued => "queued",
            JobState::Dispatched => "dispatched",
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
        }
    }

    pub fn from_short(s: &str) -> JobState {
        [
            JobState::Queued,
            JobState::Dispatched,
            JobState::Running,
            JobState::Succeeded,
            JobState::Failed,
        ]
        .into_iter()
        .find(|j| j.short() == s)
        .unwrap_or(JobState::Unspecified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_round_trips() {
        let j = Job::reset_system("local-baseline");
        let bytes = j.encode_to_vec();
        assert_eq!(Job::decode(bytes.as_slice()).unwrap(), j);
        assert_eq!(j.describe(), "reset system to local-baseline");
    }

    #[test]
    fn unknown_job_kind_decodes_as_empty() {
        // An older agent receiving a job kind it doesn't know (field 99).
        let mut bytes = RunJob { job_id: 3, job: None }.encode_to_vec();
        // field 2 (job), length-delimited, containing field 99 varint 1
        bytes.extend_from_slice(&[0x12, 0x03, 0x98, 0x06, 0x01]);
        let rj = RunJob::decode(bytes.as_slice()).unwrap();
        assert_eq!(rj.job_id, 3);
        assert_eq!(rj.job.unwrap().kind, None);
    }

    #[test]
    fn state_names() {
        for s in [JobState::Queued, JobState::Running, JobState::Failed] {
            assert_eq!(JobState::from_short(s.short()), s);
        }
    }
}

#[cfg(test)]
mod settled_tests {
    use super::*;

    #[test]
    fn settles_restart_messages() {
        let ok = JobState::Succeeded;
        assert_eq!(settled_message(ok, "installed vm-v2; restarting now"), "installed vm-v2");
        assert_eq!(settled_message(ok, "reset to local-baseline; rebooting"), "reset to local-baseline");
        assert_eq!(settled_message(ok, "rebooting"), "");
        assert_eq!(settled_message(ok, "powering off"), "");
        assert_eq!(settled_message(ok, "updated the agent to 85d620c11433; restarting it"), "updated the agent to 85d620c11433");
        assert_eq!(settled_message(ok, "installed vm-v2; starts at the next restart"), "installed vm-v2; starts at the next restart");
        assert_eq!(settled_message(JobState::Running, "rebooting"), "rebooting");
    }
}
