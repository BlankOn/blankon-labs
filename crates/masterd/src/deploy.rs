//! Deploying a VM to rooms (docs/vm-golden-image.md).
//!
//! 1. Save: the VM's disk (VM off, held) becomes the next image version
//!    `<vm>-v<n>`, written as encrypted stream files (capture.rs): the whole
//!    system, and the changes since the previous version when there is one.
//! 2. Optionally try it on one computer first: it installs, restarts, and
//!    must come back running the new image.
//! 3. Send: one InstallImage job per computer. Computers that already have
//!    the previous version get only the changes. Online computers on the
//!    same network get the stream by one multicast session (udpcast) per
//!    stream; the rest, and anyone the session misses, fetch it by unicast
//!    (Node.FetchImage). Offline computers get their job when they connect.
//!
//! A deploy's progress is worked out from its jobs when it is read.

use crate::app::{log, App};
use crate::capture;
use crate::db::{DeployRow, DeployState, JobRow, Node, StreamRow};
use anyhow::{anyhow, bail, Context, Result};
use labproto::{event, install_image, job, InstallImage, Job, JobState, Multicast};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Older versions of the VM's image kept on each computer, besides the new one.
const KEEP_IMAGES: u32 = 2;
/// The test computer must be back with the new system within this time.
const TEST_TIMEOUT: Duration = Duration::from_secs(20 * 60);

pub fn images_dir(app: &App) -> PathBuf {
    app.data_dir.join("images")
}

/// What `Deploy` was asked for, checked.
pub struct Request {
    pub vm: String,
    pub rooms: Vec<String>,
    pub reboot_now: bool,
    pub test_first: bool,
}

/// Nodes in any of `rooms` (case-insensitive), by name.
fn nodes_in(app: &App, rooms: &[String]) -> Result<Vec<Node>> {
    Ok(app
        .db()
        .nodes()?
        .into_iter()
        .filter(|n| rooms.iter().any(|r| r.eq_ignore_ascii_case(&n.room)))
        .collect())
}

/// Starts a deploy: holds the VM and records it, then saves and sends in
/// the background. Errors are for people.
pub fn start(app: &Arc<App>, req: Request) -> Result<DeployRow> {
    let rooms: Vec<String> = req.rooms.iter().map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
    if rooms.is_empty() {
        bail!("Choose at least one room.");
    }
    if nodes_in(app, &rooms)?.is_empty() {
        bail!("There are no computers in {}.", rooms.join(", "));
    }
    let hold = app.vms.hold(&req.vm, "Saving a version to deploy")?;
    let (id, version, image) = {
        let db = app.db();
        let version = db.next_version(&req.vm)?;
        let image = format!("{}-v{version}", req.vm);
        let id = db.add_deploy(&req.vm, version, &image, &rooms, req.reboot_now, req.test_first)?;
        (id, version, image)
    };
    log(format!("deploy {id}: saving {} as {image} for {}", req.vm, rooms.join(", ")));
    app.emit(event::Kind::Deploys);
    let app2 = app.clone();
    let vm = req.vm.clone();
    tokio::spawn(async move {
        if let Err(e) = run(&app2, id, hold, &vm, version, &rooms, req.reboot_now, req.test_first).await {
            let msg = format!("{e:#}");
            log(format!("deploy {id} failed: {msg}"));
            let _ = app2.db().set_deploy_state(id, DeployState::Failed, &msg, 0);
            app2.emit(event::Kind::Deploys);
        }
    });
    app.db().deploy(id)?.context("deploy vanished")
}

