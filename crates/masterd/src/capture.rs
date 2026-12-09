//! Capture: turning a teacher VM's disk into an image version that nodes
//! receive (docs/vm-golden-image.md §3.3).
//!
//! Runs as root inside blankonlabs-masterd, on the disk of a VM that is off (held with
//! `Vms::hold`). The VM's btrfs is mounted on a loop device; its system
//! subvolume is snapshotted to `@labimages/.work-<image>`, the copy is sealed
//! (no machine identity, no logs), frozen read-only as `@labimages/<image>`,
//! and sent with `btrfs send` (full, and relative to the previous version
//! when there is one) into zstd-compressed, ChaCha20-encrypted stream files.
//! The VM's own system is never changed.
//!
//! All functions block; call them from `spawn_blocking`.

use anyhow::{anyhow, bail, Context, Result};
use blankonlabs_proto::stream::{new_key, Cipher, Hasher, KEY_LEN, NONCE_LEN};
use std::io::{BufReader, BufWriter, Read, Write};
use blankonlabs_proto::sysroot::{self, plain_dir, resolve_in, Boot};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Where VM disks are mounted while captured.
const MOUNT_BASE: &str = "/run/blankonlabs-master/capture";
/// Image versions inside the VM's btrfs, at the top level.
const LABIMAGES: &str = "@labimages";
/// Versions kept in the VM's disk (the new one and its parent included).
const KEEP_VERSIONS: usize = 3;

const NOT_BTRFS: &str = "The VM's system isn't on btrfs. Reinstall it and choose btrfs for / \
                         with all files in one partition.";

const NO_SYSTEM: &str = "The VM's disk is on btrfs, but no system was found in it (looked in its \
                         default subvolume, @, @rootfs, root and the top level). Is it installed yet?";

/// One disk at a time: VM disks cloned from one install share btrfs UUIDs,
/// and the kernel can't have two of them mounted at once.
static DISK_LOCK: Mutex<()> = Mutex::new(());

pub struct Check {
    /// The system's subvolume, e.g. "@rootfs"; "/" for the top level.
    pub subvolume: String,
    /// PRETTY_NAME from os-release.
    pub os: String,
}

pub struct Stream {
    /// File id for Node.FetchImage, also the file name in `out_dir`.
    pub id: String,
    pub path: PathBuf,
    pub size: u64,
    /// Of the file as stored (encrypted).
    pub sha256: [u8; 32],
    pub key: [u8; KEY_LEN],
    pub nonce: [u8; NONCE_LEN],
}

pub struct Captured {
    /// `<vm>-v<version>`: the subvolume name nodes receive.
    pub image: String,
    #[allow(dead_code)]
    pub version: u32,
    pub full: Stream,
    /// (parent image, stream relative to it).
    pub delta: Option<(String, Stream)>,
    /// PRETTY_NAME of the system.
    pub os: String,
}

/// Whether a VM disk can be captured. Mounts it read-only (without log
/// replay, so a disk from a VM that wasn't shut down cleanly can still be
/// inspected). The error is a message for teachers.
pub fn check(disk: &Path) -> Result<Check> {
    let _lock = DISK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let name = format!("check-{}", std::process::id());
    let m = Mounted::open(disk, &name, true)?;
    let sys = find_system(m.top(), default_subvolume(m.top()).as_deref())?;
    Ok(Check {
        subvolume: sys.label(),
        os: sys.os,
    })
}

/// Captures `disk` as version `version` of `vm`, writing the stream files to
/// `out_dir`. `progress` gets a text for people and a percentage.
pub fn capture(
    disk: &Path,
    vm: &str,
    version: u32,
    // The names people see: the VM's and the snapshot's (boot menu).
    titles: (&str, &str),
    out_dir: &Path,
    progress: &mut dyn FnMut(&str, u32),
) -> Result<Captured> {
    crate::vm::valid_name(vm)?;
    if version == 0 {
        bail!("image versions start at 1");
    }
    let image = image_name(vm, version);
    progress("Opening the VM's disk", 0);
    let _lock = DISK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let m = Mounted::open(disk, vm, false)?;
    let top = m.top();
    let sys = find_system(top, default_subvolume(top).as_deref())?;

    let labimages = top.join(LABIMAGES);
    if !labimages.exists() {
        btrfs(&["subvolume", "create", s(&labimages)?])?;
    }
    let snap = labimages.join(&image);
    let work = labimages.join(format!(".work-{image}"));
    for old in [&snap, &work] {
        if old.exists() {
            delete_subvolume(old)?;
        }
    }

    progress("Sealing the system", 1);
    btrfs(&["subvolume", "snapshot", s(&sys.path)?, s(&work)?])?;
    let sealed = collect_extra(&sys, &work, progress)
        .and_then(|()| seal(&work, &image, vm, version, titles))
        .and_then(|()| btrfs(&["subvolume", "snapshot", "-r", s(&work)?, s(&snap)?]).map(drop));
    let cleaned = delete_subvolume(&work);
    sealed?;
    cleaned?;

    let existing = list_versions(&labimages, vm)?;
    let parent = pick_parent(&existing, version).map(|k| image_name(vm, k));

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("couldn't create {}", out_dir.display()))?;
    let estimate = used_bytes(&snap);
    let (full_end, delta_end) = if parent.is_some() { (80, 99) } else { (99, 99) };
    let full_id = format!("{image}.full");
    let full = send(&snap, None, out_dir, &full_id, &mut |sent| {
        let pct = 2 + scale(sent, estimate, full_end - 2);
        progress(&format!("Saving the system: {}", human(sent)), pct);
    })?;
    let delta = match &parent {
        None => None,
        Some(p) => {
            let id = format!("{image}.from-{p}");
            // Changes are usually a small part of the system.
            let guess = (estimate / 10).max(1);
            let st = send(&snap, Some(&labimages.join(p)), out_dir, &id, &mut |sent| {
                let pct = full_end + scale(sent, guess, delta_end - full_end);
                progress(&format!("Saving the changes: {}", human(sent)), pct);
            })?;
            Some((p.clone(), st))
        }
    };

    // Old versions in the VM's disk (the newest few are kept, as parents
    // for the changes of the next one).
    let pruned = prune(&existing, version, parent_version(&existing, version));
    for k in &pruned {
        let _ = delete_subvolume(&labimages.join(image_name(vm, *k)));
    }
    // Stream files of older versions are the master's to keep or drop
    // (version.rs): restoring a disk snapshot rewinds what this disk has.
    progress("Saved", 100);
    Ok(Captured {
        image,
        version,
        full,
        delta,
        os: sys.os.clone(),
    })
}

