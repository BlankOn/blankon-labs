//! Turning a stock Debian install into a node (docs/node-setup.md §9,
//! docs/adopt-walkthrough.md).
//!
//! `adopt` never changes the original root subvolume: it snapshots it to `@`
//! and edits only `@`, so the original stays bootable from a GRUB fallback
//! entry until an admin runs `adopt confirm`.

use crate::grub;
use crate::layout::{self, at_top, rel, FS_LABEL, MOUNTED, ROOT, SNAPSHOTS, SNAP_DIRS, TOP_MOUNT};
use crate::run::{output, Runner};
use crate::state::{Phase, State};
use crate::system::{self, Mount};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

const FINALIZE_UNIT: &str = "labagent-adopt-finalize.service";
const AGENT_UNIT: &str = "labagent.service";
const PENDING_MARKER: &str = "adopt-pending";
const UPDATE_GRUB: &str = "/usr/sbin/update-grub";
const MIN_FREE_PERCENT: u64 = 30;

/// What the checks learned, needed to adopt.
pub struct Facts {
    /// Block device holding the btrfs filesystem, e.g. /dev/vda2.
    pub device: String,
    /// The installer's root subvolume, e.g. "@rootfs".
    pub orig_subvol: String,
    pub uefi: bool,
    /// Whole disk, for BIOS grub-install.
    pub disk: String,
}

struct Check {
    ok: bool,
    fatal: bool,
    msg: String,
}

#[derive(Default)]
struct Report {
    checks: Vec<Check>,
}

impl Report {
    fn pass(&mut self, msg: impl Into<String>) {
        self.checks.push(Check { ok: true, fatal: false, msg: msg.into() });
    }
    fn fail(&mut self, msg: impl Into<String>) {
        self.checks.push(Check { ok: false, fatal: true, msg: msg.into() });
    }
    fn warn(&mut self, msg: impl Into<String>) {
        self.checks.push(Check { ok: false, fatal: false, msg: msg.into() });
    }
    fn print(&self) {
        for c in &self.checks {
            let mark = match (c.ok, c.fatal) {
                (true, _) => "✔",
                (false, true) => "✘",
                (false, false) => "!",
            };
            println!("{mark} {}", c.msg);
        }
    }
    fn blocked(&self) -> bool {
        self.checks.iter().any(|c| c.fatal)
    }
}

/// Runs every requirement check. Returns the facts if adoption can go ahead.
pub fn check() -> Result<Option<Facts>> {
    let mut r = Report::default();
    let facts = probe(&mut r);
    r.print();
    if r.blocked() {
        println!("\nNot ready to adopt. Fix the ✘ items above.");
        return Ok(None);
    }
    println!("\nReady to adopt. This restructures the filesystem and reboots once.");
    Ok(facts)
}

