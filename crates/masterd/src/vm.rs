//! Teacher VMs: QEMU on the master, driven over QMP, with disk-only snapshots
//! (docs/vm-golden-image.md §3.1, docs/master-app.md §3–§4).
//!
//! Layout under `<data_dir>/vms`:
//!
//! ```text
//! <name>/vm.json            settings (memory, cpus, disk size, ISO, firmware)
//! <name>/snapshots.json     snapshot list, oldest first
//! <name>/disk.raw           the VM's disk
//! <name>/OVMF_VARS.fd       UEFI variables (UEFI VMs only)
//! <name>/snapshots/<id>.raw (and <id>.vars for UEFI VMs)
//! <name>/qemu.log           QEMU's stderr from the last start
//! <name>/qmp.sock, vnc.sock, qemu.pid   only while QEMU runs
//! .new-<name>/              a VM being created (removed at startup)
//! .del-<name>-<n>/          a VM being deleted (removed at startup)
//! ```
//!
//! QEMU is started by the daemon but doesn't depend on it: it runs in its own
//! process group, and a VM keeps running when the daemon stops or restarts.
//! At startup the daemon takes over the QEMU processes it finds (`qemu.pid`)
//! and asks each over QMP what state it is in. One task per process waits for
//! it to exit; one task per process owns the QMP connection (QMP accepts one
//! client at a time) and turns QMP events into state changes. Every operation on a VM
//! takes that VM's async lock, and runs in its own task so a caller that goes
//! away (a dropped gRPC request) can't leave it half done.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};

const QEMU: &str = "qemu-system-x86_64";
const OVMF_CODE: &str = "/usr/share/OVMF/OVMF_CODE_4M.fd";
const OVMF_VARS: &str = "/usr/share/OVMF/OVMF_VARS_4M.fd";
const VARS_FILE: &str = "OVMF_VARS.fd";
const GIB: u64 = 1 << 30;
const MIN_MEMORY_MB: u32 = 256;
const MAX_DISK_GB: u32 = 16 * 1024;
/// How long QEMU gets to open its QMP socket.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// A guest that ignores the ACPI power button for this long is shown as
/// running again.
const POWERDOWN_GRACE: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------------------
// Public types

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmState {
    Off,
    Starting,
    Running,
    Paused,
    Stopping,
}

#[derive(Debug, Clone)]
pub struct NewVm {
    /// The id (folder, images, sockets): letters, digits, '.', '_', '-'.
    /// Empty: made from the title.
    pub name: String,
    /// The name people see; any characters. Empty: the id.
    pub title: String,
    pub memory_mb: u32,
    pub cpus: u32,
    pub disk_gb: u32,
    /// Installer ISO attached as a CD-ROM.
    pub iso: Option<PathBuf>,
    /// An existing disk image (any format qemu-img reads) to convert into the
    /// VM's disk instead of a blank one.
    pub import: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct VmInfo {
    pub name: String,
    /// The name people see (the id when none was given).
    pub title: String,
    pub state: VmState,
    pub memory_mb: u32,
    pub cpus: u32,
    pub disk_gb: u32,
    /// Space the disk file takes on the master's disk (it is sparse).
    pub disk_used_bytes: u64,
    pub iso: Option<String>,
    pub uefi: bool,
    /// Unix seconds.
    pub created: i64,
    /// Oldest first.
    pub snapshots: Vec<SnapshotInfo>,
    /// The QEMU guest agent in the VM answered a ping recently (false when
    /// off). With it, snapshots of a running VM are consistent.
    pub guest_agent: bool,
    /// Why the VM's disk is in use by the master (see `Vms::hold`); empty
    /// when it isn't. Starting, restoring, snapshotting, changing the ISO
    /// and deleting fail meanwhile.
    pub busy: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotInfo {
    pub id: String,
    pub label: String,
    /// Unix seconds.
    pub created: i64,
    /// Space the snapshot's files take on the master's disk.
    pub size_bytes: u64,
    /// Taken while the VM was off, or with the guest's filesystems frozen by
    /// the guest agent. Otherwise it is like a power cut: recently written
    /// files may be missing.
    pub consistent: bool,
}

// ---------------------------------------------------------------------------
// Persisted metadata

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    /// The name people see ("Lab Komputer 1"); the folder name is the id.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    title: String,
    memory_mb: u32,
    cpus: u32,
    disk_gb: u32,
    #[serde(default)]
    iso: Option<PathBuf>,
    uefi: bool,
    created: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapMeta {
    id: String,
    label: String,
    created: i64,
    #[serde(default)]
    consistent: bool,
}

// ---------------------------------------------------------------------------
// Runtime state

pub struct Vms {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    /// One slot per VM name ever touched; never removed, so a lock holder and
    /// a later caller always agree on which slot a name means.
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    /// Serializes the final rename of a new VM into place.
    create_lock: Mutex<()>,
    changes: broadcast::Sender<()>,
    kvm: bool,
    next_gen: AtomicU64,
}

#[derive(Default)]
struct Slot {
    op: tokio::sync::Mutex<()>,
    rt: Mutex<Rt>,
}

struct Rt {
    state: VmState,
    /// Which QEMU process `proc` is; events from an older one are ignored.
    gen: u64,
    proc: Option<Proc>,
    /// The guest agent answered the last ping.
    guest_agent: bool,
    /// Set while a `VmHold` exists.
    busy: Option<String>,
}

impl Default for Rt {
    fn default() -> Self {
        Rt {
            state: VmState::Off,
            gen: 0,
            proc: None,
            guest_agent: false,
            busy: None,
        }
    }
}

/// The QEMU process of a running VM.
enum QemuProc {
    /// Started by this daemon.
    Child(Child),
    /// Started by a previous daemon and found running at startup (its pid).
    Adopted(i32),
}

#[derive(Clone)]
struct Proc {
    qmp: Option<Qmp>,
    qga: Arc<Qga>,
    kill: Arc<Notify>,
    exited: watch::Receiver<bool>,
}

impl Vms {
    /// Opens `<data_dir>/vms`. VMs left running by a previous daemon are
    /// taken over (they show as starting until QEMU answers); stale sockets
    /// and half-finished creates, deletes and copies are cleaned up. Must be
    /// called inside a tokio runtime.
    pub fn new(data_dir: &Path) -> Result<Arc<Vms>> {
        let dir = data_dir.join("vms");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let running = cleanup_at_startup(&dir)?;
        let kvm = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok();
        if !kvm {
            crate::app::log("vm: /dev/kvm is not usable; VMs will run slowly without KVM");
        }
        let (changes, _) = broadcast::channel(64);
        let inner = Arc::new(Inner {
            dir,
            slots: Mutex::new(HashMap::new()),
            create_lock: Mutex::new(()),
            changes,
            kvm,
            next_gen: AtomicU64::new(0),
        });
        for (name, pid) in running {
            inner.clone().adopt(name, pid);
        }
        Ok(Arc::new(Vms { inner }))
    }

    /// All VMs, sorted by name.
    pub fn list(&self) -> Result<Vec<VmInfo>> {
        let names = self.inner.names()?;
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            match self.inner.info(&name) {
                Ok(info) => out.push(info),
                // Deleted while listing.
                Err(_) if !self.inner.vm_dir(&name).exists() => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    #[allow(dead_code)]
    pub fn get(&self, name: &str) -> Result<VmInfo> {
        self.inner.info(name)
    }

    pub async fn create(&self, spec: NewVm) -> Result<VmInfo> {
        self.detached(move |i| i.create(spec)).await
    }

    /// Attaches (or with `None` removes) the installer ISO. Takes effect at
    /// the next start.
    /// Changes the name people see; works in any state.
    pub async fn rename(&self, name: &str, title: &str) -> Result<()> {
        let (name, title) = (name.to_string(), title.to_string());
        self.detached(move |i| i.rename(name, title)).await
    }

    /// The name people see (the id when there is none, or the VM is gone).
    pub fn title(&self, name: &str) -> String {
        self.inner.load_config(name).ok().map(|c| c.title).filter(|t| !t.is_empty()).unwrap_or_else(|| name.to_string())
    }

    pub async fn set_iso(&self, name: &str, iso: Option<PathBuf>) -> Result<()> {
        let name = name.to_string();
        self.detached(move |i| i.set_iso(name, iso)).await
    }

    /// Returns once QEMU answers on QMP (state Running).
    pub async fn start(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        self.detached(move |i| i.start(name)).await
    }

    /// Presses the ACPI power button. Returns once that is sent; the VM is
    /// Stopping until the guest powers off (or shown as Running again if it
    /// ignores the button for two minutes).
    pub async fn shutdown(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        self.detached(move |i| i.shutdown(name)).await
    }

    /// Pulls the plug. Returns when the QEMU process is gone.
    pub async fn force_off(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        self.detached(move |i| i.force_off(name)).await
    }

    /// Copies the disk (the VM may be running: it is paused for the copy).
    pub async fn snapshot(&self, name: &str, label: &str) -> Result<SnapshotInfo> {
        let (name, label) = (name.to_string(), label.to_string());
        self.detached(move |i| i.snapshot(name, label)).await
    }

    /// Puts the snapshot's disk back. The VM must be off.
    pub async fn restore(&self, name: &str, snapshot_id: &str) -> Result<()> {
        let (name, id) = (name.to_string(), snapshot_id.to_string());
        self.detached(move |i| i.restore(name, id)).await
    }

    pub async fn delete_snapshot(&self, name: &str, snapshot_id: &str) -> Result<()> {
        let (name, id) = (name.to_string(), snapshot_id.to_string());
        self.detached(move |i| i.delete_snapshot(name, id)).await
    }

    /// Removes the VM with its disk and snapshots. The VM must be off.
    pub async fn delete(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        self.detached(move |i| i.delete(name)).await
    }

    /// A new connection to the VM's VNC server (RFB). The VM must be running.
    pub async fn display(&self, name: &str) -> Result<UnixStream> {
        let inner = &self.inner;
        inner.load_config(name)?;
        let slot = inner.slot(name);
        let state = slot.rt.lock().unwrap().state;
        match state {
            VmState::Off => bail!("{name} is off; start it first"),
            VmState::Starting => bail!("{name} is still starting; try again in a moment"),
            _ => {}
        }
        let sock = inner.vm_dir(name).join("vnc.sock");
        UnixStream::connect(&sock)
            .await
            .map_err(|e| anyhow!("couldn't connect to the screen of {name}: {e}"))
    }

    /// Reserves an off VM's disk for the master (e.g. to capture it). While
    /// the returned guard lives, start, restore, snapshot, set_iso and delete
    /// fail with "<name> is busy: <why>", and `VmInfo::busy` is `why`.
    pub fn hold(&self, name: &str, why: &str) -> Result<VmHold> {
        let inner = &self.inner;
        inner.load_config(name)?;
        let slot = inner.slot(name);
        // An operation in progress (a snapshot copying the disk, a start)
        // holds the op lock.
        let Ok(_op) = slot.op.try_lock() else {
            bail!("{name} is busy with another operation; try again in a moment");
        };
        {
            let mut rt = slot.rt.lock().unwrap();
            if let Some(other) = &rt.busy {
                bail!("{name} is busy: {other}");
            }
            if rt.state != VmState::Off {
                return Err(busy(name, rt.state));
            }
            rt.busy = Some(why.to_string());
        }
        drop(_op);
        inner.changed();
        Ok(VmHold {
            inner: inner.clone(),
            slot: slot.clone(),
            disk: inner.vm_dir(name).join("disk.raw"),
        })
    }

    /// Fires on every change: VMs created or deleted, state changes
    /// (including a guest powering off by itself), snapshots, ISO changes.
    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.inner.changes.subscribe()
    }

    /// Runs `f` in its own task so it finishes even if the caller is dropped.
    async fn detached<T, F, Fut>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Inner>) -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        tokio::spawn(f(self.inner.clone()))
            .await
            .map_err(|e| anyhow!("internal error in the VM manager: {e}"))?
    }
}

/// A VM's disk reserved by `Vms::hold`; dropping it releases the VM.
pub struct VmHold {
    inner: Arc<Inner>,
    slot: Arc<Slot>,
    disk: PathBuf,
}

impl VmHold {
    /// The VM's raw disk image.
    pub fn disk(&self) -> PathBuf {
        self.disk.clone()
    }
}

impl Drop for VmHold {
    fn drop(&mut self) {
        self.slot.rt.lock().unwrap().busy = None;
        self.inner.changed();
    }
}

impl Inner {
    /// Ids of the VMs, sorted.
    fn names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if valid_name(&name).is_ok() && entry.path().join("vm.json").is_file() {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// Whether another VM (not `except`) already has this title.
    fn title_taken(&self, title: &str, except: &str) -> bool {
        self.names().unwrap_or_default().iter().filter(|n| *n != except).any(|n| {
            self.load_config(n)
                .map(|c| if c.title.is_empty() { n.clone() } else { c.title })
                .is_ok_and(|t| t.eq_ignore_ascii_case(title))
        })
    }

    fn vm_dir(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn slot(&self, name: &str) -> Arc<Slot> {
        self.slots
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_default()
            .clone()
    }

    fn changed(&self) {
        let _ = self.changes.send(());
    }

    /// State, whether the guest agent answers, and why it is held.
    fn runtime(&self, name: &str) -> (VmState, bool, Option<String>) {
        match self.slots.lock().unwrap().get(name) {
            Some(slot) => {
                let rt = slot.rt.lock().unwrap();
                (rt.state, rt.guest_agent, rt.busy.clone())
            }
            None => (VmState::Off, false, None),
        }
    }

    /// Fails while the VM's disk is held.
    fn ensure_free(&self, name: &str, slot: &Slot) -> Result<()> {
        match &slot.rt.lock().unwrap().busy {
            Some(why) => bail!("{name} is busy: {why}"),
            None => Ok(()),
        }
    }

    fn load_config(&self, name: &str) -> Result<Config> {
        if valid_name(name).is_err() {
            bail!("no VM named {name}");
        }
        let path = self.vm_dir(name).join("vm.json");
        match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).with_context(|| {
                format!("the settings of {name} are damaged ({})", path.display())
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("no VM named {name}"),
            Err(e) => Err(anyhow!("couldn't read the settings of {name}: {e}")),
        }
    }

    fn save_config(&self, name: &str, cfg: &Config) -> Result<()> {
        write_json(&self.vm_dir(name).join("vm.json"), cfg)
    }

    /// An unused id made from a title: "Lab Komputer 1" → "lab-komputer-1".
    fn free_id(&self, title: &str) -> String {
        let base = id_from_title(title);
        (1..)
            .map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
            .find(|id| !self.vm_dir(id).exists() && !self.dir.join(format!(".new-{id}")).exists())
            .unwrap()
    }

    fn load_snaps(&self, name: &str) -> Result<Vec<SnapMeta>> {
        let path = self.vm_dir(name).join("snapshots.json");
        match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).with_context(|| {
                format!(
                    "the snapshot list of {name} is damaged ({})",
                    path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(anyhow!("couldn't read the snapshot list of {name}: {e}")),
        }
    }

    fn save_snaps(&self, name: &str, snaps: &[SnapMeta]) -> Result<()> {
        write_json(&self.vm_dir(name).join("snapshots.json"), &snaps)
    }

    fn snap_info(&self, name: &str, s: &SnapMeta) -> SnapshotInfo {
        let dir = self.vm_dir(name).join("snapshots");
        let size_bytes = disk_usage(&dir.join(format!("{}.raw", s.id)))
            + disk_usage(&dir.join(format!("{}.vars", s.id)));
        SnapshotInfo {
            id: s.id.clone(),
            label: s.label.clone(),
            created: s.created,
            size_bytes,
            consistent: s.consistent,
        }
    }

    fn info(&self, name: &str) -> Result<VmInfo> {
        let cfg = self.load_config(name)?;
        let snaps = self.load_snaps(name)?;
        let (state, guest_agent, busy) = self.runtime(name);
        Ok(VmInfo {
            name: name.to_string(),
            title: if cfg.title.is_empty() { name.to_string() } else { cfg.title.clone() },
            state,
            guest_agent,
            busy: busy.unwrap_or_default(),
            memory_mb: cfg.memory_mb,
            cpus: cfg.cpus,
            disk_gb: cfg.disk_gb,
            disk_used_bytes: disk_usage(&self.vm_dir(name).join("disk.raw")),
            iso: cfg.iso.as_ref().map(|p| p.display().to_string()),
            uefi: cfg.uefi,
            created: cfg.created,
            snapshots: snaps.iter().map(|s| self.snap_info(name, s)).collect(),
        })
    }

    fn ensure_off(&self, name: &str, slot: &Slot) -> Result<()> {
        match slot.rt.lock().unwrap().state {
            VmState::Off => Ok(()),
            state => Err(busy(name, state)),
        }
    }

    // -- create -------------------------------------------------------------

    async fn create(self: Arc<Self>, spec: NewVm) -> Result<VmInfo> {
        let title = check_title(&spec.title)?;
        let name = match spec.name.trim() {
            "" if title.is_empty() => bail!("Give the VM a name."),
            "" => self.free_id(&title),
            n => n.to_string(),
        };
        valid_name(&name)?;
        if !title.is_empty() && self.title_taken(&title, "") {
            bail!("there is already a VM named “{title}”");
        }
        let max_mem = host_memory_mb();
        if spec.memory_mb < MIN_MEMORY_MB || spec.memory_mb > max_mem {
            bail!("memory must be between {MIN_MEMORY_MB} MB and {max_mem} MB (this PC's RAM)");
        }
        let max_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1);
        if spec.cpus < 1 || spec.cpus > max_cpus {
            bail!("CPUs must be between 1 and {max_cpus} (this PC's CPU threads)");
        }
        if spec.disk_gb < 1 || spec.disk_gb > MAX_DISK_GB {
            bail!("disk size must be between 1 GB and {MAX_DISK_GB} GB");
        }
        let iso = spec.iso.as_deref().map(check_iso).transpose()?;
        if let Some(src) = &spec.import {
            if !src.is_file() {
                bail!("the disk image {} doesn't exist", src.display());
            }
        }
        let final_dir = self.vm_dir(&name);
        if final_dir.exists() {
            bail!("a VM named {name} already exists");
        }

        let staging = self.dir.join(format!(".new-{name}"));
        match std::fs::create_dir(&staging) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!("a VM named {name} is already being created")
            }
            Err(e) => bail!("couldn't create the folder for {name}: {e}"),
        }
        let mut guard = RemoveOnDrop(Some(staging.clone()));

        let disk = staging.join("disk.raw");
        let mut disk_gb = spec.disk_gb;
        let mut detected = None;
        if let Some(src) = &spec.import {
            import_disk(src, &disk).await?;
            let size = std::fs::metadata(&disk)?.len();
            let target = (u64::from(spec.disk_gb) * GIB).max(size.div_ceil(GIB) * GIB);
            if size < target {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&disk)?
                    .set_len(target)
                    .context("couldn't grow the imported disk")?;
            }
            disk_gb = (target / GIB) as u32;
            let disk2 = disk.clone();
            detected = tokio::task::spawn_blocking(move || read_head(&disk2))
                .await?
                .ok()
                .and_then(|head| disk_wants_uefi(&head));
        } else {
            std::fs::File::create(&disk)
                .and_then(|f| f.set_len(u64::from(spec.disk_gb) * GIB))
                .with_context(|| format!("couldn't create the disk of {name}"))?;
        }

