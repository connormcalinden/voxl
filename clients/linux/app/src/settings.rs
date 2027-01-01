//! The app's own settings: a JSON file beside the machine list.

use std::path::PathBuf;
use uuid::Uuid;

/// `$XDG_CONFIG_HOME/voxl-client`. Never the server's `voxl` folder.
pub fn directory() -> PathBuf {
    gtk::glib::user_config_dir().join("voxl-client")
}
pub fn sharpening(_machine: Uuid) -> bool {
    false
}
pub fn set_sharpening(_machine: Uuid, _on: bool) {}
/// Whether the tray icon keeps the app running after the last window closes.
pub fn tray() -> bool {
    true
}
pub fn set_tray(_on: bool) {}
pub fn forget(_machine: Uuid) {}
