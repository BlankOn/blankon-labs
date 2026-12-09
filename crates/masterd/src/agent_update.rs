//! Keeping agents up to date: the master has the agent program it was
//! installed with (next to blankonlabs-masterd, or --agent-binary). An agent whose
//! program differs (Facts.agent_sha256) gets an UpdateAgent job when it
//! connects, and fetches the program with Node.FetchAgent.

use crate::app::{log, App};
use crate::db::Node;
use anyhow::Result;
use blankonlabs_proto::{job, AgentStatus, Job, JobState, UpdateAgent};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// After a failed update to the same program, wait this long before trying again.
const RETRY_AFTER: i64 = 6 * 3600;

#[derive(Clone)]
pub struct Program {
    pub path: PathBuf,
    pub size: u64,
    pub sha256: [u8; 32],
    pub hex: String,
}

/// Where the agent program is by default: next to blankonlabs-masterd (make install
/// puts both in the same directory).
pub fn default_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("blankonlabs-agent")))
        .unwrap_or_else(|| PathBuf::from("/usr/local/sbin/blankonlabs-agent"))
}

static CACHE: Mutex<Option<(PathBuf, SystemTime, u64, Program)>> = Mutex::new(None);

/// The agent program the master hands out, if it has one. Re-read when the
/// file changes (e.g. after `make install`).
pub fn program(path: &Path) -> Option<Program> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file() && m.len() > 0)?;
    let mtime = meta.modified().ok()?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((p, t, len, prog)) = cache.as_ref() {
        if p == path && *t == mtime && *len == meta.len() {
            return Some(prog.clone());
        }
    }
    let data = std::fs::read(path).ok()?;
    let mut h = blankonlabs_proto::stream::Hasher::default();
    h.update(&data);
    let sha256 = h.finish();
    let prog = Program {
        path: path.to_path_buf(),
        size: data.len() as u64,
        sha256,
        hex: sha256.iter().map(|b| format!("{b:02x}")).collect(),
    };
    *cache = Some((path.to_path_buf(), mtime, meta.len(), prog.clone()));
    Some(prog)
}

fn is_update(j: &Job) -> bool {
    matches!(j.kind, Some(job::Kind::UpdateAgent(_)))
}

/// How a node's agent compares with the master's program.
pub fn status(app: &App, n: &Node) -> AgentStatus {
    let Some(prog) = program(&app.agent_bin) else { return AgentStatus::Unspecified };
    if n.facts.agent_sha256.is_empty() {
        return AgentStatus::TooOld;
    }
    if n.facts.agent_sha256 == prog.hex {
        return AgentStatus::Current;
    }
    let pending = app
        .db()
        .jobs_for_node(&n.id, 20)
        .unwrap_or_default()
        .into_iter()
        .any(|j| is_update(&j.job) && !j.state.is_done());
    if pending {
        AgentStatus::Updating
    } else {
        AgentStatus::Outdated
    }
}

/// Queues an UpdateAgent job for the node if its agent differs and can
/// update itself, unless one is pending or the last try at this program
/// failed recently. Call before dispatching.
pub fn check(app: &App, node_id: &str) -> Result<()> {
    let Some(prog) = program(&app.agent_bin) else { return Ok(()) };
    let Some(node) = app.db().node(node_id)? else { return Ok(()) };
    let theirs = &node.facts.agent_sha256;
    if theirs.is_empty() || *theirs == prog.hex {
        return Ok(());
    }
    let now = crate::db::now();
    for j in app.db().jobs_for_node(node_id, 50)? {
        let Some(job::Kind::UpdateAgent(u)) = &j.job.kind else { continue };
        if !j.state.is_done() {
            return Ok(()); // already on its way
        }
        if u.sha256 == prog.sha256 && j.state == JobState::Failed && now - j.updated_at < RETRY_AFTER {
            return Ok(());
        }
    }
    let job = Job { kind: Some(job::Kind::UpdateAgent(UpdateAgent { size: prog.size, sha256: prog.sha256.to_vec() })) };
    let id = app.db().add_job(node_id, &job)?;
    log(format!("{}: agent {} differs from {}; updating it (job {id})", node.name, short(theirs), short(&prog.hex)));
    app.emit(blankonlabs_proto::event::Kind::Jobs);
    Ok(())
}

fn short(s: &str) -> &str {
    &s[..s.len().min(12)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_caches_the_program() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("blankonlabs-agent");
        assert!(program(&p).is_none());
        std::fs::write(&p, b"abc").unwrap();
        let a = program(&p).unwrap();
        assert_eq!(a.hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(a.size, 3);
        std::fs::write(&p, b"abcd").unwrap();
        assert_eq!(program(&p).unwrap().size, 4, "re-read after a change");
    }
}
