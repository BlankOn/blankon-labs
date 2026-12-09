//! Saving a VM as an image version (SaveVersion), separate from deploying
//! it (deploy.rs). The VM must be off: its disk is held while the version
//! is captured (capture.rs) into stream files the master keeps.

use crate::app::{log, App};
use crate::capture;
use crate::db::{VersionRow, VersionState};
use anyhow::{anyhow, Context, Result};
use blankonlabs_proto::event;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Whether a deploy is sending `image` (or testing it) right now.
fn being_deployed(app: &App, image: &str) -> Result<bool> {
    // Fetched first: `view` asks the database again, and the lock taken by
    // `db()` in one long expression would still be held (a deadlock that
    // stopped the whole daemon).
    let deploys = app.db().recent_deploys(50)?;
    Ok(deploys
        .into_iter()
        .filter(|d| d.image == image)
        .filter_map(|d| crate::deploy::view(app, d).ok())
        .any(|d| matches!(d.state, crate::db::DeployState::Testing | crate::db::DeployState::Sending)))
}

/// Versions whose stream files the master keeps, per VM (newest first).
const KEEP_STREAMS: usize = 3;

/// A snapshot's name: 1-40 characters, letters, digits, spaces and a few
/// marks (it ends up in the computers' boot menu).
pub fn check_name(name: &str) -> Result<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        anyhow::bail!("Give the snapshot a name, e.g. \"Added GIMP\".");
    }
    if name.chars().count() > 40 {
        anyhow::bail!("A snapshot name has at most 40 characters.");
    }
    if let Some(c) = name.chars().find(|c| !(c.is_alphanumeric() || " .,-_+()&:#/'".contains(*c))) {
        anyhow::bail!("A snapshot name can't contain “{c}”.");
    }
    Ok(name)
}

/// Starts taking a snapshot of `vm` (it must be off): a copy of its disk,
/// then the next version made from it. Returns the version at once (saving).
/// With `replace`, a snapshot of `vm` with the same name is deleted once the
/// new one is saved; if saving fails, it stays.
pub fn start(app: &Arc<App>, vm: &str, name: &str, replace: bool) -> Result<VersionRow> {
    let name = check_name(name)?;
    let same_name = {
        let versions = app.db().versions()?;
        versions
            .into_iter()
            .find(|v| v.vm == vm && v.state != VersionState::Deleted && v.note.eq_ignore_ascii_case(&name))
    };
    let replaces = match same_name {
        None => None,
        Some(_) if !replace => anyhow::bail!("{vm} already has a snapshot named “{name}”."),
        Some(old) if old.state == VersionState::Saving => {
            anyhow::bail!("The snapshot “{name}” of {vm} is still being saved. Wait until it is done.")
        }
        Some(old) if being_deployed(app, &old.image)? => {
            anyhow::bail!("The snapshot “{name}” of {vm} is being deployed right now. Wait until the deploy is done.")
        }
        Some(old) => Some(old.version),
    };
    // The VM must be off and free; checked now so the error comes at once.
    drop(app.vms.hold(vm, "Taking a snapshot")?);
    let (version, image) = {
        let db = app.db();
        let version = db.next_version(vm)?;
        let image = format!("{vm}-v{version}");
        db.add_version(vm, version, &image, &name)?;
        (version, image)
    };
    log(format!("taking snapshot “{name}” of {vm} ({image})"));
    app.emit(event::Kind::Versions);
    let (app2, vm2) = (app.clone(), vm.to_string());
    tokio::spawn(async move {
        let r = save(&app2, &vm2, version, &name).await;
        match r {
            Err(e) => {
                let msg = format!("{e:#}");
                log(format!("snapshot of {vm2} (v{version}) failed: {msg}"));
                let _ = app2.db().set_version_state(&vm2, version, VersionState::Failed, &msg, 0);
            }
            Ok(()) => {
                if let Some(old) = replaces {
                    if let Err(e) = delete(&app2, &vm2, old).await {
                        log(format!("replacing “{name}” of {vm2}: couldn't delete the old one (v{old}): {e:#}"));
                    }
                }
            }
        }
        app2.emit(event::Kind::Versions);
        app2.emit(event::Kind::Vms);
    });
    app.db().version(vm, version)?.context("version vanished")
}

async fn save(app: &Arc<App>, vm: &str, version: u32, name: &str) -> Result<()> {
    // 1. A copy of the disk, to restore the VM to exactly this.
    app.db().set_version_state(vm, version, VersionState::Saving, "Securing the snapshot…", 0)?;
    app.emit(event::Kind::Versions);
    let snap = app.vms.snapshot(vm, name).await.context("securing the snapshot")?;
    app.db().set_version_snapshot(vm, version, &snap.id)?;
    app.emit(event::Kind::Vms);

    // 2. The version, for computers.
    let hold = app.vms.hold(vm, "Taking a snapshot")?;
    let out_dir = crate::deploy::images_dir(app);
    std::fs::create_dir_all(&out_dir)?;
    let captured = {
        let vm_title = app.vms.title(vm);
        let (app, vm, name) = (app.clone(), vm.to_string(), name.to_string());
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
            let r = capture::capture(&disk, &vm, version, (&vm_title, &name), &out_dir, &mut progress);
            drop(hold);
            r
        })
        .await
        .map_err(|e| anyhow!("saving crashed: {e}"))??
    };
    let full = crate::deploy::stream_row(&captured.image, "", &captured.full);
    let delta = captured.delta.as_ref().map(|(parent, s)| crate::deploy::stream_row(&captured.image, parent, s));
    {
        let db = app.db();
        db.add_stream(&full)?;
        if let Some(d) = &delta {
            db.add_stream(d)?;
        }
        db.set_version_saved(vm, version, &captured.os, full.size, delta.as_ref().map_or(0, |d| d.size))?;
    }
    keep_newest_streams(app, vm)?;
    log(format!(
        "saved {} ({} MB whole{})",
        captured.image,
        full.size >> 20,
        delta.as_ref().map(|d| format!(", {} MB changes since {}", d.size >> 20, d.parent)).unwrap_or_default()
    ));
    Ok(())
}

