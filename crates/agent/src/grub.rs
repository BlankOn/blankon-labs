//! The agent-owned bootloader (docs/design.md §7.3).
//!
//! GRUB's files live on the `@grub` subvolume, which is never rolled back, and
//! its config is static: it boots `/@/vmlinuz`, the symlink Debian keeps to the
//! newest kernel, so it works for whatever system `@` currently holds.

use crate::layout::ROOT;

pub struct Config<'a> {
    /// Kernel arguments besides root= and rootflags=, e.g. "quiet".
    pub cmdline: &'a str,
    /// Subvolume of the pre-adoption system, offered as a fallback entry.
    pub fallback_subvol: Option<&'a str>,
    /// The system replaced by the last switch or reset
    /// (`@snapshots/pre-reset/<stamp>`), offered in case the new one doesn't boot.
    pub previous_subvol: Option<&'a str>,
    /// What `@` and the previous system are, e.g. "image-1 - Added GIMP"
    /// (empty: the computer's own system).
    pub label: &'a str,
    pub previous_label: &'a str,
}

/// "BlankOn Labs - image-1 - Added GIMP", safe inside a GRUB string.
fn title(base: &str, label: &str) -> String {
    let clean: String = label.chars().filter(|c| !matches!(c, '"' | '\\' | '$' | '`') && !c.is_control()).collect();
    if clean.trim().is_empty() {
        base.to_string()
    } else {
        format!("{base} - {}", clean.trim())
    }
}

/// The label of a system from its /etc/blankonlabs-image: "<vm> - <title>",
/// or the image name for versions without a title.
pub fn label_of(image_file: &str) -> String {
    let var = |k| crate::system::shell_var(image_file, k).unwrap_or_default();
    let vm = Some(var("vm_title")).filter(|t| !t.is_empty()).unwrap_or_else(|| var("vm"));
    match (vm, var("title"), var("name")) {
        (vm, t, _) if !vm.is_empty() && !t.is_empty() => format!("{vm} - {t}"),
        (_, _, name) => name,
    }
}

pub fn render(c: &Config) -> String {
    render_for(c, crate::layout::fs_label())
}

/// The boot menu for a filesystem labelled `fs`.
fn render_for(c: &Config, fs: &str) -> String {
    let mut s = format!(
        "# Written by blankonlabs-agent. Do not edit: update-grub is disabled on this node.\n\
         insmod part_gpt\n\
         insmod part_msdos\n\
         insmod btrfs\n\
         search --no-floppy --label {fs} --set=root\n\
         set default=0\n\
         set timeout=3\n\
         \n"
    );
    s += &entry(fs, &title("BlankOn Labs", c.label), ROOT, "vmlinuz", "initrd.img", c.cmdline);
    s += &entry(
            fs,
        &format!("{} (previous kernel)", title("BlankOn Labs", c.label)),
        ROOT,
        "vmlinuz.old",
        "initrd.img.old",
        c.cmdline,
    );
    if let Some(sv) = c.previous_subvol {
        s += &entry(fs, &title("Previous system", c.previous_label), sv, "vmlinuz", "initrd.img", c.cmdline);
    }
    if let Some(sv) = c.fallback_subvol {
        s += &entry(
            fs,
            "Fallback: system before adoption",
            sv,
            "vmlinuz",
            "initrd.img",
            c.cmdline,
        );
    }
    s
}

/// Always on the kernel command line: no multipath. A lab computer has one
/// disk; an image whose system has multipath-tools (openSUSE) would otherwise
/// claim it, its partitions disappear from /dev/disk/by-* and every mount in
/// fstab times out. `multipath=off` stops the udev rule, `rd.multipath=0` the
/// initrd (dracut). Systems without multipath ignore both. Before `rootflags`
/// because what follows `ro` is read back as the computer's own options
/// (`adopt::current_cmdline`).
const FIXED_ARGS: &str = "multipath=off rd.multipath=0";

fn entry(fs: &str, title: &str, subvol: &str, kernel: &str, initrd: &str, cmdline: &str) -> String {
    let args = format!("root=LABEL={fs} {FIXED_ARGS} rootflags=subvol={subvol} ro {cmdline}");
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
        let cfg = render_for(&Config { cmdline: "quiet", fallback_subvol: Some("@rootfs"), previous_subvol: None, label: "", previous_label: "" }, "blankonlabs-root");
        assert!(cfg.contains("search --no-floppy --label blankonlabs-root --set=root"));
        assert!(cfg.contains("linux  /@/vmlinuz root=LABEL=blankonlabs-root multipath=off rd.multipath=0 rootflags=subvol=@ ro quiet"));
        assert!(cfg.contains("initrd /@/initrd.img.old"));
        assert!(cfg.contains("linux  /@rootfs/vmlinuz root=LABEL=blankonlabs-root multipath=off rd.multipath=0 rootflags=subvol=@rootfs ro quiet"));
        assert!(!cfg.contains("Previous system"));
        let no_fallback = render_for(&Config { cmdline: "", fallback_subvol: None, previous_subvol: None, label: "", previous_label: "" }, "blankonlabs-root");
        assert!(!no_fallback.contains("Fallback"));
        assert!(no_fallback.contains("rootflags=subvol=@ ro\n"));
        // Read back, the computer's own options don't pick up the fixed ones.
        assert_eq!(crate::adopt::cmdline_from_cfg(&cfg).as_deref(), Some("quiet"));
    }

    #[test]
    fn renders_previous_system() {
        let p = "@snapshots/pre-reset/2026-12-06T101500";
        let cfg = render_for(&Config { cmdline: "quiet", fallback_subvol: Some("@rootfs"), previous_subvol: Some(p), label: "", previous_label: "" }, "blankonlabs-root");
        assert!(cfg.contains("menuentry \"Previous system\""));
        let named = render_for(&Config {
            cmdline: "quiet",
            fallback_subvol: None,
            previous_subvol: Some(p),
            label: "image-1 - Added GIMP",
            previous_label: "image-1 - Fresh \"install\" $x",
        }, "blankonlabs-root");
        assert!(named.contains("menuentry \"BlankOn Labs - image-1 - Added GIMP\""));
        assert!(named.contains("menuentry \"BlankOn Labs - image-1 - Added GIMP (previous kernel)\""));
        assert!(named.contains("menuentry \"Previous system - image-1 - Fresh install x\""));
        assert_eq!(label_of("name=image-1-v3\nvm=image-1\nversion=3\ntitle=Added GIMP\n"), "image-1 - Added GIMP");
        assert_eq!(label_of("name=image-1-v1\nvm=image-1\nversion=1\n"), "image-1-v1");
        assert_eq!(
            label_of("name=lab-1-v2\nvm=lab-1\nversion=2\nvm_title=Lab Komputer 1\ntitle=Ujian\n"),
            "Lab Komputer 1 - Ujian"
        );
        assert_eq!(label_of(""), "");
        assert!(cfg.contains(&format!("linux  /{p}/vmlinuz root=LABEL=blankonlabs-root multipath=off rd.multipath=0 rootflags=subvol={p} ro quiet")));
        assert!(cfg.contains(&format!("initrd /{p}/initrd.img\n")));
        // The new system stays the default, the pre-adoption fallback stays too.
        assert!(cfg.find("\"BlankOn Labs\"").unwrap() < cfg.find("Previous system").unwrap());
        assert!(cfg.contains("Fallback: system before adoption"));
    }
}
