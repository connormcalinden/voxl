//! Camera and microphone: which ones, a local test, and turning them on.

use crate::{model::AppModel, session::Session};
use std::rc::Rc;

pub(super) fn page(_model: &Rc<AppModel>, _session: &Rc<Session>) -> adw::PreferencesPage {
    adw::PreferencesPage::builder()
        .title("Camera & Sound")
        .icon_name("camera-web-symbolic")
        .build()
}
