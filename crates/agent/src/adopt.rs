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

const FINALIZE_UNIT: &str = "blankonlabs-agent-adopt-finalize.service";
pub const AGENT_UNIT: &str = "blankonlabs-agent.service";
const PENDING_MARKER: &str = "adopt-pending";
const UPDATE_GRUB: &str = "/usr/sbin/update-grub";
const MIN_FREE_PERCENT: u64 = 30;

/// What the checks learned, needed to adopt.
pub struct Facts {
    /// Block device holding the btrfs filesystem, e.g. /dev/vda2.
    pub device: String,
    /// The installer's root subvolume as it is called once adoption starts:
    /// "@rootfs" (Debian), or "@orig" when the installer called it "@"
    /// (BlankOn's Calamares), the name the node layout needs.
    pub orig_subvol: String,
    /// Subvolumes of the install whose names the node layout needs, and
    /// what they are renamed to first (old, new): "@" → "@orig",
    /// "@home" → "@orig-home", ... The root's rename, if any, comes first.
    pub renames: Vec<(String, String)>,
    /// Mount points the install keeps in subvolumes the node layout doesn't
    /// have (Calamares: /root, /srv, /var/cache, /var/tmp), parents first.
    /// Copied into `@`, so the system is one subvolume like every image.
    pub folds: Vec<String>,
    /// The install's subvolumes besides its root (as named after the
    /// renames), deleted when the original system is retired.
    pub extra: Vec<String>,
    /// Mount points of subvolumes that stay as they are, with their fstab
    /// line: the one holding the swap file (a swap file can't be copied or
    /// be in a subvolume that gets snapshotted).
    pub keeps: Vec<String>,
    /// Subvolumes an earlier attempt at adopting left behind, deepest first:
    /// deleted before starting over.
    pub stale: Vec<String>,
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
        Ok((id, codename, _)) if id == "debian" && codename == "trixie" => {
            r.pass("Debian 13 (trixie)")
        }
        Ok((id, codename, _)) if id == "debian" => {
            r.warn(format!("Debian {codename}: only trixie is tested"))
        }
        // BlankOn, Ubuntu, ...: the same tools and layout; the checks below
        // decide (btrfs, kernel links, grub-install, dpkg-divert).
        Ok((_, _, true)) => r.pass("Debian derivative"),
        Ok((id, _, false)) => r.fail(format!("not Debian or made from it (ID={id})")),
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
    if system::is_adopted() {
        r.fail("this computer is already adopted (/ is a node system and @agent is mounted)");
        return None;
    }
    if orig.is_empty() {
        r.fail("/ is the top level of the btrfs filesystem, not a subvolume");
        return None;
    }
    if orig.contains('/') {
        r.fail(format!("/ is the nested subvolume {orig}; only a subvolume at the top level is supported"));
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

    // An earlier attempt labels the filesystem before anything else.
    let attempted = output("btrfs", &["filesystem", "label", "/"]).is_ok_and(|l| l.trim() == FS_LABEL || layout::OLD_FS_LABELS.contains(&l.trim()));
    // Other subvolumes of this install, mounted in the running system.
    let others: Vec<(String, String)> = system::mounts()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.fstype == "btrfs" && m.source == root.source && m.mountpoint != "/")
        .filter(|m| !m.mountpoint.starts_with("/run/"))
        .map(|m| (m.mountpoint.clone(), system::subvol_name(&m)))
        // Ours, mounted by an earlier attempt that got as far as the boot loader.
        .filter(|(mp, sv)| !(attempted && mp == "/boot/grub" && sv == "@grub"))
        .collect();
    // A swap file in use pins its subvolume.
    let swaps: Vec<String> = std::fs::read_to_string("/proc/swaps")
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect();
    let keeps: Vec<String> = others
        .iter()
        .map(|(m, _)| m.clone())
        .filter(|m| swaps.iter().any(|s| s.starts_with(&format!("{m}/"))))
        .collect();
    let others: Vec<(String, String)> = others.into_iter().filter(|(m, _)| !keeps.contains(m)).collect();
    if !keeps.is_empty() {
        r.pass(format!("kept as it is (swap file): {}", keeps.join(", ")));
    }
    check_same_fs(r, &root);
    let plan = plan_subvols(r, &orig, &others, attempted, &root.source);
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

