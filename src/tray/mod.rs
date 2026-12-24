//! An icon in the system tray (a Mac's menu bar) with voxl's state and its settings
//! (settings.rs). On for a Mac and for a Wayland desktop through the portal; an X11 display
//! is usually a sandbox's, with nobody at it (--tray).
//!
//! The icon belongs to a process of its own, `voxl tray-helper`: the menu needs a Mac's main
//! thread and a desktop's D-Bus, and neither should be able to hold up or end the stream.
//! It gets the menu as a line of JSON on its standard input whenever that changes, writes
//! the id of what was picked to its standard output, and ends with its input.
//!
//! Most settings only count from the start, so voxl then restarts: it replaces itself in the
//! same process, which a service manager doesn't notice, and viewers reconnect by themselves.

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod helper;
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod helper;
mod settings;

use crate::hub::Hub;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use settings::{Kind, Store, VIEW_ONLY};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

type Args = HashMap<String, String>;

/// The first argument that makes voxl the helper.
pub const HELPER: &str = "tray-helper";
/// The helper's exit code when there is no tray and asking again won't help.
const NO_TRAY: i32 = 3;
/// How often the menu is brought up to date.
const REFRESH: Duration = Duration::from_secs(1);
/// From the last choice to the restart, so several choices need only one.
const SETTLE: Duration = Duration::from_secs(4);
/// How long voxl has to run with a change to keep it.
const TRIAL: Duration = Duration::from_secs(20);
/// "Viewers can only watch" can't be turned on this soon after a viewer's click or key: that
/// viewer may have no other way to turn it off again.
const REMOTE: Duration = Duration::from_secs(60);

/// One entry of the menu, as the helper gets it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Item {
    /// What the helper answers when it's picked; empty for one that only tells something.
    id: String,
    /// Empty for a line between groups.
    label: String,
    enabled: bool,
    /// Whether it's ticked, for one that can be.
    on: Option<bool>,
    items: Vec<Item>,
}

/// What the helper shows.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
struct Menu {
    tip: String,
    items: Vec<Item>,
}

impl Item {
    fn info(label: impl Into<String>) -> Self {
        Item {
            label: label.into(),
            ..Default::default()
        }
    }
    fn action(id: impl Into<String>, label: impl Into<String>) -> Self {
        Item {
            id: id.into(),
            label: label.into(),
            enabled: true,
            ..Default::default()
        }
    }
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

/// The flags with what was picked in the menu in their place. Once, before they are used.
pub fn apply(args: Args) -> Args {
    if args.contains_key("tray") && !crate::truthy(args.get("tray"), true) {
        return args;
    }
    let port = args.get("port").map_or("6901", |p| p.as_str());
    let Some(path) = Store::path(port) else {
        return args;
    };
    let mut store = Store::open(path, args);
    if store.starting().is_some() {
        log::warn!("voxl didn't keep running with the last change in the tray menu; it's undone");
    }
    if store.changes() > 0 {
        log::info!("{} settings from the tray menu apply", store.changes());
    }
    let args = store.args();
    *STORE.lock() = Some(store);
    args
}

/// voxl was told to stop.
pub fn stopping() {
    if let Some(s) = STORE.lock().as_mut() {
        s.stopping();
    }
}

/// Shows the icon, once voxl serves. `args` are those voxl runs with, `address` where
/// viewers find it, and `password` the login's if it was made up at this start, so that it
/// stays the same after a restart.
pub fn start(hub: Arc<Hub>, args: Args, address: String, password: Option<String>) {
    let run = move || {
        Tray {
            hub,
            args,
            address,
            password,
            since: Instant::now(),
            confirmed: false,
            restart: None,
        }
        .run()
    };
    let thread = std::thread::Builder::new().name("voxl-tray".into());
    if let Err(e) = thread.spawn(run) {
        log::warn!("no tray icon: {e}");
    }
}

struct Tray {
    hub: Arc<Hub>,
    args: Args,
    address: String,
    password: Option<String>,
    since: Instant,
    confirmed: bool,
    /// When to restart, if something was picked.
    restart: Option<Instant>,
}

/// The helper and what it says.
struct Helper {
    child: Child,
    picked: mpsc::Receiver<String>,
    shown: Option<Menu>,
}

impl Helper {
    fn start() -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        // A program that embeds voxl may not know the command.
        let name = exe.file_name().unwrap_or_default().to_string_lossy();
        if !name.starts_with("voxl") {
            return Err(format!("{name} isn't voxl itself"));
        }
        let mut child = Command::new(program(exe))
            .arg(HELPER)
            .env_remove("VOXL_PASSWORD")
            .env_remove("SELKIES_BASIC_AUTH_PASSWORD")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let out = child.stdout.take().ok_or("no output")?;
        let (tx, picked) = mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Helper {
            child,
            picked,
            shown: None,
        })
    }

    fn show(&mut self, menu: Menu) {
        if self.shown.as_ref() == Some(&menu) {
            return;
        }
        let (Some(to), Ok(mut line)) = (self.child.stdin.as_mut(), serde_json::to_vec(&menu))
        else {
            return;
        };
        line.push(b'\n');
        // If it fails, the helper has ended, which `picked` tells.
        if to.write_all(&line).is_ok() {
            self.shown = Some(menu);
        }
    }

    /// Its exit code.
    fn end(mut self) -> Option<i32> {
        drop(self.child.stdin.take());
        for _ in 0..20 {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        self.child.wait().ok()?.code()
    }
}

