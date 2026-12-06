//! The agent-owned bootloader (docs/design.md §7.3).
//!
//! GRUB's files live on the `@grub` subvolume, which is never rolled back, and
//! its config is static: it boots `/@/vmlinuz`, the symlink Debian keeps to the
//! newest kernel, so it works for whatever system `@` currently holds.

use crate::layout::{FS_LABEL, ROOT};

pub struct Config<'a> {
    /// Kernel arguments besides root= and rootflags=, e.g. "quiet".
    pub cmdline: &'a str,
    /// Subvolume of the pre-adoption system, offered as a fallback entry.
    pub fallback_subvol: Option<&'a str>,
    /// The system replaced by the last switch or reset
    /// (`@snapshots/pre-reset/<stamp>`), offered in case the new one doesn't boot.
    pub previous_subvol: Option<&'a str>,
}

pub fn render(c: &Config) -> String {
    let mut s = format!(
        "# Written by labagent. Do not edit: update-grub is disabled on this node.\n\
         insmod part_gpt\n\
         insmod part_msdos\n\
         insmod btrfs\n\
         search --no-floppy --label {FS_LABEL} --set=root\n\
         set default=0\n\
         set timeout=3\n\
         \n"
    );
    s += &entry("BlankOn Labs", ROOT, "vmlinuz", "initrd.img", c.cmdline);
    s += &entry(
        "BlankOn Labs (previous kernel)",
        ROOT,
        "vmlinuz.old",
        "initrd.img.old",
        c.cmdline,
    );
    if let Some(sv) = c.previous_subvol {
        s += &entry("Previous system", sv, "vmlinuz", "initrd.img", c.cmdline);
    }
    if let Some(sv) = c.fallback_subvol {
        s += &entry(
            "Fallback: system before adoption",
            sv,
            "vmlinuz",
            "initrd.img",
            c.cmdline,
        );
    }
    s
}

fn entry(title: &str, subvol: &str, kernel: &str, initrd: &str, cmdline: &str) -> String {
    let args = format!("root=LABEL={FS_LABEL} rootflags=subvol={subvol} ro {cmdline}");
    format!(
        "menuentry \"{title}\" {{\n\
         \x20   linux  /{subvol}/{kernel} {}\n\
         \x20   initrd /{subvol}/{initrd}\n\
         }}\n",
        args.trim_end()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_static_config() {
        let cfg = render(&Config { cmdline: "quiet", fallback_subvol: Some("@rootfs"), previous_subvol: None });
        assert!(cfg.contains("search --no-floppy --label labroot --set=root"));
        assert!(cfg.contains("linux  /@/vmlinuz root=LABEL=labroot rootflags=subvol=@ ro quiet"));
        assert!(cfg.contains("initrd /@/initrd.img.old"));
        assert!(cfg.contains("linux  /@rootfs/vmlinuz root=LABEL=labroot rootflags=subvol=@rootfs ro quiet"));
        assert!(!cfg.contains("Previous system"));
        let no_fallback = render(&Config { cmdline: "", fallback_subvol: None, previous_subvol: None });
        assert!(!no_fallback.contains("Fallback"));
        assert!(no_fallback.contains("rootflags=subvol=@ ro\n"));
    }

    #[test]
    fn renders_previous_system() {
        let p = "@snapshots/pre-reset/2026-12-06T101500";
        let cfg = render(&Config { cmdline: "quiet", fallback_subvol: Some("@rootfs"), previous_subvol: Some(p) });
        assert!(cfg.contains("menuentry \"Previous system\""));
        assert!(cfg.contains(&format!("linux  /{p}/vmlinuz root=LABEL=labroot rootflags=subvol={p} ro quiet")));
        assert!(cfg.contains(&format!("initrd /{p}/initrd.img\n")));
        // The new system stays the default, the pre-adoption fallback stays too.
        assert!(cfg.find("\"BlankOn Labs\"").unwrap() < cfg.find("Previous system").unwrap());
        assert!(cfg.contains("Fallback: system before adoption"));
    }
}
