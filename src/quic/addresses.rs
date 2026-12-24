//! The addresses a viewer's page may try for the QUIC connection. The page only knows the
//! name it was loaded from, which may be a reverse proxy that carries no UDP, so the host
//! tells it where else this machine can be reached: its private LAN and VPN addresses.
//! Public addresses are never named, nor those of container and VM bridges, which lead
//! nowhere from another machine.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The most addresses offered: the page tries them all at once.
pub const MAX: usize = 6;

/// One address of a network interface that is up and isn't a loopback.
struct Found {
    /// The interface's names: the system's, and on Windows the adapter's description too.
    names: Vec<String>,
    ip: IpAddr,
    /// A bridge between containers or VMs only, as far as the system can tell.
    internal: bool,
}

/// This machine's addresses worth trying when the UDP socket is bound to `bind` (from the
/// listener's `local_addr()`, so that a host name in `--addr` is resolved), likeliest first.
/// Reads the interfaces each time, since networks come and go: call it for each offer.
pub fn candidates(bind: IpAddr) -> Vec<IpAddr> {
    let found = if bind.to_canonical().is_unspecified() {
        interfaces()
    } else {
        Vec::new()
    };
    choose(bind, found)
}

fn choose(bind: IpAddr, found: Vec<Found>) -> Vec<IpAddr> {
    let bind = bind.to_canonical();
    if !bind.is_unspecified() {
        // Bound to one address: that one or nothing, whatever its interface is called.
        let usable = bind.is_loopback() || rank(bind).is_some();
        return if usable { vec![bind] } else { Vec::new() };
    }
    // A socket on 0.0.0.0 gets no IPv6. One on [::] also gets IPv4, except on Windows.
    let (v4, v6) = match bind {
        IpAddr::V4(_) => (true, false),
        IpAddr::V6(_) => (!cfg!(windows), true),
    };
    let mut ranked: Vec<(u8, IpAddr)> = found
        .into_iter()
        .filter(|f| !f.internal && !f.names.iter().any(|n| bridge_name(n)))
        .map(|f| f.ip.to_canonical())
        .filter(|ip| if ip.is_ipv4() { v4 } else { v6 })
        .filter_map(|ip| Some((rank(ip)?, ip)))
        .collect();
    // Stable, so the system's own order stays within a rank.
    ranked.sort_by_key(|(rank, _)| *rank);
    let mut out = Vec::new();
    for (_, ip) in ranked {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out.truncate(MAX);
    out
}

/// How early an address is tried, or `None` for one that is never offered: public,
/// loopback, link-local, multicast.
fn rank(ip: IpAddr) -> Option<u8> {
    match ip {
        IpAddr::V4(ip) if ip.is_private() => Some(0),
        // 100.64.0.0/10: Tailscale and other VPNs.
        IpAddr::V4(ip) if ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64 => Some(1),
        // fc00::/7, unique local addresses.
        IpAddr::V6(ip) if ip.segments()[0] & 0xfe00 == 0xfc00 => Some(2),
        _ => None,
    }
}

/// Whether an interface is known by its name to join containers or VMs. A name alone can't
/// tell for Linux's `br-…`, macOS's `bridge0` or a Hyper-V switch on a real card.
fn bridge_name(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "docker",
        "virbr",
        "vnet",
        "cni",
        "flannel",
        "cali",
        "podman",
        "nerdctl",
        "lxcbr",
        "lxdbr",
        "incusbr",
        "waydroid",
        "kube-",
        "vmnet",
        "vboxnet",
        "vmenet",
        "vethernet (wsl",
        "vethernet (default switch",
        "vethernet (nat",
        "vethernet (docker",
        "vmware",
        "virtualbox",
    ];
    let name = name.to_ascii_lowercase();
    if PREFIXES.iter().any(|p| name.starts_with(p)) {
        return true;
    }
    // Linux's veth pairs, not the vEthernet of Hyper-V.
    if name.starts_with("veth") && !name.starts_with("vethernet") {
        return true;
    }
    // Docker's own networks: "br-" and 12 hex digits.
    if let Some(id) = name.strip_prefix("br-") {
        return id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit());
    }
    // macOS numbers the bridges of VMs and Internet Sharing from 100; bridge0 is Thunderbolt.
    name.strip_prefix("bridge")
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| n >= 100)
}

#[cfg(unix)]
fn interfaces() -> Vec<Found> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills in `list` when it returns 0; it's freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        log::debug!(
            "can't list network interfaces: {}",
            std::io::Error::last_os_error()
        );
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut next = list;
    // SAFETY: each entry is valid until freeifaddrs, and the list ends with null.
    while let Some(entry) = unsafe { next.as_ref() } {
        next = entry.ifa_next;
        let flags = entry.ifa_flags as libc::c_int;
        let up = libc::IFF_UP | libc::IFF_RUNNING;
        if flags & up != up || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        // SAFETY: ifa_addr is null or points to an address of its family's size.
        let Some(ip) = (unsafe { sockaddr_ip(entry.ifa_addr) }) else {
            continue;
        };
        // SAFETY: ifa_name is a C string owned by the list.
        let name = unsafe { std::ffi::CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .into_owned();
        out.push(Found {
            internal: internal_bridge(&name),
            names: vec![name],
            ip,
        });
    }
    // SAFETY: from getifaddrs above, freed once, and nothing refers to it any more.
    unsafe { libc::freeifaddrs(list) };
    out
}

