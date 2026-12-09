//! Agent state on the `@agent` subvolume (/var/lib/blankonlabs-agent/state.json).

use crate::layout::STATE_DIR;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// `adopt` ran; the first boot into `@` has not finished it yet.
    PendingFinalize,
    /// Running from `@`, baseline taken; the original system is still bootable.
    Adopted,
    /// The admin confirmed; the original system was retired.
    Confirmed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub phase: Phase,
    pub original_subvol: String,
    /// Other subvolumes of the original system (its /home, /var/log, ...),
    /// deleted when it is retired; their data was copied into the node's.
    #[serde(default)]
    pub original_extra: Vec<String>,
    pub firmware: String,
    pub boot_disk: String,
    pub adopted_at: String,
}

impl State {
    pub fn path() -> PathBuf {
        PathBuf::from(STATE_DIR).join("state.json")
    }

    pub fn load() -> Result<State> {
        let p = Self::path();
        let text = std::fs::read_to_string(&p)
            .with_context(|| format!("reading {} (is this machine adopted?)", p.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", p.display()))
    }

    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)? + "\n")
    }
}