/// Where voxl is now, also after an update has replaced the file it was started from.
fn program(exe: std::path::PathBuf) -> std::path::PathBuf {
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(path) => path.into(),
        None => exe,
    }
}

impl Tray {
    fn run(mut self) {
        let mut failed = 0;
        let mut helper = None;
        let mut again = Instant::now();
        loop {
            if helper.is_none() && failed < 4 && Instant::now() >= again {
                match Helper::start() {
                    Ok(h) => helper = Some(h),
                    Err(e) => {
                        log::info!("no tray icon: {e}");
                        failed = 4;
                    }
                }
            }
            let mut ended = false;
            if let Some(h) = helper.as_mut() {
                h.show(self.menu());
                match h.picked.recv_timeout(REFRESH) {
                    Ok(id) => self.picked(&id),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => ended = true,
                }
            } else {
                std::thread::sleep(REFRESH);
            }
            if ended {
                let code = helper.take().and_then(|h| h.end());
                failed = if code == Some(NO_TRAY) { 4 } else { failed + 1 };
                again = Instant::now() + Duration::from_secs(30);
                log::info!("the tray icon ended ({code:?})");
            }
            if !self.confirmed && self.since.elapsed() > TRIAL {
                self.confirmed = true;
                if let Some(s) = STORE.lock().as_mut() {
                    s.confirm();
                }
            }
            if self.restart.is_some_and(|at| Instant::now() >= at) {
                if let Some(h) = helper.take() {
                    h.end();
                }
                self.restart();
            }
        }
    }

    /// Whether a viewer used the mouse or keyboard just now.
    fn remote(&self) -> bool {
        let last = self.hub.last_input.load(Ordering::Relaxed);
        crate::hub::now_ms().saturating_sub(last) < REMOTE.as_millis() as u64
    }

    fn picked(&mut self, id: &str) {
        let mut store = STORE.lock();
        let Some(store) = store.as_mut() else { return };
        match id.split_once('=') {
            Some((VIEW_ONLY, "true")) if self.remote() => return,
            Some((flag, value)) => {
                if !store.set(flag, value) {
                    return;
                }
                log::info!("tray: {flag} is now {value}");
            }
            None if id == "reset" => {
                if !store.reset() {
                    return;
                }
                log::info!("tray: back to the settings voxl was started with");
            }
            None if id == "restart" => {
                self.restart = Some(Instant::now());
                return;
            }
            None => return,
        }
        // Something picked and undone again needs no restart.
        let same = settings::all().all(|s| s.current(&store.args()) == s.current(&self.args));
        self.restart = (!same).then(|| Instant::now() + SETTLE);
    }