#[allow(clippy::too_many_arguments)]
async fn run(
    app: &Arc<App>,
    id: i64,
    hold: crate::vm::VmHold,
    vm: &str,
    version: u32,
    rooms: &[String],
    reboot_now: bool,
    test_first: bool,
) -> Result<()> {
    // 1. Save.
    let out_dir = images_dir(app);
    std::fs::create_dir_all(&out_dir)?;
    let captured = {
        let (app, vm) = (app.clone(), vm.to_string());
        tokio::task::spawn_blocking(move || {
            let disk = hold.disk();
            let mut last = Instant::now() - Duration::from_secs(10);
            let mut progress = |text: &str, pct: u32| {
                if last.elapsed() >= Duration::from_millis(700) {
                    last = Instant::now();
                    let _ = app.db().set_deploy_state(id, DeployState::Saving, text, pct);
                    app.emit(event::Kind::Deploys);
                }
            };
            let r = capture::capture(&disk, &vm, version, &out_dir, &mut progress);
            drop(hold);
            r
        })
        .await
        .map_err(|e| anyhow!("saving crashed: {e}"))??
    };
    let full = stream_row(&captured.image, "", &captured.full);
    let delta = captured.delta.as_ref().map(|(parent, s)| stream_row(&captured.image, parent, s));
    {
        let db = app.db();
        db.add_stream(&full)?;
        if let Some(d) = &delta {
            db.add_stream(d)?;
        }
        db.set_deploy_sizes(id, full.size, delta.as_ref().map_or(0, |d| d.size))?;
        db.prune_streams()?;
    }
    log(format!(
        "deploy {id}: saved {} ({} MB whole{})",
        captured.image,
        full.size >> 20,
        delta.as_ref().map(|d| format!(", {} MB changes since {}", d.size >> 20, d.parent)).unwrap_or_default()
    ));
    let plan = Plan { image: captured.image.clone(), vm: vm.to_string(), full, delta };

    let mut targets = nodes_in(app, rooms)?;
    cancel_older_installs(app, &targets, id)?;

    // 2. One computer first.
    if test_first && targets.len() > 1 {
        let pick = targets.iter().position(|n| app.is_online(&n.id)).unwrap_or(0);
        let test = targets.remove(pick);
        app.db().set_deploy_state(id, DeployState::Testing, &format!("Trying it on {} first", test.name), 0)?;
        app.emit(event::Kind::Deploys);
        let job_id = app.db().add_job(&test.id, &plan.job(&test, install_image::Switch::Now, None))?;
        app.db().add_deploy_jobs(id, &[job_id])?;
        app.emit(event::Kind::Jobs);
        app.dispatch(&test.id)?;
        wait_for_test(app, &test, job_id, &plan.image).await?;
        log(format!("deploy {id}: {} runs {}", test.name, plan.image));
    }

    // 3. Everyone else.
    app.db().set_deploy_state(id, DeployState::Sending, "Sending", 0)?;
    let switch = if reboot_now { install_image::Switch::Now } else { install_image::Switch::NextBoot };
    let mut sessions: BTreeMap<(String, SocketAddr), Vec<Node>> = BTreeMap::new();
    let mut solo = Vec::new();
    for n in targets {
        match app.local_addr(&n.id).filter(|a| !a.ip().is_loopback()) {
            Some(addr) => sessions.entry((plan.stream_for(&n).id.clone(), addr)).or_default().push(n),
            None => solo.push(n),
        }
    }
    let mut job_ids = Vec::new();
    let mut to_dispatch = Vec::new();
    for ((stream_id, addr), nodes) in sessions {
        let session = if nodes.len() >= 2 { start_multicast(app, &stream_id, addr, &nodes) } else { None };
        for n in nodes {
            let jid = app.db().add_job(&n.id, &plan.job(&n, switch, session.clone()))?;
            job_ids.push(jid);
            to_dispatch.push(n.id.clone());
            if let Some(m) = &session {
                watch_multicast(app.clone(), m.portbase, jid);
            }
        }
    }
    for n in solo {
        job_ids.push(app.db().add_job(&n.id, &plan.job(&n, switch, None))?);
        to_dispatch.push(n.id.clone());
    }
    app.db().add_deploy_jobs(id, &job_ids)?;
    for node_id in to_dispatch {
        app.dispatch(&node_id)?;
    }
    app.emit(event::Kind::Jobs);
    app.emit(event::Kind::Deploys);
    Ok(())
}

fn stream_row(image: &str, parent: &str, s: &capture::Stream) -> StreamRow {
    StreamRow {
        id: s.id.clone(),
        image: image.to_string(),
        parent: parent.to_string(),
        path: s.path.to_string_lossy().into_owned(),
        size: s.size,
        sha256: s.sha256.to_vec(),
        key: s.key.to_vec(),
        nonce: s.nonce.to_vec(),
    }
}

struct Plan {
    image: String,
    vm: String,
    full: StreamRow,
    delta: Option<StreamRow>,
}