        // UEFI when the firmware is installed, unless an imported disk is
        // clearly set up for BIOS boot (an MBR or GPT without an EFI System
        // Partition): OVMF can't boot that.
        let ovmf = Path::new(OVMF_CODE).is_file() && Path::new(OVMF_VARS).is_file();
        let uefi = ovmf && detected != Some(false);
        if uefi {
            std::fs::copy(OVMF_VARS, staging.join(VARS_FILE))
                .context("couldn't copy the UEFI variable store")?;
        }
        std::fs::create_dir(staging.join("snapshots"))?;
        let cfg = Config {
            title: if title == name { String::new() } else { title },
            memory_mb: spec.memory_mb,
            cpus: spec.cpus,
            disk_gb,
            iso,
            uefi,
            created: now(),
        };
        write_json(&staging.join("vm.json"), &cfg)?;
        write_json(&staging.join("snapshots.json"), &Vec::<SnapMeta>::new())?;

        {
            let _g = self.create_lock.lock().unwrap();
            if final_dir.exists() {
                bail!("a VM named {name} already exists");
            }
            std::fs::rename(&staging, &final_dir)
                .with_context(|| format!("couldn't move {name} into place"))?;
        }
        guard.0 = None;
        self.changed();
        self.info(&name)
    }

    async fn rename(self: Arc<Self>, name: String, title: String) -> Result<()> {
        let title = check_title(&title)?;
        if title.is_empty() {
            bail!("Give the VM a name.");
        }
        // Renaming is fine while it runs or is busy: only vm.json changes,
        // and nothing else writes it then.
        if self.title_taken(&title, &name) {
            bail!("there is already a VM named “{title}”");
        }
        let mut cfg = self.load_config(&name)?;
        cfg.title = if title == name { String::new() } else { title };
        self.save_config(&name, &cfg)?;
        self.changed();
        Ok(())
    }

    async fn set_iso(self: Arc<Self>, name: String, iso: Option<PathBuf>) -> Result<()> {
        let slot = self.slot(&name);
        let _op = slot.op.lock().await;
        let mut cfg = self.load_config(&name)?;
        self.ensure_free(&name, &slot)?;
        cfg.iso = iso.as_deref().map(check_iso).transpose()?;
        self.save_config(&name, &cfg)?;
        self.changed();
        Ok(())
    }

    // -- start / stop -------------------------------------------------------

