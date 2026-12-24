//! Whether this machine can be woken over the network, as far as the system tells: the
//! viewer shows what `warnings` returns under this machine's name. It only reads settings.
//! Changing them needs an administrator, so each warning says how to instead.
//!
//! Only the running system can be checked. Whether the firmware keeps the network card
//! powered while the machine sleeps or is off is for desktop/SETUP.md to explain.

/// What stands in the way of waking this machine, in plain words; empty if nothing is
/// known to. Runs a system command on macOS and Windows, so call it off the async threads.
pub fn warnings() -> Vec<String> {
    #[cfg(target_os = "linux")]
    return linux::warnings();
    #[cfg(target_os = "macos")]
    return macos::warnings();
    #[cfg(windows)]
    return windows::warnings();
    #[allow(unreachable_code)]
    Vec::new()
}

/// Runs a system tool and returns what it printed, or None if it couldn't.
#[cfg(any(target_os = "macos", windows))]
fn output(command: &mut std::process::Command) -> Option<String> {
    use std::process::Stdio;
    // One that hangs is ended, or each visit to the panel would leave another behind.
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut stdout, &mut out).map(|_| out)
    });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < LIMIT => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?.ok()?;
    status
        .success()
        .then(|| String::from_utf8_lossy(&out).into_owned())
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io;
    use std::path::{Path, PathBuf};

    // From linux/ethtool.h and linux/sockios.h.
    const ETHTOOL_GWOL: u32 = 5;
    const SIOCETHTOOL: u32 = 0x8946;
    /// Wake on a magic packet, `g` in ethtool. (`s` asks for a password in it as well,
    /// which Voxl's packets don't have.)
    const WAKE_MAGIC: u32 = 1 << 5;

    /// `struct ethtool_wolinfo`. Its password never leaves `wol`.
    #[repr(C)]
    #[derive(Default)]
    struct WolInfo {
        cmd: u32,
        supported: u32,
        wolopts: u32,
        sopass: [u8; 6],
    }

    /// The wake-on-LAN modes a card supports and those that are on.
    #[derive(Clone, Copy, Debug)]
    pub(super) struct Wol {
        pub supported: u32,
        pub on: u32,
    }

    pub(super) fn warnings() -> Vec<String> {
        check(
            Path::new("/sys/class/net"),
            Path::new("/run/NetworkManager").exists(),
            wol,
        )
    }

    /// Asks the driver. The kernel answers only root (CAP_NET_ADMIN), as the answer may
    /// hold a password.
    fn wol(name: &str) -> io::Result<Wol> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let mut info = WolInfo {
            cmd: ETHTOOL_GWOL,
            ..Default::default()
        };
        // SAFETY: `req` and the `info` it points to outlive the call, which writes no more
        // than a struct ethtool_wolinfo. The name is checked to fit with its final zero.
        unsafe {
            let mut req: libc::ifreq = std::mem::zeroed();
            if name.len() >= req.ifr_name.len() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            for (to, from) in req.ifr_name.iter_mut().zip(name.bytes()) {
                *to = from as libc::c_char;
            }
            req.ifr_ifru.ifru_data = (&raw mut info).cast();
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::ioctl(fd.as_raw_fd(), SIOCETHTOOL as _, &raw mut req) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Wol {
            supported: info.supported,
            on: info.wolopts,
        })
    }

    /// Whether Linux lets the device behind a card wake the computer; None if it can't.
    /// Most drivers set this along with wake-on-LAN, and anyone may read it.
    fn may_wake(card: &Path) -> Option<bool> {
        let device = card.join("device");
        let read = |dir: PathBuf| std::fs::read_to_string(dir.join("power/wakeup")).ok();
        let state = read(device.clone()).or_else(|| {
            // A USB card is one function of a USB device, which has the setting.
            let bus = std::fs::read_link(device.join("subsystem")).ok()?;
            bus.ends_with("usb").then(|| read(device.join("..")))?
        })?;
        match state.trim() {
            "enabled" => Some(true),
            "disabled" => Some(false),
            _ => None,
        }
    }

    pub(super) fn check(
        net: &Path,
        network_manager: bool,
        wol: impl Fn(&str) -> io::Result<Wol>,
    ) -> Vec<String> {
        let mut cards: Vec<(String, PathBuf)> = std::fs::read_dir(net)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            // Real cards that are connected: bridges, VPNs and the like have no device.
            // `carrier` can't be read while a card is off.
            .filter(|(_, p)| {
                let is = |file, value| {
                    std::fs::read_to_string(p.join(file)).is_ok_and(|s| s.trim() == value)
                };
                // Phone tethering over Bluetooth and mobile modems reach no local network.
                let uevent = std::fs::read_to_string(p.join("uevent")).unwrap_or_default();
                let phone = ["DEVTYPE=bluetooth", "DEVTYPE=wwan"]
                    .iter()
                    .any(|t| uevent.lines().any(|l| l == *t));
                p.join("device").exists() && is("type", "1") && is("carrier", "1") && !phone
            })
            .collect();
        cards.sort();
        let (wireless, wired): (Vec<_>, Vec<_>) = cards
            .into_iter()
            .partition(|(_, p)| p.join("wireless").exists() || p.join("phy80211").exists());
        if wired.is_empty() {
            return vec![if wireless.is_empty() {
                "Voxl found no connected network card on this computer, so it can't tell whether \
                 it can be woken. A container or virtual machine has to be started from the \
                 computer it runs on."
                    .into()
            } else {
                "This computer is only on Wi-Fi, and most can't be woken over Wi-Fi. Connect it \
                 to the router with a network cable."
                    .into()
            }];
        }
        wired
            .iter()
            .filter_map(|(name, path)| {
                let may_wake = may_wake(path);
                match wol(name) {
                    Ok(w) if w.supported & WAKE_MAGIC == 0 => Some(unsupported(name)),
                    Ok(w) if w.on & WAKE_MAGIC == 0 => Some(off(name, network_manager)),
                    // The card would notice the packet, but not be let wake the computer.
                    Ok(_) if may_wake == Some(false) => Some(off(name, network_manager)),
                    Ok(_) => None,
                    Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => Some(unsupported(name)),
                    Err(_) => Some(match may_wake {
                        Some(false) => off(name, network_manager),
                        Some(true) => format!(
                            "Wake-on-LAN is probably on for {name}, but only an administrator can \
                             see for certain. To check, run `sudo ethtool {name} | grep Wake-on` \
                             on this computer: the last line should be `Wake-on: g`."
                        ),
                        None => format!(
                            "Voxl can't tell whether {name} can wake this computer. To check, run \
                             `sudo ethtool {name} | grep Wake-on` on it: the last line should be \
                             `Wake-on: g`. A virtual machine has to be started from the computer \
                             it runs on."
                        ),
                    }),
                }
            })
            .collect()
    }

    fn unsupported(name: &str) -> String {
        format!(
            "The network card {name} or its driver doesn't support wake-on-LAN, so this computer \
             can't be woken through it. Use another network port or card."
        )
    }

    fn off(name: &str, network_manager: bool) -> String {
        let how = if network_manager {
            // The profile's own name is looked up, as it's rarely the card's.
            format!(
                "run `nmcli connection modify \"$(nmcli -e no -g GENERAL.CONNECTION device show \
                 {name})\" 802-3-ethernet.wake-on-lan magic` on it, then restart it"
            )
        } else {
            format!(
                "run `sudo ethtool -s {name} wol g` on it. That lasts until it restarts; \
                 SETUP.md says how to make it permanent"
            )
        };
        format!(
            "Wake-on-LAN is off for {name}, so this computer can't be woken. To turn it on, {how}. \
             It may also have to be turned on in the BIOS."
        )
    }
}

