//! Who may talk to the gateway: the peer address, the Host header and the
//! Origin header. Forwarded headers are ignored.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One address of the box's own interfaces, with its prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Iface {
    pub ip: IpAddr,
    pub prefix: u8,
    /// Container, VM and bridge interfaces, never shown in links.
    pub virtual_if: bool,
}

/// Interfaces that containers and virtual machines add.
fn is_virtual(name: &str) -> bool {
    const PREFIXES: [&str; 9] = [
        "docker",
        "br-",
        "veth",
        "virbr",
        "podman",
        "cni",
        "flannel",
        "vmnet",
        "vEthernet",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

/// The box's interface addresses, read again at most every few seconds.
pub struct NetCache {
    cached: Mutex<Option<(Instant, Vec<Iface>)>>,
    fixed: Option<Vec<Iface>>,
}

const REFRESH: Duration = Duration::from_secs(5);

impl NetCache {
    pub fn new() -> Self {
        Self {
            cached: Mutex::new(None),
            fixed: None,
        }
    }

    /// Fixed addresses, for tests.
    #[cfg(test)]
    pub fn fixed(ifaces: Vec<Iface>) -> Self {
        Self {
            cached: Mutex::new(None),
            fixed: Some(ifaces),
        }
    }

    pub fn interfaces(&self) -> Vec<Iface> {
        if let Some(f) = &self.fixed {
            return f.clone();
        }
        let mut c = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, list)) = c.as_ref()
            && at.elapsed() < REFRESH
        {
            return list.clone();
        }
        let list = read_interfaces();
        *c = Some((Instant::now(), list.clone()));
        list
    }
}

impl Default for NetCache {
    fn default() -> Self {
        Self::new()
    }
}

fn read_interfaces() -> Vec<Iface> {
    match if_addrs::get_if_addrs() {
        Ok(list) => list
            .into_iter()
            .map(|i| {
                let virtual_if = is_virtual(&i.name);
                let (ip, prefix) = match i.addr {
                    if_addrs::IfAddr::V4(a) => (IpAddr::V4(a.ip), a.prefixlen),
                    if_addrs::IfAddr::V6(a) => (IpAddr::V6(a.ip), a.prefixlen),
                };
                Iface {
                    ip,
                    prefix,
                    virtual_if,
                }
            })
            .collect(),
        Err(e) => {
            log::warn!("cannot list the network interfaces: {e}");
            Vec::new()
        }
    }
}

/// IPv4-mapped IPv6 addresses are judged as IPv4.
pub fn canonical(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

fn v4_in(ip: Ipv4Addr, net: Ipv4Addr, prefix: u8) -> bool {
    let prefix = u32::from(prefix.min(32));
    if prefix == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - prefix);
    u32::from(ip) & mask == u32::from(net) & mask
}

fn v6_in(ip: Ipv6Addr, net: Ipv6Addr, prefix: u8) -> bool {
    let prefix = u32::from(prefix.min(128));
    if prefix == 0 {
        return true;
    }
    let mask = u128::MAX << (128 - prefix);
    u128::from(ip) & mask == u128::from(net) & mask
}

fn in_subnet(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (canonical(ip), canonical(net)) {
        (IpAddr::V4(a), IpAddr::V4(b)) => v4_in(a, b, prefix),
        (IpAddr::V6(a), IpAddr::V6(b)) => v6_in(a, b, prefix),
        _ => false,
    }
}

/// Loopback, private, shared (CGNAT and Tailscale), link-local and unique
/// local addresses.
pub fn private_range(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(a) => {
            a.is_loopback()
                || v4_in(a, Ipv4Addr::new(10, 0, 0, 0), 8)
                || v4_in(a, Ipv4Addr::new(172, 16, 0, 0), 12)
                || v4_in(a, Ipv4Addr::new(192, 168, 0, 0), 16)
                || v4_in(a, Ipv4Addr::new(100, 64, 0, 0), 10)
                || v4_in(a, Ipv4Addr::new(169, 254, 0, 0), 16)
        }
        IpAddr::V6(a) => {
            a.is_loopback()
                || v6_in(a, Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7)
                || v6_in(a, Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10)
        }
    }
}

/// Check 1: the peer is on a private range or on a subnet of one of the
/// box's own interfaces.
pub fn peer_allowed(peer: IpAddr, ifaces: &[Iface]) -> bool {
    let peer = canonical(peer);
    private_range(peer) || ifaces.iter().any(|i| in_subnet(peer, i.ip, i.prefix))
}

/// The names a browser may use for the box: `localhost`, the host name,
/// `<hostname>.local` and the extra names from the settings.
pub fn host_names(hostname: &str, extra: &[String]) -> Vec<String> {
    let mut names = vec!["localhost".to_string()];
    let h = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    if !h.is_empty() {
        let short = h.split('.').next().unwrap_or(&h).to_string();
        names.push(format!("{short}.local"));
        names.push(short.clone());
        if h != short {
            names.push(h);
        }
    }
    names.extend(extra.iter().cloned());
    names
}

/// Split a Host header into the name (lower case, IPv6 without brackets)
/// and the port. None when it is malformed.
pub fn split_host(host: &str) -> Option<(String, Option<u16>)> {
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    if let Some(rest) = host.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':')?.parse().ok()?),
        };
        addr.parse::<Ipv6Addr>().ok()?;
        return Some((addr.to_ascii_lowercase(), port));
    }
    let (name, port) = match host.rsplit_once(':') {
        Some((n, p)) => (n, Some(p.parse::<u16>().ok()?)),
        None => (host, None),
    };
    if name.is_empty() || name.contains(':') {
        return None;
    }
    let ok = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_');
    ok.then(|| (name.trim_end_matches('.').to_ascii_lowercase(), port))
}

