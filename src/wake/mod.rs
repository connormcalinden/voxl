//! Waking a sleeping machine from another Voxl host on the same network. A sleeping host
//! can't answer its own page, so the wake-on-LAN "magic packet" has to come from one that
//! is awake: `voxl wake` (cli.rs) or the viewer's Machines section (api.rs).

mod api;
pub mod cli;
mod interfaces;
mod packet;
pub(crate) mod peers;
mod setup;
#[cfg(test)]
mod tests;

pub use api::router;
pub use interfaces::interfaces;

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

/// A network card's hardware address. Always one card's own: parsing refuses group
/// addresses (broadcast included) and zeros, which no machine can be woken by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Mac([u8; 6]);

impl Mac {
    pub fn new(bytes: [u8; 6]) -> Option<Self> {
        (bytes[0] & 1 == 0 && bytes != [0; 6]).then_some(Self(bytes))
    }

    pub fn bytes(&self) -> [u8; 6] {
        self.0
    }
}

impl std::fmt::Display for Mac {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

impl From<Mac> for String {
    fn from(mac: Mac) -> Self {
        mac.to_string()
    }
}

impl TryFrom<String> for Mac {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl std::str::FromStr for Mac {
    type Err = String;

    /// Takes the ways systems write one: `58:11:22:ab:cd:ef`, `58-11-22-AB-CD-EF`,
    /// `5811.22ab.cdef`, `581122abcdef`, and macOS's `arp`, which drops leading zeros
    /// (`0:1b:63:4:5:6`).
    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || {
            "not a MAC address: write it as six pairs of hex digits, 58:11:22:ab:cd:ef".to_string()
        };
        let s = s.trim();
        let hex: String = match s.chars().find(|c| !c.is_ascii_hexdigit()) {
            None => s.into(),
            Some(sep @ (':' | '-' | '.')) => {
                let (count, width) = if sep == '.' { (3, 4) } else { (6, 2) };
                let groups: Vec<&str> = s.split(sep).collect();
                if groups.len() != count || groups.iter().any(|g| g.is_empty() || g.len() > width) {
                    return Err(bad());
                }
                groups.iter().map(|g| format!("{g:0>width$}")).collect()
            }
            Some(_) => return Err(bad()),
        };
        // Only ASCII digits may reach the slicing below.
        if hex.len() != 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad());
        }
        let mut bytes = [0; 6];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
        }
        Self::new(bytes).ok_or_else(|| "that MAC address isn't one machine's own".to_string())
    }
}

/// A network card (or a bridge or bond on top of one) that reaches a local network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    /// The card's own address: the one to wake this machine by.
    pub mac: Mac,
    /// False on Wi-Fi, where most machines can't be woken.
    pub wired: bool,
    pub addr: Ipv4Addr,
    /// The network's broadcast address, or 255.255.255.255 where it has none of its own.
    pub broadcast: Ipv4Addr,
}

/// Sends magic packets for `mac` into every local network and returns how many went out.
/// Blocks for about 0.2 s, so call it off the async threads (`spawn_blocking`). Nothing
/// answers a magic packet: success only means that they were sent.
pub fn wake(mac: Mac) -> Result<usize, String> {
    // Tests never put a wake packet on a real network.
    #[cfg(test)]
    let interfaces = vec![packet::loopback()];
    #[cfg(not(test))]
    let interfaces = interfaces();
    packet::send(mac, &interfaces, &packet::PORTS)
}

#[cfg(test)]
mod mac_tests {
    use super::Mac;

    #[test]
    fn reads_the_usual_notations() {
        let mac = Mac([0, 0x1b, 0x63, 4, 5, 0xaf]);
        for s in [
            "00:1b:63:04:05:af",
            "00-1B-63-04-05-AF",
            "001b.6304.05af",
            "001B630405AF",
            "0:1b:63:4:5:af",
            " 00:1b:63:04:05:af\n",
        ] {
            assert_eq!(s.parse(), Ok(mac), "{s:?}");
        }
        assert_eq!(mac.to_string(), "00:1b:63:04:05:af");
        assert_eq!(
            serde_json::to_string(&mac).unwrap(),
            "\"00:1b:63:04:05:af\""
        );
        assert_eq!(
            serde_json::from_str::<Mac>("\"0:1b:63:4:5:af\"").unwrap(),
            mac
        );
    }

    #[test]
    fn refuses_everything_else() {
        for s in [
            "",
            "pc",
            "001b630405a",
            "001b630405af0",
            "00:1b:63:04:05",
            "00:1b:63:04:05:af:00",
            "00:1b:63:04:05:",
            "00:1b:63:04:05:1af",
            "00:1b-63:04:05:af",
            "+0:1b:63:04:05:af",
            "00:1b:63:04:05:\u{e9}",
            "\u{ff11}\u{ff11}\u{ff11}\u{ff11}",
            // Broadcast, a multicast group, and none at all.
            "ff:ff:ff:ff:ff:ff",
            "01:00:5e:00:00:01",
            "00:00:00:00:00:00",
        ] {
            assert!(s.parse::<Mac>().is_err(), "{s:?}");
        }
    }
}