fn probe(r: &mut Report) -> Option<Facts> {
    if system::is_root_user() {
        r.pass("running as root");
    } else {
        r.fail("must run as root");
    }

    match system::os_release(Path::new("/")) {
        Ok((id, codename)) if id == "debian" && codename == "trixie" => {
            r.pass("Debian 13 (trixie)")
        }
        Ok((id, codename)) if id == "debian" => {
            r.warn(format!("Debian {codename}: only trixie is tested"))
        }
        Ok((id, _)) => r.fail(format!("not Debian (ID={id})")),
        Err(e) => r.fail(format!("cannot read os-release: {e}")),
    }

    let root = match system::root_mount() {
        Ok(m) => m,
        Err(e) => {
            r.fail(format!("cannot read mounts: {e}"));
            return None;
        }
    };
    if root.fstype != "btrfs" {
        r.fail(format!(
            "/ is {}, not btrfs. A reinstall with btrfs is needed.",
            root.fstype
        ));
        return None;
    }
    let orig = system::subvol_name(&root);
    if orig == ROOT {
        r.fail("/ is already the @ subvolume: this machine looks adopted");
        return None;
    }
    if orig.is_empty() {
        r.fail("/ is the top level of the btrfs filesystem, not a subvolume");
        return None;
    }
    r.pass(format!("/ is btrfs on {}, subvolume {orig}", root.source));

    match system::btrfs_device_count("/") {
        Ok(1) => r.pass("btrfs uses a single device"),
        Ok(n) => r.fail(format!("btrfs spans {n} devices; only one is supported")),
        Err(e) => r.fail(format!("cannot inspect btrfs devices: {e}")),
    }

    match system::device_stack(&root.source) {
        Ok(stack) if stack.iter().any(|t| t == "crypt") => {
            r.fail("the root filesystem is encrypted (LUKS); unattended reboots need it unencrypted")
        }
        Ok(stack) if stack.iter().any(|t| t == "lvm") => {
            r.fail("the root filesystem is on LVM; a plain partition is required")
        }
        Ok(_) => r.pass("plain partition (no LUKS, no LVM)"),
        Err(e) => r.fail(format!("cannot inspect the block device: {e}")),
    }

    check_same_fs(r, &root);
    check_existing_subvols(r);
    check_kernel_links(r);

    let uefi = system::is_uefi();
    if uefi {
        match system::mount_at("/boot/efi") {
            Ok(Some(m)) if m.fstype == "vfat" => {
                r.pass(format!("firmware: UEFI, ESP {} at /boot/efi", m.source))
            }
            _ => r.fail("firmware: UEFI, but no FAT ESP mounted at /boot/efi"),
        }
    } else {
        r.pass("firmware: BIOS");
    }
    let disk = match system::parent_disk(&root.source) {
        Ok(d) => d,
        Err(e) => {
            r.fail(e.to_string());
            String::new()
        }
    };

    match system::space("/") {
        Ok((size, avail)) => {
            let pct = avail * 100 / size.max(1);
            let msg = format!("free space: {} of {} ({pct}%)", gib(avail), gib(size));
            if pct >= MIN_FREE_PERCENT {
                r.pass(msg);
            } else {
                r.fail(format!("{msg}; at least {MIN_FREE_PERCENT}% is needed"));
            }
        }
        Err(e) => r.fail(format!("cannot read free space: {e}")),
    }

    for tool in ["/usr/sbin/grub-install", "/usr/bin/btrfs", "/usr/bin/dpkg-divert"] {
        if !Path::new(tool).exists() {
            r.fail(format!("{tool} is missing"));
        }
    }

    match output("btrfs", &["subvolume", "list", "-o", "/"]) {
        Ok(nested) if nested.trim().is_empty() => {}
        Ok(nested) => r.warn(format!(
            "nested subvolumes under / are not carried into @ (they stay empty):\n    {}",
            nested.trim().replace('\n', "\n    ")
        )),
        Err(_) => {}
    }

    Some(Facts { device: root.source, orig_subvol: orig, uefi, disk })
}

fn check_same_fs(r: &mut Report, root: &Mount) {
    let mut bad = false;
    let mounts = system::mounts().unwrap_or_default();
    let mut paths: Vec<&str> = vec!["/boot", "/home"];
    paths.extend(MOUNTED.iter().map(|s| s.mountpoint));
    for path in paths {
        if let Some(m) = mounts.iter().rfind(|m| m.mountpoint == path) {
            bad = true;
            r.fail(format!(
                "{path} is a separate mount ({} {}); it must be part of the root filesystem",
                m.fstype, m.source
            ));
        }
    }
    if !bad {
        r.pass(format!("/boot and /home are inside {}", system::subvol_name(root)));
    }
}

fn check_existing_subvols(r: &mut Report) {
    let Ok(list) = output("btrfs", &["subvolume", "list", "/"]) else {
        r.fail("cannot list btrfs subvolumes");
        return;
    };
    let ours: Vec<&str> = std::iter::once(ROOT)
        .chain(MOUNTED.iter().map(|s| s.name))
        .chain(std::iter::once(SNAPSHOTS))
        .collect();
    let existing: Vec<&str> = list
        .lines()
        .filter_map(|l| l.rsplit_once(" path ").map(|(_, p)| p.trim()))
        .filter(|p| ours.contains(p))
        .collect();
    if existing.is_empty() {
        r.pass("no leftover subvolumes from an earlier attempt");
    } else {
        r.fail(format!(
            "subvolumes already exist: {} (left over from an earlier attempt?)",
            existing.join(", ")
        ));
    }
}

