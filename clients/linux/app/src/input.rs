//! Mouse, scrolling and keyboard for one machine. Mirrors the input side of StreamView.swift.

use crate::session::Session;
use std::rc::Rc;

#[derive(Default)]
pub struct Input {}

impl Input {
    /// Adds the event controllers to `session.view.widget()`. Keep only a `Weak` of it.
    pub fn attach(&self, _session: &Rc<Session>) {}
    /// Lets go of what this view holds down. Sends nothing if that's nothing.
    pub fn release_all(&self) {}
}