    let Plan { orig: orig_subvol, renames, folds, extra, stale } = plan?;
    Some(Facts { device: root.source, orig_subvol, renames, folds, extra, keeps, stale, uefi, disk })
}

fn check_same_fs(r: &mut Report, root: &Mount) {
    let mut bad = false;
    let mounts = system::mounts().unwrap_or_default();
    let mut paths: Vec<&str> = vec!["/boot", "/home"];
    paths.extend(MOUNTED.iter().map(|s| s.mountpoint));
    for path in paths {
        if let Some(m) = mounts.iter().rfind(|m| m.mountpoint == path) {
            // A subvolume of the same filesystem is fine: its data is
            // copied into the node's subvolume (reflinked).
            if m.fstype == "btrfs" && m.source == root.source {
                continue;
            }
            bad = true;
            r.fail(format!(
                "{path} is on another filesystem ({} {}); it must be on the same btrfs as /",
                m.fstype, m.source
            ));
        }
    }
    if !bad {
        r.pass("/boot and /home are on the same btrfs as /");
    }
}

/// What to do with the subvolumes that exist already.
#[derive(Debug)]
struct Plan {
    /// The root's name during adoption.
    orig: String,
    renames: Vec<(String, String)>,
    /// Mount points to fold into `@`.
    folds: Vec<String>,
    /// The install's other subvolumes.
    extra: Vec<String>,
    /// Left behind by an earlier attempt, deepest first.
    stale: Vec<String>,
}

/// None if something is in the way.
fn plan_subvols(r: &mut Report, orig: &str, others: &[(String, String)], attempted: bool, device: &str) -> Option<Plan> {
    let Ok(list) = output("btrfs", &["subvolume", "list", "/"]) else {
        r.fail("cannot list btrfs subvolumes");
        return None;
    };
    let existing: Vec<String> =
        list.lines().filter_map(|l| l.rsplit_once(" path ").map(|(_, p)| p.trim().to_string())).collect();
    let plan = plan_from(orig, others, &existing, attempted);
    match &plan {
        Ok(p) => {
            if !p.stale.is_empty() {
                // Only what an attempt left behind and never ran: a system
                // that was started once holds people's files.
                if ran_before(device) {
                    r.fail(
                        "this computer was adopted before and is now running its system from before the adoption: \
                         restart it and choose “BlankOn Labs” in the boot menu",
                    );
                    return None;
                }
                r.pass("an earlier attempt didn't finish: it is cleaned up and started over");
            }
            if p.renames.is_empty() {
                r.pass("no subvolume names in the way");
            } else {
                let list: Vec<String> = p.renames.iter().map(|(a, b)| format!("{a} → {b}")).collect();
                r.pass(format!("this install's subvolumes are renamed first: {}", list.join(", ")));
            }
            if !p.folds.is_empty() {
                r.pass(format!("separate subvolumes become part of the system: {}", p.folds.join(", ")));
            }
        }
        Err(e) => r.fail(e.clone()),
    }
    plan.ok()
}

/// Whether the adopted system of an earlier attempt was ever started (its
/// first start removes the marker next to the state).
fn ran_before(device: &str) -> bool {
    if !system::is_root_user() {
        return false; // reported already; nothing is done without root
    }
    // Mounted quietly: this is only a check.
    let mounted = match system::mount_at(TOP_MOUNT) {
        Ok(Some(m)) => m.root == "/" && m.source == device,
        Ok(None) => {
            std::fs::create_dir_all(TOP_MOUNT).is_ok() && output("mount", &["-o", "subvolid=5", device, TOP_MOUNT]).is_ok()
        }
        Err(_) => false,
    };
    if !mounted {
        return true; // can't tell: don't delete anything
    }
    let agent = at_top("@agent");
    agent.join("state.json").exists() && !agent.join(PENDING_MARKER).exists()
}