impl Plan {
    /// The changes if the node has the previous version, else the whole system.
    fn stream_for(&self, n: &Node) -> &StreamRow {
        match &self.delta {
            Some(d) if n.facts.images.contains(&d.parent) => d,
            _ => &self.full,
        }
    }

    fn job(&self, n: &Node, switch: install_image::Switch, multicast: Option<Multicast>) -> Job {
        let s = self.stream_for(n);
        Job {
            kind: Some(job::Kind::InstallImage(InstallImage {
                image: self.image.clone(),
                parent: s.parent.clone(),
                stream: s.id.clone(),
                size: s.size,
                sha256: s.sha256.clone(),
                key: s.key.clone(),
                nonce: s.nonce.clone(),
                multicast,
                switch: switch as i32,
                prune_prefix: format!("{}-v", self.vm),
                keep: KEEP_IMAGES,
            })),
        }
    }
}

/// Queued installs from earlier deploys would only be replaced: drop them.
fn cancel_older_installs(app: &App, targets: &[Node], id: i64) -> Result<()> {
    let db = app.db();
    for n in targets {
        for j in db.queued_jobs(&n.id)? {
            if matches!(j.job.kind, Some(job::Kind::InstallImage(_))) {
                db.set_job_state(j.id, JobState::Failed, &format!("replaced by a newer deploy ({id})"))?;
            }
        }
    }
    Ok(())
}

async fn wait_for_test(app: &App, test: &Node, job_id: i64, image: &str) -> Result<()> {
    let start = Instant::now();
    let mut events = app.events.subscribe();
    loop {
        let job = app.db().job(job_id)?.context("the test job vanished")?;
        if job.state == JobState::Failed {
            bail!("{} couldn't install it: {}", test.name, job.message);
        }
        if job.state == JobState::Succeeded && app.is_online(&test.id) {
            let running = app.db().node(&test.id)?.map(|n| n.facts.system_image).unwrap_or_default();
            if running == image {
                return Ok(());
            }
        }
        if start.elapsed() > TEST_TIMEOUT {
            bail!(
                "{} didn't come back with the new system within {} minutes. Check its screen; \
                 its boot menu has \"Previous system\".",
                test.name,
                TEST_TIMEOUT.as_secs() / 60
            );
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
    }
}

// ---------------------------------------------------------------- multicast

static NEXT_PORT: AtomicU32 = AtomicU32::new(0);

fn udp_sender() -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| PathBuf::from(d).join("udp-sender"))
        .find(|p| p.is_file())
}

/// Starts udp-sender for `nodes` (all reached through local address
/// `addr`). None if multicast isn't possible; they then fetch by unicast.
fn start_multicast(app: &Arc<App>, stream_id: &str, addr: SocketAddr, nodes: &[Node]) -> Option<Multicast> {
    let sender = udp_sender()?;
    let Some(iface) = crate::access::iface_with_ip(addr.ip()) else {
        log(format!("multicast: no interface has {}; using unicast", addr.ip()));
        return None;
    };
    let stream = app.db().stream(stream_id).ok()??;
    let portbase = 9100 + 2 * (NEXT_PORT.fetch_add(1, Ordering::Relaxed) % 200);
    let mut cmd = tokio::process::Command::new(sender);
    cmd.args(["--file", &stream.path, "--portbase", &portbase.to_string(), "--interface", &iface])
        .args(["--nokbd", "--no-progress", "--nopointopoint"])
        .args(["--min-receivers", &nodes.len().to_string(), "--max-wait", "60"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log(format!("multicast: can't start udp-sender: {e}; using unicast"));
            return None;
        }
    };
    app.multicast.lock().expect("multicast").insert(portbase);
    log(format!(
        "multicast session {portbase} on {iface}: {} to {} computers",
        stream_id,
        nodes.len()
    ));
    let app = app.clone();
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut err = String::new();
        let mut stderr = child.stderr.take();
        let status = tokio::select! {
            s = child.wait() => s.ok(),
            // Nobody joined, or a receiver hangs: stop eventually.
            _ = tokio::time::sleep(Duration::from_secs(4 * 3600)) => { let _ = child.kill().await; None }
            _ = SESSION_DONE.notified_for(portbase) => { let _ = child.kill().await; None }
        };
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut err).await;
        }
        app.multicast.lock().expect("multicast").remove(&portbase);
        let tail: String = err.lines().rev().take(2).collect::<Vec<_>>().join(" / ");
        log(format!("multicast session {portbase} ended ({status:?}) {tail}"));
    });
    Some(Multicast { sender: addr.ip().to_string(), portbase })
}

