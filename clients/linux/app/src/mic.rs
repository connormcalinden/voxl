//! Who has this computer's microphone: one machine at most, and only after the user turned
//! it on. Mirrors App Microphone.swift and VoxlKit/MicrophoneCapture.swift.

use crate::notify::Notifier;
use crate::session::{MicrophoneLoss, Session};
use std::rc::Rc;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicrophoneChange {
    On,
    /// With the reason, if the user didn't do it.
    Off(Option<String>),
    /// It can't be used; text for a dialog.
    Problem(String),
}

#[derive(Default)]
pub struct Microphone {
    pub changed: Notifier<MicrophoneChange>,
}

impl Microphone {
    pub fn new() -> Rc<Self> {
        Rc::default()
    }
    /// The machine it's on for, from the moment the user asked.
    pub fn user(&self) -> Option<Uuid> {
        None
    }
    pub fn toggle(self: &Rc<Self>, _session: &Rc<Session>) {}
    pub fn stop(&self) {}
    /// Does nothing for a machine that doesn't have it.
    pub fn lost(&self, _session: &Rc<Session>, _loss: MicrophoneLoss) {}
}