/// The master keeps the stream files of a VM's newest saved versions; older
/// ones can then only go to computers that have them.
fn keep_newest_streams(app: &App, vm: &str) -> Result<()> {
    let old: Vec<String> = app
        .db()
        .versions()?
        .into_iter()
        .filter(|v| v.vm == vm && v.state == VersionState::Ready)
        .skip(KEEP_STREAMS)
        .map(|v| v.image)
        .collect();
    for image in old {
        for s in app.db().streams_of(&image)? {
            let _ = std::fs::remove_file(&s.path);
        }
    }
    app.db().prune_streams(&crate::deploy::images_dir(app))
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
    if being_deployed(app, &v.image)? {
        anyhow::bail!("{} is being deployed right now. Wait until the deploy is done.", v.image);
    }
    for s in app.db().streams_of(&v.image)? {
        let _ = std::fs::remove_file(&s.path);
    }
    app.db().prune_streams(&crate::deploy::images_dir(app))?;
    app.db().set_version_state(vm, version, VersionState::Deleted, "", 0)?;
    // Its copy of the VM's disk goes too.
    if !v.snapshot_id.is_empty() {
        if let Err(e) = app.vms.delete_snapshot(vm, &v.snapshot_id).await {
            log(format!("deleting the snapshot of {}: {e:#}", v.image));
        }
        app.emit(event::Kind::Vms);
    }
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
pub fn info(app: &App, v: VersionRow, nodes: &[crate::db::Node]) -> blankonlabs_proto::VersionInfo {
    let available = v.state == VersionState::Ready
        && app.db().streams_of(&v.image).map(|s| s.iter().any(|s| s.parent.is_empty())).unwrap_or(false);
    let have = nodes.iter().filter(|n| n.facts.images.contains(&v.image)).count() as u32;
    let running: Vec<&crate::db::Node> = nodes.iter().filter(|n| n.facts.system_image == v.image).collect();
    let mut rooms: Vec<String> = running.iter().map(|n| n.room.clone()).collect();
    rooms.sort();
    rooms.dedup();
    let state = match v.state {
        VersionState::Saving => blankonlabs_proto::VersionState::Saving,
        VersionState::Ready => blankonlabs_proto::VersionState::Ready,
        VersionState::Failed => blankonlabs_proto::VersionState::Failed,
        VersionState::Deleted => blankonlabs_proto::VersionState::Deleted,
    };
    blankonlabs_proto::VersionInfo {
        vm: v.vm,
        version: v.version,
        image: v.image,
        state: state as i32,
        message: v.message,
        percent: v.percent,
        name: v.note,
        snapshot_id: v.snapshot_id,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_app(dir: &std::path::Path) -> Arc<App> {
        crate::pki::init(dir, &[]).unwrap();
        let pki = crate::pki::load(dir).unwrap();
        let db = crate::db::Db::open(&dir.join("master.db")).unwrap();
        let vms = crate::vm::Vms::new(dir).unwrap();
        Arc::new(App::new(db, pki, 0, vms, dir.to_path_buf()))
    }

    /// Deleting a version while a deploy of it is in the "sending" state
    /// asks the database from inside an expression that already holds its
    /// lock. That used to freeze the whole daemon.
    #[test]
    fn delete_with_a_deploy_does_not_lock_up() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let r = rt.block_on(async {
                let app = test_app(&dir);
                {
                    let db = app.db();
                    db.add_version("vm1", 1, "vm1-v1", "first").unwrap();
                    db.set_version_saved("vm1", 1, "Test OS", 10, 0).unwrap();
                    let id = db.add_deploy("vm1", 1, "vm1-v1", &["Lab 1".to_string()], true, false).unwrap();
                    db.set_deploy_state(id, crate::db::DeployState::Sending, "", 0).unwrap();
                    // Nested use on the same thread is fine.
                    assert!(app.db().version("vm1", 1).unwrap().is_some());
                    assert!(app.db_reachable(Duration::from_millis(10)));
                }
                // Held by another thread: not reachable, and it comes back.
                let app2 = app.clone();
                let (held, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
                let t = std::thread::spawn(move || {
                    let _db = app2.db();
                    held.0.send(()).unwrap();
                    let _ = release.1.recv();
                });
                held.1.recv().unwrap();
                assert!(!app.db_reachable(Duration::from_millis(50)));
                release.0.send(()).unwrap();
                t.join().unwrap();
                assert!(app.db_reachable(Duration::from_millis(50)));

                delete(&app, "vm1", 1).await.map_err(|e| format!("{e:#}"))
            });
            let _ = tx.send(r);
        });
        let r = rx.recv_timeout(Duration::from_secs(20)).expect("deleting a version locked up");
        // The deploy has no computers left to wait for: the version goes.
        r.unwrap();
    }
}
