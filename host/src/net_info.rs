//! The addresses this PC can be reached at, for the viewer's address table
//! (v0.5.4).
//!
//! The viewer cannot derive any of this: an IPv4 session carries no IPv6
//! literal, and a literal carries no name. The host is the only party that
//! knows every interface it answers on, so it enumerates them here and hands
//! the list over once per session.

use std::net::{IpAddr, Ipv6Addr};

/// Bridges and host-only adapters that Windows and Linux create for containers
/// and virtual machines. They do have addresses, but nothing on the tablet's
/// network can route to them - offering them only adds dead timeouts to a
/// fallback chain that is measured in seconds.
const VIRTUAL: &[&str] = &[
    "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "tun", "tap", "wg", "vethernet",
];

/// Every address worth trying, IPv4 first (the viewer tries them in that
/// order too), each paired with the family byte used on the wire.
pub fn reachable_addresses() -> Vec<(u8, String)> {
    let mut v4: Vec<std::net::Ipv4Addr> = Vec::new();
    let mut v6: Vec<Ipv6Addr> = Vec::new();
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        if iface.is_loopback() || VIRTUAL.iter().any(|p| iface.name.starts_with(p)) {
            continue;
        }
        match iface.ip() {
            // 169.254.x.x means DHCP failed; nothing answers there.
            IpAddr::V4(a) => {
                if !a.is_link_local() && !a.is_unspecified() {
                    v4.push(a);
                }
            }
            IpAddr::V6(a) => {
                if is_global_v6(&a) {
                    v6.push(a);
                }
            }
        }
    }
    v4.sort();
    v4.dedup();

    // One literal per /64, shortest first (v0.5.4).
    //
    // Windows enables privacy addresses (RFC 4941) by default, so a single
    // NIC advertises three literals that all work but rotate on a schedule.
    // Sending all three turns the viewer's fallback chain into six seconds of
    // timeouts on a network that can't reach any of them - and two of the
    // three are throwaway addresses that will be gone next week.
    //
    // The shortest literal under a prefix is the stable one in practice: a
    // privacy suffix is random and therefore fully spelled out, while the
    // permanent address is the one with the compressed `::` form.
    v6.sort_by_key(|a| a.to_string().len());
    let mut prefixes: Vec<[u16; 4]> = Vec::new();
    let mut kept_v6: Vec<Ipv6Addr> = Vec::new();
    for a in v6 {
        let s = a.segments();
        let prefix = [s[0], s[1], s[2], s[3]];
        if prefixes.contains(&prefix) {
            continue;
        }
        prefixes.push(prefix);
        kept_v6.push(a);
        if kept_v6.len() == 2 {
            break;
        }
    }

    let mut out: Vec<(u8, String)> = Vec::with_capacity(v4.len() + kept_v6.len());
    out.extend(v4.into_iter().map(|a| (crate::protocol::ADDR_V4, a.to_string())));
    out.extend(
        kept_v6
            .into_iter()
            .map(|a| (crate::protocol::ADDR_V6, a.to_string())),
    );
    out
}

/// The name a person recognises this PC by, for the viewer's list (v0.5.4).
///
/// Without it the tablet can only title a row with whatever the user typed -
/// an IP literal, or a domain they may no longer remember - and the rename
/// feature becomes mandatory rather than optional.
pub fn host_name() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim();
            if !v.is_empty() {
                return v.chars().take(60).collect();
            }
        }
    }
    String::new()
}

/// True only for an address a machine elsewhere on the internet could dial.
///
/// IPv6 has no NAT, so a global unicast address *is* the public one - there is
/// nothing to look up. Everything else is noise here: a link-local address is
/// only valid on the wire it arrived on, and a unique-local one is the IPv6
/// equivalent of 192.168.x.x.
fn is_global_v6(a: &Ipv6Addr) -> bool {
    if a.is_loopback() || a.is_unspecified() || a.is_multicast() {
        return false;
    }
    let first = a.segments()[0];
    // fe80::/10 link-local.
    if first & 0xffc0 == 0xfe80 {
        return false;
    }
    // fc00::/7 unique-local.
    if first & 0xfe00 == 0xfc00 {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_v6_is_kept() {
        assert!(is_global_v6(&"240e:3b0:1f00::1".parse().unwrap()));
        assert!(is_global_v6(&"2001:4860:4860::8888".parse().unwrap()));
    }

    #[test]
    fn local_and_special_v6_is_dropped() {
        for a in [
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "::1",
            "::",
            "ff02::1",
        ] {
            assert!(!is_global_v6(&a.parse().unwrap()), "{a} should be dropped");
        }
    }
}
