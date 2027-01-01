//! The main window, windows of their own, actions and shortcuts. Mirrors VoxlApp.swift and
//! Window/{MainWindow,TitleBar}.swift.

use crate::{model::AppModel, secrets, settings, tray::Tray};
use adw::prelude::*;
use voxl_client_core::library::MachineStore;

/// The shortcuts reserved while a machine has the keyboard. Input can activate these
/// detailed action names on the stream widget, without a parameter. Other entry points
/// (tray, switcher, overview) use app.show-machine with a UUID string, app.show for the
/// main window, app.add for its editor and app.overview to open the overview.
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("win.tab-1", "1"),
    ("win.tab-2", "2"),
    ("win.tab-3", "3"),
    ("win.tab-4", "4"),
    ("win.tab-5", "5"),
    ("win.tab-6", "6"),
    ("win.tab-7", "7"),
    ("win.tab-8", "8"),
    ("win.tab-9", "9"),
    ("win.previous-tab", "Left"),
    ("win.next-tab", "Right"),
    ("win.add", "t"),
    ("win.switcher", "k"),
    ("win.overview", "o"),
    ("win.files", "l"),
    ("win.microphone", "m"),
    ("win.sharpen", "u"),
    ("win.fullscreen", "f"),
    ("win.expand", "Return"),
    ("win.close-tab", "w"),
    ("win.keyboard", "Escape"),
    ("app.quit", "q"),
];

pub fn activate(app: &adw::Application) {
    if let Some(window) = app.active_window() {
        return window.present();
    }
    for (action, key) in SHORTCUTS {
        app.set_accels_for_action(action, &[&format!("<Control><Alt>{key}")]);
    }
    let quit = gtk::gio::SimpleAction::new("quit", None);
    let weak = app.downgrade();
    quit.connect_activate(move |_, _| {
        if let Some(app) = weak.upgrade() {
            app.quit();
        }
    });
    app.add_action(&quit);
    let model = AppModel::new(MachineStore::new(settings::directory()), secrets::open());
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&super::tabs::bar(&model));
    content.append(&super::machine_view::stack(&model));
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("voxl")
        .default_width(1280)
        .default_height(800)
        .content(&content)
        .build();
    model.restore();
    let tray = Tray::new(app, &model);
    window.connect_destroy(move |_| tray.apply());
    window.present();
}
