//! Title bar and switcher always pair the colour with a description.

use crate::session::Session;
use gtk::prelude::*;
use voxl_client_core::connection::ConnectionState;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Status {
    pub label: &'static str,
    class: &'static str,
}

impl Status {
    pub fn of(session: Option<&Session>) -> Self {
        use ConnectionState::*;
        let (label, class) = match session.map(Session::state).unwrap_or_default() {
            Disconnected => ("Not Connected", "dim-label"),
            Connecting => ("Connecting…", "warning"),
            Connected => ("Connected", "success"),
            Reconnecting => ("Reconnecting…", "warning"),
            Unreachable => ("Not Responding", "dim-label"),
            NotRunning => ("voxl Not Running", "dim-label"),
            WrongPassword => ("Password Needed", "error"),
            UnknownCertificate(_) => ("Certificate Changed", "error"),
            PasswordUnavailable(_) => ("Password Unavailable", "error"),
            Refused(_) => ("Connection Refused", "error"),
        };
        Self { label, class }
    }

    pub fn show(self, dot: &gtk::Label) {
        if !dot.has_css_class(self.class) {
            dot.set_css_classes(&[self.class]);
        }
        dot.set_tooltip_text(Some(self.label));
    }
}
