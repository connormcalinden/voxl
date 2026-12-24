//! This machine's network cards that reach a local network. Loopback, VPNs, and the
//! private networks of containers and virtual machines are left out: no sleeping machine
//! is there, and their addresses would only confuse a list of what to wake this one by.

use super::{Interface, Mac};
use std::net::Ipv4Addr;

/// The usable ones, wired first. Empty when offline, or if the system won't say.
pub fn interfaces() -> Vec<Interface> {
    let mut all = system::interfaces();
    all.sort_by(|a, b| (!a.wired, &a.name).cmp(&(!b.wired, &b.name)));
    all
}

/// The broadcast address of `addr`'s network. Computed, because what the system lists can
/// be missing (0.0.0.0) for an address that was added by hand.
fn broadcast(addr: Ipv4Addr, mask: Ipv4Addr) -> Ipv4Addr {
    let host = !u32::from(mask);
    // Networks of one or two addresses have none.
    if host <= 1 {
        return Ipv4Addr::BROADCAST;
    }
    Ipv4Addr::from(u32::from(addr) | host)
}

/// Whether `new` is a better address for a card than `old`: any over none, and a real one
/// over the 169.254 one a card gives itself.
fn better(new: Ipv4Addr, old: Option<Ipv4Addr>) -> bool {
    old.is_none_or(|old| old.is_link_local() && !new.is_link_local())
}

/// A card's own properties, as the system knows them.
struct Card {
    mac: Mac,
    wired: bool,
}

#[cfg(unix)]
mod system {
    use super::*;
    use std::collections::BTreeMap;

    pub fn interfaces() -> Vec<Interface> {
        addresses()
            .into_iter()
            .filter_map(|(name, (addr, mask))| {
                let Card { mac, wired } = card(&name)?;
                Some(Interface {
                    name,
                    mac,
                    wired,
                    addr,
                    broadcast: broadcast(addr, mask),
                })
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn card(name: &str) -> Option<Card> {
        super::linux::card(std::path::Path::new("/sys/class/net"), name)
    }
    #[cfg(target_os = "macos")]
    use super::mac::card;

    /// The best IPv4 address and netmask of each interface that is up, connected and has
    /// broadcasts.
    fn addresses() -> BTreeMap<String, (Ipv4Addr, Ipv4Addr)> {
        let mut found = BTreeMap::new();
        each(|i, name| {
            let wanted = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST) as u32;
            let refused = (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) as u32;
            if i.ifa_flags & wanted != wanted || i.ifa_flags & refused != 0 {
                return;
            }
            // Only the address says its family: macOS leaves the netmask's out.
            let is_v4 =
                !i.ifa_addr.is_null() && unsafe { (*i.ifa_addr).sa_family } as i32 == libc::AF_INET;
            if !is_v4 || i.ifa_netmask.is_null() {
                return;
            }
            let ip = |a: *const libc::sockaddr| unsafe {
                let v4 = a.cast::<libc::sockaddr_in>().read_unaligned();
                Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr))
            };
            let addr = ip(i.ifa_addr);
            let old = found.get(name).map(|(a, _): &(Ipv4Addr, _)| *a);
            if !addr.is_unspecified() && better(addr, old) {
                found.insert(name.to_string(), (addr, ip(i.ifa_netmask)));
            }
        });
        found
    }

    /// Calls `f` for every entry the system lists: one per interface and address.
    pub fn each(mut f: impl FnMut(&libc::ifaddrs, &str)) {
        unsafe {
            let mut list = std::ptr::null_mut();
            if libc::getifaddrs(&mut list) != 0 {
                return;
            }
            let mut at = list;
            while let Some(i) = at.as_ref() {
                if let Ok(name) = std::ffi::CStr::from_ptr(i.ifa_name).to_str() {
                    f(i, name);
                }
                at = i.ifa_next;
            }
            libc::freeifaddrs(list);
        }
    }
}