    async fn start(self: Arc<Self>, name: String) -> Result<()> {
        let slot = self.slot(&name);
        let _op = slot.op.lock().await;
        let cfg = self.load_config(&name)?;
        self.ensure_free(&name, &slot)?;
        match slot.rt.lock().unwrap().state {
            VmState::Off => {}
            VmState::Stopping => bail!("{name} is shutting down; try again when it is off"),
            _ => bail!("{name} is already running"),
        }
        let dir = self.vm_dir(&name);
        if cfg.uefi && !Path::new(OVMF_CODE).is_file() {
            bail!(
                "{name} needs UEFI firmware, but {OVMF_CODE} is missing; install the ovmf package"
            );
        }
        if let Some(iso) = &cfg.iso {
            if !iso.is_file() {
                bail!(
                    "the ISO file {} is gone; choose another one or remove it",
                    iso.display()
                );
            }
        }
        if !dir.join("disk.raw").is_file() {
            bail!("the disk of {name} is missing");
        }
        remove_runtime_files(&dir);

        let log = std::fs::File::create(dir.join("qemu.log"))
            .with_context(|| format!("couldn't create {}", dir.join("qemu.log").display()))?;
        let mut cmd = Command::new(QEMU);
        cmd.args(qemu_args(&name, &dir, &cfg, self.kvm))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            // Its own process group, and not killed with the daemon: the VM
            // keeps running, and the next daemon takes it over (`adopt`).
            .process_group(0);
        let child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow!(
                    "QEMU isn't installed ({QEMU} not found); install the qemu-system-x86 package"
                )
            } else {
                anyhow!("couldn't run QEMU: {e}")
            }
        })?;
        if let Some(pid) = child.id() {
            let _ = std::fs::write(dir.join("qemu.pid"), format!("{pid}\n"));
        }

        let gen = self.next_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let kill = Arc::new(Notify::new());
        let (exited_tx, exited_rx) = watch::channel(false);
        {
            let mut rt = slot.rt.lock().unwrap();
            rt.state = VmState::Starting;
            rt.gen = gen;
            rt.guest_agent = false;
            rt.proc = Some(Proc {
                qmp: None,
                qga: Arc::new(Qga::new(dir.join("qga.sock"))),
                kill: kill.clone(),
                exited: exited_rx.clone(),
            });
        }
        self.changed();
        tokio::spawn(self.clone().watch_exit(
            name.clone(),
            slot.clone(),
            gen,
            QemuProc::Child(child),
            kill.clone(),
            exited_tx,
        ));

        match self
            .connect(&name, &dir, &slot, gen, exited_rx.clone())
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => {
                kill.notify_one();
                wait_exited(exited_rx).await;
                Err(e)
            }
        }
    }

    /// Takes over a QEMU started by a previous daemon: watches the process,
    /// connects to its QMP socket and takes the VM's state from it.
    fn adopt(self: Arc<Self>, name: String, pid: i32) {
        crate::app::log(format!("vm {name}: still running (QEMU {pid}); taking it over"));
        let slot = self.slot(&name);
        let dir = self.vm_dir(&name);
        let gen = self.next_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let kill = Arc::new(Notify::new());
        let (exited_tx, exited_rx) = watch::channel(false);
        let qga = Arc::new(Qga::new(dir.join("qga.sock")));
        {
            let mut rt = slot.rt.lock().unwrap();
            rt.state = VmState::Starting;
            rt.gen = gen;
            rt.guest_agent = false;
            rt.proc = Some(Proc {
                qmp: None,
                qga: qga.clone(),
                kill: kill.clone(),
                exited: exited_rx.clone(),
            });
        }
        tokio::spawn(self.clone().watch_exit(
            name.clone(),
            slot.clone(),
            gen,
            QemuProc::Adopted(pid),
            kill.clone(),
            exited_tx,
        ));
        tokio::spawn(async move {
            let _op = slot.op.lock().await;
            if let Err(e) = self.connect(&name, &dir, &slot, gen, exited_rx.clone()).await {
                if *exited_rx.borrow() {
                    crate::app::log(format!("vm {name}: it stopped meanwhile"));
                    return;
                }
                // Without QMP it can't be shut down, shown or snapshotted,
                // and it holds the disk.
                crate::app::log(format!("vm {name}: couldn't take it over, turning it off: {e:#}"));
                kill.notify_one();
                return;
            }
            // Only a snapshot pauses a VM; the daemon that took it is gone,
            // so nothing else would resume it.
            let (state, _, proc) = self.running_proc(&slot);
            if let (VmState::Paused, Some(qmp)) = (state, proc.and_then(|p| p.qmp)) {
                crate::app::log(format!("vm {name}: was left paused by an unfinished snapshot; resuming"));
                match qmp.exec("cont", None).await {
                    Ok(_) => set_state(&slot, gen, &self.changes, |_| Some(VmState::Running)),
                    Err(e) => crate::app::log(format!("vm {name}: resuming failed: {e}")),
                }
                let _ = qga.thaw().await;
            }
        });
    }

    /// Waits for QEMU's QMP socket, connects, and sets the state.
    async fn connect(
        self: &Arc<Self>,
        name: &str,
        dir: &Path,
        slot: &Arc<Slot>,
        gen: u64,
        mut exited: watch::Receiver<bool>,
    ) -> Result<()> {
        let qmp_path = dir.join("qmp.sock");
        let deadline = Instant::now() + START_TIMEOUT;
        let stream = loop {
            if *exited.borrow() {
                return Err(start_failure(name, dir));
            }
            if let Ok(s) = UnixStream::connect(&qmp_path).await {
                break s;
            }
            if Instant::now() > deadline {
                bail!(
                    "{name} didn't start within {} seconds",
                    START_TIMEOUT.as_secs()
                );
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                _ = exited.changed() => {}
            }
        };

        let handler = {
            let slot = slot.clone();
            let changes = self.changes.clone();
            move |event: &str| on_event(&slot, gen, &changes, event)
        };
        let setup = async {
            let qmp = Qmp::handshake(stream, handler).await?;
            let status = qmp.exec("query-status", None).await?;
            // The VNC socket is created before the monitor answers, but be sure.
            let vnc = dir.join("vnc.sock");
            for _ in 0..100 {
                if vnc.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            anyhow::Ok((qmp, status))
        };
        let (qmp, status) = match tokio::time::timeout(Duration::from_secs(15), setup).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                // Most likely QEMU died right after opening the socket.
                if tokio::time::timeout(Duration::from_secs(2), exited.wait_for(|e| *e))
                    .await
                    .is_ok()
                {
                    return Err(start_failure(name, dir));
                }
                return Err(e.context(format!("{name} started but doesn't answer")));
            }
            Err(_) => bail!("{name} started but doesn't answer"),
        };
        let qga = {
            let mut rt = slot.rt.lock().unwrap();
            let mut qga = None;
            if rt.gen == gen {
                if let Some(p) = rt.proc.as_mut() {
                    p.qmp = Some(qmp);
                    qga = Some(p.qga.clone());
                    rt.state = state_from_status(&status);
                }
            }
            qga
        };
        if let Some(qga) = qga {
            tokio::spawn(ping_agent(
                slot.clone(),
                gen,
                self.changes.clone(),
                qga,
                exited,
            ));
        }
        self.changed();
        Ok(())
    }

    async fn watch_exit(
        self: Arc<Self>,
        name: String,
        slot: Arc<Slot>,
        gen: u64,
        proc: QemuProc,
        kill: Arc<Notify>,
        exited: watch::Sender<bool>,
    ) {
        match proc {
            QemuProc::Child(mut child) => {
                let status = tokio::select! {
                    s = child.wait() => s,
                    _ = kill.notified() => {
                        let _ = child.start_kill();
                        child.wait().await
                    }
                };
                match status {
                    Ok(s) if s.success() => {}
                    Ok(s) => crate::app::log(format!("vm {name}: QEMU exited with {s}")),
                    Err(e) => crate::app::log(format!("vm {name}: waiting for QEMU failed: {e}")),
                }
            }
            // Not our child, so there is nothing to wait() on: look for it.
            QemuProc::Adopted(pid) => {
                let dir = self.vm_dir(&name);
                let gone = async {
                    while is_qemu_of(pid, &dir) {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                };
                tokio::pin!(gone);
                tokio::select! {
                    _ = &mut gone => {}
                    _ = kill.notified() => {
                        if is_qemu_of(pid, &dir) {
                            // SAFETY: plain syscall.
                            unsafe { libc::kill(pid, libc::SIGKILL) };
                        }
                        gone.await;
                    }
                }
            }
        }
        remove_runtime_files(&self.vm_dir(&name));
        {
            let mut rt = slot.rt.lock().unwrap();
            if rt.gen == gen {
                rt.state = VmState::Off;
                rt.proc = None;
                rt.guest_agent = false;
            }
        }
        let _ = exited.send(true);
        self.changed();
    }

    fn running_proc(&self, slot: &Slot) -> (VmState, u64, Option<Proc>) {
        let rt = slot.rt.lock().unwrap();
        (rt.state, rt.gen, rt.proc.clone())
    }

    async fn shutdown(self: Arc<Self>, name: String) -> Result<()> {
        let slot = self.slot(&name);
        let _op = slot.op.lock().await;
        self.load_config(&name)?;
        let (state, gen, proc) = self.running_proc(&slot);
        let qmp = match (state, proc.and_then(|p| p.qmp)) {
            (VmState::Off, _) => bail!("{name} is already off"),
            (VmState::Stopping, _) => return Ok(()),
            (_, Some(qmp)) => qmp,
            (_, None) => bail!("{name} is still starting; try again in a moment"),
        };
        if state == VmState::Paused {
            // A paused guest can't react to the power button.
            qmp.exec("cont", None)
                .await
                .map_err(|e| anyhow!("couldn't resume {name}: {e}"))?;
        }
        qmp.exec("system_powerdown", None)
            .await
            .map_err(|e| anyhow!("couldn't send the shutdown request to {name}: {e}"))?;
        set_state(&slot, gen, &self.changes, |_| Some(VmState::Stopping));

        // If the guest ignores the button, stop claiming it's shutting down.
        let inner = self.clone();
        let slot = slot.clone();
        tokio::spawn(async move {
            tokio::time::sleep(POWERDOWN_GRACE).await;
            let still = {
                let rt = slot.rt.lock().unwrap();
                rt.gen == gen && rt.state == VmState::Stopping
            };
            if still {
                if let Ok(status) = qmp.exec("query-status", None).await {
                    let new = state_from_status(&status);
                    set_state(&slot, gen, &inner.changes, |s| {
                        (s == VmState::Stopping).then_some(new)
                    });
                }
            }
        });
        Ok(())
    }

    async fn force_off(self: Arc<Self>, name: String) -> Result<()> {
        let slot = self.slot(&name);
        let _op = slot.op.lock().await;
        self.load_config(&name)?;
        let (_, gen, proc) = self.running_proc(&slot);
        let Some(proc) = proc else { return Ok(()) };
        set_state(&slot, gen, &self.changes, |_| Some(VmState::Stopping));
        if let Some(qmp) = &proc.qmp {
            // QEMU may close the connection before answering; that's fine.
            let _ = tokio::time::timeout(Duration::from_secs(3), qmp.exec("quit", None)).await;
        }
        let exited = proc.exited.clone();
        if tokio::time::timeout(Duration::from_secs(5), wait_exited(exited.clone()))
            .await
            .is_err()
        {
            proc.kill.notify_one();
            tokio::time::timeout(Duration::from_secs(10), wait_exited(exited))
                .await
                .map_err(|_| anyhow!("couldn't stop {name}"))?;
        }
        Ok(())
    }

    // -- snapshots ----------------------------------------------------------

    async fn snapshot(self: Arc<Self>, name: String, label: String) -> Result<SnapshotInfo> {
        let label = valid_label(&label)?;
        let slot = self.slot(&name);
        let _op = slot.op.lock().await;
        let cfg = self.load_config(&name)?;
        self.ensure_free(&name, &slot)?;
        let (state, gen, proc) = self.running_proc(&slot);
        let qmp = match state {
            VmState::Off => None,
            VmState::Starting => bail!("{name} is still starting; try again in a moment"),
            VmState::Stopping => bail!("{name} is shutting down; try again when it is off"),
            VmState::Running | VmState::Paused => match proc.as_ref().and_then(|p| p.qmp.clone()) {
                Some(q) => Some(q),
                None => bail!("{name} is still starting; try again in a moment"),
            },
        };
        let qga = proc.map(|p| p.qga);

        let dir = self.vm_dir(&name);
        let snap_dir = dir.join("snapshots");
        std::fs::create_dir_all(&snap_dir)?;
        let mut snaps = self.load_snaps(&name)?;
        let id = new_snapshot_id(&snaps);
        let raw = snap_dir.join(format!("{id}.raw"));
        let vars = snap_dir.join(format!("{id}.vars"));
        let copy = async {
            copy_file(&dir.join("disk.raw"), &raw).await?;
            if cfg.uefi && dir.join(VARS_FILE).is_file() {
                copy_file(&dir.join(VARS_FILE), &vars).await?;
            }
            anyhow::Ok(())
        };

        let mut consistent = qmp.is_none();
        let result = match qmp {
            None => copy.await,
            Some(qmp) => {
                let status = qmp
                    .exec("query-status", None)
                    .await
                    .map_err(|e| anyhow!("couldn't reach {name}: {e}"))?;
                let was_running = status.get("running").and_then(Value::as_bool) == Some(true);
                // Freeze the guest's filesystems so everything written so far
                // is on the disk. Without the agent, carry on crash-consistent.
                let mut frozen = None;
                if was_running {
                    if let Some(qga) = &qga {
                        match qga.freeze().await {
                            Ok(n) => {
                                frozen = Some(qga.clone());
                                consistent = n > 0;
                                set_agent(&slot, gen, &self.changes, true);
                            }
                            Err(QgaError::NoAgent) => {
                                set_agent(&slot, gen, &self.changes, false);
                            }
                            Err(QgaError::Failed(e)) => {
                                crate::app::log(format!(
                                    "vm {name}: freezing filesystems failed, snapshot is crash-consistent: {e}"
                                ));
                                // It may have frozen some before failing.
                                frozen = Some(qga.clone());
                            }
                        }
                    }
                }
                let r = async {
                    if was_running {
                        // `stop` drains and flushes all block devices before it returns.
                        tokio::time::timeout(Duration::from_secs(60), qmp.exec("stop", None))
                            .await
                            .map_err(|_| anyhow!("{name} didn't pause in time; no snapshot taken"))?
                            .map_err(|e| anyhow!("couldn't pause {name}: {e}"))?;
                    }
                    let r = copy.await;
                    if was_running {
                        if let Err(e) = qmp.exec("cont", None).await {
                            crate::app::log(format!(
                                "vm {name}: resuming after snapshot failed: {e}"
                            ));
                        }
                    }
                    r
                }
                .await;
                if let Some(qga) = frozen {
                    if let Err(e) = qga.thaw().await {
                        crate::app::log(format!("vm {name}: thawing filesystems failed: {e}"));
                    }
                }
                r
            }
        };
        if let Err(e) = result {
            let _ = std::fs::remove_file(&raw);
            let _ = std::fs::remove_file(&vars);
            return Err(e.context(format!("couldn't take a snapshot of {name}")));
        }
        let meta = SnapMeta {
            id,
            label,
            created: now(),
            consistent,
        };
        snaps.push(meta.clone());
        if let Err(e) = self.save_snaps(&name, &snaps) {
            let _ = std::fs::remove_file(&raw);
            let _ = std::fs::remove_file(&vars);
            return Err(e);
        }
        self.changed();
        Ok(self.snap_info(&name, &meta))
    }

    fn find_snap(&self, name: &str, id: &str) -> Result<(Vec<SnapMeta>, usize)> {
        let snaps = self.load_snaps(name)?;
        let idx = valid_snapshot_id(id)
            .then(|| snaps.iter().position(|s| s.id == id))
            .flatten()
            .ok_or_else(|| anyhow!("{name} has no snapshot {id}"))?;
        Ok((snaps, idx))
    }

    async fn restore(self: Arc<Self>, name: String, id: String) -> Result<()> {
        let slot = self.slot(&name);
        let _op = slot.op.lock().await;
        let cfg = self.load_config(&name)?;
        self.ensure_free(&name, &slot)?;
        self.ensure_off(&name, &slot)?;
        let (snaps, idx) = self.find_snap(&name, &id)?;
        let label = &snaps[idx].label;
        let dir = self.vm_dir(&name);
        let raw = dir.join("snapshots").join(format!("{id}.raw"));
        if !raw.is_file() {
            bail!("the disk of snapshot \"{label}\" is missing");
        }
        copy_file(&raw, &dir.join("disk.raw"))
            .await
            .with_context(|| format!("couldn't restore snapshot \"{label}\""))?;
        let vars = dir.join("snapshots").join(format!("{id}.vars"));
        if cfg.uefi && vars.is_file() {
            copy_file(&vars, &dir.join(VARS_FILE))
                .await
                .with_context(|| {
                    format!("couldn't restore the UEFI settings of snapshot \"{label}\"")
                })?;
        }
        self.changed();
        Ok(())
    }

    async fn delete_snapshot(self: Arc<Self>, name: String, id: String) -> Result<()> {
        let slot = self.slot(&name);
        let _op = slot.op.lock().await;
        self.load_config(&name)?;
        let (mut snaps, idx) = self.find_snap(&name, &id)?;
        snaps.remove(idx);
        self.save_snaps(&name, &snaps)?;
        let snap_dir = self.vm_dir(&name).join("snapshots");
        for ext in ["raw", "vars"] {
            let _ = std::fs::remove_file(snap_dir.join(format!("{id}.{ext}")));
        }
        self.changed();
        Ok(())
    }

    async fn delete(self: Arc<Self>, name: String) -> Result<()> {
        let slot = self.slot(&name);
        let _op = slot.op.lock().await;
        self.load_config(&name)?;
        self.ensure_free(&name, &slot)?;
        self.ensure_off(&name, &slot)?;
        let n = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let trash = self.dir.join(format!(".del-{name}-{n}"));
        std::fs::rename(self.vm_dir(&name), &trash)
            .map_err(|e| anyhow!("couldn't delete {name}: {e}"))?;
        self.changed();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = std::fs::remove_dir_all(&trash) {
                crate::app::log(format!("vm: removing {}: {e}", trash.display()));
            }
        })
        .await?;
        Ok(())
    }
}

