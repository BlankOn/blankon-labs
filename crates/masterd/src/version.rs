//! Saving a VM as an image version (SaveVersion), separate from deploying
//! it (deploy.rs). The VM must be off: its disk is held while the version
//! is captured (capture.rs) into stream files the master keeps.

use crate::app::{log, App};
use crate::capture;
use crate::db::{VersionRow, VersionState};
use anyhow::{anyhow, Context, Result};
use labproto::event;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Starts saving the next version of `vm`; returns it at once (saving).
pub fn start(app: &Arc<App>, vm: &str, note: &str) -> Result<VersionRow> {
    let note: String = note.trim().chars().take(200).collect();
    let hold = app.vms.hold(vm, "Saving a version")?;
    let (version, image) = {
        let db = app.db();
        let version = db.next_version(vm)?;
        let image = format!("{vm}-v{version}");
        db.add_version(vm, version, &image, &note)?;
        (version, image)
    };
    log(format!("saving {vm} as {image}"));
    app.emit(event::Kind::Versions);
    let (app2, vm2) = (app.clone(), vm.to_string());
    tokio::spawn(async move {
        let r = save(&app2, hold, &vm2, version).await;
        if let Err(e) = r {
            let msg = format!("{e:#}");
            log(format!("saving {vm2} v{version} failed: {msg}"));
            let _ = app2.db().set_version_state(&vm2, version, VersionState::Failed, &msg, 0);
        }
        app2.emit(event::Kind::Versions);
        app2.emit(event::Kind::Vms);
    });
    app.db().version(vm, version)?.context("version vanished")
}

async fn save(app: &Arc<App>, hold: crate::vm::VmHold, vm: &str, version: u32) -> Result<()> {
    let out_dir = crate::deploy::images_dir(app);
    std::fs::create_dir_all(&out_dir)?;
    let captured = {
        let (app, vm) = (app.clone(), vm.to_string());
        tokio::task::spawn_blocking(move || {
            let disk = hold.disk();
            let mut last = Instant::now() - Duration::from_secs(10);
            let mut progress = |text: &str, pct: u32| {
                if last.elapsed() >= Duration::from_millis(700) {
                    last = Instant::now();
                    let _ = app.db().set_version_state(&vm, version, VersionState::Saving, text, pct);
                    app.emit(event::Kind::Versions);
                }
            };
            let r = capture::capture(&disk, &vm, version, &out_dir, &mut progress);
            drop(hold);
            r
        })
        .await
        .map_err(|e| anyhow!("saving crashed: {e}"))??
    };
    let full = crate::deploy::stream_row(&captured.image, "", &captured.full);
    let delta = captured.delta.as_ref().map(|(parent, s)| crate::deploy::stream_row(&captured.image, parent, s));
    let db = app.db();
    db.add_stream(&full)?;
    if let Some(d) = &delta {
        db.add_stream(d)?;
    }
    // Stream files of versions the VM's disk no longer has were deleted.
    db.prune_streams()?;
    db.set_version_saved(vm, version, &captured.os, full.size, delta.as_ref().map_or(0, |d| d.size))?;
    log(format!(
        "saved {} ({} MB whole{})",
        captured.image,
        full.size >> 20,
        delta.as_ref().map(|d| format!(", {} MB changes since {}", d.size >> 20, d.parent)).unwrap_or_default()
    ));
    Ok(())
}

/// Deletes a saved version: its stream files on the master, and its copy
/// in the VM's disk if the VM is off (else a later save prunes it).
/// Computers that have it keep it.
pub async fn delete(app: &Arc<App>, vm: &str, version: u32) -> Result<()> {
    let v = app.db().version(vm, version)?.with_context(|| format!("{vm} has no version {version}"))?;
    match v.state {
        VersionState::Saving => anyhow::bail!("{} is still being saved.", v.image),
        VersionState::Deleted => return Ok(()),
        _ => {}
    }
    let busy = app
        .db()
        .recent_deploys(50)?
        .into_iter()
        .filter(|d| d.image == v.image)
        .filter_map(|d| crate::deploy::view(app, d).ok())
        .any(|d| matches!(d.state, crate::db::DeployState::Testing | crate::db::DeployState::Sending));
    if busy {
        anyhow::bail!("{} is being deployed right now. Wait until the deploy is done.", v.image);
    }
    for s in app.db().streams_of(&v.image)? {
        let _ = std::fs::remove_file(&s.path);
    }
    app.db().prune_streams()?;
    app.db().set_version_state(vm, version, VersionState::Deleted, "", 0)?;
    // The copy inside the VM's disk, if the disk is free.
    if let Ok(hold) = app.vms.hold(vm, "Deleting a version") {
        let (vm2, image) = (vm.to_string(), v.image.clone());
        let r = tokio::task::spawn_blocking(move || capture::delete_version(&hold.disk(), &vm2, &image)).await;
        if let Ok(Err(e)) = r {
            log(format!("deleting {} from {vm}'s disk: {e:#}", v.image));
        }
    }
    log(format!("deleted {}", v.image));
    app.emit(event::Kind::Versions);
    Ok(())
}

/// A version as shown: whether the master can still send it, and which
/// computers have and run it.
pub fn info(app: &App, v: VersionRow, nodes: &[crate::db::Node]) -> labproto::VersionInfo {
    let available = v.state == VersionState::Ready
        && app.db().streams_of(&v.image).map(|s| s.iter().any(|s| s.parent.is_empty())).unwrap_or(false);
    let have = nodes.iter().filter(|n| n.facts.images.contains(&v.image)).count() as u32;
    let running: Vec<&crate::db::Node> = nodes.iter().filter(|n| n.facts.system_image == v.image).collect();
    let mut rooms: Vec<String> = running.iter().map(|n| n.room.clone()).collect();
    rooms.sort();
    rooms.dedup();
    let state = match v.state {
        VersionState::Saving => labproto::VersionState::Saving,
        VersionState::Ready => labproto::VersionState::Ready,
        VersionState::Failed => labproto::VersionState::Failed,
        VersionState::Deleted => labproto::VersionState::Deleted,
    };
    labproto::VersionInfo {
        vm: v.vm,
        version: v.version,
        image: v.image,
        state: state as i32,
        message: v.message,
        percent: v.percent,
        note: v.note,
        created_at: v.created_at,
        full_bytes: v.full_bytes,
        delta_bytes: v.delta_bytes,
        os: v.os,
        available,
        computers_have: have,
        computers_running: running.len() as u32,
        rooms_running: rooms,
    }
}
