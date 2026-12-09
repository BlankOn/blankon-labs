//! Who may use the admin socket, and `blankonlabs-masterd setup`.
//!
//! The socket is open to every local user; each connection is checked here
//! against the group database. Checking at connect time (not through the
//! socket's file group) means a user added to the group can use the master
//! right away, without logging out and in again.

use anyhow::{bail, Context, Result};
use std::ffi::{CStr, CString};
use std::path::Path;
use std::process::Command;

pub const GROUP: &str = "blankonlabs-master";

/// Root, and members of the blankonlabs-master group, may manage the labs.
pub fn allowed(uid: u32) -> bool {
    uid == 0 || user_in_group(uid, GROUP).unwrap_or(false)
}

/// Whether the user `uid` could read `path` themselves: the daemon runs as
/// root, so it must not open files for callers that they can't open.
pub fn readable_by(uid: u32, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if uid == 0 {
        return true;
    }
    let Some(user) = user_by_uid(uid) else { return false };
    let Ok(path) = path.canonicalize() else { return false };
    let may = |meta: &std::fs::Metadata, bit: u32| {
        let mode = meta.mode();
        if meta.uid() == uid {
            mode & (bit << 6) != 0
        } else if in_group(&user, meta.gid()) {
            mode & (bit << 3) != 0
        } else {
            mode & bit != 0
        }
    };
    // Every directory on the way must be searchable, and the file readable.
    for dir in path.ancestors().skip(1) {
        match std::fs::metadata(dir) {
            Ok(m) if may(&m, 0o1) => {}
            _ => return false,
        }
    }
    matches!(std::fs::metadata(&path), Ok(m) if m.is_file() && may(&m, 0o4))
}

struct User {
    name: CString,
    gid: libc::gid_t,
}

fn user_by_uid(uid: u32) -> Option<User> {
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: passwd is plain data; getpwuid_r fills it from buf.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut res) };
    if rc != 0 || res.is_null() {
        return None;
    }
    // SAFETY: pw_name points into buf, which is still alive.
    let name = unsafe { CStr::from_ptr(pw.pw_name) }.to_owned();
    Some(User { name, gid: pw.pw_gid })
}

fn user_by_name(name: &str) -> Option<User> {
    let cname = CString::new(name).ok()?;
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res = std::ptr::null_mut();
    let rc = unsafe { libc::getpwnam_r(cname.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut res) };
    if rc != 0 || res.is_null() {
        return None;
    }
    Some(User { name: cname, gid: pw.pw_gid })
}

/// The uid of a local account.
pub fn uid_of(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: as in user_by_uid.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res = std::ptr::null_mut();
    let rc = unsafe { libc::getpwnam_r(cname.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut res) };
    (rc == 0 && !res.is_null()).then_some(pw.pw_uid)
}

/// The name of a local account.
pub fn name_of(uid: u32) -> Option<String> {
    user_by_uid(uid).map(|u| u.name.to_string_lossy().into_owned())
}

fn group_gid(name: &str) -> Option<libc::gid_t> {
    let cname = CString::new(name).ok()?;
    let mut buf = vec![0 as libc::c_char; 64 * 1024];
    let mut gr: libc::group = unsafe { std::mem::zeroed() };
    let mut res = std::ptr::null_mut();
    let rc = unsafe { libc::getgrnam_r(cname.as_ptr(), &mut gr, buf.as_mut_ptr(), buf.len(), &mut res) };
    if rc != 0 || res.is_null() {
        return None;
    }
    Some(gr.gr_gid)
}

fn in_group(user: &User, gid: libc::gid_t) -> bool {
    if user.gid == gid {
        return true;
    }
    let mut n: libc::c_int = 64;
    loop {
        let mut groups = vec![0 as libc::gid_t; n as usize];
        let want = n;
        // SAFETY: groups holds n entries; getgrouplist updates n.
        let rc = unsafe { libc::getgrouplist(user.name.as_ptr(), user.gid, groups.as_mut_ptr(), &mut n) };
        if rc >= 0 {
            return groups[..n as usize].contains(&gid);
        }
        if n <= want {
            n = want * 2;
        }
    }
}