/// Applies a QMP event to the VM's state.
fn on_event(slot: &Slot, gen: u64, changes: &broadcast::Sender<()>, event: &str) {
    set_state(slot, gen, changes, |cur| match (event, cur) {
        ("STOP", VmState::Running) => Some(VmState::Paused),
        ("RESUME", VmState::Paused | VmState::Starting) => Some(VmState::Running),
        ("POWERDOWN" | "SHUTDOWN", _) => Some(VmState::Stopping),
        _ => None,
    });
}

/// Sets the state of process `gen` to what `f` returns (None = no change)
/// and broadcasts if it changed.
fn set_state(
    slot: &Slot,
    gen: u64,
    changes: &broadcast::Sender<()>,
    f: impl FnOnce(VmState) -> Option<VmState>,
) {
    let changed = {
        let mut rt = slot.rt.lock().unwrap();
        if rt.gen != gen || rt.proc.is_none() {
            return;
        }
        match f(rt.state) {
            Some(new) if new != rt.state => {
                rt.state = new;
                true
            }
            _ => false,
        }
    };
    if changed {
        let _ = changes.send(());
    }
}

fn state_from_status(status: &Value) -> VmState {
    let running = status
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match status.get("status").and_then(Value::as_str).unwrap_or("") {
        "shutdown" => VmState::Stopping,
        "prelaunch" | "inmigrate" => VmState::Starting,
        _ if running => VmState::Running,
        _ => VmState::Paused,
    }
}

fn busy(name: &str, state: VmState) -> anyhow::Error {
    match state {
        VmState::Running => anyhow!("{name} is running; shut it down first"),
        VmState::Paused => anyhow!("{name} is paused; shut it down first"),
        VmState::Starting => anyhow!("{name} is starting; wait for it, then shut it down first"),
        VmState::Stopping => anyhow!("{name} is shutting down; try again when it is off"),
        VmState::Off => anyhow!("{name} is off"),
    }
}

async fn wait_exited(mut rx: watch::Receiver<bool>) {
    // An error means the watcher is gone, which also means the process is.
    let _ = rx.wait_for(|e| *e).await;
}

fn start_failure(name: &str, dir: &Path) -> anyhow::Error {
    let log = std::fs::read_to_string(dir.join("qemu.log")).unwrap_or_default();
    match last_line(&log) {
        Some(line) => anyhow!("{name} couldn't start: {line}"),
        None => anyhow!("{name} couldn't start: QEMU stopped right away"),
    }
}

fn last_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let line = line.strip_prefix(&format!("{QEMU}: ")).unwrap_or(line);
    Some(line.to_string())
}

// ---------------------------------------------------------------------------
// QEMU command line

/// Escapes a value for QEMU's comma-separated option syntax.
fn qopt(p: &Path) -> String {
    p.to_string_lossy().replace(',', ",,")
}