/// # Safety
/// `sa` is null or points to a socket address as large as its family says.
#[cfg(unix)]
unsafe fn sockaddr_ip(sa: *const libc::sockaddr) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    // SAFETY: as promised by the caller; read unaligned because only sockaddr's own
    // alignment is certain.
    unsafe {
        match (*sa).sa_family as libc::c_int {
            libc::AF_INET => {
                let a = sa.cast::<libc::sockaddr_in>().read_unaligned();
                Some(Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)).into())
            }
            libc::AF_INET6 => {
                let a = sa.cast::<libc::sockaddr_in6>().read_unaligned();
                Some(Ipv6Addr::from(a.sin6_addr.s6_addr).into())
            }
            _ => None,
        }
    }
}

/// Whether `name` is a bridge without a real network card in it. A bridge with one (the
/// usual `br0` of a VM host) carries the machine's LAN address.
#[cfg(target_os = "linux")]
fn internal_bridge(name: &str) -> bool {
    internal_bridge_in(std::path::Path::new("/sys/class/net"), name)
}

#[cfg(target_os = "linux")]
fn internal_bridge_in(net: &std::path::Path, name: &str) -> bool {
    let entries = |dir: std::path::PathBuf| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name())
    };
    if !net.join(name).join("bridge").is_dir() {
        return false;
    }
    // A card has a device; a bond or a VLAN stands on another interface.
    !entries(net.join(name).join("brif")).any(|member| {
        let member = net.join(member);
        member.join("device").exists()
            || entries(member).any(|e| e.to_string_lossy().starts_with("lower_"))
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn internal_bridge(_name: &str) -> bool {
    false
}

#[cfg(windows)]
fn interfaces() -> Vec<Found> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        IpDadStatePreferred, AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
    };

    // The size Microsoft recommends to start with; the list can grow between two calls.
    let mut size = 16 * 1024u32;
    let mut buffer: Vec<u64> = Vec::new();
    let mut result = ERROR_BUFFER_OVERFLOW.0;
    for _ in 0..4 {
        // u64s, for the alignment the structures need.
        buffer = vec![0; (size as usize).div_ceil(8)];
        // SAFETY: the buffer is `size` bytes or more, and `size` is updated when too small.
        result = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                None,
                Some(buffer.as_mut_ptr().cast()),
                &mut size,
            )
        };
        if result != ERROR_BUFFER_OVERFLOW.0 {
            break;
        }
    }
    if result != ERROR_SUCCESS.0 {
        // ERROR_NO_DATA (no adapters) ends here too.
        log::debug!("can't list network interfaces: error {result}");
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the lists lie in `buffer`, end with null, and their strings and addresses
    // are valid as long as it is.
    while let Some(adapter) = unsafe { next.as_ref() } {
        next = adapter.Next;
        if adapter.OperStatus != IfOperStatusUp || adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
            continue;
        }
        let names: Vec<String> = [adapter.FriendlyName, adapter.Description]
            .into_iter()
            .filter(|n| !n.is_null())
            .map(|n| String::from_utf16_lossy(unsafe { n.as_wide() }))
            .collect();
        let mut unicast = adapter.FirstUnicastAddress.cast_const();
        while let Some(address) = unsafe { unicast.as_ref() } {
            unicast = address.Next;
            let sa = address.Address.lpSockaddr;
            // Not an address that is still being checked or is on its way out.
            if sa.is_null() || address.DadState != IpDadStatePreferred {
                continue;
            }
            let ip: IpAddr = unsafe {
                match (*sa).sa_family {
                    AF_INET => {
                        let a = sa.cast::<SOCKADDR_IN>().read_unaligned();
                        Ipv4Addr::from(u32::from_be(a.sin_addr.S_un.S_addr)).into()
                    }
                    AF_INET6 => {
                        let a = sa.cast::<SOCKADDR_IN6>().read_unaligned();
                        Ipv6Addr::from(a.sin6_addr.u.Byte).into()
                    }
                    _ => continue,
                }
            };
            out.push(Found {
                names: names.clone(),
                ip,
                internal: false,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn found(list: &[(&str, &str)]) -> Vec<Found> {
        list.iter()
            .map(|(name, addr)| Found {
                names: vec![name.to_string()],
                ip: ip(addr),
                internal: false,
            })
            .collect()
    }

    fn chosen(bind: &str, list: &[(&str, &str)]) -> Vec<String> {
        choose(ip(bind), found(list))
            .iter()
            .map(|ip| ip.to_string())
            .collect()
    }

    #[test]
    fn only_private_addresses_are_offered() {
        for yes in [
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.5",
            "100.64.0.1",
            "100.127.255.254",
            "fc00::1",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(rank(ip(yes)).is_some(), "{yes}");
        }
        for no in [
            "8.8.8.8",
            "172.15.0.1",
            "172.32.0.1",
            "192.169.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "169.254.1.1",
            "127.0.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "2001:4860::1",
            "fe80::1",
            "::1",
            "::",
            "ff02::1",
        ] {
            assert!(rank(ip(no)).is_none(), "{no}");
        }
    }

    #[test]
    fn lan_comes_first_then_vpn_then_ipv6() {
        let list = [
            ("eth0", "fd00::5"),
            ("tailscale0", "100.100.1.2"),
            ("eth0", "203.0.113.9"),
            ("eth0", "192.168.1.5"),
            ("eth0", "fe80::5"),
            ("wlan0", "192.168.1.6"),
            ("wlan0", "192.168.1.5"),
        ];
        assert_eq!(
            chosen("0.0.0.0", &list),
            ["192.168.1.5", "192.168.1.6", "100.100.1.2"]
        );
        let v6: &[&str] = if cfg!(windows) {
            &["fd00::5"]
        } else {
            &["192.168.1.5", "192.168.1.6", "100.100.1.2", "fd00::5"]
        };
        assert_eq!(chosen("::", &list), v6);
        // IPv4's "any" written as IPv6.
        assert_eq!(chosen("::ffff:0.0.0.0", &list).len(), 3);
    }

    #[test]
    fn at_most_six() {
        let many: Vec<(String, String)> = (0..20)
            .map(|i| (format!("eth{i}"), format!("10.0.{i}.1")))
            .collect();
        let many: Vec<(&str, &str)> = many.iter().map(|(a, b)| (&a[..], &b[..])).collect();
        let got = chosen("0.0.0.0", &many);
        assert_eq!(got.len(), MAX);
        assert_eq!(got[0], "10.0.0.1");
    }

    #[test]
    fn a_bound_address_is_the_only_one() {
        let list = [("eth0", "192.168.1.5"), ("wg0", "10.8.0.2")];
        assert_eq!(chosen("127.0.0.1", &list), ["127.0.0.1"]);
        assert_eq!(chosen("::1", &list), ["::1"]);
        assert_eq!(chosen("10.8.0.2", &list), ["10.8.0.2"]);
        assert_eq!(chosen("::ffff:10.8.0.2", &list), ["10.8.0.2"]);
        assert!(chosen("203.0.113.9", &list).is_empty());
        assert!(chosen("fe80::1", &list).is_empty());
        // The whole way, without the interfaces being read.
        assert_eq!(candidates(ip("127.0.0.1")), [ip("127.0.0.1")]);
    }

    #[test]
    fn container_and_vm_bridges_are_left_out() {
        for no in [
            "docker0",
            "br-0a1b2c3d4e5f",
            "vethab12",
            "virbr0",
            "vmnet8",
            "vboxnet0",
            "bridge100",
            "podman0",
            "vEthernet (WSL (Hyper-V firewall))",
            "vEthernet (Default Switch)",
            "VirtualBox Host-Only Ethernet Adapter",
            "VMware Virtual Ethernet Adapter for VMnet8",
        ] {
            assert!(bridge_name(no), "{no}");
            assert!(chosen("0.0.0.0", &[(no, "172.17.0.1")]).is_empty(), "{no}");
        }
        for yes in [
            "eth0",
            "enp5s0",
            "br0",
            "br-lan",
            "bridge0",
            "en0",
            "utun4",
            "wg0",
            "tailscale0",
            "Ethernet",
            "vEthernet (External)",
        ] {
            assert!(!bridge_name(yes), "{yes}");
        }
        // Known by the system, not by its name.
        let mut list = found(&[("work", "10.1.0.1"), ("eth0", "10.0.0.2")]);
        list[0].internal = true;
        assert_eq!(choose(ip("0.0.0.0"), list), [ip("10.0.0.2")]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_bridge_with_a_real_card_is_no_container_bridge() {
        let net = std::env::temp_dir().join(format!("voxl-net-{}", std::process::id()));
        for dir in [
            "eth0/device",
            "veth1/statistics",
            "bond0/lower_eth0",
            "br0/bridge",
            "br0/brif/eth0",
            "br0/brif/veth1",
            "br1/bridge",
            "br1/brif/bond0",
            "work/bridge",
            "work/brif/veth1",
            "empty/bridge",
        ] {
            std::fs::create_dir_all(net.join(dir)).unwrap();
        }
        let internal: Vec<&str> = ["eth0", "br0", "br1", "work", "empty", "missing"]
            .into_iter()
            .filter(|n| internal_bridge_in(&net, n))
            .collect();
        let _ = std::fs::remove_dir_all(&net);
        assert_eq!(internal, ["work", "empty"]);
    }

    /// Whatever this machine has, only what the rules allow comes out.
    #[test]
    fn this_machines_addresses_obey_the_rules() {
        for bind in ["0.0.0.0", "::"] {
            let got = candidates(ip(bind));
            assert!(got.len() <= MAX);
            assert!(got.iter().all(|ip| rank(*ip).is_some()));
            for a in &got {
                // Really this machine's: a socket can be bound to it.
                std::net::UdpSocket::bind((*a, 0)).unwrap();
            }
        }
    }
}