/// Ends a multicast session once all its jobs are past receiving.
fn watch_multicast(app: Arc<App>, portbase: u32, job_id: i64) {
    SESSION_DONE.add(portbase, job_id);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if !app.multicast.lock().expect("multicast").contains(&portbase) {
                return;
            }
            let done = app.db().job(job_id).ok().flatten().is_none_or(|j| j.state.is_done());
            if done {
                SESSION_DONE.finish(portbase, job_id);
                return;
            }
        }
    });
}

/// Which jobs each multicast session still waits for.
struct Sessions {
    waiting: std::sync::Mutex<BTreeMap<u32, Vec<i64>>>,
    notify: tokio::sync::Notify,
}

static SESSION_DONE: std::sync::LazyLock<Sessions> = std::sync::LazyLock::new(|| Sessions {
    waiting: Default::default(),
    notify: tokio::sync::Notify::new(),
});

impl Sessions {
    fn add(&self, portbase: u32, job: i64) {
        self.waiting.lock().expect("sessions").entry(portbase).or_default().push(job);
    }
    fn finish(&self, portbase: u32, job: i64) {
        let mut w = self.waiting.lock().expect("sessions");
        if let Some(v) = w.get_mut(&portbase) {
            v.retain(|j| *j != job);
        }
        drop(w);
        self.notify.notify_waiters();
    }
    /// Resolves when every job of the session finished.
    async fn notified_for(&self, portbase: u32) {
        loop {
            let notified = self.notify.notified();
            if self.waiting.lock().expect("sessions").get(&portbase).is_some_and(|v| v.is_empty()) {
                self.waiting.lock().expect("sessions").remove(&portbase);
                return;
            }
            notified.await;
        }
    }
}

// ---------------------------------------------------------------- reading

/// A deploy as shown: while sending, its state and message come from its jobs.
pub fn view(app: &App, mut d: DeployRow) -> Result<DeployRow> {
    if d.state != DeployState::Sending {
        return Ok(d);
    }
    let jobs: Vec<JobRow> = app.db().jobs_by_ids(&d.job_ids)?;
    let total = jobs.len();
    let ok = jobs.iter().filter(|j| j.state == JobState::Succeeded).count();
    let failed: Vec<&JobRow> = jobs.iter().filter(|j| j.state == JobState::Failed).collect();
    let waiting = jobs.iter().filter(|j| j.state == JobState::Queued && !app.is_online(&j.node_id)).count();
    let busy = total - ok - failed.len() - waiting;
    let mut parts = vec![format!("{ok} of {total} computers have it")];
    if busy > 0 {
        parts.push(format!("{busy} receiving"));
    }
    if waiting > 0 {
        parts.push(format!("{waiting} off (they get it when they start)"));
    }
    if let Some(f) = failed.first() {
        let more = if failed.len() > 1 { format!(" and {} more", failed.len() - 1) } else { String::new() };
        parts.push(format!("failed on {}{more}: {}", f.node_name, f.message));
    }
    d.message = parts.join("; ");
    d.percent = if total == 0 {
        100
    } else {
        let sum: u32 = jobs
            .iter()
            .map(|j| if j.state.is_done() { 100 } else if j.state == JobState::Running { j.percent } else { 0 })
            .sum();
        sum / total as u32
    };
    if busy == 0 {
        d.state = DeployState::Done;
    }
    Ok(d)
}

/// The image a room ran before its latest deploy (or the computers' own
/// baseline).
pub fn previous_image(app: &App, room: &str) -> Result<String> {
    let deploys = app.db().recent_deploys(200)?;
    let mut in_room = deploys
        .into_iter()
        .filter(|d| matches!(d.state, DeployState::Sending | DeployState::Done))
        .filter(|d| d.rooms.iter().any(|r| r.eq_ignore_ascii_case(room)));
    let Some(latest) = in_room.next() else {
        bail!("Nothing was deployed to {room}.");
    };
    Ok(in_room
        .find(|d| d.image != latest.image)
        .map(|d| d.image)
        .unwrap_or_else(|| "local-baseline".to_string()))
}