fn qemu_args(name: &str, dir: &Path, cfg: &Config, kvm: bool) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
    push(&["-name", name, "-nodefaults", "-no-user-config"]);
    if kvm {
        push(&["-machine", "q35,accel=kvm", "-cpu", "host"]);
    } else {
        push(&["-machine", "q35,accel=tcg", "-cpu", "max"]);
    }
    push(&[
        "-m",
        &cfg.memory_mb.to_string(),
        "-smp",
        &cfg.cpus.to_string(),
    ]);
    push(&[
        "-sandbox",
        "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
    ]);
    if cfg.uefi {
        push(&[
            "-drive",
            &format!(
                "if=pflash,format=raw,unit=0,readonly=on,file={}",
                qopt(Path::new(OVMF_CODE))
            ),
        ]);
        push(&[
            "-drive",
            &format!(
                "if=pflash,format=raw,unit=1,file={}",
                qopt(&dir.join(VARS_FILE))
            ),
        ]);
    }
    push(&[
        "-drive",
        &format!(
            "file={},format=raw,if=none,id=disk0,cache=writeback,discard=unmap",
            qopt(&dir.join("disk.raw"))
        ),
        "-device",
        "virtio-blk-pci,drive=disk0,bootindex=1",
    ]);
    if let Some(iso) = &cfg.iso {
        push(&[
            "-drive",
            &format!(
                "file={},format=raw,media=cdrom,if=none,id=cd0,readonly=on",
                qopt(iso)
            ),
            "-device",
            "ide-cd,drive=cd0,bootindex=2",
        ]);
    }
    push(&[
        "-device",
        "virtio-vga",
        "-device",
        "qemu-xhci",
        "-device",
        "usb-tablet",
        "-nic",
        "user,model=virtio-net-pci",
        "-display",
        "none",
        "-vnc",
        &format!("unix:{}", qopt(&dir.join("vnc.sock"))),
        "-qmp",
        &format!("unix:{},server=on,wait=off", qopt(&dir.join("qmp.sock"))),
        "-device",
        "virtio-serial-pci",
        "-chardev",
        &format!(
            "socket,id=qga0,path={},server=on,wait=off",
            qopt(&dir.join("qga.sock"))
        ),
        "-device",
        "virtserialport,chardev=qga0,name=org.qemu.guest_agent.0",
    ]);
    a
}

// ---------------------------------------------------------------------------
// QMP client

#[derive(Debug, PartialEq)]
enum QmpMsg {
    Greeting,
    Return {
        id: Option<u64>,
        value: Value,
    },
    Error {
        id: Option<u64>,
        class: String,
        desc: String,
    },
    Event {
        name: String,
    },
}

fn parse_qmp(line: &str) -> Result<QmpMsg> {
    let v: Value = serde_json::from_str(line).context("bad QMP message")?;
    let id = v.get("id").and_then(Value::as_u64);
    if v.get("QMP").is_some() {
        Ok(QmpMsg::Greeting)
    } else if let Some(value) = v.get("return") {
        Ok(QmpMsg::Return {
            id,
            value: value.clone(),
        })
    } else if let Some(e) = v.get("error") {
        let s = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Ok(QmpMsg::Error {
            id,
            class: s("class"),
            desc: s("desc"),
        })
    } else if let Some(name) = v.get("event").and_then(Value::as_str) {
        Ok(QmpMsg::Event {
            name: name.to_string(),
        })
    } else {
        bail!("unknown QMP message: {line}")
    }
}

type QmpReply = oneshot::Sender<Result<Value>>;

/// A handle to the task owning a QMP connection. Dropping every handle
/// closes the connection.
#[derive(Clone)]
struct Qmp {
    tx: mpsc::Sender<(Value, QmpReply)>,
}

impl Qmp {
    async fn handshake(
        stream: UnixStream,
        on_event: impl Fn(&str) + Send + 'static,
    ) -> Result<Qmp> {
        let (r, mut w) = stream.into_split();
        let mut lines = BufReader::new(r).lines();
        let greeting = lines
            .next_line()
            .await?
            .ok_or_else(|| anyhow!("QMP closed"))?;
        if parse_qmp(&greeting)? != QmpMsg::Greeting {
            bail!("unexpected QMP greeting: {greeting}");
        }
        w.write_all(b"{\"execute\":\"qmp_capabilities\"}\n").await?;
        loop {
            let line = lines
                .next_line()
                .await?
                .ok_or_else(|| anyhow!("QMP closed"))?;
            match parse_qmp(&line)? {
                QmpMsg::Return { .. } => break,
                QmpMsg::Error { desc, .. } => bail!("QMP refused capabilities: {desc}"),
                QmpMsg::Event { name } => on_event(&name),
                QmpMsg::Greeting => {}
            }
        }
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(qmp_task(lines, w, rx, on_event));
        Ok(Qmp { tx })
    }

    async fn exec(&self, cmd: &str, args: Option<Value>) -> Result<Value> {
        let mut msg = json!({ "execute": cmd });
        if let Some(args) = args {
            msg["arguments"] = args;
        }
        let (tx, rx) = oneshot::channel();
        let lost = || anyhow!("lost the connection to the VM");
        self.tx.send((msg, tx)).await.map_err(|_| lost())?;
        rx.await.map_err(|_| lost())?
    }
}

async fn qmp_task(
    mut lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    mut w: tokio::net::unix::OwnedWriteHalf,
    mut rx: mpsc::Receiver<(Value, QmpReply)>,
    on_event: impl Fn(&str),
) {
    let mut pending: HashMap<u64, QmpReply> = HashMap::new();
    let mut next_id = 0u64;
    loop {
        tokio::select! {
            req = rx.recv() => {
                let Some((mut msg, reply)) = req else { break };
                next_id += 1;
                msg["id"] = json!(next_id);
                let mut line = msg.to_string();
                line.push('\n');
                if let Err(e) = w.write_all(line.as_bytes()).await {
                    let _ = reply.send(Err(anyhow!("lost the connection to the VM: {e}")));
                    break;
                }
                pending.insert(next_id, reply);
            }
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                match parse_qmp(&line) {
                    Ok(QmpMsg::Event { name }) => on_event(&name),
                    Ok(QmpMsg::Return { id, value }) => {
                        if let Some(reply) = id.and_then(|id| pending.remove(&id)) {
                            let _ = reply.send(Ok(value));
                        }
                    }
                    Ok(QmpMsg::Error { id, class, desc }) => {
                        if let Some(reply) = id.and_then(|id| pending.remove(&id)) {
                            let msg = if desc.is_empty() { class } else { desc };
                            let _ = reply.send(Err(anyhow!(msg)));
                        }
                    }
                    Ok(QmpMsg::Greeting) => {}
                    Err(e) => crate::app::log(format!("vm: {e}")),
                }
            }
        }
    }
    // Dropping `pending` tells every waiter the connection is gone.
}

// ---------------------------------------------------------------------------
// Guest agent (qemu-guest-agent inside the VM, over a virtio-serial port)

const QGA_SHORT: Duration = Duration::from_secs(1);
const QGA_FREEZE: Duration = Duration::from_secs(15);
const AGENT_PING_EVERY: Duration = Duration::from_secs(10);

#[derive(Debug)]
enum QgaError {
    /// Nothing answered `guest-sync`: no agent installed or not running.
    NoAgent,
    /// The agent answered `guest-sync` but the command failed.
    Failed(anyhow::Error),
}

impl std::fmt::Display for QgaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QgaError::NoAgent => write!(f, "the guest agent doesn't answer"),
            QgaError::Failed(e) => write!(f, "{e}"),
        }
    }
}

/// A client for the guest agent socket. The chardev takes one client at a
/// time, so the connection is kept and shared; every command is preceded by
/// `guest-sync` with a fresh id, which skips stale replies (from earlier
/// commands that timed out, or an agent that started late).
struct Qga {
    path: PathBuf,
    conn: tokio::sync::Mutex<Option<BufReader<UnixStream>>>,
}

impl Qga {
    fn new(path: PathBuf) -> Qga {
        Qga {
            path,
            conn: tokio::sync::Mutex::new(None),
        }
    }

    async fn exec(
        &self,
        cmd: &str,
        args: Option<Value>,
        timeout: Duration,
    ) -> std::result::Result<Value, QgaError> {
        let mut guard = self.conn.lock().await;
        if guard.is_none() {
            let s = UnixStream::connect(&self.path)
                .await
                .map_err(|_| QgaError::NoAgent)?;
            *guard = Some(BufReader::new(s));
        }
        let conn = guard.as_mut().unwrap();
        let id = uuid::Uuid::new_v4().as_u64_pair().0 & ((1 << 53) - 1);
        let sync = json!({"execute": "guest-sync", "arguments": {"id": id}});
        let synced = tokio::time::timeout(QGA_SHORT, async {
            qga_send(conn, &sync).await?;
            loop {
                if let QmpMsg::Return { value, .. } = qga_read(conn).await? {
                    if value.as_u64() == Some(id) {
                        return anyhow::Ok(());
                    }
                }
            }
        })
        .await;
        if !matches!(synced, Ok(Ok(()))) {
            // Reconnect next time; closing discards anything still queued.
            *guard = None;
            return Err(QgaError::NoAgent);
        }
        let mut msg = json!({ "execute": cmd });
        if let Some(args) = args {
            msg["arguments"] = args;
        }
        let reply = tokio::time::timeout(timeout, async {
            qga_send(conn, &msg).await?;
            loop {
                match qga_read(conn).await? {
                    QmpMsg::Return { value, .. } => return Ok(value),
                    QmpMsg::Error { class, desc, .. } => {
                        return Err(anyhow!(if desc.is_empty() { class } else { desc }))
                    }
                    _ => {}
                }
            }
        })
        .await;
        match reply {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => {
                *guard = None;
                Err(QgaError::Failed(e))
            }
            Err(_) => {
                *guard = None;
                Err(QgaError::Failed(anyhow!("{cmd} timed out")))
            }
        }
    }

    async fn ping(&self) -> bool {
        self.exec("guest-ping", None, QGA_SHORT).await.is_ok()
    }

    /// Freezes the guest's filesystems; returns how many were frozen.
    async fn freeze(&self) -> std::result::Result<u64, QgaError> {
        let v = self.exec("guest-fsfreeze-freeze", None, QGA_FREEZE).await?;
        Ok(v.as_u64().unwrap_or(0))
    }

    /// Thaws, retrying a few times: a guest left frozen hangs every writer.
    async fn thaw(&self) -> Result<()> {
        let mut last = anyhow!("not tried");
        for _ in 0..3 {
            match self.exec("guest-fsfreeze-thaw", None, QGA_FREEZE).await {
                Ok(_) => return Ok(()),
                Err(e) => last = anyhow!("{e}"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(last)
    }
}

async fn qga_send(conn: &mut BufReader<UnixStream>, msg: &Value) -> Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    conn.get_mut().write_all(line.as_bytes()).await?;
    Ok(())
}

/// The next parseable message; skips junk (e.g. a partial line from an
/// agent restarting).
async fn qga_read(conn: &mut BufReader<UnixStream>) -> Result<QmpMsg> {
    loop {
        let mut line = String::new();
        if conn.read_line(&mut line).await? == 0 {
            bail!("the guest agent connection closed");
        }
        let line = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{ff}');
        if let Ok(msg) = parse_qmp(line) {
            return Ok(msg);
        }
    }
}

/// Pings the agent every few seconds while the VM runs and keeps
/// `guest_agent` up to date.
async fn ping_agent(
    slot: Arc<Slot>,
    gen: u64,
    changes: broadcast::Sender<()>,
    qga: Arc<Qga>,
    mut exited: watch::Receiver<bool>,
) {
    loop {
        let state = {
            let rt = slot.rt.lock().unwrap();
            if rt.gen != gen || rt.proc.is_none() {
                return;
            }
            rt.state
        };
        // A paused guest can't answer; keep the last answer.
        if state == VmState::Running {
            let ok = qga.ping().await;
            set_agent(&slot, gen, &changes, ok);
        }
        tokio::select! {
            _ = tokio::time::sleep(AGENT_PING_EVERY) => {}
            _ = exited.wait_for(|e| *e) => return,
        }
    }
}

fn set_agent(slot: &Slot, gen: u64, changes: &broadcast::Sender<()>, ok: bool) {
    let changed = {
        let mut rt = slot.rt.lock().unwrap();
        if rt.gen != gen || rt.proc.is_none() || rt.guest_agent == ok {
            return;
        }
        rt.guest_agent = ok;
        true
    };
    if changed {
        let _ = changes.send(());
    }
}

// ---------------------------------------------------------------------------
// Files and disks

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn disk_usage(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|m| m.blocks() * 512)
        .unwrap_or(0)
}

fn host_memory_mb() -> u32 {
    // SAFETY: sysconf has no preconditions.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    if pages <= 0 || size <= 0 {
        return u32::MAX;
    }
    ((pages as u64 * size as u64) >> 20).min(u64::from(u32::MAX)) as u32
}

