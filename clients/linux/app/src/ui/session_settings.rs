//! The session settings window: everything about one machine's connection.
//! Mirrors web/src/client/settings.ts.

mod devices;
mod stats;

use crate::{model::AppModel, session::Session};
use adw::prelude::*;
use std::rc::Rc;

pub fn present(model: &Rc<AppModel>, parent: &gtk::Widget, session: &Rc<Session>) {
    let dialog = adw::PreferencesDialog::builder()
        .title(format!("Settings for “{}”", session.machine().name))
        .build();
    dialog.add(&devices::page(model, session));
    dialog.add(&stats::page(model, session));
    dialog.present(Some(parent));
}
