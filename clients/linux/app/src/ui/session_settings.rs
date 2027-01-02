//! The session settings window: everything about one machine's connection.
//! Mirrors web/src/client/settings.ts.

mod devices;
mod display;
mod machines;
mod stats;

use crate::{model::AppModel, session::Session, settings};
use adw::prelude::*;
use std::rc::Rc;
use voxl_client_core::protocol::Command;

pub fn present(model: &Rc<AppModel>, parent: &gtk::Widget, session: &Rc<Session>) {
    let dialog = adw::PreferencesDialog::builder()
        .title(format!("Settings for “{}”", session.machine().name))
        .content_width(680)
        .content_height(640)
        .build();
    dialog.add(&display::page(model, session));
    let devices = devices::page(model, session);
    devices.set_title("Devices");
    dialog.add(&devices);
    let connection = stats::page(model, session);
    connection.add(&options(model, session, &dialog));
    dialog.add(&connection);
    dialog.add(&machines::page(model, session));
    dialog.present(Some(parent));
}

fn options(
    model: &Rc<AppModel>,
    session: &Rc<Session>,
    dialog: &adw::PreferencesDialog,
) -> adw::PreferencesGroup {
    let saved = settings::session();
    let group = adw::PreferencesGroup::builder().title("Options").build();
    let direct = adw::SwitchRow::builder()
        .title("Direct Connection")
        .subtitle(
            "Video and sound go over UDP where possible, which copes better with lost packets",
        )
        .active(!saved.direct_off)
        .build();
    let all = model.clone();
    direct.connect_active_notify(move |row| {
        let on = row.is_active();
        settings::change_session(|s| s.direct_off = !on);
        all.set_direct(on);
    });
    group.add(&direct);
    let overlay = adw::SwitchRow::builder()
        .title("Show Statistics Over the Desktop")
        .active(saved.show_stats)
        .build();
    overlay.connect_active_notify(|row| {
        let on = row.is_active();
        settings::change_session(|s| s.show_stats = on);
        crate::stats::refresh_overlays();
    });
    group.add(&overlay);

    let release = adw::ActionRow::builder()
        .title("Release Keys and Buttons")
        .subtitle("If a key or mouse button seems stuck on the other machine")
        .build();
    let button = gtk::Button::builder()
        .label("Release")
        .valign(gtk::Align::Center)
        .build();
    let (s, weak) = (session.clone(), dialog.downgrade());
    button.connect_clicked(move |_| {
        s.input.release_all();
        s.send(Command::ReleaseAll);
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });
    release.add_suffix(&button);
    release.set_visible(session.hello().is_some_and(|h| !h.read_only));
    group.add(&release);
    group
}