/// `orig`: the root subvolume; `others`: (mount point, subvolume) of the
/// install's other mounted subvolumes; `existing`: every subvolume path;
/// `attempted`: an earlier adoption started on this filesystem.
fn plan_from(orig: &str, others: &[(String, String)], existing: &[String], attempted: bool) -> Result<Plan, String> {
    let ours: Vec<&str> =
        std::iter::once(ROOT).chain(MOUNTED.iter().map(|s| s.name)).chain(std::iter::once(SNAPSHOTS)).collect();
    let in_use = |name: &str| name == orig || others.iter().any(|(_, sv)| sv == name);
    let top = |p: &str| p.split('/').next().unwrap_or(p).to_string();
    // Ours by name and not part of the running system. The boot loader's
    // subvolume stays: the computer may be starting from it already.
    let mut stale: Vec<String> = existing
        .iter()
        .filter(|p| {
            let t = top(p);
            ((ours.contains(&t.as_str()) && t != "@grub") || t == "@new") && !in_use(&t)
        })
        .cloned()
        .collect();
    if !stale.is_empty() && !attempted {
        let tops: Vec<&str> = stale.iter().map(String::as_str).filter(|p| !p.contains('/')).collect();
        return Err(format!(
            "subvolumes that aren't in use have names the lab layout needs: {}. Rename or delete them first.",
            tops.join(", ")
        ));
    }
    stale.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()).then(a.cmp(b)));
    let new_name = |name: &str| {
        if name == ROOT {
            "@orig".to_string()
        } else {
            format!("@orig-{}", name.trim_start_matches('@'))
        }
    };
    let rename = |name: &str| if ours.contains(&name) { new_name(name) } else { name.to_string() };
    let mut renames: Vec<(String, String)> = Vec::new();
    if ours.contains(&orig) {
        renames.push((orig.to_string(), new_name(orig)));
    }
    let mut extra: Vec<String> = Vec::new();
    let mut folds: Vec<String> = Vec::new();
    for (mountpoint, sv) in others {
        if ours.contains(&sv.as_str()) && !renames.iter().any(|(old, _)| old == sv) {
            renames.push((sv.clone(), new_name(sv)));
        }
        // Nested subvolumes go with their parent.
        if !sv.contains('/') && !extra.contains(&rename(sv)) {
            extra.push(rename(sv));
        }
        if !MOUNTED.iter().any(|m| m.mountpoint == mountpoint) && !folds.contains(mountpoint) {
            folds.push(mountpoint.clone());
        }
    }
    if let Some((_, taken)) = renames.iter().find(|(_, new)| existing.contains(new)) {
        return Err(format!("the subvolume {taken} exists already: rename or delete it first"));
    }
    folds.sort();
    Ok(Plan { orig: rename(orig), renames, folds, extra, stale })
}