/// The static GRUB config boots /vmlinuz and /initrd.img. They must be relative
/// symlinks so GRUB resolves them inside the subvolume.
fn check_kernel_links(r: &mut Report) {
    for link in ["/vmlinuz", "/initrd.img"] {
        match std::fs::read_link(link) {
            Ok(target) if target.is_relative() => {}
            Ok(target) => {
                r.fail(format!("{link} -> {} is absolute; it must be relative", target.display()));
                return;
            }
            Err(_) => {
                r.fail(format!("{link} symlink is missing (linux-base should create it)"));
                return;
            }
        }
    }
    r.pass("kernel symlinks /vmlinuz and /initrd.img are present");
}

fn gib(b: u64) -> String {
    format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64)
}

/// Kernel arguments from the system's /etc/default/grub.
fn cmdline(root: &Path) -> String {
    let text = std::fs::read_to_string(root.join("etc/default/grub")).unwrap_or_default();
    let parts = [
        system::shell_var(&text, "GRUB_CMDLINE_LINUX").unwrap_or_default(),
        system::shell_var(&text, "GRUB_CMDLINE_LINUX_DEFAULT").unwrap_or_default(),
    ];
    parts.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Mounts the btrfs top level at TOP_MOUNT unless it already is.
pub fn mount_top(r: &Runner, device: &str) -> Result<()> {
    if let Some(m) = system::mount_at(TOP_MOUNT)? {
        if m.root == "/" && m.source == device {
            return Ok(());
        }
        bail!("{TOP_MOUNT} is mounted, but not as the top level of {device}");
    }
    r.mkdir(Path::new(TOP_MOUNT))?;
    r.run("mount", &["-o", "subvolid=5", device, TOP_MOUNT])
}

fn s(p: &Path) -> &str {
    p.to_str().expect("non-UTF-8 path")
}

pub fn adopt(r: &Runner, f: &Facts, reboot: bool) -> Result<()> {
    let orig = at_top(&f.orig_subvol);
    let new_root = at_top(ROOT);

    r.step(1, "label the filesystem and mount its top level");
    r.run("btrfs", &["filesystem", "label", "/", FS_LABEL])?;
    mount_top(r, &f.device)?;

    r.step(2, "create the subvolumes");
    for sv in MOUNTED.iter().map(|s| s.name).chain([SNAPSHOTS]) {
        r.run("btrfs", &["subvolume", "create", s(&at_top(sv))])?;
    }
    for d in SNAP_DIRS {
        r.mkdir(&at_top(SNAPSHOTS).join(d))?;
    }

    // Reflink where possible (instant, shares blocks). Files marked
    // no-copy-on-write, like systemd's journal, can't be reflinked; `auto`
    // copies those normally.
    r.step(3, "copy existing data into them (reflinked where possible)");
    for sv in MOUNTED.iter().filter(|s| s.copy_existing) {
        let src = orig.join(rel(sv.mountpoint));
        if src.is_dir() || r.dry_run {
            let src_dot = format!("{}/.", src.display());
            let dst = format!("{}/", at_top(sv.name).display());
            r.run("cp", &["-a", "--reflink=auto", &src_dot, &dst])?;
        }
    }

    r.step(4, &format!("snapshot {} to @ (the original stays untouched)", f.orig_subvol));
    r.run_ok("systemctl", &["stop", "cron.service", "unattended-upgrades.service"]);
    r.run("btrfs", &["subvolume", "snapshot", s(&orig), s(&new_root)])?;

    r.step(5, "configure the new system in @ only");
    configure_new_root(r, &new_root, f)?;

    r.step(6, "move the bootloader to @grub (agent-owned, never rolled back)");
    install_bootloader(r, f, Some(&f.orig_subvol))?;

    if reboot {
        r.step(7, "reboot into @");
        r.run("systemctl", &["reboot"])?;
    } else {
        r.step(7, "done; reboot to start the adopted system");
    }
    Ok(())
}

fn configure_new_root(r: &Runner, new_root: &Path, f: &Facts) -> Result<()> {
    let fstab_path = new_root.join("etc/fstab");
    let old = if r.dry_run {
        std::fs::read_to_string("/etc/fstab").unwrap_or_default()
    } else {
        std::fs::read_to_string(&fstab_path).context("reading the snapshot's fstab")?
    };
    r.write(&fstab_path, &new_fstab(&old))?;

    install_agent(r, new_root)?;

    // The unit that finishes adoption on first boot (adoption only).
    r.write(
        &new_root.join("etc/systemd/system").join(FINALIZE_UNIT),
        &format!(
            "[Unit]\n\
             Description=BlankOn Labs: finish adopting this machine\n\
             After=local-fs.target\n\
             ConditionPathExists={}/{PENDING_MARKER}\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             ExecStart={} adopt finalize\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            layout::STATE_DIR,
            layout::AGENT_BIN
        ),
    )?;
    let root_arg = format!("--root={}", new_root.display());
    r.run("systemctl", &[&root_arg, "enable", FINALIZE_UNIT])?;

    // State lives on @agent, outside @.
    let state_dir = at_top("@agent");
    let state = State {
        phase: Phase::PendingFinalize,
        original_subvol: f.orig_subvol.clone(),
        firmware: if f.uefi { "uefi" } else { "bios" }.into(),
        boot_disk: f.disk.clone(),
        adopted_at: now(),
    };
    r.write(&state_dir.join("state.json"), &state.to_json()?)?;
    r.write(&state_dir.join(PENDING_MARKER), "")?;
    Ok(())
}

/// Puts the agent machinery into the system tree at `root`: mountpoints for
/// the subvolumes, the running agent binary, labagent.service (enabled), no
/// unattended upgrades, and update-grub diverted. Used by adoption and by every
/// switch to an image, which may come from a machine that was never adopted.
pub fn install_agent(r: &Runner, root: &Path) -> Result<()> {
    for sv in MOUNTED {
        r.mkdir(&root.join(rel(sv.mountpoint)))?;
    }

    let exe = std::env::current_exe().context("finding own executable")?;
    let bin = root.join(rel(layout::AGENT_BIN));
    r.run("install", &["-D", "-m", "0755", s(&exe), s(&bin)])?;
    // The agent proper. It waits until the node is enrolled.
    r.mkdir(&root.join("etc/systemd/system"))?;
    r.write(
        &root.join("etc/systemd/system").join(AGENT_UNIT),
        &format!(
            "[Unit]\n\
             Description=BlankOn Labs agent\n\
             Wants=network-online.target\n\
             After=network-online.target {FINALIZE_UNIT}\n\
             \n\
             [Service]\n\
             ExecStart={} run\n\
             Restart=always\n\
             RestartSec=5\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            layout::AGENT_BIN
        ),
    )?;
    let root_arg = format!("--root={}", root.display());
    r.run("systemctl", &[&root_arg, "enable", AGENT_UNIT])?;

    // The master owns updates; unattended upgrades would race it.
    r.run_ok(
        "systemctl",
        &[&root_arg, "disable", "unattended-upgrades.service", "apt-daily-upgrade.timer"],
    );

    // Debian's grub and kernel packages call update-grub; the config is ours now.
    let diverted = output("dpkg-divert", &[&root_arg, "--list", UPDATE_GRUB])
        .map(|o| !o.trim().is_empty())
        .unwrap_or(false);
    if diverted {
        r.note(&format!("{UPDATE_GRUB} is already diverted"));
    } else {
        r.run(
            "dpkg-divert",
            &[&root_arg, "--local", "--rename", "--divert", "/usr/sbin/update-grub.distrib", "--add", UPDATE_GRUB],
        )?;
    }
    r.run("ln", &["-sf", "/bin/true", s(&root.join(rel(UPDATE_GRUB)))])?;
    Ok(())
}

/// Our mounts first, then every original line except the ones we replace.
fn new_fstab(old: &str) -> String {
    let mut s = String::from("# Managed by labagent: btrfs subvolumes, mounted by label.\n");
    s += &format!("LABEL={FS_LABEL}  /  btrfs  subvol={ROOT},noatime  0  0\n");
    for sv in MOUNTED {
        s += &format!("LABEL={FS_LABEL}  {}  btrfs  subvol={},noatime  0  0\n", sv.mountpoint, sv.name);
    }
    s += "\n# Kept from the original installation:\n";
    let ours: Vec<&str> = std::iter::once("/").chain(MOUNTED.iter().map(|s| s.mountpoint)).collect();
    for line in old.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let mountpoint = t.split_whitespace().nth(1).unwrap_or("");
        if !ours.contains(&mountpoint) {
            s += line;
            s.push('\n');
        }
    }
    s
}

