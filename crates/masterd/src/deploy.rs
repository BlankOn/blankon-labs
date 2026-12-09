//! Deploying a saved version of a VM to rooms (docs/vm-golden-image.md).
//! Saving the version is separate (version.rs, SaveVersion).
//!
//! 1. Plan: per computer, from the images it reports (Facts.images):
//!    - it has the version: it only switches (nothing is sent);
//!    - it has the version before: it gets the changes;
//!    - otherwise: the whole system.
//! 2. Optionally try it on one computer first: it installs, restarts, and
//!    must come back running the version.
//! 3. Send: one InstallImage job per computer. Online computers on the same
//!    network that need the same stream get it by one multicast session
//!    (udpcast); the rest, and anyone the session misses, fetch it by
//!    unicast (Node.FetchImage). Offline computers get their job when they
//!    connect.
//!
//! A deploy's progress is worked out from its jobs when it is read.

use crate::app::{log, App};
use crate::db::{DeployRow, DeployState, JobRow, Node, StreamRow, VersionState};
use anyhow::{bail, Context, Result};
use blankonlabs_proto::{event, install_image, job, InstallImage, Job, JobState, Multicast};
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
    /// 0: the newest saved version.
    pub version: u32,
    pub rooms: Vec<String>,
    pub reboot_now: bool,
    pub test_first: bool,
    /// Computers delete their older versions before receiving.
    pub remove_old: bool,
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

/// Starts a deploy of a saved version: checks that every computer can get
/// it, records it, and sends in the background. Errors are for people.
pub fn start(app: &Arc<App>, req: Request) -> Result<DeployRow> {
    let rooms: Vec<String> = req.rooms.iter().map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect();
    if rooms.is_empty() {
        bail!("Choose at least one room.");
    }
    let targets = nodes_in(app, &rooms)?;
    if targets.is_empty() {
        bail!("There are no computers in {}.", rooms.join(", "));
    }
    let version = {
        let db = app.db();
        if req.version == 0 {
            db.newest_version(&req.vm)?.with_context(|| {
                format!("{} has no saved version yet. Save a version first (Save Version on its page).", req.vm)
            })?
        } else {
            let v = db
                .version(&req.vm, req.version)?
                .with_context(|| format!("{} has no version {}.", req.vm, req.version))?;
            match v.state {
                VersionState::Ready => v,
                VersionState::Saving => bail!("{} is still being saved.", v.image),
                VersionState::Failed => bail!("{} wasn't saved: {}", v.image, v.message),
                VersionState::Deleted => bail!("{} was deleted.", v.image),
            }
        }
    };
    let streams = app.db().streams_of(&version.image)?;
    let mut plan = Plan::new(&req.vm, &version.image, streams);
    plan.remove_old = req.remove_old;
    let missing: Vec<&str> = targets.iter().filter(|n| plan.route(n) == Route::Missing).map(|n| n.name.as_str()).collect();
    if !missing.is_empty() {
        bail!(
            "The master no longer keeps {} to send (it keeps the last versions saved in the VM), and {} \
             {} have it. Deploy a newer version.",
            version.image,
            list_names(&missing),
            if missing.len() == 1 { "doesn't" } else { "don't" }
        );
    }
    let already = targets.iter().filter(|n| plan.route(n) == Route::Has).count() as u32;
    let id = {
        let db = app.db();
        let id = db.add_deploy(&req.vm, version.version, &version.image, &rooms, req.reboot_now, req.test_first)?;
        db.set_deploy_sizes(id, version.full_bytes, version.delta_bytes)?;
        db.set_deploy_already_had(id, already)?;
        id
    };
    log(format!(
        "deploy {id}: {} to {} ({} computers, {already} already have it)",
        version.image,
        rooms.join(", "),
        targets.len()
    ));
    app.emit(event::Kind::Deploys);
    let app2 = app.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = run(&app2, id, plan, &rooms, req.reboot_now, req.test_first).await {
            let msg = format!("{e:#}");
            log(format!("deploy {id} failed: {msg}"));
            let _ = app2.db().set_deploy_state(id, DeployState::Failed, &msg, 0);
            app2.emit(event::Kind::Deploys);
        }
        RUNNING.lock().expect("running deploys").remove(&id);
    });
    // So `stop` can end it while it waits for the first computer.
    if !task.is_finished() {
        RUNNING.lock().expect("running deploys").insert(id, task.abort_handle());
    }
    app.db().deploy(id)?.context("deploy vanished")
}

/// The tasks of deploys that are still being set up (`run`).
static RUNNING: std::sync::LazyLock<std::sync::Mutex<BTreeMap<i64, tokio::task::AbortHandle>>> =
    std::sync::LazyLock::new(Default::default);