/// Deletes version `image` of `vm` from the VM's disk (VM off, held).
pub fn delete_version(disk: &Path, vm: &str, image: &str) -> Result<()> {
    crate::vm::valid_name(vm)?;
    if version_of(vm, image).is_none() {
        bail!("{image} isn't a version of {vm}");
    }
    let _lock = DISK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let m = Mounted::open(disk, vm, false)?;
    let snap = m.top().join(LABIMAGES).join(image);
    if snap.exists() {
        delete_subvolume(&snap)?;
    }
    Ok(())
}

/// Reads a stream file back: decrypts and decompresses it into the plain
/// `btrfs send` stream.
#[cfg_attr(not(test), allow(dead_code))] // tests and tools
pub fn open_stream(path: &Path, key: &[u8], nonce: &[u8]) -> Result<impl Read> {
    let cipher = Cipher::new(key, nonce).map_err(|e| anyhow!(e))?;
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let dec = DecryptReader {
        inner: BufReader::with_capacity(1 << 20, file),
        cipher,
    };
    Ok(zstd::stream::read::Decoder::new(dec)?)
}

// ---------------------------------------------------------------------------
// Mounting

fn mount_base() -> PathBuf {
    #[cfg(test)]
    if let Some(p) = std::env::var_os("CAPTURE_MOUNT_BASE") {
        return PathBuf::from(p);
    }
    PathBuf::from(MOUNT_BASE)
}

/// A VM disk on a loop device with its btrfs top level mounted. Dropping it
/// (also on error or panic) unmounts and detaches.
struct Mounted {
    loopdev: String,
    mnt: PathBuf,
    mounted: bool,
}

impl Mounted {
    fn open(disk: &Path, name: &str, readonly: bool) -> Result<Mounted> {
        if !disk.is_file() {
            bail!("the VM's disk {} is missing", disk.display());
        }
        let mnt = mount_base().join(name);
        cleanup_stale(disk, &mnt)?;
        std::fs::create_dir_all(&mnt).with_context(|| format!("creating {}", mnt.display()))?;
        // Forget unmounted btrfs devices: a stale entry with the same UUID
        // (another copy of the same install) would be mounted instead.
        let _ = run("btrfs", &["device", "scan", "--forget"]);
        let mut args = vec!["-P", "--show", "-f"];
        if readonly {
            args.push("-r");
        }
        args.push(s(disk)?);
        let loopdev = run("losetup", &args)
            .context("couldn't attach the VM's disk")?
            .trim()
            .to_string();
        let mut m = Mounted {
            loopdev,
            mnt,
            mounted: false,
        };
        let dev = m.btrfs_partition()?;
        let opts = if readonly {
            "ro,rescue=nologreplay,subvolid=5"
        } else {
            "subvolid=5"
        };
        run("mount", &["-t", "btrfs", "-o", opts, &dev, s(&m.mnt)?])
            .map_err(|e| anyhow!("couldn't mount the VM's disk: {e}"))?;
        m.mounted = true;
        Ok(m)
    }

    fn top(&self) -> &Path {
        &self.mnt
    }

