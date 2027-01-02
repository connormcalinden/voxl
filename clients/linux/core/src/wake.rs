//! The machines a voxl host can wake over its network (GET/PUT /peers, POST /wake).
//! Mirrors web/src/client/machines.ts.

use crate::files::FileClient;
use crate::upload::TransferProblem;
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json, value::RawValue};
use url::Url;

pub const MAX_PEERS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Peer {
    pub name: String,
    pub mac: String,
    pub url: Option<String>,
    /// Something answered at `url`. None when the host couldn't check.
    pub awake: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Card {
    pub name: String,
    pub mac: String,
    pub wired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct About {
    pub name: String,
    pub macs: Vec<Card>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Machines {
    pub peers: Vec<Peer>,
    #[serde(rename = "self", default)]
    pub about: About,
}

/// Any usual way to write a MAC address, as aa:bb:cc:dd:ee:ff.
pub fn parse_mac(text: &str) -> Result<String, &'static str> {
    let hex: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, ':' | '.' | '-'))
        .collect();
    if hex.len() != 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("A MAC address has six pairs of digits and letters, like 3c:22:fb:01:9a:7e.");
    }
    let hex = hex.to_ascii_lowercase();
    // The first byte's lowest bit marks an address for a group of machines.
    let group = u8::from_str_radix(&hex[..2], 16).is_ok_and(|b| b & 1 == 1);
    if group || hex.bytes().all(|b| b == b'0') {
        return Err("That isn’t one machine’s MAC address.");
    }
    let pairs: Vec<_> = (0..6).map(|i| &hex[i * 2..i * 2 + 2]).collect();
    Ok(pairs.join(":"))
}

impl Peer {
    /// From a form. Empty `url` for none; a pasted sign-in link loses its password.
    pub fn new(name: &str, mac: &str, url: &str) -> Result<Self, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Give it a name.".into());
        }
        let mac = parse_mac(mac)?;
        let url = match url.trim() {
            "" => None,
            url => {
                let url = Url::parse(url)
                    .ok()
                    .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
                    .ok_or("Start the voxl address with http:// or https://.")?;
                Some(format!(
                    "{}{}",
                    url.origin().ascii_serialization(),
                    url.path()
                ))
            }
        };
        Ok(Self {
            name: name.into(),
            mac,
            url,
            awake: None,
        })
    }
}

/// The list with `peer` in place of the one called `before`, or added to it.
/// No `peer` removes that one.
pub fn changed(
    mut peers: Vec<Peer>,
    before: Option<&str>,
    peer: Option<Peer>,
) -> Result<Vec<Peer>, String> {
    let at = before.and_then(|name| peers.iter().position(|p| p.name == name));
    let Some(peer) = peer else {
        if let Some(at) = at {
            peers.remove(at);
        }
        return Ok(peers);
    };
    let lower = peer.name.to_lowercase();
    if peers
        .iter()
        .enumerate()
        .any(|(i, p)| Some(i) != at && p.name.to_lowercase() == lower)
    {
        return Err(format!("There’s already a machine called {}.", peer.name));
    }
    match at {
        Some(at) => peers[at] = peer,
        None if peers.len() >= MAX_PEERS => return Err("The list is full.".into()),
        None => peers.push(peer),
    }
    Ok(peers)
}

pub async fn list(client: &FileClient) -> Result<Machines, TransferProblem> {
    let raw: Box<RawValue> = client.call("GET", "/peers", None).await?;
    // Bound the allocation before expanding arbitrary arrays into Rust structs.
    if raw.get().len() > 256 << 10 {
        return Err(TransferProblem::malformed());
    }
    checked(serde_json::from_str(raw.get()).map_err(|_| TransferProblem::malformed())?)
}