/// Stops a deploy that is still going on. Computers that haven't started
/// receiving (waiting, off, or not answering) don't get it; a computer in
/// the middle of receiving can't be called back and finishes on its own.
/// The deploy ends as failed, saying it was stopped, so nothing waits for
/// it any more (its version can be deleted, a new deploy can start).
pub fn stop(app: &Arc<App>, id: i64) -> Result<DeployRow> {
    let d = app.db().deploy(id)?.with_context(|| format!("There is no deploy {id}."))?;
    let shown = view(app, d.clone())?;
    if !matches!(shown.state, DeployState::Saving | DeployState::Testing | DeployState::Sending) {
        bail!("This deploy is already over.");
    }
    if let Some(task) = RUNNING.lock().expect("running deploys").remove(&id) {
        task.abort();
    }
    let (mut dropped, mut going) = (0, 0);
    for j in app.db().jobs_by_ids(&d.job_ids)? {
        if j.state.is_done() {
            continue;
        }
        if j.state == JobState::Queued || !app.is_online(&j.node_id) {
            app.db().set_job_state(j.id, JobState::Failed, "the deploy was stopped")?;
            dropped += 1;
        } else {
            going += 1;
        }
    }
    let mut msg = String::from("Stopped");
    if going > 0 {
        msg += &format!(
            "; {going} {} already receiving it and {} on their own",
            if going == 1 { "computer was" } else { "computers were" },
            if going == 1 { "finishes" } else { "finish" }
        );
    }
    app.db().set_deploy_state(id, DeployState::Failed, &msg, shown.percent)?;
    log(format!("deploy {id} stopped ({dropped} computers dropped, {going} still receiving)"));
    app.emit(event::Kind::Jobs);
    app.emit(event::Kind::Deploys);
    app.db().deploy(id)?.context("deploy vanished")
}

fn list_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [a] => a.to_string(),
        _ if names.len() <= 4 => format!("{} and {}", names[..names.len() - 1].join(", "), names[names.len() - 1]),
        _ => format!("{} and {} more", names[..3].join(", "), names.len() - 3),
    }
}