    /// The btrfs partition (or the whole device, if unpartitioned).
    fn btrfs_partition(&self) -> Result<String> {
        let name = self.loopdev.trim_start_matches("/dev/").to_string();
        let mut parts = Vec::new();
        if let Ok(rd) = std::fs::read_dir(format!("/sys/block/{name}")) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&name) && n.len() > name.len() {
                    parts.push(format!("/dev/{n}"));
                }
            }
        }
        parts.sort();
        parts.push(self.loopdev.clone());
        for dev in parts {
            // The partition nodes appear shortly after losetup returns.
            for _ in 0..20 {
                if Path::new(&dev).exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let ty = run("blkid", &["-p", "-s", "TYPE", "-o", "value", &dev]).unwrap_or_default();
            if ty.trim() == "btrfs" {
                return Ok(dev);
            }
        }
        bail!(NOT_BTRFS)
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if self.mounted {
            let mnt = self.mnt.to_string_lossy().into_owned();
            let mut ok = false;
            for _ in 0..10 {
                if run("umount", &[&mnt]).is_ok() {
                    ok = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
            if !ok {
                crate::app::log(format!("capture: {mnt} is busy; detaching it lazily"));
                let _ = run("umount", &["-l", &mnt]);
            }
        }
        if let Err(e) = run("losetup", &["-d", &self.loopdev]) {
            crate::app::log(format!("capture: detaching {}: {e}", self.loopdev));
        }
        let _ = std::fs::remove_dir(&self.mnt);
        let _ = run("btrfs", &["device", "scan", "--forget"]);
    }
}

/// Undoes what a crashed earlier run left: our mount, and loop devices on
/// this disk.
fn cleanup_stale(disk: &Path, mnt: &Path) -> Result<()> {
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let base = mount_base();
    let loops = run("losetup", &["-n", "-O", "NAME", "-j", s(disk)?]).unwrap_or_default();
    for lo in loops.split_whitespace() {
        for line in mounts.lines() {
            let mut f = line.split(' ');
            let (Some(dev), Some(at)) = (f.next(), f.next()) else {
                continue;
            };
            if !dev.starts_with(lo) {
                continue;
            }
            let at = unescape_mount(at);
            if Path::new(&at).starts_with(&base) {
                let _ = run("umount", &[&at]);
            } else {
                bail!("the VM's disk is in use (mounted at {at})");
            }
        }
        let _ = run("losetup", &["-d", lo]);
    }
    if mounts
        .lines()
        .any(|l| l.split(' ').nth(1).map(unescape_mount).as_deref() == mnt.to_str())
    {
        let _ = run("umount", &[s(mnt)?]);
    }
    Ok(())
}

fn unescape_mount(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

// ---------------------------------------------------------------------------
// Finding and checking the system

struct System {
    /// Subvolume path from the top level, empty for the top level itself.
    subvol: String,
    path: PathBuf,
    os: String,
    /// Parts of the system the installer put in subvolumes of their own
    /// (openSUSE: /var, /usr/local, ...): mount point without the leading
    /// slash, and where the subvolume is. An image is one subvolume, so
    /// they are copied into it.
    extra: Vec<(String, PathBuf)>,
    /// How it boots; nodes prepare `Boot::Dracut` systems themselves.
    #[allow(dead_code)]
    boot: Boot,
}

impl System {
    fn label(&self) -> String {
        if self.subvol.is_empty() {
            "/".to_string()
        } else {
            self.subvol.clone()
        }
    }
}

/// The subvolume the filesystem mounts when none is asked for, when that
/// isn't the top level. openSUSE boots this one (a snapshot made by snapper).
fn default_subvolume(top: &Path) -> Option<String> {
    let out = btrfs(&["subvolume", "get-default", s(top).ok()?]).ok()?;
    parse_default(&out)
}

/// "ID 266 gen 48 top level 265 path @/.snapshots/1/snapshot" → the path;
/// "ID 5 (FS_TREE)" → none.
fn parse_default(out: &str) -> Option<String> {
    let (_, path) = out.trim().split_once(" path ")?;
    let path = path.trim().trim_start_matches("<FS_TREE>/").trim_matches('/');
    (!path.is_empty()).then(|| path.to_string())
}

/// Finds the system in the VM's btrfs (mounted at `top`) and checks that
/// nodes can boot it. Where it is depends on the installer:
/// Debian `@rootfs`, Fedora `root`, openSUSE the default subvolume, others
/// `@` or the top level. See docs/vm-golden-image.md §10.
fn find_system(top: &Path, default: Option<&str>) -> Result<System> {
    let (subvol, path) = default
        .into_iter()
        .chain(["@", "@rootfs", "root", ""])
        .filter(|sv| !sv.starts_with(LABIMAGES))
        .find_map(|sv| {
            let path = plain_dir(top, sv)?;
            resolve_in(&path, "etc/os-release").map(|_| (sv.to_string(), path))
        })
        .ok_or_else(|| anyhow!(NO_SYSTEM))?;
    let os_release = resolve_in(&path, "etc/os-release")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .ok_or_else(|| anyhow!(NO_SYSTEM))?;
    let os = pretty_name(&os_release).unwrap_or_else(|| "Linux".to_string());
    let boot = sysroot::boot_of(&path).map_err(|e| anyhow!(e))?;
    let inits = [
        "sbin/init",
        "usr/sbin/init",
        "lib/systemd/systemd",
        "usr/lib/systemd/systemd",
    ];
    if !inits.iter().any(|i| resolve_in(&path, i).is_some()) {
        bail!("The VM's system has no init program (systemd); it can't boot.");
    }
    let fstab = resolve_in(&path, "etc/fstab").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let extra = sysroot::extra_subvolumes(&fstab)
        .into_iter()
        .filter(|(_, sv)| !sv.starts_with(LABIMAGES))
        .filter_map(|(mount, sv)| Some((mount, plain_dir(top, &sv)?)))
        .filter(|(_, src)| *src != path)
        .collect();
    Ok(System {
        subvol,
        path,
        os,
        extra,
        boot,
    })
}

/// Copies the parts of the system kept in other subvolumes into the work
/// copy `work` (shared blocks where possible, so it is quick and takes
/// little space).
fn collect_extra(sys: &System, work: &Path, progress: &mut dyn FnMut(&str, u32)) -> Result<()> {
    for (mount, src) in &sys.extra {
        // Only into a real directory of the copy: never through a symlink.
        let Some(dst) = plain_dir(work, mount) else {
            continue;
        };
        progress(&format!("Collecting /{mount}"), 1);
        let (from, to) = (format!("{}/.", s(src)?), format!("{}/", s(&dst)?));
        run("cp", &["-a", "--reflink=auto", &from, &to]).with_context(|| format!("copying /{mount} into the system"))?;
    }
    Ok(())
}

fn pretty_name(os_release: &str) -> Option<String> {
    os_release.lines().find_map(|l| {
        let v = l.trim().strip_prefix("PRETTY_NAME=")?;
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(v);
        Some(v.to_string())
    })
}

// ---------------------------------------------------------------------------
// Sealing

/// Directories whose contents are dropped: on nodes they are mount points
/// (their own subvolumes) or should start empty.
const EMPTIED: &[&str] = &[
    "home",
    "var/log",
    "var/cache/apt",
    "var/cache/zypp",
    "var/cache/dnf",
    "var/cache/libdnf5",
    "var/cache/PackageKit",
    "boot/grub",
    "var/lib/blankonlabs-agent",
    "tmp",
    "var/tmp",
    // The VM's network identity: saved connections (they can hold a fixed
    // IP or pin the VM's MAC address), extra interface files and DHCP
    // leases. Each computer keeps its own (carried over when it switches);
    // without them NetworkManager uses DHCP on every card.
    "etc/NetworkManager/system-connections",
    "etc/network/interfaces.d",
    "etc/netplan",
    "etc/systemd/network",
    "var/lib/NetworkManager",
    "var/lib/dhcp",
    "var/lib/wicked",
];

/// Single files removed for the same reason (the VM's network cards).
const REMOVED: &[&str] = &["etc/udev/rules.d/70-persistent-net.rules"];

/// Removes the VM's identity and leftovers from the work copy `root`.
/// A value for /etc/blankonlabs-image: one line, no quotes (it is read like
/// a shell variable).
fn one_line(s: &str) -> String {
    s.chars().map(|c| if c.is_control() || matches!(c, '"' | '\'') { ' ' } else { c }).collect()
}

fn seal(root: &Path, image: &str, vm: &str, version: u32, (vm_title, title): (&str, &str)) -> Result<()> {
    let etc = root.join("etc");
    if etc.is_symlink() || !etc.is_dir() {
        bail!("the VM's system has no /etc");
    }
    write_new(
        &etc.join("blankonlabs-image"),
        &format!(
            "name={image}\nvm={vm}\nversion={version}\nvm_title={}\ntitle={}\ncreated={}\n",
            one_line(vm_title),
            one_line(title),
            rfc3339(now())
        ),
    )?;
    write_new(&etc.join("machine-id"), "")?;
    let dbus_id = root.join("var/lib/dbus/machine-id");
    if std::fs::symlink_metadata(&dbus_id)
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        std::fs::remove_file(&dbus_id).context("removing var/lib/dbus/machine-id")?;
    }
    let ssh = etc.join("ssh");
    if ssh.is_dir() && !ssh.is_symlink() {
        for e in std::fs::read_dir(&ssh)? {
            let e = e?;
            if e.file_name().to_string_lossy().starts_with("ssh_host_") {
                std::fs::remove_file(e.path())
                    .with_context(|| format!("removing {}", e.path().display()))?;
            }
        }
    }
    for d in EMPTIED {
        empty_dir(root, d)?;
    }
    for f in REMOVED {
        // Resolved inside the image: a symlink can't point us outside it.
        if let Some(p) = resolve_in(root, f) {
            if p.symlink_metadata().is_ok_and(|m| m.is_file()) {
                std::fs::remove_file(&p).with_context(|| format!("removing {f}"))?;
            }
        }
    }
    Ok(())
}

/// Replaces a file (never following a symlink at its place).
fn write_new(path: &Path, content: &str) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    }
    std::fs::write(path, content).with_context(|| format!("writing {}", path.display()))
}

