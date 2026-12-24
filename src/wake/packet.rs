//! The magic packet: six 0xff bytes and the sleeping card's address sixteen times, which
//! the card recognizes in any broadcast. Which UDP port it names doesn't matter to the
//! card; 9 and 7 are the customary ones, and some network gear only passes one of them.

use super::{Interface, Mac};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::Duration;

pub const PORTS: [u16; 2] = [9, 7];
/// Nothing acknowledges a packet, so each goes out this many times.
const ROUNDS: u32 = 3;
/// Far enough apart that one hiccup of the network or the card doesn't lose them all.
const GAP: Duration = Duration::from_millis(100);

pub fn magic(mac: Mac) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for copy in packet[6..].chunks_exact_mut(6) {
        copy.copy_from_slice(&mac.bytes());
    }
    packet
}

/// This machine alone, for tests: what is sent on it never leaves the computer.
#[cfg(test)]
pub fn loopback() -> Interface {
    Interface {
        name: if cfg!(target_os = "macos") {
            "lo0"
        } else {
            "lo"
        }
        .into(),
        mac: Mac::new([2, 0, 0, 0, 0, 1]).unwrap(),
        wired: true,
        addr: Ipv4Addr::LOCALHOST,
        broadcast: Ipv4Addr::LOCALHOST,
    }
}

/// Sends the rounds from every interface to `ports` and returns how many packets went out.
/// Fails only if none did: a machine often has a second network that takes nothing.
pub fn send(mac: Mac, interfaces: &[Interface], ports: &[u16]) -> Result<usize, String> {
    let mut failure = None;
    let mut open = Vec::new();
    for i in interfaces {
        match socket(i) {
            Ok(s) => open.push((s, i, targets(i, ports))),
            Err(e) => failure = Some((i, e)),
        }
    }
    let packet = magic(mac);
    let mut sent = 0;
    for round in 0..ROUNDS {
        if round > 0 && !open.is_empty() {
            std::thread::sleep(GAP);
        }
        for (socket, i, targets) in &open {
            for target in targets {
                match socket.send_to(&packet, target) {
                    Ok(_) => sent += 1,
                    Err(e) => failure = Some((i, e)),
                }
            }
        }
    }
    match failure {
        _ if sent > 0 => Ok(sent),
        Some((i, e)) => Err(format!(
            "couldn't send a wake packet over {}: {e}{}",
            i.name,
            hint(&e)
        )),
        None => Err(
            "this machine is on no wired or Wi-Fi network it could send a wake packet to".into(),
        ),
    }
}

/// macOS 15 and later answer "No route to host" to a program that may not use the local
/// network, which says nothing about the cause.
fn hint(e: &std::io::Error) -> &'static str {
    if cfg!(target_os = "macos") && e.kind() == std::io::ErrorKind::HostUnreachable {
        " (if this Mac is online, allow voxl under System Settings > Privacy & Security > Local Network)"
    } else {
        ""
    }
}

/// The network's own broadcast address, and the one that needs no address on it: some
/// systems and access points pass on only one of the two.
fn targets(i: &Interface, ports: &[u16]) -> Vec<SocketAddrV4> {
    let mut to = vec![i.broadcast];
    if i.broadcast != Ipv4Addr::BROADCAST && !i.addr.is_loopback() {
        to.push(Ipv4Addr::BROADCAST);
    }
    to.iter()
        .flat_map(|ip| ports.iter().map(|p| SocketAddrV4::new(*ip, *p)))
        .collect()
}

