//! Making an image's kernel startable on this computer.
//!
//! The node's boot menu (grub.rs) starts `/<subvolume>/vmlinuz` with
//! `/<subvolume>/initrd.img`. Debian keeps those two links itself, and its
//! initrd has drivers for any computer. Fedora and openSUSE have neither:
//! their kernel is in /usr/lib/modules/<version>/ (or /boot), and dracut
//! builds an initrd holding only the drivers of the machine it ran on — the
//! teacher's VM — which can't find the disk of a real computer. So for those
//! systems the node builds a general initrd here and adds the two links
//! (docs/vm-golden-image.md §10).

use crate::run::Runner;
use anyhow::{anyhow, bail, Result};
use blankonlabs_proto::sysroot::{self, plain_dir, resolve_in, Boot};
use std::path::Path;

/// The initrd built here, in the system's /boot.
const INITRD: &str = "boot/initrd-blankonlabs.img";

/// Prepares the system tree at `root` (a writable copy of an image, not yet
/// running). `image` is what it was copied from: looked at in a dry run,
/// when `root` doesn't exist.
pub fn prepare(r: &Runner, root: &Path, image: &Path) -> Result<()> {
    let probe = if root.is_dir() { root } else { image };
    let kernel = match sysroot::boot_of(probe).map_err(|e| anyhow!(e.replace("The VM's", "The image's")))? {
        Boot::Links => return Ok(()),
        Boot::Dracut(k) => k,
    };
    r.note(&format!("kernel {}: building a start-up image (initrd) with drivers for any computer", kernel.version));
    if !r.dry_run && plain_dir(root, "boot").is_none() {
        bail!("the image has no /boot directory");
    }
    {
        // dracut runs inside the image (its own tools and kernel modules).
        let _binds = Binds::mount(r, root)?;
        r.run(
            "chroot",
            &[
                s(root),
                "/usr/bin/env",
                "PATH=/usr/sbin:/usr/bin:/sbin:/bin",
                "dracut",
                "--force",
                "--no-hostonly",
                "--no-hostonly-cmdline",
                &format!("/{INITRD}"),
                &kernel.version,
            ],
        )?;
    }
    // Relative, so the boot loader finds them inside the subvolume.
    r.run("ln", &["-sfn", &kernel.path, s(&root.join("vmlinuz"))])?;
    r.run("ln", &["-sfn", INITRD, s(&root.join("initrd.img"))])?;

    // SELinux (Fedora): files written from outside the system (by the
    // master when sealing, by this agent) carry no label. Have the system
    // label everything on its first start; it restarts once by itself.
    let selinux = resolve_in(probe, "etc/selinux/config").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let mode = crate::system::shell_var(&selinux, "SELINUX").unwrap_or_default();
    if mode == "enforcing" || mode == "permissive" {
        r.note("SELinux: files are labelled on the first start (takes a few minutes, restarts once)");
        r.write(&root.join(".autorelabel"), "")?;
    }
    Ok(())
}

/// /dev, /proc and /sys inside `root` while dracut runs; unmounted on drop.
struct Binds<'a> {
    r: &'a Runner,
    mounted: Vec<String>,
}

impl<'a> Binds<'a> {
    fn mount(r: &'a Runner, root: &Path) -> Result<Binds<'a>> {
        let mut b = Binds { r, mounted: Vec::new() };
        for (dir, args) in [("dev", &["--bind", "/dev"][..]), ("proc", &["-t", "proc", "proc"]), ("sys", &["-t", "sysfs", "sys"])] {
            let at = match plain_dir(root, dir) {
                Some(p) => s(&p).to_string(),
                None if r.dry_run => s(&root.join(dir)).to_string(),
                None => bail!("the image has no /{dir} directory"),
            };
            let mut a: Vec<&str> = args.to_vec();
            a.push(&at);
            r.run("mount", &a)?;
            b.mounted.push(at);
        }
        Ok(b)
    }
}

impl Drop for Binds<'_> {
    fn drop(&mut self) {
        for at in self.mounted.iter().rev() {
            if self.r.run("umount", &[at]).is_err() {
                self.r.run_ok("umount", &["-l", at]);
            }
        }
    }
}

fn s(p: &Path) -> &str {
    p.to_str().expect("non-UTF-8 path")
}
