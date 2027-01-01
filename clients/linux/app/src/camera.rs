mod codec;
mod sources;
pub use sources::sources;
// Who has this computer's camera: one machine at most, and only after the user turned it on.
// Mirrors web/src/client/camera.ts.

use crate::notify::Notifier;
use crate::session::{MicrophoneLoss, Session};
use std::rc::Rc;
use uuid::Uuid;
use voxl_client_core::connection::Event;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CameraChange {
    /// Refresh the stop action and the settings, without an on/off notice.
    Updated,
    On,
    /// With the reason, if the user didn't do it.
    Off(Option<String>),
    /// It can't be used; text for a dialog.
    Problem(String),
}

#[derive(Default)]
pub struct Camera {
    pub changed: Notifier<CameraChange>,
}

impl Camera {
    pub fn new() -> Rc<Self> {
        Rc::default()
    }

    /// The machine it's on for, from the moment the user asked.
    pub fn user(&self) -> Option<Uuid> {
        None
    }

    /// The machine has it.
    pub fn sending_to(&self) -> Option<Uuid> {
        None
    }

    pub fn toggle(self: &Rc<Self>, _session: &Rc<Session>) {}

    pub fn stop(&self) {}

    pub fn server(&self, _session: &Rc<Session>, _event: &Event) {}

    /// Does nothing for a machine that doesn't have it.
    pub fn lost(&self, _session: &Rc<Session>, _loss: MicrophoneLoss) {}
}