#[cfg(any(target_os = "macos", test))]
mod macos {
    #[cfg(target_os = "macos")]
    pub(super) fn warnings() -> Vec<String> {
        let pmset =
            |what| super::output(std::process::Command::new("/usr/bin/pmset").args(["-g", what]));
        let wired = crate::wake::interfaces().iter().any(|i| i.wired);
        check(
            &pmset("custom").unwrap_or_default(),
            &pmset("ps").unwrap_or_default(),
            wired,
        )
    }

    /// "Wake for network access" (`womp`) on the power adapter and on battery, from
    /// `pmset -g custom`. Each is None if it isn't listed: a desktop Mac has no battery.
    fn womp(custom: &str) -> (Option<bool>, Option<bool>) {
        let (mut adapter, mut battery) = (None, None);
        let mut source = "AC";
        for line in custom.lines() {
            // "AC Power:", "Battery Power:" and "UPS Power:" start a list of settings.
            if let Some(s) = line.trim().strip_suffix(" Power:") {
                source = s;
                continue;
            }
            let mut words = line.split_whitespace();
            if words.next() == Some("womp") {
                let on = words.next().map(|v| v != "0");
                match source {
                    "AC" => adapter = on,
                    "Battery" => battery = on,
                    _ => {}
                }
            }
        }
        (adapter, battery)
    }

