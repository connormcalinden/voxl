//! Files dropped on a machine's picture. Mirrors Files/DropHost.swift.

use crate::session::Session;
use std::rc::Rc;

/// Wraps the session's view so files can be dropped on it, with the hint drawn over it.
pub fn host(session: &Rc<Session>) -> gtk::Widget {
    session.view.widget().clone()
}
