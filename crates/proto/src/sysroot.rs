//! Looking into a system tree that isn't the running one (a VM's disk on the
//! master, an image on a node): where its kernel is and how its disk is laid
//! out. Distributions differ here; see docs/vm-golden-image.md §10.
//!
//! The tree's content is not trusted: nothing here follows a symlink out of
//! the tree.

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};

/// Resolves `rel` inside `root` as if `root` were `/`: symlinks (absolute
/// ones too) never leave it. Returns the path of the regular file it names.
pub fn resolve_in(root: &Path, rel: &str) -> Option<PathBuf> {
    let p = resolve(root, rel)?;
    std::fs::metadata(&p).ok().filter(|m| m.is_file()).map(|_| p)
}

/// Like `resolve_in`, for a directory.
pub fn resolve_dir_in(root: &Path, rel: &str) -> Option<PathBuf> {
    let p = resolve(root, rel)?;
    std::fs::symlink_metadata(&p).ok().filter(|m| m.is_dir()).map(|_| p)
}

fn resolve(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut todo: Vec<String> = rel.split('/').filter(|c| !c.is_empty()).map(str::to_string).rev().collect();
    let mut cur: Vec<String> = Vec::new();
    let mut hops = 0;
    while let Some(c) = todo.pop() {
        match c.as_str() {
            "." => continue,
            ".." => {
                cur.pop();
                continue;
            }
            _ => {}
        }
        let mut p = root.to_path_buf();
        p.extend(&cur);
        p.push(&c);
        let meta = std::fs::symlink_metadata(&p).ok()?;
        if meta.file_type().is_symlink() {
            hops += 1;
            if hops > 40 {
                return None;
            }
            let target = std::fs::read_link(&p).ok()?;
            if target.is_absolute() {
                cur.clear();
            }
            let parts: Vec<String> = target
                .components()
                .filter_map(|c| match c {
                    Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
                    Component::ParentDir => Some("..".into()),
                    _ => None,
                })
                .collect();
            todo.extend(parts.into_iter().rev());
        } else {
            cur.push(c);
        }
    }
    let mut p = root.to_path_buf();
    p.extend(&cur);
    Some(p)
}

/// `base/rel` when every part of `rel` is a plain name and a real directory
/// (no "..", no symlink), so the result is inside `base`.
pub fn plain_dir(base: &Path, rel: &str) -> Option<PathBuf> {
    let mut p = base.to_path_buf();
    for c in rel.split('/').filter(|c| !c.is_empty()) {
        if c == "." || c == ".." {
            return None;
        }
        p.push(c);
        if !std::fs::symlink_metadata(&p).ok()?.is_dir() {
            return None;
        }
    }
    Some(p)
}

/// How a system gets its kernel and initrd to the boot loader. Nodes boot
/// `/<subvolume>/vmlinuz` and `/<subvolume>/initrd.img`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Boot {
    /// Debian and its family: the system keeps /vmlinuz and /initrd.img
    /// links itself, and its initrd has drivers for any computer.
    Links,
    /// Fedora, openSUSE and others using dracut: no such links, and an
    /// initrd made for the machine it was built on only. Each node makes
    /// an initrd for this kernel and the two links (`blankonlabs-agent`).
    Dracut(Kernel),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kernel {
    /// As in /usr/lib/modules/<version>.
    pub version: String,
    /// The kernel file, relative to the system's root.
    pub path: String,
}

/// How the system in `root` boots, or why it can't be deployed (a message
/// for teachers).
pub fn boot_of(root: &Path) -> Result<Boot, String> {
    if resolve_in(root, "vmlinuz").is_some() && resolve_in(root, "initrd.img").is_some() {
        return Ok(Boot::Links);
    }
    let Some(kernel) = find_kernel(root) else {
        return Err("The VM's kernel isn't inside its system (no /vmlinuz, and no kernel in /usr/lib/modules or \
                    /boot). It probably has a separate /boot partition; reinstall it with /boot on the same btrfs \
                    partition."
            .into());
    };
    if resolve_in(root, "usr/bin/dracut").is_none() {
        return Err("The VM's system has no /vmlinuz and /initrd.img links and no dracut to make a start-up \
                    image (initrd) for the computers. Install dracut in the VM."
            .into());
    }
    Ok(Boot::Dracut(kernel))
}

