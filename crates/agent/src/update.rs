//! Updating the agent itself (job `UpdateAgent`, lab.proto): the master
//! sends the program it has (Node.FetchAgent); it is checked against the
//! job's sha256 and that it runs, then replaces the running program.
//! The agent then exits and systemd (Restart=always) starts the new one.

use crate::layout::AGENT_BIN;
use anyhow::{bail, Context, Result};
use blankonlabs_proto::stream::Hasher;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

/// Biggest program accepted (the static agent is a few MB).
const MAX_SIZE: u64 = 64 << 20;

/// sha256 (hex) of the program this process runs, worked out once.
pub fn own_sha256() -> String {
    static SUM: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SUM.get_or_init(|| file_sha256(Path::new("/proc/self/exe")).map(|s| hex(&s)).unwrap_or_default()).clone()
}

fn file_sha256(path: &Path) -> Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Hasher::default();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finish());
        }
        h.update(&buf[..n]);
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Fetches, checks and installs the master's agent. Returns the message for
/// the job; the caller restarts the agent.
pub fn update(
    job: &blankonlabs_proto::UpdateAgent,
    handle: &tokio::runtime::Handle,
    ch: tonic::transport::Channel,
    report: &dyn Fn(u32, &str),
) -> Result<String> {
    if job.sha256.len() != 32 {
        bail!("the job's sha256 has {} bytes, not 32", job.sha256.len());
    }
    if job.size == 0 || job.size > MAX_SIZE {
        bail!("the agent program would be {} bytes; refusing", job.size);
    }
    let want = hex(&job.sha256);
    if own_sha256() == want {
        return Ok("the agent is already up to date".into());
    }
    report(0, "Downloading the new agent");
    let data = fetch(job, handle, ch)?;
    // The program the service runs: /usr/bin/blankonlabs-agent, or /usr/local/sbin
    // on a computer adopted before the agent moved.
    let own = std::env::current_exe().unwrap_or_else(|_| AGENT_BIN.into());
    install(&data, &job.sha256, &own)?;
    Ok(format!("updated the agent to {}; restarting it", &want[..12]))
}

fn fetch(job: &blankonlabs_proto::UpdateAgent, handle: &tokio::runtime::Handle, ch: tonic::transport::Channel) -> Result<Vec<u8>> {
    let mut client = blankonlabs_proto::node_client::NodeClient::new(ch);
    let req = blankonlabs_proto::FetchAgentRequest { sha256: job.sha256.clone() };
    handle.block_on(async {
        let mut stream = tokio::time::timeout(Duration::from_secs(60), client.fetch_agent(req))
            .await
            .context("the master didn't answer")?
            .map_err(|s| anyhow::anyhow!("the master refused: {}", s.message()))?
            .into_inner();
        let mut data = Vec::with_capacity(job.size as usize);
        loop {
            let chunk = tokio::time::timeout(Duration::from_secs(60), stream.message())
                .await
                .context("the download stalled")?
                .map_err(|s| anyhow::anyhow!("download failed: {}", s.message()))?;
            match chunk {
                Some(c) => {
                    data.extend_from_slice(&c.data);
                    if data.len() as u64 > job.size {
                        bail!("the master sent more than {} bytes", job.size);
                    }
                }
                None => break,
            }
        }
        if data.len() as u64 != job.size {
            bail!("got {} of {} bytes", data.len(), job.size);
        }
        Ok(data)
    })
}

/// Checks `data` (sha256, and that it runs) and puts it in place of `dest`
/// atomically.
fn install(data: &[u8], sha256: &[u8], dest: &Path) -> Result<()> {
    let mut h = Hasher::default();
    h.update(data);
    if h.finish().as_slice() != sha256 {
        bail!("the downloaded agent is damaged: its sha256 doesn't match");
    }
    let dir = dest.parent().context("agent path has no directory")?;
    let tmp = dir.join(".blankonlabs-agent.new");
    let _ = std::fs::remove_file(&tmp);
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    // It must at least start on this computer.
    let ok = std::process::Command::new(&tmp)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        bail!("the new agent doesn't run on this computer; keeping the old one");
    }
    std::fs::rename(&tmp, dest).with_context(|| format!("replacing {}", dest.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_only_a_checked_program_that_runs() {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("blankonlabs-agent");
        std::fs::write(&dest, b"old").unwrap();
        let good = b"#!/bin/sh\nexit 0\n".to_vec();
        let sum = |b: &[u8]| {
            let mut h = Hasher::default();
            h.update(b);
            h.finish()
        };
        assert!(install(&good, &[0; 32], &dest).unwrap_err().to_string().contains("damaged"));
        let bad = b"#!/bin/sh\nexit 1\n".to_vec();
        assert!(install(&bad, &sum(&bad), &dest).unwrap_err().to_string().contains("doesn't run"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
        install(&good, &sum(&good), &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), good);
        assert!(!d.path().join(".blankonlabs-agent.new").exists());
        assert_eq!(own_sha256().len(), 64);
    }
}