/// Deletes everything inside `root/rel`, keeping the directory (and its
/// mode). Skips it if any part of the path is a symlink, so nothing outside
/// the work copy is touched.
fn empty_dir(root: &Path, rel: &str) -> Result<()> {
    let mut p = root.to_path_buf();
    for c in rel.split('/') {
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {}
            _ => return Ok(()),
        }
    }
    for e in std::fs::read_dir(&p)? {
        let e = e?;
        let path = e.path();
        let ft = e.file_type()?;
        if ft.is_dir() {
            remove_tree(&path)
        } else {
            std::fs::remove_file(&path)
        }
        .with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

/// remove_dir_all, but a nested subvolume inside is deleted as one.
fn remove_tree(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if std::fs::symlink_metadata(path)?.ino() == 256 {
        return delete_subvolume(path).map_err(std::io::Error::other);
    }
    for e in std::fs::read_dir(path)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            remove_tree(&e.path())?;
        } else {
            std::fs::remove_file(e.path())?;
        }
    }
    std::fs::remove_dir(path)
}

// ---------------------------------------------------------------------------
// Versions

fn image_name(vm: &str, version: u32) -> String {
    format!("{vm}-v{version}")
}

/// `<vm>-v<k>` → k.
fn version_of(vm: &str, name: &str) -> Option<u32> {
    let k = name.strip_prefix(vm)?.strip_prefix("-v")?;
    if k.is_empty() || !k.bytes().all(|b| b.is_ascii_digit()) || k.starts_with('0') {
        return None;
    }
    k.parse().ok()
}

fn list_versions(labimages: &Path, vm: &str) -> Result<Vec<u32>> {
    let mut v: Vec<u32> = std::fs::read_dir(labimages)?
        .flatten()
        .filter_map(|e| version_of(vm, &e.file_name().to_string_lossy()))
        .collect();
    v.sort_unstable();
    Ok(v)
}

fn parent_version(existing: &[u32], version: u32) -> Option<u32> {
    existing.iter().copied().filter(|&k| k < version).max()
}

fn pick_parent(existing: &[u32], version: u32) -> Option<u32> {
    parent_version(existing, version)
}

/// Versions to delete so at most KEEP_VERSIONS remain, never the new one or
/// its parent; the newest others are kept.
fn prune(existing: &[u32], version: u32, parent: Option<u32>) -> Vec<u32> {
    let mut keep: Vec<u32> = vec![version];
    keep.extend(parent);
    let mut others: Vec<u32> = existing
        .iter()
        .copied()
        .filter(|k| !keep.contains(k))
        .collect();
    others.sort_unstable_by(|a, b| b.cmp(a));
    let room = KEEP_VERSIONS.saturating_sub(keep.len());
    others.into_iter().skip(room).collect()
}

// ---------------------------------------------------------------------------
// Streams

/// `btrfs send` of `snap` (relative to `parent`) → zstd → ChaCha20 → file.
fn send(
    snap: &Path,
    parent: Option<&Path>,
    out_dir: &Path,
    id: &str,
    progress: &mut dyn FnMut(u64),
) -> Result<Stream> {
    match send_with(snap, parent, out_dir, id, true, progress) {
        Err(SendError::Refused(msg)) => {
            crate::app::log(format!(
                "capture: btrfs send refused --proto 2 ({msg}); retrying plain"
            ));
            send_with(snap, parent, out_dir, id, false, progress).map_err(|e| e.into())
        }
        r => r.map_err(|e| e.into()),
    }
}

enum SendError {
    /// btrfs send rejected the options before sending anything.
    Refused(String),
    Other(anyhow::Error),
}

impl From<SendError> for anyhow::Error {
    fn from(e: SendError) -> Self {
        match e {
            SendError::Refused(m) => anyhow!("btrfs send failed: {m}"),
            SendError::Other(e) => e,
        }
    }
}

impl From<anyhow::Error> for SendError {
    fn from(e: anyhow::Error) -> Self {
        SendError::Other(e)
    }
}