fn install_bootloader(r: &Runner, f: &Facts, fallback: Option<&str>) -> Result<()> {
    if system::mount_at("/boot/grub")?.is_none() {
        r.run("mount", &["-o", "subvol=@grub", &f.device, "/boot/grub"])?;
    }
    write_adopt_grub_cfg(r, fallback)?;
    if f.uefi {
        r.run(
            "grub-install",
            &["--target=x86_64-efi", "--efi-directory=/boot/efi", "--bootloader-id=debian", "--force-extra-removable"],
        )
    } else {
        r.run("grub-install", &["--target=i386-pc", &f.disk])
    }
}

fn write_adopt_grub_cfg(r: &Runner, fallback: Option<&str>) -> Result<()> {
    // Kernel arguments come from the new system; in a dry run it doesn't exist
    // yet, but it is a copy of the running one.
    let new_root = at_top(ROOT);
    let args = if new_root.join("etc/default/grub").exists() {
        cmdline(&new_root)
    } else {
        cmdline(Path::new("/"))
    };
    write_grub_cfg(r, &args, fallback)
}

/// Writes /boot/grub/grub.cfg, with a "Previous system" entry for the last
/// system that ran before the current `@`: the running one if it is parked
/// (a switch happened since this boot), else the newest parked.
pub fn write_grub_cfg(r: &Runner, args: &str, fallback: Option<&str>) -> Result<()> {
    let running = system::root_mount().map(|m| system::subvol_name(&m)).unwrap_or_default();
    let previous = if running != ROOT && layout::is_node_root(&running) {
        Some(running)
    } else {
        crate::reset::list_parked().unwrap_or_default().pop().map(|p| format!("{SNAPSHOTS}/pre-reset/{p}"))
    };
    let cfg = grub::render(&grub::Config {
        cmdline: args,
        fallback_subvol: fallback,
        previous_subvol: previous.as_deref(),
    });
    r.write(Path::new("/boot/grub/grub.cfg"), &cfg)
}

