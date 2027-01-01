//! Who has this computer's microphone: one machine at most, and only after the user turned
//! it on. Mirrors App Microphone.swift and VoxlKit/MicrophoneCapture.swift.

mod capture;
#[cfg(test)]
mod tests;

use crate::notify::Notifier;
use crate::session::{MicrophoneLoss, Session};
use bytes::Bytes;
use gtk::{gio, glib};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use uuid::Uuid;
use voxl_client_core::connection::{Connection, Event};
use voxl_client_core::protocol::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicrophoneChange {
    /// Refresh the stop action while waiting for input, without an on/off notice.
    PendingChanged,
    On,
    /// With the reason, if the user didn't do it.
    Off(Option<String>),
    /// It can't be used; text for a dialog.
    Problem(String),
}

/// A tab closed and reopened has the same machine ID but a new session.
struct Owner {
    id: Uuid,
    session: Weak<Session>,
}

impl From<&Rc<Session>> for Owner {
    fn from(session: &Rc<Session>) -> Self {
        Self {
            id: session.id,
            session: Rc::downgrade(session),
        }
    }
}

trait Output {
    fn enable(&self, on: bool);
    fn packet(&self, packet: Bytes);
}

impl Output for Connection {
    fn enable(&self, on: bool) {
        self.send(Command::Microphone(on));
    }
    fn packet(&self, packet: Bytes) {
        self.send_microphone(packet);
    }
}

struct Active {
    owner: Owner,
    output: Box<dyn Output>,
    input: capture::Input,
    /// We have told the machine. Until then, turning it off needs no notice.
    on: bool,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.input.stop();
        if self.on {
            self.output.enable(false);
        }
    }
}

#[derive(Default)]
pub struct Microphone {
    pub changed: Notifier<MicrophoneChange>,
    active: RefCell<Option<Active>>,
    sleep: RefCell<Option<gio::SignalSubscription>>,
}

impl Microphone {
    pub fn new() -> Rc<Self> {
        let mic = Rc::new(Self::default());
        let weak = Rc::downgrade(&mic);
        gio::bus_get(gio::BusType::System, gio::Cancellable::NONE, move |bus| {
            let Some(mic) = weak.upgrade() else { return };
            let Ok(bus) = bus else {
                log::warn!("Couldn’t watch for system sleep on the system bus");
                return;
            };
            let subscription = bus.subscribe_to_signal(
                Some("org.freedesktop.login1"),
                Some("org.freedesktop.login1.Manager"),
                Some("PrepareForSleep"),
                Some("/org/freedesktop/login1"),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some(mic) = weak.upgrade() {
                        mic.prepare_for_sleep(signal.parameters);
                    }
                },
            );
            *mic.sleep.borrow_mut() = Some(subscription);
        });
        mic
    }

    fn prepare_for_sleep(&self, parameters: &glib::Variant) {
        if parameters.get::<(bool,)>() == Some((true,)) {
            self.stop();
        }
    }

    /// The machine it's on for, from the moment the user asked.
    pub fn user(&self) -> Option<Uuid> {
        self.active.borrow().as_ref().map(|a| a.owner.id)
    }

    /// The tab's on indicator only appears once the first packet is sent.
    pub fn sending_to(&self) -> Option<Uuid> {
        self.active
            .borrow()
            .as_ref()
            .filter(|a| a.on)
            .map(|a| a.owner.id)
    }

    fn owns(&self, owner: &Owner) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|a| a.owner.id == owner.id && a.owner.session.ptr_eq(&owner.session))
    }

    pub fn toggle(self: &Rc<Self>, session: &Rc<Session>) {
        // Keep this connection even if the session gets a different one meanwhile.
        let output = session.connection().filter(|_| session.takes_microphone());
        self.toggle_for(session.into(), output, capture::start);
    }

    fn toggle_for(
        self: &Rc<Self>,
        owner: Owner,
        output: Option<impl Output + 'static>,
        open: impl FnOnce() -> capture::Input,
    ) {
        if self.owns(&owner) {
            return self.stop();
        }
        let Some(output) = output else { return };
        self.stop();
        let input = open();
        let packets = input.packets.clone();
        *self.active.borrow_mut() = Some(Active {
            owner,
            output: Box::new(output),
            input,
            on: false,
        });
        self.changed.emit(&MicrophoneChange::PendingChanged);

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            loop {
                let packet = packets
                    .recv()
                    .await
                    .unwrap_or_else(|_| Err("The microphone stopped working.".into()));
                let Some(mic) = weak.upgrade() else { return };
                // Even for the same tab, the old device may still have sound on its way.
                let mut active = mic.active.borrow_mut();
                let Some(a) = active
                    .as_mut()
                    .filter(|a| a.input.packets.same_channel(&packets))
                else {
                    return;
                };
                let packet = match packet {
                    Ok(packet) => packet,
                    Err(reason) => {
                        drop(active);
                        mic.stop();
                        mic.changed.emit(&MicrophoneChange::Problem(reason));
                        return;
                    }
                };
                let first = !a.on;
                if first {
                    a.output.enable(true);
                    a.on = true;
                }
                a.output.packet(packet);
                drop(active);
                if first {
                    mic.changed.emit(&MicrophoneChange::On);
                }
            }
        });
    }

    pub fn stop(&self) {
        self.stop_because(None);
    }

    fn stop_because(&self, reason: Option<String>) {
        let Some(was_on) = self.active.take().map(|a| a.on) else {
            return;
        };
        if was_on {
            self.changed.emit(&MicrophoneChange::Off(reason));
        } else {
            self.changed.emit(&MicrophoneChange::PendingChanged);
        }
    }

    /// Keys for a socket of its own, and pings that say whether an app there listens.
    pub fn server(&self, _session: &Rc<Session>, _event: &Event) {}

    /// Does nothing for a machine that doesn't have it.
    pub fn lost(&self, session: &Rc<Session>, loss: MicrophoneLoss) {
        if self.owns(&session.into()) {
            self.lost_by(&session.machine().name, loss);
        }
    }

    fn lost_by(&self, name: &str, loss: MicrophoneLoss) {
        self.stop_because(match loss {
            MicrophoneLoss::Closed => None,
            MicrophoneLoss::Disconnected => Some(format!("“{name}” disconnected")),
            MicrophoneLoss::Taken => Some(format!("another device took over on “{name}”")),
        });
    }
}
