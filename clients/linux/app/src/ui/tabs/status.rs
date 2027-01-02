//! Title bar and switcher always pair the colour with a description.

use crate::session::Session;
use gtk::prelude::*;
use voxl_client_core::connection::ConnectionState;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Status {
    pub label: &'static str,
    color: &'static str,
}

impl Status {
    /// Not open, and voxl answers.
    pub const AVAILABLE: Self = Self {
        label: "Available",
        color: "#2da44e",
    };

    pub fn of(session: Option<&Session>) -> Self {
        Self::of_state(&session.map(Session::state).unwrap_or_default())
    }

    pub fn of_state(state: &ConnectionState) -> Self {
        use ConnectionState::*;
        let (label, color) = match state {
            Disconnected => ("Not Connected", "#929292"),
            Connecting => ("Connecting…", "#e5b012"),
            Connected => ("Connected", "#2da44e"),
            Reconnecting => ("Reconnecting…", "#e5b012"),
            Unreachable => ("Not Responding", "#929292"),
            NotRunning => ("voxl Not Running", "#929292"),
            WrongPassword => ("Password Needed", "#ed750e"),
            UnknownCertificate(_) => ("Certificate Changed", "#ed750e"),
            PasswordUnavailable(_) => ("Password Unavailable", "#ed750e"),
            Refused(_) => ("Connection Refused", "#ed750e"),
        };
        Self { label, color }
    }

    pub fn show(self, dot: &gtk::Label) {
        dot.set_markup(&format!(r#"<span foreground="{}">●</span>"#, self.color));
        dot.set_tooltip_text(Some(self.label));
    }
}