/// The newest kernel in `root` that has its modules: /usr/lib/modules/<v>/vmlinuz
/// (Fedora, openSUSE Tumbleweed; also when /boot is another partition), or
/// /boot/vmlinuz-<v>.
pub fn find_kernel(root: &Path) -> Option<Kernel> {
    let mut found: Vec<Kernel> = Vec::new();
    let modules = resolve_dir_in(root, "usr/lib/modules").or_else(|| resolve_dir_in(root, "lib/modules"));
    if let Some(dir) = &modules {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let version = e.file_name().to_string_lossy().into_owned();
            let path = format!("usr/lib/modules/{version}/vmlinuz");
            if resolve_in(root, &path).is_some() {
                found.push(Kernel { version, path });
            }
        }
    }
    if let Some(boot) = resolve_dir_in(root, "boot") {
        for e in std::fs::read_dir(boot).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(version) = name.strip_prefix("vmlinuz-") else { continue };
            let has_modules = modules.as_ref().is_some_and(|m| m.join(version).is_dir());
            if has_modules && !found.iter().any(|k| k.version == version) && resolve_in(root, &format!("boot/{name}")).is_some() {
                found.push(Kernel { version: version.to_string(), path: format!("boot/{name}") });
            }
        }
    }
    found.into_iter().filter(|k| !k.version.contains("rescue")).max_by(|a, b| cmp_versions(&a.version, &b.version))
}

