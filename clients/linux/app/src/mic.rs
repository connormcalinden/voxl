//! Who has this computer's microphone: one machine at most, and only after the user turned
//! it on. Mirrors App Microphone.swift and VoxlKit/MicrophoneCapture.swift.

mod capture;
#[cfg(test)]
mod tests;

use crate::notify::Notifier;
use crate::session::{MicrophoneLoss, Session};
use bytes::Bytes;
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Instant;
use uuid::Uuid;
use voxl_client_core::{connection::Event, protocol::MICROPHONE, uplink::Uplink};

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
    fn packet(&mut self, packet: Bytes, at: Instant);
    fn attach(&mut self, _: &Session, _: &str) {}
    fn local(&self) -> bool {
        false
    }
}

struct Test;
impl Output for Test {
    fn enable(&self, _: bool) {}
    fn packet(&mut self, _: Bytes, _: Instant) {}
    fn local(&self) -> bool {
        true
    }
}

impl Output for Uplink {
    fn enable(&self, on: bool) {
        Uplink::enable(self, on);
    }
    fn packet(&mut self, packet: Bytes, at: Instant) {
        let mut data = Vec::with_capacity(packet.len() + 1);
        data.push(MICROPHONE);
        data.extend_from_slice(&packet);
        self.send(data.into(), at);
    }
    fn attach(&mut self, session: &Session, key: &str) {
        if let Some(password) = session.password() {
            Uplink::attach(self, session.machine(), password, key.into());
        }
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
    previous: Cell<Option<Uuid>>,
    used: Cell<Option<bool>>,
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
        self.active
            .borrow()
            .as_ref()
            .filter(|a| !a.output.local())
            .map(|a| a.owner.id)
    }

    /// The tab's on indicator only appears once the first packet is sent.
    pub fn sending_to(&self) -> Option<Uuid> {
        self.active
            .borrow()
            .as_ref()
            .filter(|a| a.on && !a.output.local())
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
        if self.testing(session.id) {
            self.stop()
        }
        let output = session
            .connection()
            .filter(|_| session.takes_microphone())
            .and_then(|c| Uplink::new(c, false, session.hello()?.media_sockets));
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
        if !output.local() {
            self.previous.set(None)
        }
        self.used.set(None);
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
                let (packet, at) = match packet {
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
                a.output.packet(packet, at);
                let local = a.output.local();
                drop(active);
                if first && !local {
                    mic.changed.emit(&MicrophoneChange::On);
                }
            }
        });
    }

    pub fn stop(&self) {
        self.stop_because(None);
    }

    fn stop_because(&self, reason: Option<String>) {
        let Some(was_on) = self.active.take().map(|a| a.on && !a.output.local()) else {
            return;
        };
        if was_on {
            self.changed.emit(&MicrophoneChange::Off(reason));
        } else {
            self.changed.emit(&MicrophoneChange::PendingChanged);
        }
    }

    /// Keys for a socket of its own, and pings that say whether an app there listens.
    pub fn server(&self, session: &Rc<Session>, event: &Event) {
        if !self.owns(&session.into()) {
            return;
        }
        let mut active = self.active.borrow_mut();
        let Some(a) = active.as_mut().filter(|a| a.on && !a.output.local()) else {
            return;
        };
        match event {
            Event::MediaKey { camera: false, key } => a.output.attach(session, key),
            Event::Ping(ping) => self.used.set(ping.microphone_used),
            _ => {}
        }
    }

    pub fn used(&self) -> Option<bool> {
        self.used.get()
    }
    pub fn level(&self) -> f64 {
        self.active.borrow().as_ref().map_or(0., |a| {
            a.input.level.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1000.
        })
    }
    pub fn testing(&self, id: Uuid) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|a| a.owner.id == id && a.output.local())
    }
    pub fn test(self: &Rc<Self>, session: &Rc<Session>) {
        if self.user().is_none() && session.takes_microphone() {
            self.toggle_for(session.into(), Some(Test), capture::start)
        }
    }

    /// The user doesn't want it on again after a reconnect.
    pub fn keep_off(&self, id: Uuid) {
        if self.was_sharing(id) {
            self.previous.set(None);
        }
    }
    pub fn was_sharing(&self, id: Uuid) -> bool {
        self.previous.get() == Some(id)
    }
    pub fn resume(self: &Rc<Self>, session: &Rc<Session>) {
        if self.was_sharing(session.id) && self.user().is_none() {
            self.toggle(session)
        }
    }

    /// Does nothing for a machine that doesn't have it.
    pub fn lost(&self, session: &Rc<Session>, loss: MicrophoneLoss) {
        if loss == MicrophoneLoss::Closed && self.was_sharing(session.id) {
            self.previous.set(None)
        }
        if self.owns(&session.into()) {
            if loss == MicrophoneLoss::Disconnected && self.sending_to() == Some(session.id) {
                self.previous.set(Some(session.id))
            }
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
