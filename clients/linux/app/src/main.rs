//! voxl for Linux. `voxl-client-core` has everything without a user interface.

mod audio;
mod clipboard;
mod drop;
mod input;
mod mic;
mod model;
mod notify;
mod secrets;
mod session;
mod settings;
mod transfers;
mod tray;
mod ui;
mod video;

use adw::prelude::*;

pub const APP_ID: &str = "dev.voxl.Client";

fn main() -> gtk::glib::ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(ui::window::activate);
    app.run()
}