/// Orders kernel versions: runs of digits compare as numbers ("6.9" < "6.10").
pub fn cmp_versions(a: &str, b: &str) -> Ordering {
    fn chunks(s: &str) -> Vec<(bool, &str)> {
        let mut out = Vec::new();
        let mut start = 0;
        let bytes = s.as_bytes();
        for i in 1..=bytes.len() {
            if i == bytes.len() || bytes[i].is_ascii_digit() != bytes[start].is_ascii_digit() {
                out.push((bytes[start].is_ascii_digit(), &s[start..i]));
                start = i;
            }
        }
        out
    }
    let (ca, cb) = (chunks(a), chunks(b));
    for (x, y) in ca.iter().zip(&cb) {
        let o = match (x, y) {
            ((true, x), (true, y)) => {
                let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
                x.len().cmp(&y.len()).then_with(|| x.cmp(y))
            }
            ((_, x), (_, y)) => x.cmp(y),
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    ca.len().cmp(&cb.len())
}

/// Parts of the system that the installer put in btrfs subvolumes of their
/// own, from its /etc/fstab: (mount point, subvolume), both without the
/// leading slash, parents before children. An image is one subvolume, so
/// these are copied into it. Left out: what nodes keep per computer or
/// don't need (/home, snapshots, the boot loader's own files, /tmp).
pub fn extra_subvolumes(fstab: &str) -> Vec<(String, String)> {
    let skip = |m: &str| {
        m == "home" || m == ".snapshots" || m == "tmp" || m == "var/tmp" || m == "boot/efi" || m.starts_with("boot/grub")
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for line in fstab.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 || f[0].starts_with('#') || f[2] != "btrfs" {
            continue;
        }
        let mount = f[1].trim_matches('/');
        let Some(subvol) = f[3].split(',').find_map(|o| o.strip_prefix("subvol=")) else { continue };
        let subvol = subvol.trim_matches('/');
        if mount.is_empty() || subvol.is_empty() || skip(mount) || out.iter().any(|(m, _)| m == mount) {
            continue;
        }
        out.push((mount.to_string(), subvol.to_string()));
    }
    out.sort();
    out
}

/// The subvolume fstab mounts at /, if it names one (Fedora: "root").
/// openSUSE names none: it boots the filesystem's default subvolume.
pub fn root_subvolume(fstab: &str) -> Option<String> {
    fstab.lines().find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 || f[0].starts_with('#') || f[1] != "/" || f[2] != "btrfs" {
            return None;
        }
        f[3].split(',').find_map(|o| o.strip_prefix("subvol=")).map(|s| s.trim_matches('/').to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sysroot-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &Path, rel: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "").unwrap();
    }

    #[test]
    fn versions() {
        use Ordering::*;
        assert_eq!(cmp_versions("6.9.1-default", "6.10.0-default"), Less);
        assert_eq!(cmp_versions("6.12.4-200.fc41.x86_64", "6.12.4-100.fc41.x86_64"), Greater);
        assert_eq!(cmp_versions("6.1", "6.1"), Equal);
        assert_eq!(cmp_versions("6.1", "6.1.2"), Less);
    }

    #[test]
    fn fstab() {
        let suse = "UUID=x  /                       btrfs  defaults                      0  0\n\
                    UUID=x  /var                    btrfs  subvol=/@/var                 0  0\n\
                    UUID=x  /usr/local              btrfs  subvol=/@/usr/local           0  0\n\
                    UUID=x  /home                   btrfs  subvol=/@/home                0  0\n\
                    UUID=x  /boot/grub2/x86_64-efi  btrfs  subvol=/@/boot/grub2/x86_64-efi  0  0\n\
                    UUID=x  /.snapshots             btrfs  subvol=/@/.snapshots          0  0\n\
                    UUID=y  /boot/efi               vfat   utf8                          0  2\n\
                    # UUID=x /opt btrfs subvol=/@/opt 0 0\n";
        assert_eq!(
            extra_subvolumes(suse),
            vec![("usr/local".to_string(), "@/usr/local".to_string()), ("var".to_string(), "@/var".to_string())]
        );
        assert_eq!(root_subvolume(suse), None);
        let fedora = "UUID=a / btrfs subvol=root,compress=zstd:1 0 0\nUUID=b /boot ext4 defaults 1 2\n\
                      UUID=a /home btrfs subvol=home,compress=zstd:1 0 0\n";
        assert!(extra_subvolumes(fedora).is_empty());
        assert_eq!(root_subvolume(fedora).as_deref(), Some("root"));
        assert_eq!(root_subvolume("UUID=a / btrfs subvol=@rootfs 0 0\n").as_deref(), Some("@rootfs"));
    }

    #[test]
    fn boot_kinds() {
        // Debian.
        let d = tmp("debian");
        put(&d, "boot/vmlinuz-6.1");
        put(&d, "boot/initrd.img-6.1");
        symlink("boot/vmlinuz-6.1", d.join("vmlinuz")).unwrap();
        symlink("boot/initrd.img-6.1", d.join("initrd.img")).unwrap();
        assert_eq!(boot_of(&d), Ok(Boot::Links));

        // Fedora: /boot is another partition (empty here), usr-merged.
        let f = tmp("fedora");
        std::fs::create_dir_all(f.join("boot")).unwrap();
        put(&f, "usr/lib/modules/6.9.5-200.fc40.x86_64/vmlinuz");
        put(&f, "usr/lib/modules/6.10.3-200.fc40.x86_64/vmlinuz");
        std::fs::create_dir_all(f.join("usr/lib/modules/6.11.0-rc1/kernel")).unwrap();
        symlink("usr/lib", f.join("lib")).unwrap();
        assert!(boot_of(&f).unwrap_err().contains("dracut"));
        put(&f, "usr/bin/dracut");
        assert_eq!(
            boot_of(&f),
            Ok(Boot::Dracut(Kernel {
                version: "6.10.3-200.fc40.x86_64".into(),
                path: "usr/lib/modules/6.10.3-200.fc40.x86_64/vmlinuz".into()
            }))
        );

        // openSUSE Leap: the kernel only in /boot.
        let s = tmp("leap");
        put(&s, "boot/vmlinuz-6.4.0-150600.23-default");
        put(&s, "boot/vmlinuz-9.9.9-nomodules");
        std::fs::create_dir_all(s.join("lib/modules/6.4.0-150600.23-default")).unwrap();
        put(&s, "usr/bin/dracut");
        assert_eq!(
            boot_of(&s),
            Ok(Boot::Dracut(Kernel {
                version: "6.4.0-150600.23-default".into(),
                path: "boot/vmlinuz-6.4.0-150600.23-default".into()
            }))
        );

        let none = tmp("none");
        put(&none, "usr/bin/dracut");
        assert!(boot_of(&none).unwrap_err().contains("separate /boot"));
        for d in [d, f, s, none] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn plain_dirs() {
        let d = tmp("plain");
        std::fs::create_dir_all(d.join("@/var")).unwrap();
        symlink("/etc", d.join("@/link")).unwrap();
        assert_eq!(plain_dir(&d, "@/var"), Some(d.join("@/var")));
        assert_eq!(plain_dir(&d, "@/link"), None);
        assert_eq!(plain_dir(&d, "@/../.."), None);
        assert_eq!(plain_dir(&d, "@/none"), None);
        let _ = std::fs::remove_dir_all(d);
    }
}
