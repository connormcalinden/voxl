//! Who has this computer's camera. Mirrors web/src/client/camera.ts.
mod capture;
mod codec;
mod sources;
pub use sources::sources;

use capture::{Control, Update};
use gtk::{gio, glib};
use parking_lot::Mutex;
use std::{
    cell::{Cell, RefCell},
    rc::Weak,
    sync::Arc,
};
use voxl_client_core::uplink::Uplink;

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

struct Active {
    id: Uuid,
    session: Weak<Session>,
    link: Option<Uplink>,
    control: Arc<Mutex<Control>>,
    updates: async_channel::Receiver<Update>,
    on: bool,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.updates.close();
        if self.on
            && let Some(link) = &self.link
        {
            link.enable(false)
        }
    }
}

#[derive(Default)]
pub struct Camera {
    pub changed: Notifier<CameraChange>,
    active: RefCell<Option<Active>>,
    previous: Cell<Option<Uuid>>,
    sleep: RefCell<Option<gio::SignalSubscription>>,
}

impl Camera {
    pub fn new() -> Rc<Self> {
        let camera = Rc::new(Self::default());
        let weak = Rc::downgrade(&camera);
        gio::bus_get(gio::BusType::System, gio::Cancellable::NONE, move |bus| {
            let (Ok(bus), Some(camera)) = (bus, weak.upgrade()) else {
                return;
            };
            *camera.sleep.borrow_mut() = Some(bus.subscribe_to_signal(
                Some("org.freedesktop.login1"),
                Some("org.freedesktop.login1.Manager"),
                Some("PrepareForSleep"),
                Some("/org/freedesktop/login1"),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if signal.parameters.get::<(bool,)>() == Some((true,))
                        && let Some(camera) = weak.upgrade()
                    {
                        camera.stop()
                    }
                },
            ));
        });
        camera
    }

    pub fn user(&self) -> Option<Uuid> {
        self.active
            .borrow()
            .as_ref()
            .filter(|a| a.link.is_some())
            .map(|a| a.id)
    }

    pub fn sending_to(&self) -> Option<Uuid> {
        self.active
            .borrow()
            .as_ref()
            .filter(|a| a.on && a.link.is_some())
            .map(|a| a.id)
    }

    pub fn used(&self) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|a| a.control.lock().want)
    }

    pub fn testing(&self, id: Uuid) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|a| a.id == id && a.link.is_none())
    }

    pub fn preview(&self, id: Uuid) -> Option<codec::Preview> {
        let active = self.active.borrow();
        let a = active.as_ref().filter(|a| a.id == id)?;
        let mut state = a.control.lock();
        state.preview = true;
        state.image.take()
    }

    pub fn test(self: &Rc<Self>, s: &Rc<Session>) {
        if self.testing(s.id) {
            self.stop()
        } else if self.user().is_none() {
            self.start(s, true)
        }
    }

    pub fn toggle(self: &Rc<Self>, s: &Rc<Session>) {
        if self.user() == Some(s.id) {
            self.stop()
        } else {
            self.start(s, false)
        }
    }

    fn start(self: &Rc<Self>, s: &Rc<Session>, test: bool) {
        let Some(hello) = s.hello().filter(|_| s.takes_camera()) else {
            return;
        };
        let Some(mut c) = hello.camera else { return };
        let link = if test {
            None
        } else {
            let Some(link) = s
                .connection()
                .and_then(|conn| Uplink::new(conn, true, hello.media_sockets))
            else {
                return;
            };
            self.previous.set(None);
            Some(link)
        };
        self.stop();
        let settings = crate::settings::session();
        if c.flexible {
            (c.width, c.height) = match settings.camera_height {
                480 => (854, 480),
                1080 => (1920, 1080),
                _ => (1280, 720),
            };
        }
        let control = Arc::new(Mutex::new(Control {
            quality: link.as_ref().map_or(1., Uplink::quality),
            ..Control::default()
        }));
        let (tx, updates) = async_channel::bounded(2);
        *self.active.borrow_mut() = Some(Active {
            id: s.id,
            session: Rc::downgrade(s),
            link,
            control: control.clone(),
            updates: updates.clone(),
            on: false,
        });
        self.changed.emit(&CameraChange::Updated);
        let worker = std::thread::Builder::new()
            .name("voxl-camera".into())
            .spawn(move || {
                if let Err(e) = capture::run(c, settings.camera, test, control, tx.clone()) {
                    let _ = tx.force_send(Update::Error(e));
                }
            });
        if worker.is_err() {
            self.stop();
            self.changed.emit(&CameraChange::Problem(
                "Couldn’t start the camera thread.".into(),
            ));
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            loop {
                let event = updates
                    .recv()
                    .await
                    .unwrap_or(Update::Error("Camera disconnected."));
                let Some(camera) = weak.upgrade() else { return };
                let mut active = camera.active.borrow_mut();
                let Some(a) = active.as_mut().filter(|a| a.updates.same_channel(&updates)) else {
                    return;
                };
                match event {
                    Update::Ready => {
                        a.on = true;
                        if let Some(link) = &a.link {
                            link.enable(true);
                            drop(active);
                            camera.changed.emit(&CameraChange::On);
                        }
                    }
                    Update::Frame(data, at, generation) => {
                        let Some(link) = &mut a.link else { continue };
                        let mut state = a.control.lock();
                        if !state.want || state.generation != generation {
                            continue;
                        }
                        link.send(data, at);
                        state.key |= link.take_key_request();
                        state.quality = link.quality();
                    }
                    Update::Error(reason) => {
                        drop(active);
                        camera.stop();
                        camera.changed.emit(&CameraChange::Problem(reason.into()));
                        return;
                    }
                }
            }
        });
    }

    pub fn stop(&self) {
        self.stop_because(None)
    }
    fn stop_because(&self, reason: Option<String>) {
        let Some(sent) = self.active.take().map(|a| a.on && a.link.is_some()) else {
            return;
        };
        self.changed.emit(&if sent {
            CameraChange::Off(reason)
        } else {
            CameraChange::Updated
        });
    }

    pub fn server(&self, s: &Rc<Session>, event: &Event) {
        let mut active = self.active.borrow_mut();
        let Some(a) = active
            .as_mut()
            .filter(|a| a.on && a.session.ptr_eq(&Rc::downgrade(s)))
        else {
            return;
        };
        let Some(link) = &mut a.link else { return };
        match event {
            Event::Camera { on: false, .. } => {
                drop(active);
                self.lost(s, MicrophoneLoss::Taken);
            }
            Event::Camera { want, .. } => {
                let mut state = a.control.lock();
                if *want != state.want {
                    state.want = *want;
                    state.generation = state.generation.wrapping_add(1);
                    if *want {
                        state.key = true;
                        link.resume()
                    }
                    drop(state);
                    drop(active);
                    self.changed.emit(&CameraChange::Updated);
                }
            }
            Event::CameraKeyframe => a.control.lock().key = true,
            Event::MediaKey { camera: true, key } => {
                if let Some(password) = s.password() {
                    link.attach(s.machine(), password, key.clone())
                }
            }
            _ => {}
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
    pub fn resume(self: &Rc<Self>, s: &Rc<Session>) {
        if self.was_sharing(s.id) && self.user().is_none() {
            self.toggle(s)
        }
    }

    pub fn lost(&self, s: &Rc<Session>, loss: MicrophoneLoss) {
        if loss == MicrophoneLoss::Closed && self.was_sharing(s.id) {
            self.previous.set(None)
        }
        if !self
            .active
            .borrow()
            .as_ref()
            .is_some_and(|a| a.session.ptr_eq(&Rc::downgrade(s)))
        {
            return;
        }
        if loss == MicrophoneLoss::Disconnected && self.sending_to() == Some(s.id) {
            self.previous.set(Some(s.id))
        }
        let name = s.machine().name;
        self.stop_because(match loss {
            MicrophoneLoss::Closed => None,
            MicrophoneLoss::Disconnected => Some(format!("“{name}” disconnected")),
            MicrophoneLoss::Taken => Some(format!("another device took over on “{name}”")),
        })
    }
}
