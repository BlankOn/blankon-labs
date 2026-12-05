//! Messages shared by the BlankOn Labs master (`labmasterd`), the node agent
//! (`labagent`), and the tools (`labctl`, the desktop app).
//!
//! Everything is JSON. Two channels use these types:
//!
//! - **master ↔ agent**: a WebSocket over TLS on [`MASTER_PORT`]. `/enroll` for
//!   new nodes (server certificate only), `/agent` for enrolled nodes (client
//!   certificate required).
//! - **tools → master**: HTTP and a WebSocket for events on a Unix socket.
//!
//! Versions can differ: a node reset to an older image runs an older agent.
//! Unknown fields are ignored on both sides; an unknown job type makes the
//! agent report the job as failed instead of dropping the connection.

use serde::{Deserialize, Serialize};

/// Bumped only for changes old agents can't cope with.
pub const PROTOCOL_VERSION: u32 = 1;

/// TLS port for agents (`/enroll`, `/agent`).
pub const MASTER_PORT: u16 = 7443;

/// Default path of the master's admin socket.
pub const DEFAULT_SOCKET: &str = "/run/labmaster/labmaster.sock";

/// What an agent knows about its machine.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Facts {
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub agent_version: String,
    pub firmware: String,
    /// Subvolume mounted as `/`, e.g. "@".
    pub root_subvol: String,
    /// Adoption phase, e.g. "adopted" or "confirmed"; empty if not adopted.
    pub phase: String,
    pub images: Vec<String>,
    pub links: Vec<NetLink>,
    /// Users logged in right now.
    pub users: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetLink {
    pub name: String,
    pub mac: String,
    /// Negotiated speed, if the link is up and the driver reports it.
    pub speed_mbps: Option<u32>,
}

/// Something the master asks a node to do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Job {
    /// Replace the system with a fresh copy of an image, then reboot.
    ResetSystem { image: String },
    Reboot,
    Poweroff,
}

impl Job {
    pub fn describe(&self) -> String {
        match self {
            Job::ResetSystem { image } => format!("reset system to {image}"),
            Job::Reboot => "reboot".into(),
            Job::Poweroff => "power off".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Waiting for the node (offline, or busy with another job).
    Queued,
    /// Sent to the node.
    Dispatched,
    Running,
    Succeeded,
    Failed,
}

impl JobState {
    pub fn is_done(self) -> bool {
        matches!(self, JobState::Succeeded | JobState::Failed)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Dispatched => "dispatched",
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
        }
    }
    pub fn parse(s: &str) -> Option<JobState> {
        Some(match s {
            "queued" => JobState::Queued,
            "dispatched" => JobState::Dispatched,
            "running" => JobState::Running,
            "succeeded" => JobState::Succeeded,
            "failed" => JobState::Failed,
            _ => return None,
        })
    }
}

// ---------------------------------------------------------------- enrollment

/// First message on `/enroll`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub token: String,
    /// PEM certificate signing request for the agent's own key.
    pub csr_pem: String,
    pub facts: Facts,
    /// Set when resuming after a dropped connection.
    #[serde(default)]
    pub request_id: Option<String>,
}

/// Master's replies on `/enroll`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EnrollReply {
    /// Waiting for an admin. `code` is shown on the node's screen and in the app.
    Pending { request_id: String, code: String },
    Approved { node_id: String, node_name: String, cert_pem: String, ca_pem: String },
    Rejected { reason: String },
}

// ------------------------------------------------------------- agent channel

/// Agent → master on `/agent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMsg {
    Hello { protocol: u32, facts: Facts },
    Facts { facts: Facts },
    JobUpdate { job_id: i64, state: JobState, message: String },
}

/// Master → agent on `/agent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MasterMsg {
    Welcome { node_name: String, room: String },
    RunJob { job_id: i64, job: Job },
}

// ----------------------------------------------------------------- admin API

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeView {
    pub id: String,
    pub name: String,
    pub room: String,
    pub online: bool,
    /// Unix seconds.
    pub last_seen: Option<i64>,
    pub facts: Facts,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollmentView {
    pub id: String,
    pub code: String,
    pub facts: Facts,
    pub created_at: i64,
    /// The node is connected and waiting for an answer.
    pub waiting: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveRequest {
    pub name: String,
    pub room: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRequest {
    pub hours: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenView {
    pub token: String,
    pub expires_at: i64,
    /// What a node needs to enroll, besides the token.
    pub ca_pem: String,
}

/// Which nodes a job is for: names, a room, or both.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Target {
    #[serde(default)]
    pub nodes: Vec<String>,
    #[serde(default)]
    pub room: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRequest {
    pub target: Target,
    pub job: Job,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobView {
    pub id: i64,
    pub node_id: String,
    pub node_name: String,
    pub job: Job,
    pub state: JobState,
    pub message: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Pushed to tools on the `/events` WebSocket. Tools reload what changed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    NodesChanged,
    EnrollmentsChanged,
    JobsChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_tagged_json() {
        let m = MasterMsg::RunJob { job_id: 7, job: Job::ResetSystem { image: "local-baseline".into() } };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(
            s,
            r#"{"type":"run_job","job_id":7,"job":{"type":"reset_system","image":"local-baseline"}}"#
        );
    }

    #[test]
    fn tolerates_unknown_fields() {
        let s = r#"{"type":"hello","protocol":1,"facts":{"hostname":"pc-01","shoe_size":44},"extra":true}"#;
        let m: AgentMsg = serde_json::from_str(s).unwrap();
        match m {
            AgentMsg::Hello { facts, .. } => assert_eq!(facts.hostname, "pc-01"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn unknown_job_type_is_an_error_the_agent_can_catch() {
        let s = r#"{"type":"run_job","job_id":3,"job":{"type":"teleport"}}"#;
        assert!(serde_json::from_str::<MasterMsg>(s).is_err());
        let v: serde_json::Value = serde_json::from_str(s).unwrap();
        assert_eq!(v["job_id"], 3);
    }
}