/// Writes JSON via a temporary file and rename, so readers never see half.
fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(value)?;
    let mut f =
        std::fs::File::create(&tmp).with_context(|| format!("couldn't write {}", tmp.display()))?;
    f.write_all(&data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("couldn't write {}", path.display()))?;
    Ok(())
}

/// Deletes a directory when dropped, unless disarmed by taking the path.
struct RemoveOnDrop(Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

fn remove_runtime_files(dir: &Path) {
    for f in ["qmp.sock", "vnc.sock", "qga.sock", "qemu.pid"] {
        let _ = std::fs::remove_file(dir.join(f));
    }
}

fn check_iso(iso: &Path) -> Result<PathBuf> {
    let p = std::fs::canonicalize(iso)
        .map_err(|_| anyhow!("the ISO file {} doesn't exist", iso.display()))?;
    if !p.is_file() {
        bail!("{} is not a file", iso.display());
    }
    if p.to_str().is_none() {
        bail!(
            "the path of the ISO file {} has unsupported characters",
            iso.display()
        );
    }
    Ok(p)
}

/// Copies a disk file with `cp --reflink=auto --sparse=always` into a
/// temporary file, syncs it, and renames it over `dst`.
async fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);
    let out = Command::new("cp")
        .arg("--reflink=auto")
        .arg("--sparse=always")
        .arg("--")
        .arg(src)
        .arg(&tmp)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("couldn't run cp")?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("No space left") {
            bail!("there isn't enough free disk space on this PC");
        }
        bail!(
            "copying failed: {}",
            last_line(&err).unwrap_or_else(|| out.status.to_string())
        );
    }
    let tmp2 = tmp.clone();
    let synced =
        tokio::task::spawn_blocking(move || std::fs::File::open(&tmp2)?.sync_all()).await?;
    if let Err(e) = synced.and_then(|()| std::fs::rename(&tmp, dst)) {
        let _ = std::fs::remove_file(&tmp);
        bail!("copying failed: {e}");
    }
    Ok(())
}

/// Converts any image qemu-img can read into a raw file.
async fn import_disk(src: &Path, dst: &Path) -> Result<()> {
    let out = Command::new("qemu-img")
        .args(["convert", "-O", "raw", "--"])
        .arg(src)
        .arg(dst)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow!("qemu-img isn't installed; install the qemu-utils package")
            } else {
                anyhow!("couldn't run qemu-img: {e}")
            }
        })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("No space left") {
            bail!(
                "there isn't enough free disk space on this PC to import {}",
                src.display()
            );
        }
        let detail = last_line(&err).unwrap_or_default();
        let detail = detail.strip_prefix("qemu-img: ").unwrap_or(&detail);
        bail!("couldn't import the disk image {}: {detail}", src.display());
    }
    Ok(())
}

/// The first 1 MiB of a disk: enough for the MBR, GPT header and entries.
fn read_head(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::with_capacity(1 << 20);
    std::fs::File::open(path)?
        .take(1 << 20)
        .read_to_end(&mut buf)?;
    Ok(buf)
}

/// Whether a disk is set up for UEFI boot: Some(true) with an EFI System
/// Partition, Some(false) with a partition table without one, None with no
/// partition table. Assumes 512-byte sectors.
fn disk_wants_uefi(head: &[u8]) -> Option<bool> {
    if head.len() < 512 || head[510] != 0x55 || head[511] != 0xAA {
        return None;
    }
    let types: Vec<u8> = (0..4).map(|i| head[446 + 16 * i + 4]).collect();
    if types.contains(&0xEF) {
        return Some(true);
    }
    if !types.contains(&0xEE) {
        return types.iter().any(|&t| t != 0).then_some(false);
    }
    // GPT: header at LBA 1.
    const ESP: [u8; 16] = [
        0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9,
        0x3B,
    ];
    let hdr = head.get(512..512 + 92)?;
    if &hdr[0..8] != b"EFI PART" {
        return Some(false);
    }
    let u32_at = |o: usize| u32::from_le_bytes(hdr[o..o + 4].try_into().unwrap()) as usize;
    let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().unwrap()) as usize;
    let (count, size) = (u32_at(80), u32_at(84));
    if size < 16 {
        return Some(false);
    }
    let start = entries_lba.saturating_mul(512);
    for i in 0..count.min(256) {
        let off = start.saturating_add(i * size);
        match head.get(off..off + 16) {
            Some(guid) if guid == ESP => return Some(true),
            Some(_) => {}
            None => break,
        }
    }
    Some(false)
}

// ---------------------------------------------------------------------------
// Names, labels, ids

/// A VM's title: any letters (also spaces and marks), at most 60
/// characters, no control characters. Spaces are tidied.
pub fn check_title(title: &str) -> Result<String> {
    let t = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() > 60 {
        bail!("a VM name has at most 60 characters");
    }
    if t.chars().any(|c| c.is_control() || matches!(c, '"' | '\\' | '`' | '$')) {
        bail!("a VM name can't contain quotes, backslashes, '`' or '$'");
    }
    Ok(t)
}

/// The id made from a title: ASCII letters and digits, the rest as '-'.
pub fn id_from_title(title: &str) -> String {
    let mut id = String::new();
    for c in title.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            id.push(c);
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    let mut id: String = id.trim_end_matches('-').chars().take(24).collect();
    id = id.trim_end_matches('-').to_string();
    if id.is_empty() {
        "vm".into()
    } else {
        id
    }
}

pub fn valid_name(name: &str) -> Result<()> {
    let ok = (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        bail!(
            "\"{name}\" can't be a VM name: use 1–32 letters, digits, '.', '_' or '-', starting with a letter or digit"
        );
    }
    Ok(())
}

fn valid_label(label: &str) -> Result<String> {
    let label = label.trim();
    if label.is_empty() {
        bail!("give the snapshot a name");
    }
    if label.chars().count() > 60 {
        bail!("the snapshot name is too long (at most 60 characters)");
    }
    if label.chars().any(char::is_control) {
        bail!("the snapshot name can't contain line breaks or control characters");
    }
    Ok(label.to_string())
}

fn valid_snapshot_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
}

/// Milliseconds since the epoch in hex, bumped past any existing id.
fn new_snapshot_id(existing: &[SnapMeta]) -> String {
    let mut n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    loop {
        let id = format!("{n:x}");
        if !existing.iter().any(|s| s.id == id) {
            return id;
        }
        n += 1;
    }
}

// ---------------------------------------------------------------------------
// Startup cleanup

/// Returns the VMs whose QEMU is still running (name and pid); their
/// sockets stay.
fn cleanup_at_startup(dir: &Path) -> Result<Vec<(String, i32)>> {
    let mut running = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if name.starts_with(".new-") || name.starts_with(".del-") {
            if let Err(e) = std::fs::remove_dir_all(&path) {
                crate::app::log(format!("vm: removing {}: {e}", path.display()));
            }
            continue;
        }
        match live_qemu(&path) {
            Some(pid) if path.join("vm.json").is_file() => running.push((name, pid)),
            _ => remove_runtime_files(&path),
        }
        let _ = std::fs::remove_file(path.join("vm.json.tmp"));
        let _ = std::fs::remove_file(path.join("snapshots.json.tmp"));
        for d in [path.clone(), path.join("snapshots")] {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for f in rd.flatten() {
                    if f.file_name().to_string_lossy().ends_with(".part") {
                        let _ = std::fs::remove_file(f.path());
                    }
                }
            }
        }
    }
    Ok(running)
}

/// The pid of the QEMU a previous daemon left running for this VM.
fn live_qemu(vm_dir: &Path) -> Option<i32> {
    let pid = std::fs::read_to_string(vm_dir.join("qemu.pid")).ok()?;
    let pid = pid.trim().parse::<i32>().ok()?;
    is_qemu_of(pid, vm_dir).then_some(pid)
}

