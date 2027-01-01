//! The main window, windows of their own, actions and shortcuts. Mirrors VoxlApp.swift and
//! Window/{MainWindow,TitleBar}.swift.

use crate::{model::AppModel, secrets, settings, tray::Tray};
use adw::prelude::*;
use voxl_client_core::library::MachineStore;

pub fn activate(app: &adw::Application) {
    if let Some(window) = app.active_window() {
        return window.present();
    }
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