/// In an fstab, points `subvol=` options at renamed subvolumes.
fn rename_in_fstab(fstab: &str, renames: &[(String, String)]) -> String {
    let mut out = String::new();
    for line in fstab.lines() {
        let mut line = line.to_string();
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 4 && !fields[0].starts_with('#') {
            let opts: Vec<String> = fields[3]
                .split(',')
                .map(|o| {
                    let Some(sv) = o.strip_prefix("subvol=") else { return o.to_string() };
                    let slash = if sv.starts_with('/') { "/" } else { "" };
                    match renames.iter().find(|(old, _)| old == sv.trim_start_matches('/')) {
                        Some((_, new)) => format!("subvol={slash}{new}"),
                        None => o.to_string(),
                    }
                })
                .collect();
            let opts = opts.join(",");
            if opts != fields[3] {
                line = line.replacen(fields[3], &opts, 1);
            }
        }
        out += &line;
        out.push('\n');
    }
    out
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
    if !f.stale.is_empty() {
        r.note("remove what an earlier attempt left behind");
        for sv in &f.stale {
            r.run("btrfs", &["subvolume", "delete", s(&at_top(sv))])?;
        }
    }

    // The install's own subvolumes that have names the node layout needs
    // (BlankOn: @, @home, ...) step aside. They stay mounted and in use;
    // the original system's fstab follows, so it still starts as before.
    // The root is renamed last, right before `@` is made again in step 4:
    // the boot loader in place looks for /@ until step 6.
    let (root_rename, other_renames): (Vec<_>, Vec<_>) = f.renames.iter().cloned().partition(|(_, new)| *new == f.orig_subvol);
    if !other_renames.is_empty() {
        r.note("move this install's subvolumes out of the way");
        for (old, new) in &other_renames {
            r.run("mv", &[s(&at_top(old)), s(&at_top(new))])?;
        }
        fix_orig_fstab(r, Path::new("/etc/fstab"), &other_renames)?;
        // So systemd doesn't hold on to the mounts as fstab named them.
        r.run_optional("systemctl", &["daemon-reload"]);
    }

    r.step(2, "create the subvolumes");
    for sv in MOUNTED.iter().map(|s| s.name).chain([SNAPSHOTS]) {
        // The boot loader's may be there from an earlier attempt.
        if r.dry_run || !at_top(sv).exists() {
            r.run("btrfs", &["subvolume", "create", s(&at_top(sv))])?;
        }
    }
    for d in SNAP_DIRS {
        r.mkdir(&at_top(SNAPSHOTS).join(d))?;
    }
    // Joined the lab already (`enroll`): the identity moves to @agent, which
    // takes the place of /var/lib/blankonlabs-agent.
    let identity = Path::new(layout::STATE_DIR).join("identity");
    if identity.is_dir() {
        r.run("cp", &["-a", s(&identity), s(&at_top("@agent"))])?;
    }

    // Reflink where possible (instant, shares blocks). Files marked
    // no-copy-on-write, like systemd's journal, can't be reflinked; `auto`
    // copies those normally.
    r.step(3, "copy existing data into them (reflinked where possible)");
    for sv in MOUNTED.iter().filter(|s| s.copy_existing) {
        // As the running system sees it: the directory in the root
        // subvolume, or the install's own subvolume mounted there.
        let src = Path::new(sv.mountpoint);
        // Ours already, mounted there by an earlier attempt (the boot
        // loader's subvolume at /boot/grub): nothing to copy.
        let same = {
            use std::os::unix::fs::MetadataExt;
            match (std::fs::metadata(src), std::fs::metadata(at_top(sv.name))) {
                (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
                _ => false,
            }
        };
        if same {
            continue;
        }
        if src.is_dir() || r.dry_run {
            let src_dot = format!("{}/.", src.display());
            let dst = format!("{}/", at_top(sv.name).display());
            r.run("cp", &["-a", "--reflink=auto", &src_dot, &dst])?;
        }
    }

    r.step(4, &format!("snapshot {} to @ (the original stays untouched)", f.orig_subvol));
    for unit in ["cron.service", "unattended-upgrades.service"] {
        r.run_optional("systemctl", &["stop", unit]);
    }
    for (old, new) in &root_rename {
        r.run("mv", &[s(&at_top(old)), s(&at_top(new))])?;
    }
    r.run("btrfs", &["subvolume", "snapshot", s(&orig), s(&new_root)])?;
    if !root_rename.is_empty() {
        fix_orig_fstab(r, &orig.join("etc/fstab"), &root_rename)?;
    }
    // A snapshot stops at other subvolumes: what the install kept in
    // them comes into @ as plain directories.
    for mountpoint in &f.folds {
        let dst = new_root.join(rel(mountpoint));
        r.mkdir(&dst)?;
        r.run("cp", &["-a", "--reflink=auto", &format!("{mountpoint}/."), &format!("{}/", dst.display())])?;
    }

    r.step(5, "configure the new system in @ only");
    configure_new_root(r, &new_root, f)?;

    r.step(6, "move the bootloader to @grub (agent-owned, never rolled back)");
    install_bootloader(r, f, Some(&f.orig_subvol))?;

    if reboot {
        r.step(7, "reboot into @");
        // -i: a desktop session that is logged in doesn't hold it up.
        r.run("systemctl", &["reboot", "-i"])?;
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
    r.write(&fstab_path, &new_fstab(&old, &f.keeps))?;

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
        original_extra: f.extra.clone(),
        firmware: if f.uefi { "uefi" } else { "bios" }.into(),
        boot_disk: f.disk.clone(),
        adopted_at: now(),
    };
    r.write(&state_dir.join("state.json"), &state.to_json()?)?;
    r.write(&state_dir.join(PENDING_MARKER), "")?;
    Ok(())
}

/// blankonlabs-agent.service: the agent proper. It waits until the node is enrolled.
pub fn agent_unit() -> String {
    format!(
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
    )
}

/// Puts the agent machinery into the system tree at `root`: mountpoints for
/// the subvolumes, the running agent binary, blankonlabs-agent.service (enabled), no
/// unattended upgrades, and (Debian) update-grub diverted. Used by adoption and by every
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
        &agent_unit(),
    )?;
    let root_arg = format!("--root={}", root.display());
    r.run("systemctl", &[&root_arg, "enable", AGENT_UNIT])?;

    // The master owns updates; unattended upgrades would race it.
    for unit in ["unattended-upgrades.service", "apt-daily-upgrade.timer"] {
        r.run_optional("systemctl", &[&root_arg, "disable", unit]);
    }

    // Debian's grub and kernel packages call update-grub; the config is ours
    // now. Other systems (Fedora, openSUSE) write a grub.cfg of their own in
    // /boot/grub2, which the node's boot loader never reads.
    let probe = if root.is_dir() { root } else { Path::new("/") };
    if blankonlabs_proto::sysroot::resolve_in(probe, "usr/bin/dpkg-divert").is_none() {
        return Ok(());
    }
    // With this system's dpkg-divert when it has one, else the image's own
    // (the running system may be of another kind than the image).
    let divert = |args: &[&str]| -> (String, Vec<String>) {
        if Path::new("/usr/bin/dpkg-divert").exists() {
            ("dpkg-divert".into(), std::iter::once(root_arg.as_str()).chain(args.iter().copied()).map(String::from).collect())
        } else {
            ("chroot".into(), [s(root), "dpkg-divert"].into_iter().chain(args.iter().copied()).map(String::from).collect())
        }
    };
    let (prog, args) = divert(&["--list", UPDATE_GRUB]);
    let diverted = output(&prog, &args.iter().map(String::as_str).collect::<Vec<_>>())
        .map(|o| !o.trim().is_empty())
        .unwrap_or(false);
    if diverted {
        r.note(&format!("{UPDATE_GRUB} is already diverted"));
    } else {
        let (prog, args) = divert(&["--local", "--rename", "--divert", "/usr/sbin/update-grub.distrib", "--add", UPDATE_GRUB]);
        r.run(&prog, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    }
    r.run("ln", &["-sf", "/bin/true", s(&root.join(rel(UPDATE_GRUB)))])?;
    Ok(())
}