/// Kernel arguments the node boots with now: from the agent's grub.cfg (the
/// bootloader is the node's, whatever image runs), else /etc/default/grub of @.
pub fn current_cmdline() -> String {
    std::fs::read_to_string("/boot/grub/grub.cfg")
        .ok()
        .and_then(|t| cmdline_from_cfg(&t))
        .unwrap_or_else(|| cmdline(&at_top(ROOT)))
}

fn cmdline_from_cfg(cfg: &str) -> Option<String> {
    let want = format!("rootflags=subvol={ROOT}");
    cfg.lines().map(str::trim).filter(|l| l.starts_with("linux ")).find_map(|l| {
        let words: Vec<&str> = l.split_whitespace().collect();
        let i = words.iter().position(|w| *w == want)?;
        (words.get(i + 1) == Some(&"ro")).then(|| words[i + 2..].join(" "))
    })
}

/// Runs on the first boot of `@` (from labagent-adopt-finalize.service).
pub fn finalize(r: &Runner) -> Result<()> {
    let root = system::root_mount()?;
    if system::subvol_name(&root) != ROOT {
        bail!("/ is {}, not @: the system did not boot into the adopted layout", root.root);
    }
    for sv in MOUNTED {
        match system::mount_at(sv.mountpoint)? {
            Some(m) if system::subvol_name(&m) == sv.name => {}
            other => bail!(
                "{} should be subvolume {}, found {:?}",
                sv.mountpoint,
                sv.name,
                other.map(|m| m.root)
            ),
        }
    }
    let mut state = State::load()?;
    r.step(1, "the system booted into @ with every subvolume mounted");
    mount_top(r, &root.source)?;

    r.step(2, "remove the old copies hidden under the new mounts");
    for sv in MOUNTED.iter().filter(|s| s.copy_existing) {
        empty_dir(r, &at_top(ROOT).join(rel(sv.mountpoint)))?;
    }

    r.step(3, "disable this one-time unit");
    r.run("systemctl", &["disable", FINALIZE_UNIT])?;
    let marker = PathBuf::from(layout::STATE_DIR).join(PENDING_MARKER);
    println!("    rm {}", marker.display());
    if !r.dry_run {
        std::fs::remove_file(&marker).ok();
    }

    r.step(4, "take the read-only baseline snapshot");
    let baseline = layout::image_path(layout::BASELINE_IMAGE);
    r.run("btrfs", &["subvolume", "snapshot", "-r", s(&at_top(ROOT)), s(&baseline)])?;

    state.phase = Phase::Adopted;
    r.write(&PathBuf::from(layout::STATE_DIR).join("state.json"), &state.to_json()?)?;
    println!(
        "\nAdopted. The original system is still in {} and bootable from the GRUB menu.\n\
         Run `labagent adopt confirm` once this machine works, to retire it.",
        state.original_subvol
    );
    Ok(())
}