/// Whether process `pid` is alive and is the QEMU running this VM's disk
/// (and not another process that got the same pid, or a zombie).
fn is_qemu_of(pid: i32, vm_dir: &Path) -> bool {
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let cmdline = String::from_utf8_lossy(&cmdline);
    cmdline.contains("qemu-system") && cmdline.contains(&qopt(&vm_dir.join("disk.raw")))
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_from_titles() {
        assert_eq!(id_from_title("Lab Komputer 1"), "lab-komputer-1");
        assert_eq!(id_from_title("  Kelas  X/IPA (2026) "), "kelas-x-ipa-2026");
        assert_eq!(id_from_title("Ujian Akhir — Lab Bahasa Inggris"), "ujian-akhir-lab-bahasa-i");
        assert_eq!(id_from_title("日本語"), "vm");
        assert!(valid_name(&id_from_title("Ujian Akhir — Lab Bahasa Inggris")).is_ok());
        assert_eq!(check_title("  Lab   1 ").unwrap(), "Lab 1");
        assert!(check_title("a\"b").is_err());
    }

    #[test]
    fn names() {
        for ok in ["a", "pc-lab", "Win10_x64.v2", "0abc", &"x".repeat(32)] {
            assert!(valid_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-a",
            ".a",
            "_a",
            "a b",
            "a/b",
            "..",
            "ä",
            "a,b",
            &"x".repeat(33),
        ] {
            assert!(valid_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn labels() {
        assert_eq!(valid_label("  fresh install ").unwrap(), "fresh install");
        assert!(valid_label("   ").is_err());
        assert!(valid_label(&"é".repeat(60)).is_ok());
        assert!(valid_label(&"é".repeat(61)).is_err());
        assert!(valid_label("a\nb").is_err());
    }

    #[test]
    fn snapshot_ids() {
        let a = new_snapshot_id(&[]);
        assert!(valid_snapshot_id(&a));
        let b = new_snapshot_id(&[SnapMeta {
            id: a.clone(),
            label: "x".into(),
            created: 0,
            consistent: false,
        }]);
        assert_ne!(a, b);
        assert!(!valid_snapshot_id("../x"));
        assert!(!valid_snapshot_id(""));
    }

    #[test]
    fn qmp_messages() {
        assert_eq!(
            parse_qmp(r#"{"QMP": {"version": {"qemu": {"micro": 1, "minor": 1, "major": 11}}, "capabilities": ["oob"]}}"#)
                .unwrap(),
            QmpMsg::Greeting
        );
        assert_eq!(
            parse_qmp(r#"{"return": {}, "id": 3}"#).unwrap(),
            QmpMsg::Return {
                id: Some(3),
                value: json!({})
            }
        );
        assert_eq!(
            parse_qmp(r#"{"return": {"status": "running", "running": true}}"#).unwrap(),
            QmpMsg::Return {
                id: None,
                value: json!({"status": "running", "running": true})
            }
        );
        assert_eq!(
            parse_qmp(r#"{"id": 7, "error": {"class": "CommandNotFound", "desc": "The command foo has not been found"}}"#)
                .unwrap(),
            QmpMsg::Error {
                id: Some(7),
                class: "CommandNotFound".into(),
                desc: "The command foo has not been found".into()
            }
        );
        assert_eq!(
            parse_qmp(r#"{"timestamp": {"seconds": 1, "microseconds": 2}, "event": "STOP"}"#)
                .unwrap(),
            QmpMsg::Event {
                name: "STOP".into()
            }
        );
        assert!(parse_qmp("{}").is_err());
        assert!(parse_qmp("not json").is_err());
    }

    #[test]
    fn old_snapshot_metadata() {
        let old: Vec<SnapMeta> =
            serde_json::from_str(r#"[{"id": "a1", "label": "x", "created": 5}]"#).unwrap();
        assert!(!old[0].consistent);
    }

    #[tokio::test]
    async fn qga_without_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qga.sock");
        // A socket that accepts but never answers, like QEMU's chardev with
        // no agent in the guest.
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        });
        let qga = Qga::new(path);
        let t = Instant::now();
        assert!(!qga.ping().await);
        assert!(matches!(qga.freeze().await, Err(QgaError::NoAgent)));
        assert!(t.elapsed() < Duration::from_secs(3));
        assert!(!Qga::new(dir.path().join("none")).ping().await);
    }

    #[tokio::test]
    async fn qga_skips_stale_replies() {
        use tokio::io::AsyncBufReadExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("qga.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut lines = tokio::io::BufReader::new(r).lines();
            // Stale output from an earlier exchange comes first.
            w.write_all(b"{\"return\": 12345}\n{\"return\": {}}\n")
                .await
                .unwrap();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: Value = serde_json::from_str(&line).unwrap();
                let reply = match v["execute"].as_str().unwrap() {
                    "guest-sync" => json!({"return": v["arguments"]["id"]}),
                    "guest-fsfreeze-freeze" => json!({"return": 2}),
                    _ => json!({"error": {"class": "GenericError", "desc": "nope"}}),
                };
                w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        });
        let qga = Qga::new(path);
        assert_eq!(qga.freeze().await.unwrap(), 2);
        match qga.exec("guest-other", None, QGA_SHORT).await {
            Err(QgaError::Failed(e)) => assert_eq!(e.to_string(), "nope"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn status_mapping() {
        assert_eq!(
            state_from_status(&json!({"running": true, "status": "running"})),
            VmState::Running
        );
        assert_eq!(
            state_from_status(&json!({"running": false, "status": "paused"})),
            VmState::Paused
        );
        assert_eq!(
            state_from_status(&json!({"running": false, "status": "shutdown"})),
            VmState::Stopping
        );
    }

    #[test]
    fn events_change_state() {
        let slot = Slot::default();
        let (tx, mut rx) = broadcast::channel(8);
        let (_etx, erx) = watch::channel(false);
        {
            let mut rt = slot.rt.lock().unwrap();
            rt.gen = 5;
            rt.state = VmState::Running;
            rt.proc = Some(Proc {
                qmp: None,
                qga: Arc::new(Qga::new("/nonexistent".into())),
                kill: Arc::new(Notify::new()),
                exited: erx,
            });
        }
        on_event(&slot, 5, &tx, "STOP");
        assert_eq!(slot.rt.lock().unwrap().state, VmState::Paused);
        assert!(rx.try_recv().is_ok());
        on_event(&slot, 4, &tx, "RESUME"); // an older process: ignored
        assert_eq!(slot.rt.lock().unwrap().state, VmState::Paused);
        on_event(&slot, 5, &tx, "RESUME");
        assert_eq!(slot.rt.lock().unwrap().state, VmState::Running);
        on_event(&slot, 5, &tx, "POWERDOWN");
        assert_eq!(slot.rt.lock().unwrap().state, VmState::Stopping);
        on_event(&slot, 5, &tx, "RESUME");
        assert_eq!(slot.rt.lock().unwrap().state, VmState::Stopping);
    }

    #[test]
    fn last_log_line() {
        let log = "qemu-system-x86_64: warning: x\nqemu-system-x86_64: -drive file=a: Could not open 'a'\n\n";
        assert_eq!(last_line(log).unwrap(), "-drive file=a: Could not open 'a'");
        assert_eq!(last_line(" \n"), None);
    }

    #[test]
    fn args() {
        let cfg = Config {
            title: String::new(),
            memory_mb: 512,
            cpus: 2,
            disk_gb: 1,
            iso: Some("/x,y.iso".into()),
            uefi: true,
            created: 0,
        };
        let a = qemu_args("t", Path::new("/v/t"), &cfg, true).join(" ");
        assert!(a.contains("-machine q35,accel=kvm -cpu host"));
        assert!(a.contains("file=/x,,y.iso,format=raw,media=cdrom"));
        assert!(a.contains("if=pflash,format=raw,unit=1,file=/v/t/OVMF_VARS.fd"));
        assert!(a.contains("-qmp unix:/v/t/qmp.sock,server=on,wait=off"));
        let cfg = Config {
            iso: None,
            uefi: false,
            ..cfg
        };
        let a = qemu_args("t", Path::new("/v/t"), &cfg, false).join(" ");
        assert!(a.contains("accel=tcg -cpu max"));
        assert!(!a.contains("pflash") && !a.contains("cdrom"));
    }

    fn mbr(types: &[u8]) -> Vec<u8> {
        let mut d = vec![0u8; 1 << 20];
        d[510] = 0x55;
        d[511] = 0xAA;
        for (i, t) in types.iter().enumerate() {
            d[446 + 16 * i + 4] = *t;
        }
        d
    }

    #[test]
    fn firmware_detection() {
        assert_eq!(disk_wants_uefi(&vec![0u8; 4096]), None);
        assert_eq!(disk_wants_uefi(&mbr(&[0x83, 0x05])), Some(false));
        assert_eq!(disk_wants_uefi(&mbr(&[0xEF, 0x83])), Some(true));
        let mut gpt = mbr(&[0xEE]);
        gpt[512..520].copy_from_slice(b"EFI PART");
        gpt[512 + 72..512 + 80].copy_from_slice(&2u64.to_le_bytes());
        gpt[512 + 80..512 + 84].copy_from_slice(&128u32.to_le_bytes());
        gpt[512 + 84..512 + 88].copy_from_slice(&128u32.to_le_bytes());
        // Entry 0: BIOS boot partition (21686148-6449-6E6F-744E-656564454649).
        gpt[1024..1040].copy_from_slice(&[
            0x48, 0x61, 0x68, 0x21, 0x49, 0x64, 0x6F, 0x6E, 0x74, 0x4E, 0x65, 0x65, 0x64, 0x45,
            0x46, 0x49,
        ]);
        assert_eq!(disk_wants_uefi(&gpt), Some(false));
        gpt[1024 + 128..1024 + 144].copy_from_slice(&[
            0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
            0xC9, 0x3B,
        ]);
        assert_eq!(disk_wants_uefi(&gpt), Some(true));
    }

    // -- integration (real QEMU) --------------------------------------------

    fn test_root() -> tempfile::TempDir {
        let base = std::env::var_os("VMTEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        std::fs::create_dir_all(&base).unwrap();
        tempfile::TempDir::new_in(base).unwrap()
    }

    async fn wait_state(vms: &Vms, name: &str, want: VmState, secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while vms.get(name).unwrap().state != want {
            assert!(Instant::now() < deadline, "{name} never reached {want:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn qga_of(vms: &Vms, name: &str) -> Arc<Qga> {
        let slot = vms.inner.slot(name);
        let rt = slot.rt.lock().unwrap();
        rt.proc.as_ref().unwrap().qga.clone()
    }

    async fn qmp_of(vms: &Vms, name: &str) -> Qmp {
        let slot = vms.inner.slot(name);
        let rt = slot.rt.lock().unwrap();
        rt.proc.as_ref().unwrap().qmp.clone().unwrap()
    }

    /// `VMTEST_DIR=/some/dir cargo test -p blankonlabs-masterd vm::tests::blank -- --ignored`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs QEMU"]
    async fn blank_vm_lifecycle() {
        use tokio::io::AsyncReadExt;
        let root = test_root();
        let vms = Vms::new(root.path()).unwrap();
        let mut changes = vms.subscribe();
        let spec = NewVm {
            name: "blank".into(),
            title: String::new(),
            memory_mb: 512,
            cpus: 1,
            disk_gb: 1,
            iso: None,
            import: None,
        };
        let info = vms.create(spec.clone()).await.unwrap();
        assert_eq!(info.state, VmState::Off);
        assert_eq!(info.disk_gb, 1);
        assert!(changes.try_recv().is_ok());
        assert!(vms
            .create(spec)
            .await
            .unwrap_err()
            .to_string()
            .contains("already exists"));
        let dir = root.path().join("vms/blank");

        // QEMU failing at startup: its last stderr line comes back.
        if info.uefi {
            std::fs::rename(dir.join(VARS_FILE), dir.join("vars.bak")).unwrap();
            let err = vms.start("blank").await.unwrap_err().to_string();
            eprintln!("start error: {err}");
            assert!(
                err.starts_with("blank couldn't start: ") && err.contains(VARS_FILE),
                "{err}"
            );
            assert_eq!(vms.get("blank").unwrap().state, VmState::Off);
            std::fs::rename(dir.join("vars.bak"), dir.join(VARS_FILE)).unwrap();
        }

        {
            let mut changes = vms.subscribe();
            let hold = vms.hold("blank", "saving it as an image version").unwrap();
            assert!(changes.try_recv().is_ok());
            assert_eq!(hold.disk(), dir.join("disk.raw"));
            assert_eq!(
                vms.get("blank").unwrap().busy,
                "saving it as an image version"
            );
            let err = vms.start("blank").await.unwrap_err().to_string();
            assert_eq!(err, "blank is busy: saving it as an image version");
            assert!(vms.delete("blank").await.is_err());
            assert!(vms.snapshot("blank", "x").await.is_err());
            assert!(vms.set_iso("blank", None).await.is_err());
            assert!(vms.hold("blank", "again").is_err());
        }
        assert_eq!(vms.get("blank").unwrap().busy, "");

        vms.start("blank").await.unwrap();
        assert_eq!(vms.get("blank").unwrap().state, VmState::Running);
        assert!(vms
            .hold("blank", "x")
            .err()
            .unwrap()
            .to_string()
            .contains("running"));
        assert!(vms
            .start("blank")
            .await
            .unwrap_err()
            .to_string()
            .contains("already running"));
        let err = vms.restore("blank", "x").await.unwrap_err().to_string();
        assert_eq!(err, "blank is running; shut it down first");

        let mut vnc = vms.display("blank").await.unwrap();
        let mut greeting = [0u8; 12];
        vnc.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"RFB 003.008\n");
        drop(vnc);

        let snap = vms.snapshot("blank", " first ").await.unwrap();
        assert_eq!(snap.label, "first");
        assert!(!snap.consistent, "no guest agent in a blank VM");
        assert!(!vms.get("blank").unwrap().guest_agent);
        let info = vms.get("blank").unwrap();
        assert_eq!(info.state, VmState::Running, "resumed after the snapshot");
        assert_eq!(info.snapshots, vec![snap.clone()]);
        let status = qmp_of(&vms, "blank")
            .await
            .exec("query-status", None)
            .await
            .unwrap();
        assert_eq!(status["status"], "running");

        vms.force_off("blank").await.unwrap();
        assert_eq!(vms.get("blank").unwrap().state, VmState::Off);
        assert!(!dir.join("qmp.sock").exists() && !dir.join("vnc.sock").exists());
        assert!(vms.display("blank").await.is_err());

        let off = vms.snapshot("blank", "off").await.unwrap();
        assert!(off.consistent, "a snapshot of an off VM is consistent");
        vms.delete_snapshot("blank", &off.id).await.unwrap();
        vms.restore("blank", &snap.id).await.unwrap();
        vms.delete_snapshot("blank", &snap.id).await.unwrap();
        assert!(vms.get("blank").unwrap().snapshots.is_empty());
        assert!(!dir.join(format!("snapshots/{}.raw", snap.id)).exists());
        assert!(vms
            .restore("blank", &snap.id)
            .await
            .unwrap_err()
            .to_string()
            .contains("no snapshot"));

        vms.force_off("blank").await.unwrap();
        drop(vms);

        // A new manager (daemon restart) takes over a QEMU that is still
        // running: its state comes from QMP, the screen and force-off work.
        let cfg: Config = serde_json::from_slice(&std::fs::read(dir.join("vm.json")).unwrap()).unwrap();
        let kvm = std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok();
        let mut qemu = std::process::Command::new(QEMU)
            .args(qemu_args("blank", &dir, &cfg, kvm))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::fs::write(dir.join("qemu.pid"), format!("{}\n", qemu.id())).unwrap();
        // The old daemon died in the middle of a snapshot: the VM is paused.
        let stream = loop {
            match UnixStream::connect(dir.join("qmp.sock")).await {
                Ok(s) => break s,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        let old = Qmp::handshake(stream, |_| {}).await.unwrap();
        old.exec("stop", None).await.unwrap();
        drop(old);

        let vms = Vms::new(root.path()).unwrap();
        assert_eq!(vms.get("blank").unwrap().state, VmState::Starting);
        wait_state(&vms, "blank", VmState::Running, 30).await;
        let status = qmp_of(&vms, "blank").await.exec("query-status", None).await.unwrap();
        assert_eq!(status["status"], "running", "resumed");
        assert!(vms.start("blank").await.unwrap_err().to_string().contains("already running"));
        let mut vnc = vms.display("blank").await.unwrap();
        vnc.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"RFB 003.008\n");
        drop(vnc);
        vms.force_off("blank").await.unwrap();
        assert_eq!(vms.get("blank").unwrap().state, VmState::Off);
        assert!(!dir.join("qmp.sock").exists() && !dir.join("qemu.pid").exists());
        let _ = qemu.wait();

        vms.delete("blank").await.unwrap();
        assert!(!dir.exists());
        assert_eq!(
            vms.get("blank").unwrap_err().to_string(),
            "no VM named blank"
        );
        assert!(vms.list().unwrap().is_empty());
    }

    /// `VMTEST_IMPORT=<image> VMTEST_DIR=/some/dir cargo test -p blankonlabs-masterd vm::tests::imported -- --ignored`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs QEMU with a real guest"]
    async fn imported_guest_boots_and_powers_off() {
        let image = std::env::var_os("VMTEST_IMPORT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/vm/work/bios-clean.qcow2")
            });
        assert!(image.is_file(), "no test image at {}", image.display());
        let root = test_root();
        let vms = Vms::new(root.path()).unwrap();
        let spec = NewVm {
            name: "deb".into(),
            title: String::new(),
            memory_mb: 1024,
            cpus: 2,
            disk_gb: 4,
            iso: None,
            import: Some(image),
        };
        let info = vms.create(spec).await.unwrap();
        eprintln!("imported: {info:?}");
        assert!(info.disk_gb >= 20, "grown to the image's size");
        assert!(!info.uefi, "a BIOS-installed disk gets SeaBIOS");
        let disk = root.path().join("vms/deb/disk.raw");
        let before = std::fs::metadata(&disk).unwrap().modified().unwrap();

        vms.start("deb").await.unwrap();
        let started = Instant::now();
        // The guest's first disk write (the root filesystem mounting) shows it
        // got past the firmware, GRUB and the initramfs: ~20 s here.
        while std::fs::metadata(&disk).unwrap().modified().unwrap() == before {
            assert!(
                started.elapsed() < Duration::from_secs(90),
                "the guest never wrote to its disk"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        eprintln!("first disk write after {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_secs(20).saturating_sub(started.elapsed())).await;
        let status = qmp_of(&vms, "deb")
            .await
            .exec("query-status", None)
            .await
            .unwrap();
        assert_eq!(status["status"], "running");
        assert_eq!(vms.get("deb").unwrap().state, VmState::Running);

        // Give the guest time to finish booting so it handles the power button.
        tokio::time::sleep(Duration::from_secs(20)).await;
        // Consistent exactly when the guest has a working agent; without
        // one it falls back to crash-consistent.
        let agent = vms.get("deb").unwrap().guest_agent;
        let t = Instant::now();
        let snap = vms.snapshot("deb", "boot").await.unwrap();
        eprintln!(
            "guest agent: {agent}; snapshot took {:?}: {snap:?}",
            t.elapsed()
        );
        assert_eq!(snap.consistent, agent);
        assert_eq!(vms.get("deb").unwrap().state, VmState::Running);
        let mut changes = vms.subscribe();
        vms.shutdown("deb").await.unwrap();
        assert_eq!(vms.get("deb").unwrap().state, VmState::Stopping);
        wait_state(&vms, "deb", VmState::Off, 120).await;
        let mut fired = 0;
        while changes.try_recv().is_ok() {
            fired += 1;
        }
        assert!(fired >= 1, "subscribe() fired");
        assert!(!root.path().join("vms/deb/qmp.sock").exists());
        vms.delete("deb").await.unwrap();
    }

    /// Needs an image with qemu-guest-agent installed:
    /// `VMTEST_QGA_IMAGE=<image> VMTEST_DIR=/some/dir cargo test -p blankonlabs-masterd vm::tests::guest_agent -- --ignored --nocapture`
    /// With `VMTEST_KEEP=1` the VM is kept (off, restored to the snapshot) and
    /// its folder printed, to inspect the disk.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "runs QEMU with a guest that has the agent"]
    async fn guest_agent_consistent_snapshot() {
        let Some(image) = std::env::var_os("VMTEST_QGA_IMAGE").map(PathBuf::from) else {
            panic!("set VMTEST_QGA_IMAGE");
        };
        let root = test_root();
        let vms = Vms::new(root.path()).unwrap();
        let spec = NewVm {
            name: "qga".into(),
            title: String::new(),
            memory_mb: 1024,
            cpus: 2,
            disk_gb: 4,
            iso: None,
            import: Some(image),
        };
        vms.create(spec).await.unwrap();
        vms.start("qga").await.unwrap();
        let started = Instant::now();
        while !vms.get("qga").unwrap().guest_agent {
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "the agent never answered"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        eprintln!("agent answered after {:?}", started.elapsed());

        // Write files without syncing; with btrfs's 30 s commit interval they
        // are only in the guest's page cache.
        let qga = qga_of(&vms, "qga");
        let marker = format!("written-{}", now());
        let write = |path: &'static str| {
            let (qga, marker) = (qga.clone(), marker.clone());
            async move {
                let h = qga
                    .exec(
                        "guest-file-open",
                        Some(json!({"path": path, "mode": "w"})),
                        QGA_FREEZE,
                    )
                    .await
                    .unwrap();
                qga.exec(
                    "guest-file-write",
                    Some(json!({"handle": h, "buf-b64": base64_free::encode(marker.as_bytes())})),
                    QGA_FREEZE,
                )
                .await
                .unwrap();
                qga.exec("guest-file-close", Some(json!({"handle": h})), QGA_FREEZE)
                    .await
                    .unwrap();
            }
        };

        // For contrast: a copy taken the old way (pause and copy, no freeze).
        write("/root/nofreeze-marker.txt").await;
        let qmp = qmp_of(&vms, "qga").await;
        qmp.exec("stop", None).await.unwrap();
        let unfrozen = root.path().join("unfrozen.raw");
        copy_file(&root.path().join("vms/qga/disk.raw"), &unfrozen)
            .await
            .unwrap();
        qmp.exec("cont", None).await.unwrap();

        write("/root/qga-marker.txt").await;

        let t = Instant::now();
        let snap = vms.snapshot("qga", "with agent").await.unwrap();
        eprintln!("snapshot with agent took {:?}: {snap:?}", t.elapsed());
        assert!(snap.consistent);
        // Thawed again: a guest write goes through.
        let h = qga
            .exec(
                "guest-file-open",
                Some(json!({"path": "/root/after-thaw.txt", "mode": "w"})),
                QGA_FREEZE,
            )
            .await
            .expect("the guest is thawed");
        qga.exec("guest-file-close", Some(json!({"handle": h})), QGA_FREEZE)
            .await
            .unwrap();
        let fs = qga
            .exec("guest-fsfreeze-status", None, QGA_SHORT)
            .await
            .unwrap();
        assert_eq!(fs, json!("thawed"));

        vms.force_off("qga").await.unwrap();
        assert!(!vms.get("qga").unwrap().guest_agent);
        vms.restore("qga", &snap.id).await.unwrap();
        eprintln!("marker: {marker}");
        if std::env::var_os("VMTEST_KEEP").is_some() {
            let keep = root.keep();
            eprintln!("kept: {}", keep.join("vms/qga").display());
            eprintln!("unfrozen copy: {}", keep.join("unfrozen.raw").display());
        } else {
            vms.delete("qga").await.unwrap();
        }
    }

    /// Enough base64 for a test, without another dependency.
    mod base64_free {
        pub fn encode(data: &[u8]) -> String {
            const T: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for c in data.chunks(3) {
                let n = (c[0] as u32) << 16
                    | (*c.get(1).unwrap_or(&0) as u32) << 8
                    | *c.get(2).unwrap_or(&0) as u32;
                for i in 0..4 {
                    if i <= c.len() {
                        out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                    } else {
                        out.push('=');
                    }
                }
            }
            out
        }

        #[test]
        fn encodes() {
            assert_eq!(encode(b"Man"), "TWFu");
            assert_eq!(encode(b"Ma"), "TWE=");
            assert_eq!(encode(b"M"), "TQ==");
        }
    }
}
