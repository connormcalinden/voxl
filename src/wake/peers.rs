//! The machines voxl can wake: `peers.json`, a list of `{name, mac, url?}` the viewer edits
//! and people may edit by hand. It is read again each time it's needed, so an edit counts at
//! once. A file that doesn't make sense is reported and left alone: whoever wrote it can
//! correct it, and voxl never replaces it with a list that lacks what it couldn't read.

use super::Mac;
use serde::Serialize;
use serde_json::Value;
use std::ffi::OsString;
use std::io::{ErrorKind, Read};
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};

pub const MAX_PEERS: usize = 32;
/// Far more than a full list needs.
pub const MAX_BYTES: usize = 64 * 1024;
const MAX_NAME: usize = 64;
const MAX_URL: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Peer {
    pub name: String,
    pub mac: Mac,
    /// The machine's own Voxl page.
    pub url: Option<String>,
}

/// Where the list is kept: %APPDATA%\voxl on Windows, $XDG_CONFIG_HOME/voxl or
/// ~/.config/voxl elsewhere, macOS included.
pub fn path() -> Result<PathBuf, String> {
    path_from(cfg!(windows), |name| std::env::var_os(name))
}

fn path_from(windows: bool, env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    // A relative path would depend on where voxl was started.
    let absolute = |name| env(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = if windows {
        absolute("APPDATA").ok_or("APPDATA isn't set, so there is no place for peers.json")?
    } else {
        absolute("XDG_CONFIG_HOME")
            .or_else(|| absolute("HOME").map(|h| h.join(".config")))
            .ok_or("HOME isn't set, so there is no place for peers.json")?
    };
    Ok(base.join("voxl").join("peers.json"))
}

/// The saved machines; none if there is no file yet.
pub fn load() -> Result<Vec<Peer>, String> {
    load_from(&path()?)
}

/// Replaces the saved machines, unless the file there now can't be read.
#[allow(dead_code)] // The API saves to the path it was given.
pub fn save(peers: &[Peer]) -> Result<(), String> {
    save_to(&path()?, peers)
}

pub fn load_from(path: &Path) -> Result<Vec<Peer>, String> {
    read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn read(path: &Path) -> Result<Vec<Peer>, String> {
    // Opening a named pipe would wait for a writer.
    match std::fs::metadata(path) {
        Ok(m) if !m.is_file() => return Err("not a file".into()),
        Ok(_) => {}
        // Saving would replace the link, when what it leads to may only be unplugged.
        Err(e) if e.kind() == ErrorKind::NotFound && std::fs::symlink_metadata(path).is_ok() => {
            return Err("a link to a file that isn't there".into())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    }
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_BYTES as u64 + 1).read_to_end(&mut data))
        .map_err(|e| e.to_string())?;
    if data.len() > MAX_BYTES {
        return Err("too large for a list of machines".into());
    }
    parse(&data, true)
}

pub fn save_to(path: &Path, peers: &[Peer]) -> Result<(), String> {
    load_from(path)?;
    write(path, peers).map_err(|e| format!("saving {}: {e}", path.display()))
}

/// Writes the whole list to a file of its own, then puts that in place, so neither a reader
/// nor a crash ever meets half a list.
fn write(path: &Path, peers: &[Peer]) -> std::io::Result<()> {
    let list: Vec<Value> = peers
        .iter()
        .map(|p| {
            let mut entry = serde_json::json!({"name": p.name, "mac": p.mac.to_string()});
            if let Some(url) = &p.url {
                entry["url"] = url.as_str().into();
            }
            entry
        })
        .collect();
    let mut data = serde_json::to_vec_pretty(&list)?;
    data.push(b'\n');
    // Someone may keep the file elsewhere and link to it.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let dir = path.parent().ok_or(ErrorKind::InvalidInput)?;
    let mut make = std::fs::DirBuilder::new();
    make.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    make.create(dir)?;
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
    let own = dir.join(format!(".peers-{:016x}.tmp", u64::from_le_bytes(nonce)));
    let done = crate::tls::write_private(&own, &data).and_then(|()| std::fs::rename(&own, &path));
    if done.is_err() {
        let _ = std::fs::remove_file(&own);
    }
    done?;
    // So the new name survives a power cut too. Not every file system can.
    #[cfg(unix)]
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

/// Reads and checks a list. `strict`, for the file, also refuses fields voxl doesn't know: a
/// misspelt one would be ignored, and lost with the next change made in the viewer.
/// Messages don't repeat a URL, which may have a password in it.
pub fn parse(data: &[u8], strict: bool) -> Result<Vec<Peer>, String> {
    let list: Value = serde_json::from_slice(data).map_err(|e| format!("not valid JSON: {e}"))?;
    let list = list
        .as_array()
        .ok_or("expected a list: [{\"name\": …, \"mac\": …, \"url\": …}]")?;
    if list.len() > MAX_PEERS {
        return Err(format!("at most {MAX_PEERS} machines"));
    }
    let mut peers: Vec<Peer> = Vec::with_capacity(list.len());
    for (i, entry) in list.iter().enumerate() {
        let peer = peer(entry, strict).map_err(|e| format!("machine {}: {e}", i + 1))?;
        if peers.iter().any(|p| same_name(&p.name, &peer.name)) {
            return Err(format!("two machines are called {:?}", peer.name));
        }
        peers.push(peer);
    }
    Ok(peers)
}

fn peer(entry: &Value, strict: bool) -> Result<Peer, String> {
    let entry = entry.as_object().ok_or("expected {name, mac, url}")?;
    if strict {
        if let Some(k) = entry
            .keys()
            .find(|k| !matches!(k.as_str(), "name" | "mac" | "url"))
        {
            return Err(format!("unknown field {k:?}"));
        }
    }
    let text = |key: &str| match entry.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(s)) => Ok(s.trim()),
        Some(_) => Err(format!("{key} isn't text")),
    };
    let name = text("name")?;
    check_name(name)?;
    // Parsing also refuses broadcast, multicast and zero addresses.
    let mac = text("mac")?.parse()?;
    let url = text("url")?;
    if !url.is_empty() {
        check_url(url)?;
    }
    Ok(Peer {
        name: name.into(),
        mac,
        url: (!url.is_empty()).then(|| url.into()),
    })
}

fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("it needs a name".into());
    }
    if name.chars().count() > MAX_NAME {
        return Err(format!("the name is longer than {MAX_NAME} characters"));
    }
    // Invisible characters and those that turn the text around make one name pass for another.
    if name.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    }) {
        return Err("the name has characters that can't be shown".into());
    }
    // `voxl wake <name|MAC>` has to tell them apart.
    if name.starts_with('-') || name.parse::<Mac>().is_ok() {
        return Err("the name looks like an option or a MAC address".into());
    }
    Ok(())
}

pub fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The machine called `name`.
pub fn find<'a>(peers: &'a [Peer], name: &str) -> Option<&'a Peer> {
    peers.iter().find(|p| same_name(&p.name, name.trim()))
}

fn check_url(url: &str) -> Result<(), String> {
    if url.len() > MAX_URL {
        return Err("the URL is too long".into());
    }
    if url.contains(['?', '#']) {
        return Err(
            "leave the part of the URL from ? or # out: it may hold that machine's password".into(),
        );
    }
    if url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\') {
        return Err("that isn't a URL".into());
    }
    address(url).map(|_| ())
}

/// The host (an IPv6 address without its brackets) and port of an http(s) URL.
pub fn address(url: &str) -> Result<(String, u16), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or("the URL has to start with http:// or https://")?;
    let default = match scheme.to_ascii_lowercase().as_str() {
        "http" => 80,
        "https" => 443,
        _ => return Err("the URL has to start with http:// or https://".into()),
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return Err("leave the user name and password out of the URL".into());
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => {
            let (ip, port) = rest.split_once(']').ok_or("the URL's host is wrong")?;
            ip.parse::<Ipv6Addr>()
                .map_err(|_| "the URL's IPv6 address is wrong")?;
            (ip, port)
        }
        None => authority.split_at(authority.find(':').unwrap_or(authority.len())),
    };
    let named = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.' | '_');
    if host.is_empty() || (!authority.starts_with('[') && !host.chars().all(named)) {
        return Err("the URL's host is wrong".into());
    }
    let port = match port.strip_prefix(':') {
        None if port.is_empty() => default,
        Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => p
            .parse()
            .ok()
            .filter(|p| *p != 0)
            .ok_or("the URL's port is wrong")?,
        _ => return Err("the URL's port is wrong".into()),
    };
    Ok((host.into(), port))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A folder of its own, deleted at the end.
    pub(crate) struct Folder(pub PathBuf);

    impl Folder {
        pub(crate) fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("voxl-peers-{}", crate::login::random_password()));
            std::fs::create_dir(&dir).unwrap();
            Folder(dir)
        }

        pub(crate) fn file(&self) -> PathBuf {
            self.0.join("voxl").join("peers.json")
        }

        pub(crate) fn write(&self, text: &str) {
            std::fs::create_dir_all(self.0.join("voxl")).unwrap();
            std::fs::write(self.file(), text).unwrap();
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn one(name: &str, mac: &str, url: &str) -> Result<Vec<Peer>, String> {
        parse(
            serde_json::json!([{"name": name, "mac": mac, "url": url}])
                .to_string()
                .as_bytes(),
            true,
        )
    }

    const MAC: &str = "02:11:22:33:44:55";

    #[test]
    fn a_saved_list_reads_back() {
        let dir = Folder::new();
        assert_eq!(load_from(&dir.file()), Ok(vec![]));
        let mut peers = one("Büro PC", MAC, "https://pc.local:6901/voxl").unwrap();
        peers.extend(one("mac", "02:11:22:33:44:56", "").unwrap());
        save_to(&dir.file(), &peers).unwrap();
        assert_eq!(load_from(&dir.file()).unwrap(), peers);
        save_to(&dir.file(), &peers[..1]).unwrap();
        assert_eq!(load_from(&dir.file()).unwrap(), peers[..1]);
        // Nothing but the list is left behind.
        let left = std::fs::read_dir(dir.0.join("voxl")).unwrap().count();
        assert_eq!(left, 1);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_can_read_it_and_links_stay() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = Folder::new();
        let peers = one("pc", MAC, "").unwrap();
        save_to(&dir.file(), &peers).unwrap();
        assert_eq!(mode(&dir.file()), 0o600);
        assert_eq!(mode(&dir.0.join("voxl")), 0o700);
        // A file made by hand becomes private when voxl writes it.
        std::fs::set_permissions(dir.file(), PermissionsExt::from_mode(0o644)).unwrap();
        save_to(&dir.file(), &peers).unwrap();
        assert_eq!(mode(&dir.file()), 0o600);

        let real = dir.0.join("elsewhere.json");
        std::fs::rename(dir.file(), &real).unwrap();
        std::os::unix::fs::symlink(&real, dir.file()).unwrap();
        save_to(&dir.file(), &[]).unwrap();
        assert!(std::fs::symlink_metadata(dir.file()).unwrap().is_symlink());
        assert_eq!(load_from(&real), Ok(vec![]));
    }

    #[test]
    fn a_bad_file_is_reported_and_kept() {
        let long = " ".repeat(MAX_BYTES + 1);
        for bad in [
            "",
            "[{\"name\":",
            "{\"name\": \"pc\"}",
            "[{\"name\": \"pc\", \"mac\": \"nonsense\"}]",
            "[{\"name\": \"pc\", \"mac\": \"02:11:22:33:44:55\", \"adress\": \"x\"}]",
            &long,
        ] {
            let dir = Folder::new();
            dir.write(bad);
            let e = load_from(&dir.file()).unwrap_err();
            assert!(e.contains("peers.json"), "{e}");
            assert!(save_to(&dir.file(), &[]).is_err());
            assert_eq!(std::fs::read_to_string(dir.file()).unwrap(), bad);
        }
        let dir = Folder::new();
        std::fs::create_dir_all(dir.file()).unwrap();
        assert!(load_from(&dir.file()).is_err());
    }

    #[test]
    fn a_failed_save_leaves_the_old_list() {
        let dir = Folder::new();
        // The folder can't be made: a file has its name.
        std::fs::write(dir.0.join("voxl"), "x").unwrap();
        assert!(save_to(&dir.file(), &[]).is_err());
        assert_eq!(std::fs::read(dir.0.join("voxl")).unwrap(), b"x");
    }

    #[test]
    fn names_and_macs_are_checked() {
        for name in ["pc", "Connor's Mac (desk)", "書斎", &"x".repeat(MAX_NAME)] {
            assert!(one(name, MAC, "").is_ok(), "{name}");
        }
        for name in [
            "",
            "  ",
            "a\nb",
            "a\u{202e}b",
            "a\u{200b}",
            "--list",
            "02:11:22:33:44:55",
            &"x".repeat(MAX_NAME + 1),
        ] {
            assert!(one(name, MAC, "").is_err(), "{name:?}");
        }
        for mac in [
            "",
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "01:00:5e:00:00:01",
            "02:11:22:33:44",
        ] {
            assert!(one("pc", mac, "").is_err(), "{mac}");
        }
        let two = |a: &str, b: &str| {
            parse(
                serde_json::json!([{"name": a, "mac": MAC}, {"name": b, "mac": MAC}])
                    .to_string()
                    .as_bytes(),
                true,
            )
        };
        assert!(two("pc", "mac").is_ok());
        assert!(two("pc", " PC ").is_err());
    }

    #[test]
    fn at_most_32_machines() {
        let list = |n: usize| {
            let v: Vec<_> = (0..n)
                .map(|i| serde_json::json!({"name": format!("pc {i}"), "mac": MAC}))
                .collect();
            parse(&serde_json::to_vec(&v).unwrap(), true)
        };
        assert_eq!(list(MAX_PEERS).unwrap().len(), MAX_PEERS);
        assert!(list(MAX_PEERS + 1).is_err());
    }

    #[test]
    fn urls_are_checked() {
        for (url, host, port) in [
            ("http://10.0.0.5:6901", "10.0.0.5", 6901),
            ("HTTPS://mac.local/", "mac.local", 443),
            ("http://[fd00::5]:80/x", "fd00::5", 80),
            ("https://büro.example", "büro.example", 443),
        ] {
            assert!(one("pc", MAC, url).is_ok(), "{url}");
            assert_eq!(address(url), Ok((host.into(), port)));
        }
        for url in [
            "javascript:alert(1)",
            "javascript://x/%0aalert(1)",
            "file:///etc/passwd",
            "//pc",
            "pc:6901",
            "http://",
            "http:///x",
            "http://:80",
            "http://pc:0",
            "http://pc:70000",
            "http://pc:",
            "http://pc:+80",
            "http://me:secret@pc",
            "http://secret@pc/",
            "http://pc/?token=secret",
            "http://pc/#secret",
            "http://p c/",
            "http://pc\\@x/",
            "http://[fd00::5",
            "http://[fd00::5]x",
            "http://[pc]/",
            "http://a%2eb/",
            &format!("http://pc/{}", "x".repeat(MAX_URL)),
        ] {
            let e = one("pc", MAC, url).unwrap_err();
            assert!(!e.contains("secret"), "{e}");
        }
    }

    #[test]
    fn the_file_is_in_the_config_folder() {
        let env = |vars: &'static [(&str, &str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let at = |vars| path_from(false, env(vars));
        #[cfg(unix)]
        {
            assert_eq!(
                at(&[("HOME", "/home/u")]),
                Ok("/home/u/.config/voxl/peers.json".into())
            );
            assert_eq!(
                at(&[("HOME", "/home/u"), ("XDG_CONFIG_HOME", "/c")]),
                Ok("/c/voxl/peers.json".into())
            );
            assert_eq!(
                path_from(true, env(&[("APPDATA", "/roaming")])),
                Ok("/roaming/voxl/peers.json".into())
            );
        }
        assert!(at(&[]).is_err());
        assert!(at(&[("HOME", ""), ("XDG_CONFIG_HOME", "relative")]).is_err());
    }
}
