//! Text and PNG images between this desktop and the machine in front. Mirrors the clipboard
//! side of StreamView.swift; the policy is core's `clipboard`.

use crate::session::Session;
use std::rc::Rc;

#[derive(Default)]
pub struct ClipboardBridge {}

impl ClipboardBridge {
    /// Keep only a `Weak` of the session.
    pub fn attach(&self, _session: &Rc<Session>) {}
    pub fn receive_text(&self, _text: String) {}
    pub fn receive_image(&self, _png: bytes::Bytes) {}
    /// Sends the local clipboard, then presses the remote's paste shortcut. For `input`.
    pub fn paste(&self, _shift: bool) {}
    pub fn reset(&self) {}
}