fn send_with(
    snap: &Path,
    parent: Option<&Path>,
    out_dir: &Path,
    id: &str,
    v2: bool,
    progress: &mut dyn FnMut(u64),
) -> std::result::Result<Stream, SendError> {
    let mut cmd = Command::new("btrfs");
    cmd.arg("send");
    if v2 {
        cmd.args(["--proto", "2", "--compressed-data"]);
    }
    if let Some(p) = parent {
        cmd.arg("-p").arg(p);
    }
    cmd.arg(snap)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("couldn't run btrfs send")?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let final_path = out_dir.join(id);
    let tmp = out_dir.join(format!(".{id}.part"));
    let (key, nonce) = new_key();
    let result = (|| -> Result<(u64, [u8; 32], u64)> {
        let file = std::fs::File::create(&tmp)
            .with_context(|| format!("couldn't create {}", tmp.display()))?;
        let w = EncryptWriter {
            inner: BufWriter::with_capacity(1 << 20, file),
            cipher: Cipher::new(&key, &nonce).map_err(|e| anyhow!(e))?,
            hasher: Hasher::default(),
            written: 0,
            buf: Vec::new(),
        };
        let mut enc = zstd::stream::write::Encoder::new(w, 3)?;
        let workers = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1);
        enc.multithread(workers)?;
        let mut buf = vec![0u8; 1 << 20];
        let mut sent = 0u64;
        let mut last = Instant::now();
        progress(0);
        loop {
            let n = match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            enc.write_all(&buf[..n]).map_err(disk_full)?;
            sent += n as u64;
            if last.elapsed() >= Duration::from_millis(500) {
                progress(sent);
                last = Instant::now();
            }
        }
        progress(sent);
        let w = enc.finish().map_err(disk_full)?;
        let (written, sha) = w.finish().map_err(disk_full)?;
        Ok((written, sha, sent))
    })();
    // On a write error, stop btrfs send instead of letting it block.
    if result.is_err() {
        let _ = child.kill();
    }
    drop(stdout);
    let status = child.wait().context("waiting for btrfs send")?;
    let err = err_thread.join().unwrap_or_default();
    let fail = |e: SendError| {
        let _ = std::fs::remove_file(&tmp);
        Err(e)
    };
    let (size, sha256, sent) = match result {
        Ok(v) => v,
        Err(e) => return fail(SendError::Other(e)),
    };
    if !status.success() {
        let msg = err
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string();
        let msg = if msg.is_empty() {
            status.to_string()
        } else {
            msg
        };
        if v2 && sent == 0 {
            return fail(SendError::Refused(msg));
        }
        return fail(SendError::Other(anyhow!("btrfs send failed: {msg}")));
    }
    if let Err(e) = std::fs::rename(&tmp, &final_path) {
        return fail(SendError::Other(anyhow!(
            "couldn't save {}: {e}",
            final_path.display()
        )));
    }
    Ok(Stream {
        id: id.to_string(),
        path: final_path,
        size,
        sha256,
        key,
        nonce,
    })
}

fn disk_full(e: std::io::Error) -> anyhow::Error {
    if e.raw_os_error() == Some(libc::ENOSPC) {
        anyhow!("there isn't enough free disk space on this PC to save the image")
    } else {
        anyhow!("couldn't write the image: {e}")
    }
}

/// Encrypts, hashes (the encrypted bytes) and writes.
struct EncryptWriter {
    inner: BufWriter<std::fs::File>,
    cipher: Cipher,
    hasher: Hasher,
    written: u64,
    buf: Vec<u8>,
}

impl EncryptWriter {
    fn finish(mut self) -> std::io::Result<(u64, [u8; 32])> {
        self.inner.flush()?;
        self.inner.get_ref().sync_all()?;
        Ok((self.written, self.hasher.finish()))
    }
}

impl Write for EncryptWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.clear();
        self.buf.extend_from_slice(data);
        self.cipher.apply(&mut self.buf);
        self.hasher.update(&self.buf);
        self.inner.write_all(&self.buf)?;
        self.written += data.len() as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg_attr(not(test), allow(dead_code))] // tests and tools
struct DecryptReader<R> {
    inner: R,
    cipher: Cipher,
}

impl<R: Read> Read for DecryptReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.cipher.apply(&mut buf[..n]);
        Ok(n)
    }
}

