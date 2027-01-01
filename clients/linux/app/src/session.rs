//! A machine with a tab: its connection, decoder and picture. Mirrors MachineSession in
//! clients/macos/App/Sources/Voxl/AppModel.swift.

use crate::audio::Player;
use crate::clipboard::ClipboardBridge;
use crate::input::Input;
use crate::notify::Notifier;
use crate::transfers::Transfers;
use crate::video::{decoder::Decoder, view::StreamView};
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use voxl_client_core::connection::{Connection, ConnectionState, Event, Sink};
use voxl_client_core::library::Machine;
use voxl_client_core::protocol::{Command, FileAccess, Hello, VideoPacket};
use voxl_client_core::stream::{StreamReadiness, VideoStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneLoss {
    Closed,
    Disconnected,
    /// By another client.
    Taken,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionChange {
    /// State, readiness, desktop size, file access or microphone support.
    Status,
    Platform(String),
    MicrophoneLost(MicrophoneLoss),
    /// The password has to be read again, then `connect` called.
    NeedsPassword,
}

enum Update {
    Event(Event),
    Began(u64),
}

/// From the connection's task: video straight to the decoder, the rest to the main thread.
struct AppSink {
    decoder: Decoder,
    player: Player,
    updates: async_channel::Sender<Update>,
}

impl Sink for AppSink {
    fn event(&self, event: Event) {
        let _ = self.updates.try_send(Update::Event(event));
    }
    fn stream_began(&self, stream: VideoStream) {
        let id = stream.id;
        self.decoder.begin(stream);
        let _ = self.updates.try_send(Update::Began(id));
    }
    fn stream_ended(&self, stream: u64) {
        self.decoder.end(stream);
    }
    fn video(&self, stream: u64, packet: VideoPacket) {
        self.decoder.decode(stream, packet);
    }
    fn audio(&self, packet: bytes::Bytes) {
        self.player.push(packet);
    }
}

pub struct Session {
    pub id: Uuid,
    pub changed: Notifier<SessionChange>,
    pub view: StreamView,
    pub transfers: Rc<Transfers>,
    pub input: Input,
    pub clipboard: ClipboardBridge,
    player: Player,
    machine: RefCell<Machine>,
    state: RefCell<ConnectionState>,
    readiness: RefCell<StreamReadiness>,
    hello: RefCell<Option<Hello>>,
    /// The one in use; None until it's read from the secret store.
    password: RefCell<Option<String>>,
    connection: RefCell<Option<Connection>>,
    was_live: Cell<bool>,
    visible: Cell<bool>,
    /// What this connection was told last; 0 for nothing.
    frame_rate: Cell<u32>,
    previewed: Cell<bool>,
    generation: Cell<u64>,
}

impl Session {
    pub fn new(machine: Machine) -> Rc<Self> {
        let session = Rc::new(Self {
            id: machine.id,
            changed: Notifier::default(),
            view: StreamView::new(),
            transfers: Transfers::new(),
            input: Input::default(),
            clipboard: ClipboardBridge::default(),
            player: Player::new(),
            machine: RefCell::new(machine),
            state: RefCell::new(ConnectionState::Connecting),
            readiness: RefCell::default(),
            hello: RefCell::default(),
            password: RefCell::default(),
            connection: RefCell::default(),
            was_live: Cell::default(),
            visible: Cell::default(),
            frame_rate: Cell::default(),
            previewed: Cell::default(),
            generation: Cell::default(),
        });
        let weak = Rc::downgrade(&session);
        session.view.connect_presented(move |stream| {
            let Some(s) = weak.upgrade() else { return };
            s.readiness.borrow_mut().presented(stream);
            if let Some(c) = &*s.connection.borrow() {
                c.presented(stream);
            }
            s.update();
        });
        // The window may move to another screen.
        let weak = Rc::downgrade(&session);
        glib::timeout_add_seconds_local(5, move || match weak.upgrade() {
            Some(s) => {
                s.request_frame_rate();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        session.input.attach(&session);
        session.clipboard.attach(&session);
        session
    }

    pub fn machine(&self) -> Machine {
        self.machine.borrow().clone()
    }
    pub fn state(&self) -> ConnectionState {
        self.state.borrow().clone()
    }
    pub fn hello(&self) -> Option<Hello> {
        self.hello.borrow().clone()
    }
    pub fn os(&self) -> Option<String> {
        self.hello
            .borrow()
            .as_ref()
            .and_then(|h| h.os.clone())
            .or_else(|| self.machine.borrow().os.clone())
    }
    pub fn password(&self) -> Option<String> {
        self.password.borrow().clone()
    }
    /// The desktop's size in pixels; 16x10 until known.
    pub fn desktop(&self) -> (u32, u32) {
        self.hello
            .borrow()
            .as_ref()
            .map_or((16, 10), |h| (h.width, h.height))
    }
    fn connected(&self) -> bool {
        *self.state.borrow() == ConnectionState::Connected
    }
    /// None unless it's connected and does something with files.
    pub fn file_access(&self) -> Option<FileAccess> {
        self.connected()
            .then(|| self.hello.borrow().as_ref()?.files.clone())
            .flatten()
    }
    pub fn takes_microphone(&self) -> bool {
        self.connected() && self.hello.borrow().as_ref().is_some_and(|h| h.microphone)
    }
    pub fn is_started(&self) -> bool {
        self.connection.borrow().is_some()
    }
    /// Its desktop is shown.
    pub fn is_live(&self) -> bool {
        self.connected() && self.readiness.borrow().has_picture()
    }
    /// It showed its desktop before, so it's coming back rather than new.
    pub fn was_live(&self) -> bool {
        self.was_live.get()
    }
    /// The picture is the machine as it is now, so clicks land where they should.
    pub fn takes_input(&self) -> bool {
        self.connected()
            && self.readiness.borrow().takes_input()
            && self.hello.borrow().as_ref().is_some_and(|h| !h.read_only)
    }
    /// Asks for as many frames as the screen the picture is on can show.
    fn request_frame_rate(&self) {
        use gtk::prelude::*;
        let widget = self.view.widget();
        let Some(surface) = widget.native().and_then(|n| n.surface()) else {
            return;
        };
        let Some(monitor) = widget.display().monitor_at_surface(&surface) else {
            return;
        };
        // In thousandths of a hertz, 0 if unknown. 59.94 is a 60.
        let rate = (monitor.refresh_rate().max(0) as u32).div_ceil(1000);
        if rate > 0 && self.visible.get() && self.frame_rate.replace(rate) != rate {
            self.send(Command::FrameRate(rate));
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible.get()
    }

    pub fn send(&self, command: Command) {
        if let Some(c) = &*self.connection.borrow() {
            c.send(command);
        }
    }
    /// For sending from other threads: to this connection only, not one that replaces it.
    pub fn connection(&self) -> Option<Connection> {
        self.connection.borrow().as_ref()?.current_socket()
    }

    pub fn connect(
        self: &Rc<Self>,
        rt: &tokio::runtime::Handle,
        machine: Machine,
        password: String,
    ) {
        self.stop();
        *self.machine.borrow_mut() = machine.clone();
        *self.password.borrow_mut() = Some(password.clone());
        self.was_live.set(false);
        self.enter(ConnectionState::Connecting);

        let generation = self.generation.get();
        let (updates, incoming) = async_channel::unbounded();
        let decoder = Decoder::spawn(self.view.frames());
        let sink = Arc::new(AppSink {
            decoder: decoder.clone(),
            player: self.player.clone(),
            updates,
        });
        let connection = Connection::new(
            rt,
            machine.clone(),
            password.clone(),
            Duration::from_secs(10),
            sink,
        );
        let commands = connection.clone();
        decoder.set_commands(move |c| commands.send(c));
        self.transfers.connect(rt, machine, password);

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(update) = incoming.recv().await {
                let Some(s) = weak.upgrade() else { return };
                if s.generation.get() != generation {
                    return;
                }
                s.handle(update);
            }
        });
        connection.set_video(self.visible.get());
        connection.set_preview(self.previewed.get());
        connection.start();
        *self.connection.borrow_mut() = Some(connection);
    }

    pub fn stop(&self) {
        self.generation.set(self.generation.get() + 1);
        self.changed
            .emit(&SessionChange::MicrophoneLost(MicrophoneLoss::Closed));
        self.transfers.stop(None);
        self.input.release_all();
        self.clipboard.reset();
        *self.hello.borrow_mut() = None;
        if let Some(c) = self.connection.borrow_mut().take() {
            c.stop();
        }
    }

    /// An edit can start another read for the same tab before this one completes.
    pub fn wait_for_password(&self, machine: Machine) -> u64 {
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        *self.machine.borrow_mut() = machine;
        self.enter(ConnectionState::Connecting);
        generation
    }

    pub fn waiting_for_password(&self, generation: u64) -> bool {
        self.generation.get() == generation && !self.is_started()
    }

    pub fn password_failed(&self, why: String) {
        self.enter(ConnectionState::PasswordUnavailable(why));
    }

    /// On screen: selected in a window that isn't hidden.
    pub fn set_visible(&self, on: bool) {
        if self.visible.replace(on) == on {
            return;
        }
        self.view.set_shown(on);
        self.player.set_audible(on);
        // What's on screen when it's shown again is from before.
        self.readiness.borrow_mut().paused();
        if !on {
            self.input.release_all();
        }
        if let Some(c) = &*self.connection.borrow() {
            c.set_video(on);
            c.send(Command::Audio(on));
        }
        self.request_frame_rate();
        self.update();
    }

    /// In the overview, which shows it now and then even if it isn't visible otherwise.
    pub fn set_previewed(&self, on: bool) {
        if self.previewed.replace(on) != on {
            if let Some(c) = &*self.connection.borrow() {
                c.set_preview(on);
            }
        }
    }

    pub fn retry(&self) {
        if let Some(c) = &*self.connection.borrow() {
            return c.retry_now();
        }
        if self.state.borrow().needs_user() {
            self.changed.emit(&SessionChange::NeedsPassword);
        }
    }

    fn update(&self) {
        if self.is_live() {
            self.was_live.set(true);
        }
        self.changed.emit(&SessionChange::Status);
    }

    fn enter(&self, new: ConnectionState) {
        let connected = new == ConnectionState::Connected;
        if new.needs_user() {
            self.transfers
                .stop(Some("The machine is no longer connected."));
        }
        *self.state.borrow_mut() = new;
        if !connected {
            self.readiness.borrow_mut().disconnected();
            self.input.release_all();
            self.clipboard.reset();
            self.changed
                .emit(&SessionChange::MicrophoneLost(MicrophoneLoss::Disconnected));
        }
        self.update();
    }

    fn handle(&self, update: Update) {
        match update {
            Update::Began(id) => {
                self.readiness.borrow_mut().began(id);
                self.update();
            }
            Update::Event(Event::State(new)) => self.enter(new),
            Update::Event(Event::Hello(hello)) => {
                self.frame_rate.set(0);
                self.request_frame_rate();
                self.send(Command::Audio(self.visible.get()));
                self.view.set_desktop(hello.width, hello.height);
                self.transfers.connected(&hello);
                let (os, mic) = (hello.os.clone(), hello.microphone);
                *self.hello.borrow_mut() = Some(hello);
                if !mic {
                    self.changed
                        .emit(&SessionChange::MicrophoneLost(MicrophoneLoss::Closed));
                }
                if let Some(os) = os {
                    self.changed.emit(&SessionChange::Platform(os));
                }
                self.update();
            }
            Update::Event(Event::Cursor(image)) => self.view.set_cursor(&image),
            Update::Event(Event::ClipboardText(text)) => self.clipboard.receive_text(text),
            Update::Event(Event::ClipboardImage(png)) => self.clipboard.receive_image(png),
            Update::Event(Event::Microphone(on)) => {
                if !on {
                    self.changed
                        .emit(&SessionChange::MicrophoneLost(MicrophoneLoss::Taken));
                }
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(c) = self.connection.borrow_mut().take() {
            c.stop();
        }
    }
}