/// Deletes everything inside `dir`, which must be under the top-level mount's `@`.
fn empty_dir(r: &Runner, dir: &Path) -> Result<()> {
    let guard = at_top(ROOT);
    if !dir.starts_with(&guard) || dir == guard {
        bail!("refusing to empty {}: not inside {}", dir.display(), guard.display());
    }
    println!("    empty {}", dir.display());
    if r.dry_run || !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_dir() && !p.is_symlink() {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        }
        .with_context(|| format!("removing {}", p.display()))?;
    }
    Ok(())
}

/// Retires the original system once the admin is happy with the adopted one.
pub fn confirm(r: &Runner) -> Result<()> {
    let mut state = State::load()?;
    if state.phase != Phase::Adopted {
        bail!("adoption is in phase {:?}; finalize must run first", state.phase);
    }
    let root = system::root_mount()?;
    mount_top(r, &root.source)?;

    r.step(1, "drop the fallback entry from the GRUB menu");
    write_grub_cfg(r, &current_cmdline(), None)?;

    r.step(2, &format!("move {} to {SNAPSHOTS}/pre-adopt, read-only", state.original_subvol));
    let dst = at_top(SNAPSHOTS).join("pre-adopt");
    r.run("mv", &[s(&at_top(&state.original_subvol)), s(&dst)])?;
    r.run("btrfs", &["property", "set", "-ts", s(&dst), "ro", "true"])?;

    state.phase = Phase::Confirmed;
    r.write(&PathBuf::from(layout::STATE_DIR).join("state.json"), &state.to_json()?)?;
    println!("\nDone. Delete {} when it is no longer needed.", dst.display());
    Ok(())
}

pub fn now() -> String {
    output("date", &["+%Y-%m-%dT%H:%M:%S%z"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_fstab() {
        let old = "# /etc/fstab\n\
                   UUID=aaa /         btrfs defaults,subvol=@rootfs 0 0\n\
                   UUID=bbb /boot/efi vfat  umask=0077             0 1\n\
                   UUID=ccc none      swap  sw                     0 0\n";
        let new = new_fstab(old);
        assert!(new.contains("LABEL=labroot  /  btrfs  subvol=@,noatime"));
        assert!(new.contains("LABEL=labroot  /home  btrfs  subvol=@home,noatime"));
        assert!(new.contains("LABEL=labroot  /boot/grub  btrfs  subvol=@grub,noatime"));
        assert!(new.contains("UUID=bbb /boot/efi"));
        assert!(new.contains("UUID=ccc none"));
        assert!(!new.contains("subvol=@rootfs"));
    }

    #[test]
    fn reads_cmdline_from_grub_cfg() {
        let cfg = grub::render(&grub::Config {
            cmdline: "console=ttyS0,115200n8 quiet",
            fallback_subvol: Some("@rootfs"),
            previous_subvol: None,
        });
        assert_eq!(cmdline_from_cfg(&cfg).as_deref(), Some("console=ttyS0,115200n8 quiet"));
        let bare = grub::render(&grub::Config { cmdline: "", fallback_subvol: None, previous_subvol: None });
        assert_eq!(cmdline_from_cfg(&bare).as_deref(), Some(""));
        assert_eq!(cmdline_from_cfg("set default=0\n"), None);
    }
}