/// Approximate bytes of data in a subvolume, for progress.
fn used_bytes(path: &Path) -> u64 {
    let Ok(out) = run(
        "btrfs",
        &["filesystem", "du", "-s", "--raw", &path.to_string_lossy()],
    ) else {
        return 0;
    };
    out.lines()
        .nth(1)
        .and_then(|l| l.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn scale(done: u64, total: u64, span: u32) -> u32 {
    if total == 0 {
        return 0;
    }
    ((done.min(total) as u128 * span as u128) / total as u128) as u32
}

fn human(b: u64) -> String {
    const U: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut v = b as f64 / 1000.0;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if v < 10.0 {
        format!("{v:.1} {}", U[i])
    } else {
        format!("{v:.0} {}", U[i])
    }
}

// ---------------------------------------------------------------------------
// Helpers

fn s(p: &Path) -> Result<&str> {
    p.to_str()
        .ok_or_else(|| anyhow!("unsupported characters in {}", p.display()))
}

fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("couldn't run {cmd}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        bail!(
            "{cmd} {}: {}",
            args.join(" "),
            if line.is_empty() {
                out.status.to_string()
            } else {
                line.to_string()
            }
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn btrfs(args: &[&str]) -> Result<String> {
    run("btrfs", args)
}

fn delete_subvolume(p: &Path) -> Result<()> {
    btrfs(&["subvolume", "delete", s(p)?]).map(drop)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `2026-12-06T05:09:00Z`.
fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_796_533_996), "2026-12-06T05:13:16Z");
    }

    #[test]
    fn os_release() {
        let t = "NAME=\"Debian GNU/Linux\"\nPRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\n";
        assert_eq!(pretty_name(t).unwrap(), "Debian GNU/Linux 13 (trixie)");
        assert_eq!(pretty_name("PRETTY_NAME=Arch").unwrap(), "Arch");
        assert_eq!(pretty_name("NAME=x"), None);
    }

    #[test]
    fn resolves_inside_root() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("usr/lib/systemd")).unwrap();
        std::fs::create_dir_all(r.join("boot")).unwrap();
        std::fs::write(r.join("usr/lib/systemd/systemd"), "").unwrap();
        std::fs::write(r.join("boot/vmlinuz-6"), "").unwrap();
        symlink("usr/sbin", r.join("sbin")).unwrap();
        std::fs::create_dir_all(r.join("usr/sbin")).unwrap();
        symlink("/lib/systemd/systemd", r.join("usr/sbin/init")).unwrap();
        symlink("usr/lib", r.join("lib")).unwrap();
        symlink("/boot/vmlinuz-6", r.join("vmlinuz")).unwrap();
        symlink("boot/missing", r.join("initrd.img")).unwrap();
        symlink("/etc/passwd", r.join("escape")).unwrap();
        symlink("loop", r.join("loop")).unwrap();
        assert_eq!(
            resolve_in(r, "sbin/init").unwrap(),
            r.join("usr/lib/systemd/systemd")
        );
        assert_eq!(resolve_in(r, "vmlinuz").unwrap(), r.join("boot/vmlinuz-6"));
        assert_eq!(resolve_in(r, "initrd.img"), None);
        assert_eq!(
            resolve_in(r, "escape"),
            None,
            "absolute links stay inside the root"
        );
        assert_eq!(resolve_in(r, "loop"), None);
        assert_eq!(resolve_in(r, "boot"), None, "directories don't count");
    }

    #[test]
    fn finds_the_system() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path();
        let make = |root: &Path, with_kernel: bool| {
            std::fs::create_dir_all(root.join("etc")).unwrap();
            std::fs::create_dir_all(root.join("usr/lib/systemd")).unwrap();
            std::fs::create_dir_all(root.join("boot")).unwrap();
            std::fs::write(root.join("etc/os-release"), "PRETTY_NAME=\"Test OS\"\n").unwrap();
            std::fs::write(root.join("usr/lib/systemd/systemd"), "").unwrap();
            symlink("/usr/lib/systemd/systemd", root.join("init-link")).unwrap();
            std::fs::create_dir_all(root.join("sbin")).unwrap();
            symlink("/init-link", root.join("sbin/init")).unwrap();
            if with_kernel {
                std::fs::write(root.join("boot/vmlinuz-6"), "").unwrap();
                std::fs::write(root.join("boot/initrd.img-6"), "").unwrap();
            }
            symlink("boot/vmlinuz-6", root.join("vmlinuz")).unwrap();
            symlink("boot/initrd.img-6", root.join("initrd.img")).unwrap();
        };
        assert_eq!(find_system(top, None).err().unwrap().to_string(), NO_SYSTEM);
        make(top, true);
        let s = find_system(top, None).unwrap();
        assert_eq!((s.label(), s.os.as_str()), ("/".to_string(), "Test OS"));
        make(&top.join("@rootfs"), false);
        let err = find_system(top, None).err().unwrap().to_string();
        assert!(err.contains("separate /boot partition"), "{err}");
        make(&top.join("@"), true);
        let s = find_system(top, None).unwrap();
        assert_eq!((s.label(), &s.boot, s.extra.len()), ("@".to_string(), &Boot::Links, 0));
    }

    /// openSUSE: the system is the default subvolume (a snapper snapshot),
    /// /var and others are subvolumes next to it, the kernel has no links.
    #[test]
    fn opensuse_layout() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path();
        let root = top.join("@/.snapshots/1/snapshot");
        let put = |rel: &str, text: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        put("usr/lib/os-release", "PRETTY_NAME=\"openSUSE Tumbleweed\"\n");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        symlink("../usr/lib/os-release", root.join("etc/os-release")).unwrap();
        put("usr/lib/systemd/systemd", "");
        put("usr/lib/modules/6.11.2-1-default/vmlinuz", "");
        put("usr/bin/dracut", "");
        put(
            "etc/fstab",
            "UUID=x / btrfs defaults 0 0\nUUID=x /var btrfs subvol=/@/var 0 0\n\
             UUID=x /home btrfs subvol=/@/home 0 0\nUUID=x /opt btrfs subvol=/@/../../etc 0 0\n\
             UUID=x /srv btrfs subvol=/@/srv 0 0\n",
        );
        for sv in ["@/var/lib", "@/home/user"] {
            std::fs::create_dir_all(top.join(sv)).unwrap();
        }
        std::fs::write(top.join("@/var/lib/file"), "x").unwrap();
        for dir in ["var", "home", "opt", "srv"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }

        assert_eq!(parse_default("ID 266 gen 48 top level 265 path @/.snapshots/1/snapshot\n").as_deref(), Some("@/.snapshots/1/snapshot"));
        assert_eq!(parse_default("ID 5 (FS_TREE)\n"), None);
        assert_eq!(find_system(top, None).err().unwrap().to_string(), NO_SYSTEM);
        let s = find_system(top, Some("@/.snapshots/1/snapshot")).unwrap();
        assert_eq!(s.os, "openSUSE Tumbleweed");
        assert!(matches!(&s.boot, Boot::Dracut(k) if k.version == "6.11.2-1-default"));
        // /home stays out, /srv has no subvolume, and a path leaving the
        // disk is ignored.
        assert_eq!(s.extra, vec![("var".to_string(), top.join("@/var"))]);

        // Collected into a copy of the system.
        let work = top.join("work");
        run("cp", &["-a", root.to_str().unwrap(), work.to_str().unwrap()]).unwrap();
        collect_extra(&s, &work, &mut |_, _| {}).unwrap();
        assert_eq!(std::fs::read_to_string(work.join("var/lib/file")).unwrap(), "x");
        assert!(!work.join("home/user").exists());
    }

    /// Fedora: the system is the "root" subvolume, /boot another partition.
    #[test]
    fn fedora_layout() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path();
        let root = top.join("root");
        for f in ["etc/os-release", "usr/lib/systemd/systemd", "usr/bin/dracut", "usr/lib/modules/6.11.4-301.fc41.x86_64/vmlinuz"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "PRETTY_NAME=\"Fedora Linux 41\"\n").unwrap();
        }
        std::fs::create_dir_all(root.join("boot")).unwrap();
        std::fs::write(root.join("etc/fstab"), "UUID=a / btrfs subvol=root 0 0\nUUID=a /home btrfs subvol=home 0 0\n").unwrap();
        std::fs::create_dir_all(top.join("home")).unwrap();
        let s = find_system(top, None).unwrap();
        assert_eq!((s.label().as_str(), s.os.as_str(), s.extra.len()), ("root", "Fedora Linux 41", 0));
        assert!(matches!(&s.boot, Boot::Dracut(k) if k.path == "usr/lib/modules/6.11.4-301.fc41.x86_64/vmlinuz"));
    }

    #[test]
    fn versions() {
        assert_eq!(version_of("lab", "lab-v3"), Some(3));
        assert_eq!(version_of("lab", "lab-v2-v1"), None);
        assert_eq!(version_of("lab", "lab-v03"), None);
        assert_eq!(version_of("lab", ".work-lab-v3"), None);
        assert_eq!(pick_parent(&[1, 2, 5], 4), Some(2));
        assert_eq!(pick_parent(&[4, 5], 4), None);
        assert_eq!(prune(&[1, 2, 3, 4], 5, Some(4)), vec![2, 1]);
        assert_eq!(prune(&[1, 2, 3, 4, 7], 5, Some(4)), vec![3, 2, 1]);
        assert_eq!(prune(&[1], 5, Some(1)), Vec::<u32>::new());
        assert_eq!(prune(&[1, 2], 5, None), Vec::<u32>::new());
    }

    #[test]
    fn stream_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("s");
        let (key, nonce) = new_key();
        let w = EncryptWriter {
            inner: BufWriter::new(std::fs::File::create(&path).unwrap()),
            cipher: Cipher::new(&key, &nonce).unwrap(),
            hasher: Hasher::default(),
            written: 0,
            buf: Vec::new(),
        };
        let mut enc = zstd::stream::write::Encoder::new(w, 3).unwrap();
        enc.multithread(4).unwrap();
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 97) as u8).collect();
        enc.write_all(&data).unwrap();
        let (size, sha) = enc.finish().unwrap().finish().unwrap();
        let file = std::fs::read(&path).unwrap();
        assert_eq!(size, file.len() as u64);
        let mut h = Hasher::default();
        h.update(&file);
        assert_eq!(h.finish(), sha);
        assert!(
            zstd::stream::decode_all(&file[..]).is_err(),
            "the file is encrypted"
        );
        let mut back = Vec::new();
        open_stream(&path, &key, &nonce)
            .unwrap()
            .read_to_end(&mut back)
            .unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn seals_a_tree() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for dir in [
            "etc/ssh",
            "var/lib/dbus",
            "var/log/apt",
            "home/u/.cache",
            "tmp",
            "var/tmp",
        ] {
            std::fs::create_dir_all(r.join(dir)).unwrap();
        }
        std::fs::write(r.join("etc/machine-id"), "abc\n").unwrap();
        std::fs::write(r.join("var/lib/dbus/machine-id"), "abc\n").unwrap();
        std::fs::write(r.join("etc/ssh/ssh_host_ed25519_key"), "k").unwrap();
        std::fs::write(r.join("etc/ssh/sshd_config"), "c").unwrap();
        std::fs::write(r.join("var/log/apt/history.log"), "x").unwrap();
        std::fs::write(r.join("home/u/.bashrc"), "x").unwrap();
        // A symlinked dir in the list must not be followed.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep"), "x").unwrap();
        std::fs::create_dir_all(r.join("var/cache")).unwrap();
        symlink(outside.path(), r.join("var/cache/apt")).unwrap();
        // The VM's network identity.
        std::fs::create_dir_all(r.join("etc/NetworkManager/system-connections")).unwrap();
        std::fs::write(r.join("etc/NetworkManager/system-connections/Wired.nmconnection"), "address1=10.0.2.15/24").unwrap();
        std::fs::write(r.join("etc/NetworkManager/NetworkManager.conf"), "keep").unwrap();
        std::fs::create_dir_all(r.join("etc/udev/rules.d")).unwrap();
        std::fs::write(r.join("etc/udev/rules.d/70-persistent-net.rules"), "mac").unwrap();
        std::fs::write(r.join("etc/udev/rules.d/99-other.rules"), "keep").unwrap();
        seal(r, "lab-v1", "lab", 1, ("Lab Komputer", "Added GIMP")).unwrap();
        assert_eq!(std::fs::read_dir(r.join("etc/NetworkManager/system-connections")).unwrap().count(), 0);
        assert!(r.join("etc/NetworkManager/NetworkManager.conf").exists());
        assert!(!r.join("etc/udev/rules.d/70-persistent-net.rules").exists());
        assert!(r.join("etc/udev/rules.d/99-other.rules").exists());
        assert_eq!(
            std::fs::read_to_string(r.join("etc/machine-id")).unwrap(),
            ""
        );
        assert!(!r.join("var/lib/dbus/machine-id").exists());
        assert!(!r.join("etc/ssh/ssh_host_ed25519_key").exists());
        assert!(r.join("etc/ssh/sshd_config").exists());
        assert_eq!(std::fs::read_dir(r.join("var/log")).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(r.join("home")).unwrap().count(), 0);
        assert!(outside.path().join("keep").exists());
        let info = std::fs::read_to_string(r.join("etc/blankonlabs-image")).unwrap();
        assert!(info.starts_with("name=lab-v1\nvm=lab\nversion=1\nvm_title=Lab Komputer\ntitle=Added GIMP\ncreated=20"));
    }

    // -- integration: needs root, btrfs-progs, and a Debian-on-btrfs image ---

    fn sh(cmd: &str, args: &[&str]) -> String {
        run(cmd, args).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Receives a stream file with `btrfs receive` into `dir`.
    fn receive(st: &Stream, dir: &Path) {
        let mut child = Command::new("btrfs")
            .arg("receive")
            .arg(dir)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut r = open_stream(&st.path, &st.key, &st.nonce).unwrap();
        std::io::copy(&mut r, &mut stdin).unwrap();
        drop(stdin);
        assert!(
            child.wait().unwrap().success(),
            "btrfs receive of {}",
            st.id
        );
    }

    /// As root:
    /// `VMTEST_DIR=/var/tmp/x VMTEST_IMPORT=<debian btrfs qcow2> <test binary> capture::tests::real --ignored --nocapture`
    #[test]
    #[ignore = "needs root and a VM image"]
    fn real_capture_and_receive() {
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let base = PathBuf::from(std::env::var_os("VMTEST_DIR").expect("set VMTEST_DIR"));
        let image = PathBuf::from(std::env::var_os("VMTEST_IMPORT").expect("set VMTEST_IMPORT"));
        let work = base.join("capture-test");
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        std::env::set_var("CAPTURE_MOUNT_BASE", work.join("mnt"));
        let disk = work.join("disk.raw");
        let t = Instant::now();
        sh(
            "qemu-img",
            &[
                "convert",
                "-O",
                "raw",
                s(&image).unwrap(),
                s(&disk).unwrap(),
            ],
        );
        eprintln!("converted in {:?}", t.elapsed());

        // check()
        let c = check(&disk).unwrap();
        eprintln!("check: {} / {}", c.subvolume, c.os);
        assert_eq!(c.subvolume, "@rootfs");
        assert_eq!(c.os, "Debian GNU/Linux 13 (trixie)");
        let blank = work.join("blank.raw");
        std::fs::File::create(&blank)
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        let err = check(&blank).err().unwrap().to_string();
        assert_eq!(err, NOT_BTRFS);

        let out = work.join("streams");

        // v1: full only.
        let t = Instant::now();
        let v1 = capture(&disk, "deb", 1, ("deb", "one"), &out, &mut |_, _| {}).unwrap();
        eprintln!("v1 in {:?}: full {} bytes", t.elapsed(), v1.full.size);
        assert_eq!(v1.image, "deb-v1");
        assert!(v1.delta.is_none());
        assert_eq!(v1.full.id, "deb-v1.full");
        // Capturing v2 deletes v1's files from out_dir; nodes would have it.
        let v1_copy = work.join("v1.full");
        std::fs::copy(&v1.full.path, &v1_copy).unwrap();
        let v1_full = Stream {
            path: v1_copy,
            ..v1.full
        };

        // Change the VM: add a file, remember its machine-id.
        let machine_id;
        {
            let m = Mounted::open(&disk, "edit", false).unwrap();
            std::fs::write(m.top().join("@rootfs/root/marker-v2"), "v2\n").unwrap();
            machine_id = std::fs::read_to_string(m.top().join("@rootfs/etc/machine-id")).unwrap();
            assert!(!machine_id.trim().is_empty());
        }

        // v2: full and delta.
        let t = Instant::now();
        let mut last = Vec::new();
        let v2 = capture(&disk, "deb", 2, ("deb", "two"), &out, &mut |t, p| {
            last.push((t.to_string(), p))
        })
        .unwrap();
        let (parent, delta) = v2.delta.as_ref().unwrap();
        eprintln!(
            "v2 in {:?}: full {} bytes, delta {} bytes",
            t.elapsed(),
            v2.full.size,
            delta.size
        );
        assert_eq!(parent, "deb-v1");
        assert_eq!(delta.id, "deb-v2.from-deb-v1");
        assert_ne!(delta.key, v2.full.key);
        assert!(delta.size < v2.full.size / 10);
        // v1's files are gone from out_dir; v2's are there.
        let mut files: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(files, vec!["deb-v2.from-deb-v1", "deb-v2.full"]);
        let pcts: Vec<u32> = last.iter().map(|(_, p)| *p).collect();
        assert!(
            pcts.windows(2).all(|w| w[0] <= w[1]),
            "progress only grows: {pcts:?}"
        );
        eprintln!(
            "progress samples: {}, e.g. {:?}",
            last.len(),
            last.get(last.len() / 2)
        );

        // The VM itself is untouched.
        {
            let m = Mounted::open(&disk, "edit", true).unwrap();
            let root = m.top().join("@rootfs");
            assert!(root.join("root/marker-v2").exists());
            assert_eq!(
                std::fs::read_to_string(root.join("etc/machine-id")).unwrap(),
                machine_id
            );
            assert!(std::fs::read_dir(root.join("etc/ssh")).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("ssh_host_")));
            assert!(!root.join("etc/blankonlabs-image").exists());
            let mut imgs: Vec<String> = std::fs::read_dir(m.top().join(LABIMAGES))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            imgs.sort();
            assert_eq!(imgs, vec!["deb-v1", "deb-v2"]);
        }

        // A node: scratch btrfs, receive v1 full, then the v2 delta; and v2
        // full on its own.
        let fs = work.join("node.img");
        std::fs::File::create(&fs)
            .unwrap()
            .set_len(30 << 30)
            .unwrap();
        sh("mkfs.btrfs", &["-q", "-L", "blankonlabs-root", s(&fs).unwrap()]);
        let mnt = work.join("node");
        std::fs::create_dir_all(&mnt).unwrap();
        sh("mount", &["-o", "loop", s(&fs).unwrap(), s(&mnt).unwrap()]);
        struct Umount(PathBuf);
        impl Drop for Umount {
            fn drop(&mut self) {
                let _ = run("umount", &[&self.0.to_string_lossy()]);
            }
        }
        let _u = Umount(mnt.clone());
        let a = mnt.join("a");
        let b = mnt.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let t = Instant::now();
        receive(&v1_full, &a);
        eprintln!("received v1 full in {:?}", t.elapsed());
        let t = Instant::now();
        receive(delta, &a);
        eprintln!("received v2 delta in {:?}", t.elapsed());
        receive(&v2.full, &b);
        assert!(!a.join("deb-v1/root/marker-v2").exists());
        for v2root in [a.join("deb-v2"), b.join("deb-v2")] {
            assert_eq!(
                std::fs::read_to_string(v2root.join("root/marker-v2")).unwrap(),
                "v2\n"
            );
            assert_eq!(
                std::fs::read_to_string(v2root.join("etc/machine-id")).unwrap(),
                ""
            );
            assert!(
                !std::fs::read_dir(v2root.join("etc/ssh")).unwrap().any(|e| e
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("ssh_host_"))
            );
            assert_eq!(
                std::fs::read_dir(v2root.join("var/log")).unwrap().count(),
                0
            );
            assert!(v2root.join("var/log").is_dir());
            let info = std::fs::read_to_string(v2root.join("etc/blankonlabs-image")).unwrap();
            eprintln!("{}:\n{info}", v2root.display());
            assert!(info.starts_with("name=deb-v2\nvm=deb\nversion=2\ncreated="));
            let ro = sh(
                "btrfs",
                &["property", "get", "-ts", s(&v2root).unwrap(), "ro"],
            );
            assert_eq!(ro.trim(), "ro=true");
        }
        drop(_u);
        let _ = std::fs::remove_dir_all(&work);
    }
}
