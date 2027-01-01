//! What the connection does, where the delay is, and "Copy for AI".

use crate::{model::AppModel, session::Session};
use std::rc::Rc;

pub(super) fn page(_model: &Rc<AppModel>, _session: &Rc<Session>) -> adw::PreferencesPage {
    adw::PreferencesPage::builder()
        .title("Connection")
        .icon_name("network-transmit-receive-symbolic")
        .build()
}