/// What /sys says about a network device.
#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::path::Path;

    /// The card behind `name`: itself, or the one below a bridge, bond or VLAN. A desktop
    /// that shares its network with virtual machines has its address on such a bridge.
    pub fn card(net: &Path, name: &str) -> Option<Card> {
        below(net, name, 3)
    }

    fn below(net: &Path, name: &str, depth: u32) -> Option<Card> {
        let dir = net.join(name);
        let kind = std::fs::read_to_string(dir.join("uevent")).unwrap_or_default();
        let kind = kind.lines().find_map(|l| l.strip_prefix("DEVTYPE="));
        // Only what has hardware behind it has a `device`.
        if dir.join("device").exists() {
            // Phone tethering over Bluetooth and mobile modems reach no local network.
            if matches!(kind, Some("bluetooth" | "wwan")) {
                return None;
            }
            // 1 is Ethernet, which Wi-Fi cards also say they are.
            let ethernet = std::fs::read_to_string(dir.join("type")).ok()?.trim() == "1";
            let mac = std::fs::read_to_string(dir.join("address")).ok()?;
            let wifi = dir.join("wireless").exists() || dir.join("phy80211").exists();
            return ethernet.then_some(Card {
                mac: mac.parse().ok()?,
                wired: !wifi,
            });
        }
        // Others that sit on a card (macvlan, vxlan) belong to containers and VPNs. Team
        // devices don't say what they are.
        if depth == 0 || !matches!(kind, None | Some("bridge" | "bond" | "vlan")) {
            return None;
        }
        let mut lower: Vec<String> = std::fs::read_dir(&dir)
            .ok()?
            .flatten()
            .filter_map(|e| Some(e.file_name().to_str()?.strip_prefix("lower_")?.to_string()))
            .collect();
        lower.sort();
        let cards = lower.iter().filter_map(|l| below(net, l, depth - 1));
        // A wired one if there is one; else the first.
        cards.min_by_key(|c| !c.wired)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct Net(std::path::PathBuf);

        impl Drop for Net {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        impl Net {
            fn add(&self, name: &str, mac: &str, kind: &str, dirs: &[&str]) {
                let dir = self.0.join(name);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("type"), "1\n").unwrap();
                std::fs::write(dir.join("address"), format!("{mac}\n")).unwrap();
                let kind = if kind.is_empty() {
                    String::new()
                } else {
                    format!("DEVTYPE={kind}\n")
                };
                std::fs::write(dir.join("uevent"), format!("{kind}INTERFACE={name}\n")).unwrap();
                for d in dirs {
                    std::fs::create_dir(dir.join(d)).unwrap();
                }
            }

            fn card(&self, name: &str) -> Option<(String, bool)> {
                card(&self.0, name).map(|c| (c.mac.to_string(), c.wired))
            }
        }

        #[test]
        fn finds_the_card_and_leaves_virtual_networks_out() {
            let dir = std::env::temp_dir().join(format!("voxl-wake-net-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let net = Net(dir);
            let (eth, wifi) = ("58:11:22:00:00:01", "58:11:22:00:00:02");
            net.add("eno1", eth, "", &["device"]);
            net.add("wlan0", wifi, "wlan", &["device", "phy80211"]);
            net.add("bnep0", eth, "bluetooth", &["device"]);
            net.add("veth1", "02:00:00:00:00:03", "", &[]);
            net.add("docker0", "02:00:00:00:00:04", "bridge", &["lower_veth1"]);
            net.add("virbr0", "02:00:00:00:00:05", "bridge", &[]);
            let ports = ["lower_eno1", "lower_veth1"];
            net.add("br0", "02:00:00:00:00:06", "bridge", &ports);
            net.add("vlan7", eth, "vlan", &["lower_br0"]);
            let ports = ["lower_eno1", "lower_wlan0"];
            net.add("bond0", "02:00:00:00:00:07", "bond", &ports);
            net.add("macvtap0", "02:00:00:00:00:08", "macvlan", &["lower_eno1"]);
            net.add("tailscale0", "", "", &[]);
            // A loop, which the kernel wouldn't make, still ends.
            net.add("loop0", "", "bridge", &["lower_loop0"]);

            let wired = Some((eth.to_string(), true));
            assert_eq!(net.card("eno1"), wired);
            assert_eq!(net.card("wlan0"), Some((wifi.to_string(), false)));
            // By the card's address, not the bridge's: the card is what stays awake.
            for name in ["br0", "vlan7", "bond0"] {
                assert_eq!(net.card(name), wired, "{name}");
            }
            for name in [
                "bnep0",
                "veth1",
                "docker0",
                "virbr0",
                "macvtap0",
                "tailscale0",
                "loop0",
                "missing",
            ] {
                assert_eq!(net.card(name), None, "{name}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;

    /// `struct ifreq` with the one member used here (net/if.h).
    #[repr(C)]
    struct FunctionalType {
        name: [u8; 16],
        value: u32,
        rest: [u32; 3],
    }

    /// `struct ifmediareq`, which the header packs to 4 bytes.
    #[repr(C, packed(4))]
    struct Media {
        name: [u8; 16],
        current: i32,
        mask: i32,
        status: i32,
        active: i32,
        count: i32,
        list: *mut i32,
    }

    /// _IOWR('i', 173, struct ifreq): what the system uses an interface for. Missing from
    /// the public headers, so SIOCGIFMEDIA stands by.
    const SIOCGIFFUNCTIONALTYPE: libc::c_ulong = 0xc020_69ad;
    /// _IOWR('i', 56, struct ifmediareq)
    const SIOCGIFMEDIA: libc::c_ulong = 0xc02c_6938;
    const _: () = assert!(size_of::<FunctionalType>() == 0x20 && size_of::<Media>() == 0x2c);

    /// Real cards are en0, en1...; everything else (utun VPNs, bridge100 and vmenet of
    /// virtual machines, awdl, feth, the Thunderbolt bridge) has another name.
    pub fn card(name: &str) -> Option<Card> {
        let number = name.strip_prefix("en")?;
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Card {
            mac: address(name)?,
            wired: wired(name)?,
        })
    }

    /// The hardware address, listed as one more of the interface's addresses.
    fn address(name: &str) -> Option<Mac> {
        let mut found = None;
        system::each(|i, n| unsafe {
            if n != name || i.ifa_addr.is_null() || (*i.ifa_addr).sa_family as i32 != libc::AF_LINK
            {
                return;
            }
            let link = i.ifa_addr.cast::<libc::sockaddr_dl>();
            if (*link).sdl_alen != 6 {
                return;
            }
            // The address follows the name, and can lie past the end of the declared array.
            let at = std::ptr::addr_of!((*link).sdl_data)
                .cast::<u8>()
                .add((*link).sdl_nlen as usize);
            found = Mac::new(at.cast::<[u8; 6]>().read_unaligned());
        });
        found
    }

    /// Whether it's a cable (true) or Wi-Fi (false); None for the links to a Mac's own
    /// parts and to an iPhone, which are also called en.
    fn wired(name: &str) -> Option<bool> {
        let mut padded = [0; 16];
        // The last byte stays 0.
        padded[..15]
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
        let fd = std::os::fd::AsRawFd::as_raw_fd(&socket);
        let mut kind = FunctionalType {
            name: padded,
            value: 0,
            rest: [0; 3],
        };
        if unsafe { libc::ioctl(fd, SIOCGIFFUNCTIONALTYPE, &mut kind) } == 0 {
            match kind.value {
                0 => {} // unknown
                2 => return Some(true),
                3 => return Some(false),
                _ => return None,
            }
        }
        let mut media = Media {
            name: padded,
            current: 0,
            mask: 0,
            status: 0,
            active: 0,
            count: 0,
            list: std::ptr::null_mut(),
        };
        let known = unsafe { libc::ioctl(fd, SIOCGIFMEDIA, &mut media) } == 0;
        // IFM_NMASK and IFM_IEEE80211
        Some(!(known && media.current & 0xe0 == 0x80))
    }
}

#[cfg(windows)]
mod system {
    use super::*;
    use windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    struct Adapter {
        name: String,
        mac: Mac,
        wired: bool,
        /// There is a card, not only a driver.
        hardware: bool,
        up: bool,
        addr: Option<(Ipv4Addr, Ipv4Addr)>,
    }

    pub fn interfaces() -> Vec<Interface> {
        let all = adapters();
        all.iter()
            .filter(|a| a.up)
            .filter_map(|a| {
                let (addr, mask) = a.addr?;
                // A Hyper-V switch that shares the card takes over its network, and its
                // hardware address. Every other virtual adapter has one of its own.
                let card = if a.hardware {
                    a
                } else {
                    all.iter().find(|c| c.hardware && c.mac == a.mac)?
                };
                Some(Interface {
                    name: a.name.clone(),
                    mac: card.mac,
                    wired: card.wired,
                    addr,
                    broadcast: broadcast(addr, mask),
                })
            })
            .collect()
    }

    fn adapters() -> Vec<Adapter> {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size = 16 * 1024u32;
        // The list can grow between two calls, so not forever.
        for _ in 0..4 {
            // u64: the list needs its alignment.
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            size = (buf.len() * 8) as u32;
            let list = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            let status = unsafe {
                GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(list), &mut size)
            };
            if status == ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            if status != 0 {
                return Vec::new();
            }
            let mut found = Vec::new();
            let mut at = list.cast_const();
            // `buf` outlives the loop, and every pointer in the list points into it.
            while let Some(a) = unsafe { at.as_ref() } {
                found.extend(unsafe { adapter(a) });
                at = a.Next;
            }
            return found;
        }
        Vec::new()
    }

    /// # Safety
    /// `a` is from a list GetAdaptersAddresses filled in, which is still there.
    unsafe fn adapter(a: &IP_ADAPTER_ADDRESSES_LH) -> Option<Adapter> {
        let wired = match a.IfType {
            IF_TYPE_ETHERNET_CSMACD => true,
            IF_TYPE_IEEE80211 => false,
            _ => return None,
        };
        if a.PhysicalAddressLength != 6 {
            return None;
        }
        let mac = Mac::new(a.PhysicalAddress[..6].try_into().ok()?)?;
        let mut row = MIB_IF_ROW2 {
            InterfaceLuid: a.Luid,
            ..Default::default()
        };
        // The first bit is HardwareInterface.
        let hardware = unsafe { GetIfEntry2(&mut row) }.0 == 0
            && row.InterfaceAndOperStatusFlags._bitfield & 1 != 0
            && !virtual_by_name(&unsafe { a.Description.to_string() }.unwrap_or_default());
        let mut addr = None;
        let mut at = a.FirstUnicastAddress.cast_const();
        while let Some(u) = unsafe { at.as_ref() } {
            at = u.Next;
            let Some(sa) = (unsafe { u.Address.lpSockaddr.as_ref() }) else {
                continue;
            };
            if sa.sa_family != AF_INET {
                continue;
            }
            let v4 = unsafe { u.Address.lpSockaddr.cast::<SOCKADDR_IN>().read_unaligned() };
            let ip = Ipv4Addr::from(u32::from_be(unsafe { v4.sin_addr.S_un.S_addr }));
            if !ip.is_unspecified() && better(ip, addr.map(|(a, _)| a)) {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(u.OnLinkPrefixLength).min(32))
                    .unwrap_or(0);
                addr = Some((ip, Ipv4Addr::from(mask)));
            }
        }
        Some(Adapter {
            name: unsafe { a.FriendlyName.to_string() }.unwrap_or_default(),
            mac,
            wired,
            hardware,
            up: a.OperStatus == IfOperStatusUp,
            addr,
        })
    }

    /// Adapters of virtual machines, VPNs and Bluetooth, in case their driver claims
    /// hardware.
    fn virtual_by_name(description: &str) -> bool {
        let d = description.to_ascii_lowercase();
        [
            "hyper-v virtual",
            "virtualbox",
            "vmware virtual",
            "wi-fi direct",
            "bluetooth",
            "tap-",
            "wireguard",
            "zerotier",
        ]
        .iter()
        .any(|v| d.contains(v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_addresses() {
        let of = |a: [u8; 4], m: [u8; 4]| broadcast(a.into(), m.into()).octets();
        assert_eq!(of([192, 168, 1, 5], [255, 255, 255, 0]), [192, 168, 1, 255]);
        assert_eq!(of([10, 1, 2, 3], [255, 255, 252, 0]), [10, 1, 3, 255]);
        assert_eq!(of([10, 1, 2, 3], [255, 255, 255, 254]), [255; 4]);
        assert_eq!(of([10, 1, 2, 3], [255; 4]), [255; 4]);
    }

    #[test]
    fn a_real_address_wins_over_a_self_assigned_one() {
        let (real, own) = (Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(169, 254, 3, 4));
        assert!(better(own, None) && better(real, Some(own)));
        assert!(!better(own, Some(real)) && !better(real, Some(real)));
    }

    /// Whatever this machine has, the list keeps its promises.
    #[test]
    fn lists_only_usable_interfaces() {
        let all = interfaces();
        for i in &all {
            assert!(
                !i.name.is_empty() && !i.addr.is_loopback() && !i.addr.is_unspecified(),
                "{i:?}"
            );
            assert_ne!(i.addr, i.broadcast);
        }
        assert!(all.is_sorted_by_key(|i| !i.wired));
    }
}