    fn menu(&self) -> Menu {
        let hub = &self.hub;
        let viewers = hub.clients.lock().len();
        let state = match viewers {
            0 => "Nobody is connected".to_string(),
            1 => "1 viewer connected".to_string(),
            n => format!("{n} viewers connected"),
        };
        let mut items = vec![Item::info(state.as_str())];
        let (w, h) = (
            hub.width.load(Ordering::Relaxed),
            hub.height.load(Ordering::Relaxed),
        );
        if let (Some(encoder), true) = (hub.encoder(), w > 0) {
            items.push(Item::info(format!("{w} × {h}, {encoder}")));
        }
        items.push(Item::info(self.address.as_str()));
        if self.restart.is_some() {
            items.push(Item::info("Restarting in a moment to apply this…"));
        }
        items.push(Item::default());
        let store = STORE.lock();
        if let Some(store) = store.as_ref() {
            let args = store.args();
            items.extend(settings_menu(&args, self.remote()));
            items.push(Item::default());
            if store.changes() > 0 {
                items.push(Item::action("reset", "Undo all changes made here"));
            }
        }
        items.push(Item::action("restart", "Restart Voxl"));
        items.push(Item::info(concat!("Voxl ", env!("CARGO_PKG_VERSION"))));
        Menu { tip: state, items }
    }

    /// Replaces this process with a new voxl. As on any orderly end, held keys are let go.
    fn restart(&self) -> ! {
        use std::os::unix::process::CommandExt;
        log::info!("restarting for the tray menu");
        if let Some(tx) = self.hub.input.lock().as_ref() {
            let _ = tx.send(crate::input::InputEvent::Shutdown);
        }
        std::thread::sleep(Duration::from_millis(200));
        // Not one of the crashes that make voxl try the other encoder.
        let _ = std::fs::remove_file(crate::encoder_starts());
        // What a library opened without close-on-exec would stay open forever.
        #[cfg(target_os = "linux")]
        unsafe {
            const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;
            libc::syscall(
                libc::SYS_close_range,
                3,
                libc::c_uint::MAX,
                CLOSE_RANGE_CLOEXEC,
            );
        }
        let mut args = std::env::args_os();
        let name = args.next().unwrap_or_default();
        let e = match std::env::current_exe() {
            Ok(exe) => {
                let mut c = Command::new(program(exe));
                c.arg0(name).args(args);
                if let Some(p) = &self.password {
                    c.env("VOXL_PASSWORD", p);
                }
                c.exec()
            }
            Err(e) => e,
        };
        log::error!("can't restart: {e}");
        // For a service manager to try.
        std::process::exit(1);
    }
}

/// The settings' part of the menu.
fn settings_menu(args: &Args, remote: bool) -> Vec<Item> {
    let mut out = Vec::new();
    for setting in settings::MENU {
        let Some(s) = setting else {
            out.push(Item::default());
            continue;
        };
        let now = s.current(args);
        let option = |value: &str, label: &str| Item {
            on: Some(value == now),
            ..Item::action(format!("{}={value}", s.flag), label)
        };
        let list = |items| Item {
            items,
            enabled: true,
            ..Item::info(s.label)
        };
        match &s.kind {
            Kind::Toggle(_) => {
                let on = now == "true";
                let mut item = Item {
                    on: Some(on),
                    ..Item::action(format!("{}={}", s.flag, !on), s.label)
                };
                if s.flag == VIEW_ONLY && !on && remote {
                    item.enabled = false;
                    item.label += " (not while a viewer is in control)";
                }
                out.push(item);
            }
            Kind::Pick { options, .. } => {
                let mut items: Vec<_> = options.iter().map(|(v, l)| option(v, l)).collect();
                if items.iter().all(|i| i.on != Some(true)) {
                    items.insert(0, option(&now, &format!("Custom ({now})")));
                }
                out.push(list(items));
            }
            #[cfg(target_os = "linux")]
            Kind::Monitor => {
                let found = monitors(std::path::Path::new("/sys/class/drm"));
                // Only a voxl that already picks one of several monitors can go to another
                // without asking the desktop for permission again.
                if found.len() > 1 && found.contains(&now) {
                    out.push(list(found.iter().map(|m| option(m, m)).collect()));
                }
            }
        }
    }
    out
}