    /// `custom` and `ps` are what `pmset -g custom` and `pmset -g ps` print.
    pub(super) fn check(custom: &str, ps: &str, wired: bool) -> Vec<String> {
        let (adapter, battery) = womp(custom);
        let laptop = battery.is_some();
        let on_battery = ps.lines().any(|l| l.contains("'Battery Power'"));
        let place = if laptop {
            "System Settings > Battery (Energy in macOS 27) > Options"
        } else {
            "System Settings > Energy"
        };
        let mut warnings = Vec::new();
        match (adapter, battery) {
            (None, None) => warnings.push(
                "Voxl can't tell whether this Mac wakes for network access. Look for \"Wake for \
                 network access\" in System Settings > Energy, or on a laptop Battery > Options."
                    .into(),
            ),
            (Some(false), _) => warnings.push(format!(
                "\"Wake for network access\" is off, so this Mac can't be woken from sleep. Turn \
                 it on in {place}."
            )),
            (_, Some(false)) if on_battery => warnings.push(
                "This Mac is on battery, where it doesn't wake for network access. Connect its \
                 power adapter before it goes to sleep."
                    .into(),
            ),
            _ => {}
        }
        if !wired {
            warnings.push(
                "This Mac is only on Wi-Fi, where waking it often fails. Connect it to the router \
                 with a network cable, or set it not to sleep while its display is off."
                    .into(),
            );
        }
        warnings
    }
}

