//! Finding masters on the local network by UDP broadcast
//! (blankonlabs_proto::discovery). Answers are only hints: the PIN or the lab CA
//! decides whether the agent trusts a master.

use blankonlabs_proto::discovery::{Answer, QUESTION};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

/// The discovery port; BLANKONLABS_AGENT_PAIR_PORT overrides it (for tests).
pub fn port() -> u16 {
    std::env::var("BLANKONLABS_AGENT_PAIR_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(blankonlabs_proto::PAIR_PORT)
}

/// Broadcast addresses of this computer's IPv4 interfaces, and the global one.
fn broadcast_addresses() -> Vec<Ipv4Addr> {
    let mut out = vec![Ipv4Addr::BROADCAST];
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a list we walk read-only and free below.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
        return out;
    }
    let mut p = ifap;
    while !p.is_null() {
        let ifa = unsafe { &*p };
        p = ifa.ifa_next;
        let flags = ifa.ifa_flags as i32;
        if flags & libc::IFF_BROADCAST == 0 || flags & libc::IFF_UP == 0 || ifa.ifa_addr.is_null() {
            continue;
        }
        if unsafe { (*ifa.ifa_addr).sa_family } as i32 != libc::AF_INET || ifa.ifa_ifu.is_null() {
            continue;
        }
        let b = unsafe { &*(ifa.ifa_ifu as *const libc::sockaddr_in) };
        let ip = Ipv4Addr::from(u32::from_be(b.sin_addr.s_addr));
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    unsafe { libc::freeifaddrs(ifap) };
    out
}

/// Asks the network for masters for about `wait`; one answer per address.
pub async fn discover(wait: Duration) -> std::io::Result<Vec<(IpAddr, Answer)>> {
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    sock.set_broadcast(true)?;
    let port = port();
    let targets = broadcast_addresses();
    let mut found: HashMap<IpAddr, Answer> = HashMap::new();
    let deadline = tokio::time::Instant::now() + wait;
    let mut resend = tokio::time::interval(wait / 3);
    let mut buf = [0u8; 1024];
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = resend.tick() => {
                for t in &targets {
                    let _ = sock.send_to(QUESTION, SocketAddr::new(IpAddr::V4(*t), port)).await;
                }
            }
            r = sock.recv_from(&mut buf) => {
                if let Ok((n, from)) = r {
                    if let Some(a) = Answer::decode(&buf[..n]) {
                        found.insert(from.ip(), a);
                    }
                }
            }
        }
    }
    let mut v: Vec<_> = found.into_iter().collect();
    v.sort_by_key(|(ip, _)| *ip);
    Ok(v)
}