/// The connected monitors, by connector ("DP-1").
#[cfg(target_os = "linux")]
fn monitors(drm: &std::path::Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(drm)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let status = std::fs::read_to_string(e.path().join("status"));
            status.is_ok_and(|s| s.trim() == "connected")
        })
        .filter_map(|e| Some(e.file_name().to_str()?.split_once('-')?.1.to_string()))
        .collect();
    found.sort();
    found.dedup();
    found
}

/// `voxl tray-helper`.
pub fn helper() -> ! {
    helper::run(|line: &str| serde_json::from_str::<Menu>(line).ok())
}

/// Reads menus until voxl is gone, and then ends this process.
fn read_menus(parse: impl Fn(&str) -> Option<Menu>, mut show: impl FnMut(Menu)) -> ! {
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if let Some(menu) = parse(&line) {
            show(menu);
        }
    }
    std::process::exit(0)
}

/// Tells voxl what was picked.
fn tell(id: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{id}").and_then(|()| out.flush());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(given: &[(&str, &str)]) -> Args {
        given
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn entry<'a>(menu: &'a [Item], id: &str) -> &'a Item {
        let mut all = menu.iter().flat_map(|i| std::iter::once(i).chain(&i.items));
        all.find(|i| i.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
    }

    #[test]
    fn ticks_what_applies() {
        let menu = settings_menu(
            &args(&[("framerate", "144"), ("crf", "20"), ("quic", "0")]),
            false,
        );
        assert_eq!(entry(&menu, "framerate=144").on, Some(true));
        assert_eq!(entry(&menu, "framerate=60").on, Some(false));
        let custom = entry(&menu, "crf=20");
        assert_eq!(
            (custom.on, custom.label.as_str()),
            (Some(true), "Custom (20)")
        );
        // A tick's id is what it changes to.
        assert_eq!(entry(&menu, "quic=true").on, Some(false));
        assert_eq!(entry(&menu, "audio-enabled=false").on, Some(true));
        for i in menu.iter().filter(|i| !i.items.is_empty()) {
            assert_eq!(
                i.items.iter().filter(|o| o.on == Some(true)).count(),
                1,
                "{}",
                i.label
            );
        }
    }

    #[test]
    fn a_viewer_cannot_lock_themselves_out() {
        assert!(!entry(&settings_menu(&args(&[]), true), "read-only=true").enabled);
        assert!(entry(&settings_menu(&args(&[]), false), "read-only=true").enabled);
        // But anybody may end it.
        let on = settings_menu(&args(&[("read-only", "true")]), true);
        assert!(entry(&on, "read-only=false").enabled);
    }

    #[test]
    fn menus_survive_the_way_to_the_helper() {
        let menu = Menu {
            tip: "×".into(),
            items: settings_menu(&args(&[]), false),
        };
        let line = serde_json::to_string(&menu).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(serde_json::from_str::<Menu>(&line).unwrap(), menu);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lists_connected_monitors() {
        let dir = std::env::temp_dir().join(format!("voxl-drm-{}", std::process::id()));
        for (name, status) in [
            ("card1-HDMI-A-1", "connected\n"),
            ("card1-DP-2", "disconnected\n"),
            ("card0-DP-4", "connected\n"),
        ] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("status"), status).unwrap();
        }
        std::fs::create_dir_all(dir.join("card1")).unwrap();
        let found = monitors(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, ["DP-4", "HDMI-A-1"]);
    }

    #[test]
    fn finds_itself_after_an_update() {
        assert_eq!(
            program("/a/voxl (deleted)".into()),
            std::path::Path::new("/a/voxl")
        );
        assert_eq!(program("/a/voxl".into()), std::path::Path::new("/a/voxl"));
    }
}