#[cfg(any(windows, test))]
mod windows {
    #[cfg(windows)]
    pub(super) fn warnings() -> Vec<String> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // By its full path, so that no other powercfg is found first.
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let armed = super::output(
            std::process::Command::new(format!(r"{root}\System32\powercfg.exe"))
                .args(["/devicequery", "wake_armed"])
                .creation_flags(CREATE_NO_WINDOW),
        );
        let wired = crate::wake::interfaces().iter().any(|i| i.wired);
        check(armed.as_deref(), wired)
    }

    /// `armed` is what `powercfg /devicequery wake_armed` prints: the devices allowed to
    /// wake the computer, one name a line, or NONE.
    pub(super) fn check(armed: Option<&str>, wired: bool) -> Vec<String> {
        if !wired {
            return vec![
                "This computer is only on Wi-Fi, and most can't be woken over Wi-Fi. Connect it \
                 to the router with a network cable."
                    .into(),
            ];
        }
        // The list has only names, so a network card is known by the words in its name.
        let card = |line: &str| {
            let line = line.to_lowercase();
            let has = |words: &[&str]| words.iter().any(|w| line.contains(w));
            has(&["ethernet", "gbe", "network", "gigabit", " lan"])
                && !has(&["wi-fi", "wifi", "wireless", "wlan", "bluetooth"])
        };
        let look = "In Device Manager, open the network card's Properties, and under Power \
                    Management tick \"Allow this device to wake the computer\" and \"Only allow a \
                    magic packet to wake the computer\".";
        match armed {
            None => vec![format!(
                "Voxl can't tell whether the network card may wake this computer. {look}"
            )],
            Some(list) if !list.lines().any(card) => vec![format!(
                "Windows doesn't seem to let the network card wake this computer. {look}"
            )],
            Some(_) => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{macos, windows};

    #[cfg(target_os = "linux")]
    mod linux {
        use super::super::linux::{check, Wol};
        use std::io;
        use std::os::unix::fs::symlink;
        use std::path::{Path, PathBuf};

        /// A made-up /sys with the files the check reads, removed when dropped.
        struct Sys(PathBuf);

        impl Sys {
            fn new(name: &str) -> Self {
                let dir = std::env::temp_dir()
                    .join(format!("voxl-wake-setup-{}-{name}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(dir.join("net")).unwrap();
                Self(dir)
            }

            fn net(&self) -> PathBuf {
                self.0.join("net")
            }

            /// A connected card on a device of its own. Returns the device's folder.
            fn card(&self, name: &str, bus: &str, wakeup: Option<&str>) -> PathBuf {
                let device = self.0.join("devices").join(name).join("function");
                std::fs::create_dir_all(device.join("power")).unwrap();
                std::fs::create_dir_all(self.0.join("bus").join(bus)).unwrap();
                symlink(self.0.join("bus").join(bus), device.join("subsystem")).unwrap();
                if let Some(w) = wakeup {
                    write(&device.join("power/wakeup"), w);
                }
                let card = self.net().join(name);
                std::fs::create_dir(&card).unwrap();
                symlink(&device, card.join("device")).unwrap();
                write(&card.join("type"), "1");
                write(&card.join("carrier"), "1");
                device
            }
        }

        impl Drop for Sys {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn write(path: &Path, text: &str) {
            std::fs::write(path, format!("{text}\n")).unwrap();
        }

        fn denied(_: &str) -> io::Result<Wol> {
            Err(io::Error::from_raw_os_error(libc::EPERM))
        }

        fn one(warnings: Vec<String>) -> String {
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            warnings.into_iter().next().unwrap()
        }

        #[test]
        fn what_the_driver_says_decides() {
            let sys = Sys::new("driver");
            sys.card("eno1", "pci", Some("enabled"));
            // An Intel I225 as `ethtool` shows it: supports pumbg, wake-on g.
            let says = |supported, on| check(&sys.net(), true, move |_| Ok(Wol { supported, on }));
            assert!(says(0x2f, 0x20).is_empty());
            let off = one(says(0x2f, 0));
            assert!(off.contains("off for eno1"), "{off}");
            assert!(off.contains("nmcli connection modify"), "{off}");
            // Woken by other traffic, or only with a password: a plain packet does nothing.
            assert!(one(says(0x6f, 0x42)).contains("off for eno1"));
            assert!(one(says(0x01, 0x01)).contains("doesn't support"));
            let none = |_: &str| Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
            assert!(one(check(&sys.net(), true, none)).contains("doesn't support"));
        }

        #[test]
        fn a_card_that_may_not_wake_the_computer_is_off_whatever_it_listens_for() {
            let sys = Sys::new("disarmed");
            sys.card("eno1", "pci", Some("disabled"));
            let on = |_: &str| {
                Ok(Wol {
                    supported: 0x2f,
                    on: 0x20,
                })
            };
            assert!(one(check(&sys.net(), true, on)).contains("off for eno1"));
        }

        #[test]
        fn without_root_sysfs_is_the_best_evidence() {
            let sys = Sys::new("sysfs");
            sys.card("eno1", "pci", Some("enabled"));
            let on = one(check(&sys.net(), true, denied));
            assert!(on.contains("probably on"), "{on}");
            assert!(on.contains("sudo ethtool eno1"), "{on}");

            let sys = Sys::new("sysfs-off");
            sys.card("enp3s0", "pci", Some("disabled"));
            let off = one(check(&sys.net(), false, denied));
            assert!(off.contains("off for enp3s0"), "{off}");
            assert!(off.contains("sudo ethtool -s enp3s0 wol g"), "{off}");

            let sys = Sys::new("sysfs-none");
            let virtio = sys.card("ens3", "virtio", None);
            // The parent's setting is about something else, unless both are one USB device.
            let parent = virtio.parent().unwrap().join("power");
            std::fs::create_dir(&parent).unwrap();
            write(&parent.join("wakeup"), "enabled");
            assert!(one(check(&sys.net(), true, denied)).contains("can't tell"));
        }

        #[test]
        fn a_usb_card_has_the_setting_on_its_device() {
            let sys = Sys::new("usb");
            let function = sys.card("enp0s20u1", "usb", None);
            let device = function.parent().unwrap().join("power");
            std::fs::create_dir(&device).unwrap();
            write(&device.join("wakeup"), "disabled");
            assert!(one(check(&sys.net(), true, denied)).contains("off for enp0s20u1"));
        }

        #[test]
        fn only_connected_real_cards_count() {
            let sys = Sys::new("cards");
            assert!(one(check(&sys.net(), true, denied)).contains("no connected network card"));

            // Wi-Fi, an unplugged port and a bridge, which has no device.
            sys.card("wlan0", "pci", Some("disabled"));
            std::fs::create_dir(sys.net().join("wlan0/phy80211")).unwrap();
            sys.card("enp4s0", "pci", Some("disabled"));
            write(&sys.net().join("enp4s0/carrier"), "0");
            std::fs::create_dir(sys.net().join("br0")).unwrap();
            write(&sys.net().join("br0/type"), "1");
            write(&sys.net().join("br0/carrier"), "1");
            assert!(one(check(&sys.net(), true, denied)).contains("only on Wi-Fi"));

            // A phone sharing its connection over Bluetooth.
            sys.card("bnep0", "bluetooth", None);
            write(
                &sys.net().join("bnep0/uevent"),
                "DEVTYPE=bluetooth\nINTERFACE=bnep0",
            );
            assert!(one(check(&sys.net(), true, denied)).contains("only on Wi-Fi"));

            // With a cable in, Wi-Fi no longer matters.
            sys.card("eno1", "pci", Some("disabled"));
            assert!(one(check(&sys.net(), true, denied)).contains("off for eno1"));
        }

        /// The real calls, on whatever this machine has: they only read.
        #[test]
        fn the_real_check_runs() {
            for w in crate::wake::setup::warnings() {
                assert!(!w.is_empty() && !w.contains("  "), "{w}");
            }
        }
    }

    /// `pmset -g custom` on a MacBook Pro with macOS's own settings.
    const LAPTOP: &str = "\
Battery Power:
 Sleep On Power Button 1
 lowpowermode         0
 standby              1
 ttyskeepawake        1
 hibernatemode        3
 powernap             0
 hibernatefile        /var/vm/sleepimage
 displaysleep         2
 womp                 0
 networkoversleep     0
 sleep                1
 lessbright           1
 tcpkeepalive         1
 disksleep            10
AC Power:
 Sleep On Power Button 1
 lowpowermode         0
 standby              1
 ttyskeepawake        1
 hibernatemode        3
 powernap             1
 hibernatefile        /var/vm/sleepimage
 displaysleep         10
 womp                 1
 networkoversleep     0
 sleep                1
 tcpkeepalive         1
 disksleep            10
";
    /// The same on a Mac Studio, which has no battery.
    const DESKTOP: &str = "\
AC Power:
 Sleep On Power Button 1
 autorestart          0
 powernap             1
 networkoversleep     0
 disksleep            10
 sleep                1
 ttyskeepawake        1
 displaysleep         10
 tcpkeepalive         1
 womp                 1
";
    const ON_ADAPTER: &str = "Now drawing from 'AC Power'
 -InternalBattery-0 (id=23134307)\t100%; charged; 0:00 remaining present: true
";
    const ON_BATTERY: &str = "Now drawing from 'Battery Power'
 -InternalBattery-0 (id=23134307)\t81%; discharging; 6:12 remaining present: true
";

    #[test]
    fn a_mac_that_wakes_has_no_warnings() {
        assert!(macos::check(LAPTOP, ON_ADAPTER, true).is_empty());
        assert!(macos::check(DESKTOP, "Now drawing from 'AC Power'\n", true).is_empty());
        // With a UPS attached there's a list for it too, which decides nothing.
        let ups = format!("{DESKTOP}UPS Power:\n womp                 0\n");
        assert!(macos::check(&ups, "Now drawing from 'AC Power'\n", true).is_empty());
    }

    #[test]
    fn a_mac_with_wake_for_network_access_off_says_where_to_turn_it_on() {
        let off = |s: &str| s.replace("womp                 1", "womp                 0");
        let desktop = macos::check(&off(DESKTOP), "", true);
        assert_eq!(desktop.len(), 1);
        assert!(desktop[0].contains("System Settings > Energy."));
        let laptop = macos::check(&off(LAPTOP), ON_BATTERY, true);
        assert_eq!(laptop.len(), 1);
        assert!(laptop[0].contains("> Options"));
    }

    #[test]
    fn a_mac_on_battery_or_wifi_is_told_what_to_connect() {
        let battery = macos::check(LAPTOP, ON_BATTERY, true);
        assert_eq!(battery.len(), 1);
        assert!(battery[0].contains("power adapter"));
        // "Always" in the settings.
        let always = LAPTOP.replace("womp                 0", "womp                 1");
        assert!(macos::check(&always, ON_BATTERY, true).is_empty());
        let wifi = macos::check(LAPTOP, ON_ADAPTER, false);
        assert_eq!(wifi.len(), 1);
        assert!(wifi[0].contains("network cable"));
    }

    #[test]
    fn a_mac_that_doesnt_say_isnt_called_off() {
        for custom in ["", "AC Power:\n sleep                1\n"] {
            let w = macos::check(custom, "", true);
            assert_eq!(w.len(), 1);
            assert!(w[0].contains("can't tell"));
        }
    }

    #[test]
    fn windows_lists_the_card_if_it_may_wake_the_computer() {
        for card in [
            "Intel(R) Ethernet Connection I217-LM",
            "Intel(R) Ethernet Controller (3) I225-V",
            "Realtek PCIe GbE Family Controller",
            "Realtek Gaming 2.5GbE Family Controller (001)",
        ] {
            let list = format!("HID Keyboard Device\r\nHID-compliant mouse\r\n{card}\r\n\r\n");
            assert!(windows::check(Some(&list), true).is_empty(), "{card}");
        }
        for list in [
            "NONE\r\n\r\n",
            "HID Keyboard Device\r\nIntel(R) Wi-Fi 6E AX210 160MHz\r\n",
            "Realtek 8822CE Wireless LAN 802.11ac PCI-E NIC\r\n",
        ] {
            let w = windows::check(Some(list), true);
            assert_eq!(w.len(), 1, "{list}");
            assert!(w[0].contains("Device Manager"));
        }
        assert!(windows::check(None, true)[0].contains("can't tell"));
        assert!(windows::check(Some("NONE"), false)[0].contains("network cable"));
    }
}