/// Our mounts first, then every original line except the ones we replace.
fn new_fstab(old: &str, keeps: &[String]) -> String {
    let mut s = String::from("# Managed by blankonlabs-agent: btrfs subvolumes, mounted by label.\n");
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
        let mut fields = t.split_whitespace();
        let (mountpoint, fstype) = (fields.nth(1).unwrap_or(""), fields.next().unwrap_or(""));
        // Other btrfs subvolumes of the install are part of @ now.
        if !ours.contains(&mountpoint) && (fstype != "btrfs" || keeps.iter().any(|k| k == mountpoint)) {
            s += line;
            s.push('\n');
        }
    }
    s
}

/// Rewrites the original system's fstab for its renamed subvolumes (the
/// file before is kept next to it).
fn fix_orig_fstab(r: &Runner, path: &Path, renames: &[(String, String)]) -> Result<()> {
    let old = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) if r.dry_run => std::fs::read_to_string("/etc/fstab").unwrap_or_default(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let new = rename_in_fstab(&old, renames);
    if new == old {
        return Ok(());
    }
    let backup = path.with_file_name("fstab.before-blankonlabs-agent");
    if !backup.exists() {
        r.write(&backup, &old)?;
    }
    r.write(path, &new)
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
    // What each system is, from its /etc/blankonlabs-image.
    let label = |sv: &str| {
        std::fs::read_to_string(at_top(sv).join("etc/blankonlabs-image")).map(|t| grub::label_of(&t)).unwrap_or_default()
    };
    let (label_now, label_prev) = (label(ROOT), previous.as_deref().map(label).unwrap_or_default());
    let cfg = grub::render(&grub::Config {
        cmdline: args,
        fallback_subvol: fallback,
        previous_subvol: previous.as_deref(),
        label: &label_now,
        previous_label: &label_prev,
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

pub(crate) fn cmdline_from_cfg(cfg: &str) -> Option<String> {
    let want = format!("rootflags=subvol={ROOT}");
    cfg.lines().map(str::trim).filter(|l| l.starts_with("linux ")).find_map(|l| {
        let words: Vec<&str> = l.split_whitespace().collect();
        let i = words.iter().position(|w| *w == want)?;
        (words.get(i + 1) == Some(&"ro")).then(|| words[i + 2..].join(" "))
    })
}

/// Runs on the first boot of `@` (from blankonlabs-agent-adopt-finalize.service).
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
         Run `blankonlabs-agent adopt confirm` once this machine works, to retire it.",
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
    if !state.original_extra.is_empty() {
        r.note("its other subvolumes: their data is in the node's own by now");
        for sv in &state.original_extra {
            r.run_ok("btrfs", &["subvolume", "delete", s(&at_top(sv))]);
        }
    }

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
        let new = new_fstab(old, &[]);
        assert!(new.contains("LABEL=blankonlabs-root  /  btrfs  subvol=@,noatime"));
        assert!(new.contains("LABEL=blankonlabs-root  /home  btrfs  subvol=@home,noatime"));
        assert!(new.contains("LABEL=blankonlabs-root  /boot/grub  btrfs  subvol=@grub,noatime"));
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
            label: "",
            previous_label: "",
        });
        assert_eq!(cmdline_from_cfg(&cfg).as_deref(), Some("console=ttyS0,115200n8 quiet"));
        let bare = grub::render(&grub::Config {
            cmdline: "",
            fallback_subvol: None,
            previous_subvol: None,
            label: "",
            previous_label: "",
        });
        assert_eq!(cmdline_from_cfg(&bare).as_deref(), Some(""));
        assert_eq!(cmdline_from_cfg("set default=0\n"), None);
    }

    /// BlankOn's installer (Calamares) already uses @, @home, @cache, @log.
    #[test]
    fn plans_for_calamares_layout() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let others: Vec<(String, String)> = [
            ("/home", "@home"),
            ("/root", "@root"),
            ("/srv", "@srv"),
            ("/var/cache", "@cache"),
            ("/var/log", "@log"),
            ("/var/tmp", "@tmp"),
        ]
        .iter()
        .map(|(m, s)| (m.to_string(), s.to_string()))
        .collect();
        let existing = v(&["@", "@home", "@root", "@srv", "@cache", "@log", "@tmp"]);
        let Plan { orig, renames, folds, extra, stale } = plan_from("@", &others, &existing, false).unwrap();
        assert!(stale.is_empty());
        assert_eq!(orig, "@orig");
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(renames, vec![pair("@", "@orig"), pair("@home", "@orig-home"), pair("@cache", "@orig-cache"), pair("@log", "@orig-log")]);
        assert_eq!(folds, v(&["/root", "/srv", "/var/cache", "/var/tmp"]));
        assert_eq!(extra, v(&["@orig-home", "@root", "@srv", "@orig-cache", "@orig-log", "@tmp"]));

        // Debian: one subvolume, nothing to rename.
        let p = plan_from("@rootfs", &[], &v(&["@rootfs"]), false).unwrap();
        assert_eq!((p.orig.as_str(), p.renames.len(), p.folds.len(), p.extra.len()), ("@rootfs", 0, 0, 0));

        // Unused subvolumes with our names, and no attempt before: not ours to delete.
        assert!(plan_from("@rootfs", &[], &v(&["@rootfs", "@", "@home"]), false).unwrap_err().contains("@, @home"));
        // Leftovers of an earlier attempt go, deepest first; the boot loader's stays.
        let p = plan_from("@rootfs", &[], &v(&["@rootfs", "@", "@home", "@grub", "@snapshots", "@snapshots/images/x"]), true).unwrap();
        assert_eq!(p.stale, v(&["@snapshots/images/x", "@", "@home", "@snapshots"]));
        // Started over on an install that was renamed by the first attempt.
        let others2: Vec<(String, String)> = vec![("/home".into(), "@orig-home".into()), ("/root".into(), "@root".into())];
        let p = plan_from("@orig", &others2, &v(&["@orig", "@orig-home", "@root", "@", "@home", "@agent", "@grub"]), true).unwrap();
        assert_eq!((p.orig.as_str(), p.renames.len()), ("@orig", 0));
        assert_eq!(p.stale, v(&["@", "@agent", "@home"]));
        assert_eq!(p.extra, v(&["@orig-home", "@root"]));
        // A rename target that is taken.
        assert!(plan_from("@", &[], &v(&["@", "@orig"]), false).is_err());

        let fstab = "UUID=x /          btrfs subvol=/@,defaults,noatime 0 0\n\
                     UUID=x /home      btrfs subvol=/@home,defaults 0 0\n\
                     UUID=x /root      btrfs subvol=/@root,defaults 0 0\n\
                     # UUID=x /old     btrfs subvol=/@home 0 0\n\
                     UUID=y /boot/efi  vfat  umask=0077 0 2\n";
        let fixed = rename_in_fstab(fstab, &renames);
        assert!(fixed.contains("/          btrfs subvol=/@orig,defaults,noatime"), "{fixed}");
        assert!(fixed.contains("/home      btrfs subvol=/@orig-home,defaults"));
        assert!(fixed.contains("/root      btrfs subvol=/@root,defaults"));
        assert!(fixed.contains("# UUID=x /old     btrfs subvol=/@home 0 0"));
        // The node's fstab: ours, plus what isn't btrfs.
        let node = new_fstab(&fixed, &[]);
        assert!(node.contains("subvol=@,noatime") && node.contains("/boot/efi") && !node.contains("@orig") && !node.contains("@root"));
        // The swap file's subvolume keeps its line.
        let with_swap = format!("{fixed}UUID=x /swap btrfs subvol=/@swap 0 0\n/swap/swapfile none swap sw 0 0\n");
        let node = new_fstab(&with_swap, &["/swap".to_string()]);
        assert!(node.contains("/swap btrfs subvol=/@swap") && node.contains("/swap/swapfile none swap"));
        assert!(!new_fstab(&with_swap, &[]).contains("@swap"));
    }
}