/// Check 2: the Host header names this box, with the gateway's port.
pub fn host_allowed(host: &str, port: u16, names: &[String], ifaces: &[Iface]) -> bool {
    let Some((name, p)) = split_host(host) else {
        return false;
    };
    if p.unwrap_or(80) != port {
        return false;
    }
    if let Ok(ip) = name.parse::<IpAddr>() {
        let ip = canonical(ip);
        return ifaces.iter().any(|i| canonical(i.ip) == ip);
    }
    names.contains(&name)
}

/// Check 3: `Origin` is exactly `http://<Host>`.
pub fn origin_allowed(origin: &str, host: &str) -> bool {
    match origin.strip_prefix("http://") {
        Some(o) => o.eq_ignore_ascii_case(host),
        None => false,
    }
}

/// How likely an IPv4 address is the home network's: 192.168/16, then
/// 10/8, 172.16/12, the shared range (Tailscale) and the rest.
fn rank(a: Ipv4Addr) -> u8 {
    if v4_in(a, Ipv4Addr::new(192, 168, 0, 0), 16) {
        0
    } else if v4_in(a, Ipv4Addr::new(10, 0, 0, 0), 8) {
        1
    } else if v4_in(a, Ipv4Addr::new(172, 16, 0, 0), 12) {
        2
    } else if v4_in(a, Ipv4Addr::new(100, 64, 0, 0), 10) {
        3
    } else {
        4
    }
}

/// IPv4 addresses to show a person, the likely home network first. No
/// loopback, link-local or container and VM interfaces. Empty when the box
/// has no such address.
pub fn display_addresses(ifaces: &[Iface]) -> Vec<String> {
    let mut v4: Vec<(u8, Ipv4Addr)> = ifaces
        .iter()
        .filter(|i| !i.virtual_if)
        .filter_map(|i| match canonical(i.ip) {
            IpAddr::V4(a) if !a.is_loopback() && !a.is_link_local() => Some((rank(a), a)),
            _ => None,
        })
        .collect();
    v4.sort();
    v4.dedup();
    v4.into_iter().map(|(_, a)| a.to_string()).collect()
}

/// `addr:port` for a link, with brackets for IPv6.
pub fn host_port(addr: &str, port: u16) -> String {
    if addr.contains(':') {
        format!("[{addr}]:{port}")
    } else {
        format!("{addr}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(ip: &str, prefix: u8) -> Iface {
        Iface {
            ip: ip.parse().unwrap(),
            prefix,
            virtual_if: false,
        }
    }

    fn lan() -> Vec<Iface> {
        vec![
            iface("127.0.0.1", 8),
            iface("203.0.113.20", 24),
            iface("100.101.1.2", 32),
            Iface {
                virtual_if: true,
                ..iface("172.17.0.1", 16)
            },
            iface("192.168.1.20", 24),
            iface("2001:db8::20", 64),
        ]
    }

    #[test]
    fn peers_on_private_ranges_and_own_subnets_are_let_in() {
        let ifaces = lan();
        for ok in [
            "127.0.0.1",
            "::1",
            "10.1.2.3",
            "172.31.0.1",
            "192.168.50.2",
            "100.100.1.1",
            "169.254.3.3",
            "fd12::1",
            "fe80::1",
            "::ffff:192.168.1.7",
            "203.0.113.99",
            "2001:db8::99",
        ] {
            assert!(peer_allowed(ok.parse().unwrap(), &ifaces), "{ok}");
        }
        for bad in [
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "203.0.114.1",
            "2001:db9::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!peer_allowed(bad.parse().unwrap(), &ifaces), "{bad}");
        }
    }

    #[test]
    fn the_host_must_name_this_box_with_the_port() {
        let ifaces = lan();
        let names = host_names("Mini-PC", &["box.lan".into()]);
        for ok in [
            "192.168.1.20:7380",
            "127.0.0.1:7380",
            "localhost:7380",
            "mini-pc:7380",
            "MINI-PC.local:7380",
            "mini-pc.local.:7380",
            "box.lan:7380",
            "[2001:db8::20]:7380",
        ] {
            assert!(host_allowed(ok, 7380, &names, &ifaces), "{ok}");
        }
        for bad in [
            "",
            "192.168.1.20",
            "192.168.1.20:80",
            "192.168.1.21:7380",
            "evil.example:7380",
            "localhost.evil.example:7380",
            "2001:db8::20:7380",
            "[2001:db8::21]:7380",
            "mini-pc:7380:7380",
            "user@localhost:7380",
        ] {
            assert!(!host_allowed(bad, 7380, &names, &ifaces), "{bad}");
        }
    }

    #[test]
    fn the_origin_must_match_the_host() {
        assert!(origin_allowed(
            "http://192.168.1.20:7380",
            "192.168.1.20:7380"
        ));
        assert!(origin_allowed(
            "http://mini-pc.local:7380",
            "Mini-PC.local:7380"
        ));
        assert!(!origin_allowed(
            "https://192.168.1.20:7380",
            "192.168.1.20:7380"
        ));
        assert!(!origin_allowed("http://evil.example", "192.168.1.20:7380"));
        assert!(!origin_allowed("null", "192.168.1.20:7380"));
        assert!(!origin_allowed(
            "http://192.168.1.20:7380/",
            "192.168.1.20:7380"
        ));
    }

    #[test]
    fn display_addresses_put_private_ipv4_first() {
        assert_eq!(
            display_addresses(&lan()),
            vec!["192.168.1.20", "100.101.1.2", "203.0.113.20"]
        );
        assert_eq!(host_port("fe80::1", 7380), "[fe80::1]:7380");
    }
}