async fn run(app: &Arc<App>, id: i64, plan: Plan, rooms: &[String], reboot_now: bool, test_first: bool) -> Result<()> {
    // Computers on the list now (one may have been removed meanwhile).
    let mut targets = nodes_in(app, rooms)?;
    cancel_older_installs(app, &targets, id)?;

    // 1. One computer first.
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

    // 2. Everyone else.
    app.db().set_deploy_state(id, DeployState::Sending, "Sending", 0)?;
    let switch = if reboot_now { install_image::Switch::Now } else { install_image::Switch::NextBoot };
    let mut sessions: BTreeMap<(String, SocketAddr), Vec<Node>> = BTreeMap::new();
    let mut solo = Vec::new();
    for n in targets {
        let addr = app.local_addr(&n.id).filter(|a| !a.ip().is_loopback());
        match (plan.stream_for(&n), addr) {
            (Some(s), Some(addr)) => sessions.entry((s.id.clone(), addr)).or_default().push(n),
            _ => solo.push(n),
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

pub fn stream_row(image: &str, parent: &str, s: &crate::capture::Stream) -> StreamRow {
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

/// How a computer gets the version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// It has it: it only switches.
    Has,
    /// The changes since a version it has.
    Changes,
    Whole,
    /// It needs the version but the master no longer has a stream for it.
    Missing,
}

struct Plan {
    image: String,
    vm: String,
    remove_old: bool,
    full: Option<StreamRow>,
    /// Changes since earlier versions (each from one parent).
    deltas: Vec<StreamRow>,
}

impl Plan {
    fn new(vm: &str, image: &str, streams: Vec<StreamRow>) -> Plan {
        let (full, deltas): (Vec<_>, Vec<_>) = streams.into_iter().partition(|s| s.parent.is_empty());
        Plan { image: image.to_string(), vm: vm.to_string(), remove_old: false, full: full.into_iter().next(), deltas }
    }

    fn delta_for(&self, n: &Node) -> Option<&StreamRow> {
        self.deltas.iter().find(|d| n.facts.images.contains(&d.parent))
    }

    fn route(&self, n: &Node) -> Route {
        if n.facts.images.contains(&self.image) {
            Route::Has
        } else if self.delta_for(n).is_some() {
            Route::Changes
        } else if self.full.is_some() {
            Route::Whole
        } else {
            Route::Missing
        }
    }

    /// What the node has to receive; None when it already has the version.
    fn stream_for(&self, n: &Node) -> Option<&StreamRow> {
        match self.route(n) {
            Route::Has | Route::Missing => None,
            Route::Changes => self.delta_for(n),
            Route::Whole => self.full.as_ref(),
        }
    }

    fn job(&self, n: &Node, switch: install_image::Switch, multicast: Option<Multicast>) -> Job {
        // A computer that has the version gets the whole stream anyway (when
        // the master has it), without multicast: the agent doesn't receive
        // what it has, and if its copy is gone after all it can still fetch.
        let s = self.stream_for(n).or(self.full.as_ref());
        let multicast = if self.stream_for(n).is_some() { multicast } else { None };
        Job {
            kind: Some(job::Kind::InstallImage(InstallImage {
                image: self.image.clone(),
                parent: s.map(|s| s.parent.clone()).unwrap_or_default(),
                stream: s.map(|s| s.id.clone()).unwrap_or_default(),
                size: s.map_or(0, |s| s.size),
                sha256: s.map(|s| s.sha256.clone()).unwrap_or_default(),
                key: s.map(|s| s.key.clone()).unwrap_or_default(),
                nonce: s.map(|s| s.nonce.clone()).unwrap_or_default(),
                multicast,
                switch: switch as i32,
                prune_prefix: format!("{}-v", self.vm),
                keep: KEEP_IMAGES,
                remove_old_first: self.remove_old,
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
    if d.already_had > 0 {
        parts[0].push_str(&format!(" ({} only switched)", d.already_had));
    }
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

/// The VM and version an image name was deployed as, if it was.
pub fn version_of_image(app: &App, image: &str) -> Result<Option<(String, u32)>> {
    Ok(app.db().recent_deploys(500)?.into_iter().find(|d| d.image == image).map(|d| (d.vm, d.version)))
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

#[cfg(test)]
mod tests {
    use super::*;
    use blankonlabs_proto::Facts;

    fn node(name: &str, images: &[&str]) -> Node {
        Node {
            id: name.into(),
            name: name.into(),
            room: "Lab 1".into(),
            facts: Facts { images: images.iter().map(|s| s.to_string()).collect(), ..Default::default() },
            ..Default::default()
        }
    }

    fn stream(image: &str, parent: &str) -> StreamRow {
        let id = if parent.is_empty() { format!("{image}.full") } else { format!("{image}.from-{parent}") };
        StreamRow {
            id,
            image: image.into(),
            parent: parent.into(),
            path: "/x".into(),
            size: 10,
            sha256: vec![1; 32],
            key: vec![2; 32],
            nonce: vec![3; 12],
        }
    }

    #[test]
    fn routes_per_computer() {
        let plan = Plan::new("vm", "vm-v3", vec![stream("vm-v3", "vm-v2"), stream("vm-v3", "")]);
        let has = node("a", &["vm-v1", "vm-v3"]);
        let prev = node("b", &["vm-v2"]);
        let none = node("c", &["vm-v1"]);
        assert_eq!(plan.route(&has), Route::Has);
        assert_eq!(plan.route(&prev), Route::Changes);
        assert_eq!(plan.route(&none), Route::Whole);
        assert!(plan.stream_for(&has).is_none());
        assert_eq!(plan.stream_for(&prev).unwrap().id, "vm-v3.from-vm-v2");

        // Has it: no multicast, but the whole stream as a fallback.
        let m = Some(Multicast { sender: "10.0.0.1".into(), portbase: 9100 });
        let Some(job::Kind::InstallImage(j)) = plan.job(&has, install_image::Switch::Now, m.clone()).kind else { panic!() };
        assert_eq!((j.stream.as_str(), j.multicast.is_none()), ("vm-v3.full", true));
        let Some(job::Kind::InstallImage(j)) = plan.job(&prev, install_image::Switch::Now, m).kind else { panic!() };
        assert_eq!((j.parent.as_str(), j.multicast.is_some()), ("vm-v2", true));

        // Streams gone: only computers that have it can switch.
        let gone = Plan::new("vm", "vm-v3", vec![]);
        assert_eq!(gone.route(&has), Route::Has);
        assert_eq!(gone.route(&none), Route::Missing);
        let Some(job::Kind::InstallImage(j)) = gone.job(&has, install_image::Switch::Now, None).kind else { panic!() };
        assert!(j.stream.is_empty());
    }

    #[test]
    fn lists_names() {
        assert_eq!(list_names(&["a"]), "a");
        assert_eq!(list_names(&["a", "b", "c"]), "a, b and c");
        assert_eq!(list_names(&["a", "b", "c", "d", "e", "f"]), "a, b, c and 3 more");
    }
}
