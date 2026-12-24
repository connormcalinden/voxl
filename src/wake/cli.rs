//! `voxl wake`: wakes a machine from a terminal, without a server.

use super::peers::{self, Peer};
use super::{Interface, Mac};
use std::fmt::Write;

const USAGE: &str = "\
Usage: voxl wake <name|MAC>
       voxl wake --list

Wakes a sleeping machine on this network by sending it wake-on-LAN packets, then
exits. It doesn't need voxl to be running here. The machine has to allow being
woken (Wake for network access on a Mac, wake-on-LAN on a PC), usually by cable.

  <name>                        a machine saved in the viewer's settings, under
                                Machines, or in peers.json
  <MAC>                         any machine, by its network card's hardware
                                address (58:11:22:ab:cd:ef)
  -l, --list                    print the saved machines and this one's addresses
  -h, --help                    print this and exit
";

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    List,
    Wake(String),
}

fn parse(args: &[String]) -> Result<Command, String> {
    let has = |long: &str, short: &str| args.iter().any(|a| a == long || a == short);
    if has("--help", "-h") {
        return Ok(Command::Help);
    }
    match args {
        [] => Err("which machine? Give its name or MAC address".into()),
        [a] if a == "--list" || a == "-l" => Ok(Command::List),
        [a] if a.starts_with('-') => Err(format!("unknown option {a}")),
        [a] => Ok(Command::Wake(a.clone())),
        _ => Err("one machine at a time; put a name with spaces in quotes".into()),
    }
}

/// The machine to wake and what to call it. A MAC address works whatever the saved list
/// says, even if that can't be read.
fn find(who: &str, load: impl Fn() -> Result<Vec<Peer>, String>) -> Result<(Mac, String), String> {
    if let Ok(mac) = who.parse::<Mac>() {
        return Ok((mac, mac.to_string()));
    }
    let peers = load()?;
    let wanted = who.trim().to_lowercase();
    if let Some(p) = peers.iter().find(|p| p.name.to_lowercase() == wanted) {
        return Ok((p.mac, format!("{} ({})", p.name, p.mac)));
    }
    let known: Vec<&str> = peers.iter().map(|p| p.name.as_str()).collect();
    Err(if known.is_empty() {
        format!("{who:?} is no MAC address, and no machines are saved here")
    } else {
        format!(
            "{who:?} is no MAC address or saved machine; saved: {}",
            known.join(", ")
        )
    })
}

/// `peers` is None if the saved list couldn't be read, which isn't the same as empty.
fn list(peers: Option<&[Peer]>, own: &[Interface]) -> String {
    let mut out = String::from("Saved machines:\n");
    for p in peers.unwrap_or_default() {
        let url = p.url.as_deref().unwrap_or("");
        let _ = writeln!(
            out,
            "{}",
            format!("  {}  {:<20} {url}", p.mac, p.name).trim_end()
        );
    }
    match peers {
        None => out += "  the list can't be read\n",
        Some([]) => out += "  none\n",
        Some(_) => {}
    }
    out += "\nThis machine, to wake it from another:\n";
    for i in own {
        let kind = if i.wired { "wired" } else { "Wi-Fi" };
        let _ = writeln!(out, "  {}  {} ({kind})", i.mac, i.name);
    }
    if own.is_empty() {
        out += "  not on a wired or Wi-Fi network\n";
    }
    out
}

/// Runs the command with the arguments after `wake`; returns the exit code: 1 if it
/// failed, 2 if it was asked wrongly.
pub fn run(args: &[String]) -> i32 {
    let done = match parse(args) {
        Err(e) => {
            eprintln!("voxl wake: {e}\n\n{USAGE}");
            return 2;
        }
        Ok(Command::Help) => {
            print!("{USAGE}");
            return 0;
        }
        Ok(Command::List) => {
            let peers = peers::load();
            print!("{}", list(peers.as_deref().ok(), &super::interfaces()));
            for warning in super::setup::warnings() {
                println!("\n{warning}");
            }
            peers.map(|_| ())
        }
        Ok(Command::Wake(who)) => find(&who, peers::load).and_then(|(mac, what)| {
            let sent = super::wake(mac)?;
            println!("Sent {sent} wake packets to {what}. It can take a minute to answer.");
            Ok(())
        }),
    };
    match done {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("voxl wake: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: &str = "58:11:22:ab:cd:ef";

    fn command(args: &[&str]) -> Result<Command, String> {
        parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    fn saved() -> Result<Vec<Peer>, String> {
        Ok(vec![Peer {
            name: "Büro Mac".into(),
            mac: MAC.parse().unwrap(),
            url: Some("https://mac.example".into()),
        }])
    }

    #[test]
    fn arguments() {
        assert_eq!(command(&["pc"]), Ok(Command::Wake("pc".into())));
        assert_eq!(command(&["--list"]), Ok(Command::List));
        assert_eq!(command(&["-l"]), Ok(Command::List));
        assert_eq!(command(&["pc", "--help"]), Ok(Command::Help));
        for wrong in [&[][..], &["--port=1"], &["my", "pc"], &["--list", "pc"]] {
            assert!(command(wrong).is_err(), "{wrong:?}");
        }
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["--help".into()]), 0);
    }

    #[test]
    fn finds_machines_by_name_or_address() {
        let mac: Mac = MAC.parse().unwrap();
        assert_eq!(find("bÜRO mac", saved).unwrap().0, mac);
        let broken = || Err("peers.json: broken".to_string());
        assert_eq!(find("58-11-22-AB-CD-EF", broken).unwrap().0, mac);
        assert_eq!(find("pc", broken).unwrap_err(), "peers.json: broken");
        assert!(find("pc", saved).unwrap_err().contains("Büro Mac"));
        assert!(find("pc", || Ok(vec![]))
            .unwrap_err()
            .contains("no machines"));
        // Broadcast isn't a machine.
        assert!(find("ff:ff:ff:ff:ff:ff", saved).is_err());
    }

    #[test]
    fn lists_saved_machines_and_this_one() {
        let text = list(Some(&saved().unwrap()), &[super::super::packet::loopback()]);
        assert!(text.contains("58:11:22:ab:cd:ef  Büro Mac             https://mac.example\n"));
        assert!(text.contains("02:00:00:00:00:01  lo"));
        assert!(!list(None, &[]).contains("none"));
        let text = list(Some(&[]), &[]);
        assert!(text.contains("none") && text.contains("not on a wired"));
    }

    #[test]
    fn sends_without_a_server() {
        // In tests, to this machine's loopback only (see `wake`).
        assert_eq!(run(&[MAC.into()]), 0);
    }
}