// Peer edits replace the entire list. Never silently drop entries before a PUT.
// Bound what goes into GTK and only offer an actual address on Copy MAC Address.
fn checked(mut machines: Machines) -> Result<Machines, TransferProblem> {
    let bad = TransferProblem::malformed;
    if machines.peers.len() > MAX_PEERS {
        return Err(bad());
    }
    let address = |s: &str| {
        if s.len() > 32 {
            return Err(bad());
        }
        parse_mac(s).map_err(|_| bad())
    };
    // Wake, edit and remove identify a peer by name alone.
    let mut names = std::collections::HashSet::new();
    for peer in &mut machines.peers {
        if peer.name.trim().is_empty()
            || peer.name.chars().count() > 64
            || peer.name.chars().any(|c| c.is_control()
                || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
            || !names.insert(peer.name.trim().to_lowercase())
            || peer
                .url
                .as_ref()
                .is_some_and(|s| s.len() > 512 || s.contains(char::is_control))
        {
            return Err(bad());
        }
        peer.mac = address(&peer.mac)?;
    }
    machines.about.macs.truncate(16);
    for card in &mut machines.about.macs {
        if card.name.len() > 512 || card.name.contains(char::is_control) {
            return Err(bad());
        }
        card.mac = address(&card.mac)?;
    }
    machines.about.warnings.truncate(8);
    if machines
        .about
        .warnings
        .iter()
        .any(|s| s.len() > 4096 || s.contains('\0'))
    {
        return Err(bad());
    }
    Ok(machines)
}

/// Changes the list as it is on the host now: someone else may have changed it since.
pub async fn change(
    client: &FileClient,
    before: Option<&str>,
    peer: Option<Peer>,
) -> Result<(), String> {
    let now = list(client).await.map_err(|e| e.to_string())?;
    let peers: Vec<Value> = changed(now.peers, before, peer)?
        .into_iter()
        .map(|p| match p.url {
            Some(url) => json!({"name": p.name, "mac": p.mac, "url": url}),
            None => json!({"name": p.name, "mac": p.mac}),
        })
        .collect();
    client
        .call::<IgnoredAny>("PUT", "/peers", Some(Value::Array(peers)))
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

pub async fn wake(client: &FileClient, name: &str) -> Result<(), TransferProblem> {
    client
        .call::<IgnoredAny>("POST", "/wake", Some(json!({"name": name})))
        .await
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_in_every_usual_way() {
        for text in ["3C:22:FB:01:9A:7E", "3c-22-fb-01-9a-7e", " 3c22.fb01.9a7e "] {
            assert_eq!(parse_mac(text).as_deref(), Ok("3c:22:fb:01:9a:7e"));
        }
        for text in [
            "",
            "3c:22:fb:01:9a",
            "ff:ff:ff:ff:ff:ff",
            "00:00:00:00:00:00",
            "ßßßßßß",
        ] {
            assert!(parse_mac(text).is_err(), "{text}");
        }
    }

    #[test]
    fn never_edit_a_truncated_list_or_offer_arbitrary_clipboard_data() {
        let peer = Peer::new("example", "3c22fb019a7e", "").unwrap();
        let mut list = Machines {
            peers: vec![peer; MAX_PEERS + 1],
            about: About::default(),
        };
        assert!(checked(list.clone()).is_err());
        list.peers.truncate(1);
        list.about.macs.push(Card {
            name: "eth0".into(),
            mac: "3c:22:fb:01:9a:7e\nother text".into(),
            wired: true,
        });
        assert!(checked(list.clone()).is_err());
        list.about.macs[0].mac = "3C22FB019A7E".into();
        assert_eq!(
            checked(list.clone()).unwrap().about.macs[0].mac,
            "3c:22:fb:01:9a:7e"
        );
        let mut duplicate = list.peers[0].clone();
        duplicate.name = duplicate.name.to_uppercase();
        list.peers.push(duplicate);
        assert!(checked(list.clone()).is_err());
        list.peers.pop();
        list.peers[0].name.push('\0');
        assert!(checked(list).is_err());
    }

    #[test]
    fn a_sign_in_link_keeps_only_the_address() {
        let mac = "3c22fb019a7e";
        let peer = Peer::new(" PC ", mac, "https://pc:6901/?token=secret#x").unwrap();
        assert_eq!(peer.name, "PC");
        assert_eq!(peer.url.as_deref(), Some("https://pc:6901/"));
        assert_eq!(Peer::new("PC", mac, " ").unwrap().url, None);
        assert!(Peer::new("PC", mac, "javascript:alert(1)").is_err());
        assert!(Peer::new("", mac, "").is_err());
    }

    #[test]
    fn changes_keep_names_unique_and_the_order() {
        let peer = |name: &str| Peer::new(name, "3c22fb019a7e", "").unwrap();
        let list = changed(vec![peer("a"), peer("b")], None, Some(peer("c"))).unwrap();
        assert!(changed(list.clone(), None, Some(peer("B"))).is_err());
        let list = changed(list, Some("b"), Some(peer("B"))).unwrap();
        let list = changed(list, Some("a"), None).unwrap();
        let names: Vec<_> = list.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["B", "c"]);
        // Removed elsewhere while it was being edited: saving adds it again.
        assert_eq!(
            changed(list, Some("gone"), Some(peer("gone")))
                .unwrap()
                .len(),
            3
        );
    }
}
