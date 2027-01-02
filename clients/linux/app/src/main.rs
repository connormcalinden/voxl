//! voxl for Linux. `voxl-client-core` has everything without a user interface.

mod audio;
mod camera;
mod clipboard;
mod display;
mod drop;
mod input;
mod mic;
mod model;
mod notify;
mod secrets;
mod session;
mod settings;
mod stats;
mod transfers;
mod tray;
mod ui;
mod video;

use adw::prelude::*;
use gtk::{gio, glib};

pub const APP_ID: &str = "dev.voxl.Client";

fn main() -> glib::ExitCode {
    // A package check must also work without a display or an existing session.
    if std::env::args_os().skip(1).eq(["--version"]) {
        println!("voxl-client {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
    }
    // GTK can sample the desktop GL texture directly with its GL renderer.
    // The Vulkan path may download and upload the entire picture every paint.
    if std::env::var_os("GSK_RENDERER").is_none() {
        // Before GTK, logging or any worker threads have started.
        unsafe { std::env::set_var("GSK_RENDERER", "gl") };
    }
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,voxl_client=info"),
    )
    .init();
    glib::set_application_name("voxl");
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    app.add_main_option(
        "show-all",
        glib::Char(0),
        glib::OptionFlags::NONE,
        glib::OptionArg::None,
        "Show All Machines",
        None,
    );
    app.connect_activate(ui::window::activate);
    // The desktop action also works when the main window is already open.
    app.connect_command_line(|app, line| {
        app.activate();
        if line.options_dict().contains("show-all") {
            app.activate_action("overview", None);
        }
        glib::ExitCode::SUCCESS
    });
    let status = app.run();
    settings::flush();
    video::decoder::shutdown();
    status
}
