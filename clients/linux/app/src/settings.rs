//! The app's own settings: a JSON file beside the machine list.

use gtk::glib;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use uuid::Uuid;

/// `$XDG_CONFIG_HOME/voxl-client`. Never the server's `voxl` folder.
pub fn directory() -> PathBuf {
    glib::user_config_dir().join("voxl-client")
}

#[derive(Serialize)]
struct Settings {
    tray: bool,
    sharpening: BTreeSet<Uuid>,
}

static SETTINGS: LazyLock<Mutex<Settings>> =
    LazyLock::new(|| Mutex::new(Settings::load(&directory())));

impl Settings {
    fn load(directory: &Path) -> Self {
        // Keep what can be read, even if another setting or one machine id is damaged.
        let json: Value = fs::read(directory.join("settings.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        Self {
            tray: json["tray"].as_bool().unwrap_or(true),
            sharpening: json["sharpening"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str()?.parse().ok())
                .collect(),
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
        if change(&mut settings)
            && let Err(e) = settings.write(&directory())
        {
            log::error!("couldn’t save settings: {e}");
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

pub fn forget(machine: Uuid) {
    set_sharpening(machine, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_valid_settings_and_replaces_damaged_files() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir)?;
        let file = dir.join("settings.json");
        let id = Uuid::new_v4();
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