/// A socket whose packets leave through `i`. Its address is enough on Windows, and on Linux
/// for 255.255.255.255; elsewhere the routing table would choose, sending everything to
/// one network when two overlap (cable and Wi-Fi) or a VPN has the default route.
fn socket(i: &Interface) -> std::io::Result<UdpSocket> {
    let socket = UdpSocket::bind((i.addr, 0))?;
    socket.set_broadcast(true)?;
    // Best effort: without it, packets still leave from the interface's address.
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::fd::AsRawFd;
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            i.name.as_ptr().cast(),
            i.name.len() as libc::socklen_t,
        );
    }
    #[cfg(target_os = "macos")]
    if let Ok(name) = std::ffi::CString::new(i.name.as_str()) {
        use std::os::fd::AsRawFd;
        unsafe {
            let index = libc::if_nametoindex(name.as_ptr());
            if index != 0 {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    libc::IPPROTO_IP,
                    libc::IP_BOUND_IF,
                    std::ptr::from_ref(&index).cast(),
                    size_of_val(&index) as libc::socklen_t,
                );
            }
        }
    }
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac() -> Mac {
        "58:11:22:ab:cd:ef".parse().unwrap()
    }

    fn receiver(addr: Ipv4Addr) -> (UdpSocket, u16) {
        let socket = UdpSocket::bind((addr, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let port = socket.local_addr().unwrap().port();
        (socket, port)
    }

    /// The packets that arrived, checked to be whole and from this machine's loopback.
    fn arrived(socket: &UdpSocket) -> usize {
        let mut n = 0;
        let mut buf = [0; 200];
        while let Ok((len, from)) = socket.recv_from(&mut buf) {
            assert_eq!(&buf[..len], &magic(mac())[..]);
            assert_eq!(from.ip(), Ipv4Addr::LOCALHOST);
            n += 1;
        }
        n
    }

    #[test]
    fn magic_packet_is_six_ff_and_the_address_sixteen_times() {
        let p = magic(mac());
        assert_eq!(p.len(), 102);
        assert_eq!(p[..6], [0xff; 6]);
        for i in 0..16 {
            assert_eq!(p[6 + 6 * i..12 + 6 * i], mac().bytes());
        }
    }

    #[test]
    fn three_rounds_reach_every_port() {
        let (a, port_a) = receiver(Ipv4Addr::LOCALHOST);
        let (b, port_b) = receiver(Ipv4Addr::LOCALHOST);
        assert_eq!(send(mac(), &[loopback()], &[port_a, port_b]), Ok(6));
        assert_eq!((arrived(&a), arrived(&b)), (3, 3));
    }

    /// A real broadcast, on the loopback network: fails without SO_BROADCAST.
    #[cfg(target_os = "linux")]
    #[test]
    fn broadcasts() {
        let broadcast = Ipv4Addr::new(127, 255, 255, 255);
        let (r, port) = receiver(broadcast);
        let i = Interface {
            broadcast,
            ..loopback()
        };
        assert_eq!(send(mac(), &[i], &[port]), Ok(3));
        assert_eq!(arrived(&r), 3);
    }

    #[test]
    fn one_dead_network_does_not_stop_the_others() {
        // 192.0.2.0/24 is for documentation: no machine has it, so binding to it fails.
        let gone = Interface {
            name: "gone0".into(),
            addr: Ipv4Addr::new(192, 0, 2, 1),
            ..loopback()
        };
        let (r, port) = receiver(Ipv4Addr::LOCALHOST);
        assert_eq!(send(mac(), &[gone.clone(), loopback()], &[port]), Ok(3));
        assert_eq!(arrived(&r), 3);
        assert!(send(mac(), &[gone], &[port]).unwrap_err().contains("gone0"));
        assert!(send(mac(), &[], &[port]).is_err());
    }

    #[test]
    fn both_broadcast_addresses_are_used_once() {
        let mut i = Interface {
            addr: Ipv4Addr::new(192, 168, 1, 5),
            broadcast: Ipv4Addr::new(192, 168, 1, 255),
            ..loopback()
        };
        let to: Vec<String> = targets(&i, &PORTS).iter().map(|t| t.to_string()).collect();
        assert_eq!(
            to,
            [
                "192.168.1.255:9",
                "192.168.1.255:7",
                "255.255.255.255:9",
                "255.255.255.255:7"
            ]
        );
        i.broadcast = Ipv4Addr::BROADCAST;
        assert_eq!(targets(&i, &PORTS).len(), 2);
    }
}