fn user_in_group(uid: u32, group: &str) -> Option<bool> {
    let user = user_by_uid(uid)?;
    Some(in_group(&user, group_gid(group)?))
}

pub fn hostname() -> String {
    let mut host = [0 as libc::c_char; 256];
    if unsafe { libc::gethostname(host.as_mut_ptr(), host.len()) } != 0 {
        return String::new();
    }
    unsafe { CStr::from_ptr(host.as_ptr()) }.to_string_lossy().into_owned()
}

/// Addresses lab computers can probably reach this PC by: its host name and
/// its IPv4 addresses, leaving out loopback and container/VM bridges.
pub fn detect_names() -> Vec<String> {
    let mut names = vec![blankonlabs_proto::MASTER_TLS_NAME.to_string()];
    let h = hostname();
    if !h.is_empty() && h != "localhost" {
        names.push(format!("{h}.local"));
        names.push(h);
    }
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } == 0 {
        let mut p = ifap;
        while !p.is_null() {
            // SAFETY: p walks the list getifaddrs returned, freed below.
            let ifa = unsafe { &*p };
            p = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || unsafe { (*ifa.ifa_addr).sa_family } as i32 != libc::AF_INET {
                continue;
            }
            let ifname = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
            if ["lo", "docker", "br-", "veth", "virbr", "vnet", "podman", "cni"].iter().any(|x| ifname.starts_with(x)) {
                continue;
            }
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            if !ip.is_loopback() && !ip.is_link_local() && !names.contains(&ip.to_string()) {
                names.push(ip.to_string());
            }
        }
        unsafe { libc::freeifaddrs(ifap) };
    }
    names
}

/// The network interface that has address `ip`, e.g. "enp3s0".
pub fn iface_with_ip(ip: std::net::IpAddr) -> Option<String> {
    let mut found = None;
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
        return None;
    }
    let mut p = ifap;
    while !p.is_null() {
        // SAFETY: p walks the list getifaddrs returned, freed below.
        let ifa = unsafe { &*p };
        p = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || unsafe { (*ifa.ifa_addr).sa_family } as i32 != libc::AF_INET {
            continue;
        }
        let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        let a = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        if std::net::IpAddr::V4(a) == ip {
            found = Some(unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned());
            break;
        }
    }
    unsafe { libc::freeifaddrs(ifap) };
    found
}

fn sh(cmd: &mut Command) -> Result<()> {
    let what = format!("{cmd:?}");
    let st = cmd.status().with_context(|| format!("running {what}"))?;
    if !st.success() {
        bail!("{what} failed ({st})");
    }
    Ok(())
}

/// Everything needed to use the master on this PC, safe to run again:
/// the group, the lab CA, the running service, and access for `user`.
pub fn setup(data_dir: &Path, user: Option<&str>, names: Vec<String>) -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("setup needs root: sudo blankonlabs-masterd setup");
    }
    if group_gid(GROUP).is_none() {
        sh(Command::new("groupadd").args(["--system", GROUP]))?;
        println!("Created the {GROUP} group.");
    }

    if data_dir.join("ca.key").exists() {
        crate::pki::load(data_dir)?;
        println!("The lab CA already exists.");
    } else {
        let names = if names.is_empty() { detect_names() } else { names };
        if names.is_empty() {
            bail!("couldn't find this PC's addresses; pass them with --name");
        }
        crate::pki::init(data_dir, &names)?;
        println!("Created the lab CA.");
    }

    if let Some(name) = user.filter(|u| *u != "root") {
        let u = user_by_name(name).with_context(|| format!("no user named {name}"))?;
        let gid = group_gid(GROUP).context("the blankonlabs-master group is missing")?;
        if in_group(&u, gid) {
            println!("{name} may already manage the labs.");
        } else {
            sh(Command::new("usermod").args(["-aG", GROUP, name]))?;
            println!("{name} may now manage the labs.");
        }
    }

    sh(Command::new("systemctl").args(["enable", "--now", "--quiet", "blankonlabs-masterd.service"]))?;
    println!("The master is running.");
    Ok(())
}
