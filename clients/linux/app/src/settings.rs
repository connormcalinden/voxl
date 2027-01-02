//! The app's own settings: a JSON file beside the machine list.

use gtk::{gio, glib};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use uuid::Uuid;

/// `$XDG_CONFIG_HOME/voxl-client`. Never the server's `voxl` folder.
pub fn directory() -> PathBuf {
    glib::user_config_dir().join("voxl-client")
}

#[derive(Clone, Serialize)]
struct Settings {
    tray: bool,
    reopen_tabs: bool,
    sharpening: BTreeSet<Uuid>,
    #[serde(flatten)]
    session: SessionSettings,
}

/// What the session settings window changes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SessionSettings {
    /// PipeWire node names; None for the system's default.
    pub microphone: Option<String>,
    pub camera: Option<String>,
    /// Lines: 480, 720 or 1080; 0 for 720.
    pub camera_height: u32,
    pub show_stats: bool,
    /// Keep video and sound off UDP.
    pub direct_off: bool,
    /// By machine: frames per second, if not the screen's own.
    pub frame_rate: BTreeMap<Uuid, u32>,
    /// By machine: percent of this window's size, if not what the machine prefers.
    pub scale: BTreeMap<Uuid, u32>,
}

static SETTINGS: LazyLock<Mutex<Settings>> =
    LazyLock::new(|| Mutex::new(Settings::load(&directory())));

static PENDING: Mutex<Option<Settings>> = Mutex::new(None);

/// Serialize writes and drain the newest snapshot on exit, even if a worker
/// hasn't started yet. Reads and changes never take the disk lock.
pub fn flush() {
    static DISK: Mutex<()> = Mutex::new(());
    let _disk = DISK.lock();
    let snapshot = PENDING.lock().take();
    if let Some(settings) = snapshot
        && let Err(e) = settings.write(&directory())
    {
        log::error!("couldn’t save settings: {e}");
    }
}

impl Settings {
    fn read(directory: &Path) -> Option<Value> {
        // A named pipe in place of the file mustn't block application startup.
        const LIMIT: u64 = 16 << 20;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(directory.join("settings.json"))
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut data = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut data).ok()?;
        if data.len() as u64 > LIMIT {
            return None;
        }
        serde_json::from_slice(&data).ok()
    }

    fn load(directory: &Path) -> Self {
        // Keep what can be read, even if another setting or one machine id is damaged.
        let json = Self::read(directory).unwrap_or_default();
        Self {
            tray: json["tray"].as_bool().unwrap_or(true),
            reopen_tabs: json["reopen_tabs"].as_bool().unwrap_or(false),
            sharpening: json["sharpening"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str()?.parse().ok())
                .collect(),
            session: serde_json::from_value(json).unwrap_or_default(),
        }
    }

    fn write(&self, directory: &Path) -> Result<(), Box<dyn std::error::Error>> {
        fs::create_dir_all(directory)?;
        glib::file_set_contents_full(
            directory.join("settings.json"),
            &serde_json::to_vec_pretty(self)?,
            glib::FileSetContentsFlags::CONSISTENT,
            0o600,
        )?;
        Ok(())
    }

    fn update(change: impl FnOnce(&mut Self) -> bool) {
        let mut settings = SETTINGS.lock();
        if change(&mut settings) && PENDING.lock().replace(settings.clone()).is_none() {
            gio::spawn_blocking(flush);
        }
    }
}

pub fn sharpening(machine: Uuid) -> bool {
    SETTINGS.lock().sharpening.contains(&machine)
}

pub fn set_sharpening(machine: Uuid, on: bool) {
    Settings::update(|settings| {
        if on {
            settings.sharpening.insert(machine)
        } else {
            settings.sharpening.remove(&machine)
        }
    });
}

/// Whether the tray icon keeps the app running after the last window closes.
pub fn tray() -> bool {
    SETTINGS.lock().tray
}

pub fn set_tray(on: bool) {
    Settings::update(|settings| std::mem::replace(&mut settings.tray, on) != on);
}

/// Connect to the machines of the last time at start, instead of showing all to choose from.
pub fn reopen_tabs() -> bool {
    SETTINGS.lock().reopen_tabs
}

pub fn set_reopen_tabs(on: bool) {
    Settings::update(|settings| std::mem::replace(&mut settings.reopen_tabs, on) != on);
}

pub fn session() -> SessionSettings {
    SETTINGS.lock().session.clone()
}

pub fn change_session(change: impl FnOnce(&mut SessionSettings)) {
    Settings::update(|settings| {
        let before = settings.session.clone();
        change(&mut settings.session);
        settings.session != before
    });
}

pub fn forget(machine: Uuid) {
    set_sharpening(machine, false);
    change_session(|s| {
        s.frame_rate.remove(&machine);
        s.scale.remove(&machine);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "run only under ./test-desktop.sh"]
    fn quit_saves_the_last_toggle() {
        let root = std::env::var("VOXL_TEST_ROOT").expect("private desktop");
        assert!(!root.is_empty());
        assert_eq!(std::env::var("HOME").as_deref(), Ok(root.as_str()));
        assert_eq!(directory(), Path::new(&root).join("config/voxl-client"));
        let id = Uuid::new_v4();
        for i in 0..100 {
            set_sharpening(id, i % 2 == 0);
            set_tray(i % 2 == 0);
        }
        set_sharpening(id, true);
        flush();
        let saved = Settings::load(&directory());
        assert!(!saved.tray);
        assert!(saved.sharpening.contains(&id));
    }

    #[test]
    fn recovers_valid_settings_and_replaces_damaged_files() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir)?;
        let file = dir.join("settings.json");
        let id = Uuid::new_v4();
        let other = dir.join("other.json");
        fs::write(&other, b"{}")?;
        std::os::unix::fs::symlink(&other, &file)?;
        assert!(Settings::read(&dir).is_none());
        fs::remove_file(&file)?;
        fs::remove_file(other)?;
        fs::write(&file, b"{")?;
        let defaults = Settings::load(&dir);
        assert!(defaults.tray && defaults.sharpening.is_empty());

        fs::write(
            &file,
            format!(r#"{{"tray":"bad","sharpening":["bad","{id}",42]}}"#),
        )?;
        let mut settings = Settings::load(&dir);
        assert!(settings.tray);
        assert_eq!(settings.sharpening, BTreeSet::from([id]));
        settings.tray = false;
        settings.write(&dir).expect("save settings");
        let saved = Settings::load(&dir);
        assert!(!saved.tray);
        assert_eq!(saved.sharpening, settings.sharpening);
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        fs::remove_dir_all(dir)
    }
}
