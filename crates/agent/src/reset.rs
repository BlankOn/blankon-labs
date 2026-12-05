//! `system` reset: put a fresh copy of an image in place of `@` and reboot
//! (docs/design.md §7.2, §7.4).

use crate::layout::{at_top, image_path, ROOT, SNAPSHOTS};
use crate::run::{output, Runner};
use crate::system;
use anyhow::{bail, Result};
use std::path::Path;

pub fn list_images() -> Result<Vec<String>> {
    list_dir(&image_path(""))
}

/// Replaced systems kept by earlier resets, oldest first.
pub fn list_parked() -> Result<Vec<String>> {
    list_dir(&at_top(SNAPSHOTS).join("pre-reset"))
}

fn list_dir(dir: &Path) -> Result<Vec<String>> {
    let mut names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    Ok(names)
}

pub fn reset_system(r: &Runner, image: &str, reboot: bool) -> Result<()> {
    let root = system::root_mount()?;
    if system::subvol_name(&root) != ROOT {
        bail!("/ is {}, not @: this machine is not adopted", root.root);
    }
    crate::adopt::mount_top(r, &root.source)?;

    let src = image_path(image);
    if !r.dry_run && !src.is_dir() {
        bail!(
            "no image {image} in {}; available: {}",
            image_path("").display(),
            list_images()?.join(", ")
        );
    }
    let new = at_top("@new");
    let stamp = output("date", &["+%Y-%m-%dT%H%M%S"])?.trim().to_string();
    let parked = at_top(SNAPSHOTS).join("pre-reset").join(&stamp);

    r.step(1, &format!("make a writable copy of image {image}"));
    if new.exists() {
        r.run("btrfs", &["subvolume", "delete", s(&new)])?;
    }
    r.run("btrfs", &["subvolume", "snapshot", s(&src), s(&new)])?;

    r.step(2, "swap it in for @ (the running system keeps going until reboot)");
    r.run("mv", &[s(&at_top(ROOT)), s(&parked)])?;
    r.run("mv", &[s(&new), s(&at_top(ROOT))])?;
    r.note(&format!("the replaced system is kept at {}", parked.display()));

    if reboot {
        r.step(3, "reboot");
        r.run("systemctl", &["reboot"])?;
    } else {
        r.step(3, "done; reboot to boot the reset system");
    }
    Ok(())
}

fn s(p: &Path) -> &str {
    p.to_str().expect("non-UTF-8 path")
}
