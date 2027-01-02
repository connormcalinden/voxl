//! A machine with a tab: its connection, decoder and picture. Mirrors MachineSession in
//! clients/macos/App/Sources/Voxl/AppModel.swift.

use crate::audio::Player;
use crate::clipboard::ClipboardBridge;
use crate::display::DisplayControl;
use crate::input::Input;
use crate::notify::Notifier;
use crate::stats::Stats;
use crate::transfers::Transfers;
use crate::video::{decoder::Decoder, view::StreamView};
use gtk::glib;
use parking_lot::Mutex;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use uuid::Uuid;
use voxl_client_core::clipboard::ClipboardItem;
use voxl_client_core::connection::{Connection, ConnectionState, Event, Sink};
use voxl_client_core::library::Machine;
use voxl_client_core::protocol::{Command, FileAccess, Hello, Ping, VideoPacket};
use voxl_client_core::report::hide_password;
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
    CameraLost(MicrophoneLoss),
    /// A camera, media key, ping or display error event: `AppModel` and the settings window
    /// hand it to whoever it's for.
    Server(Event),
    /// The password has to be read again, then `connect` called.
    NeedsPassword,
}

enum Update {
    Event(Event),
    Began(u64),
    Overflow,
}

impl Update {
    fn clipboard(&self) -> bool {
        matches!(
            self,
            Self::Event(
                Event::ClipboardText(_) | Event::ClipboardImage(_) | Event::ClipboardRich(_)
            )
        )
    }

    fn cursor(&self) -> bool {
        matches!(self, Self::Event(Event::Cursor(_)))
    }

    fn ping(&self) -> bool {
        matches!(self, Self::Event(Event::Ping(_)))
    }
}

/// A slow GTK frame must not let the socket queue up screenshots. Reinsert
/// replaceable events at the tail, on the correct side of any state changes.
#[derive(Default)]
struct Pending(VecDeque<Update>);

impl Pending {
    const LIMIT: usize = 64;

    /// False once, when the producer must disconnect.
    fn push(&mut self, update: Update) -> bool {
        if matches!(self.0.back(), Some(Update::Overflow)) {
            return true;
        }
        if matches!(update, Update::Event(Event::ClipboardRich(_))) {
            // Rich text supplements the preceding plain copy. GTK must decide
            // whether to accept that copy first, even in a single dispatch.
            self.0
                .retain(|u| !matches!(u, Update::Event(Event::ClipboardRich(_))));
        } else if update.clipboard() {
            self.0.retain(|u| !u.clipboard());
        } else if update.cursor() {
            self.0.retain(|u| !u.cursor());
        } else if update.ping() {
            self.0.retain(|u| !u.ping());
        }
        // A hello has two variable length strings in addition to its layout.
        let too_large = matches!(&update, Update::Event(Event::Hello(h))
            if h.os.as_ref().is_some_and(|s| s.len() > 256)
                || h.files.as_ref().is_some_and(|f| f.folder.len() > 65536));
        // Reserve slots for the latest cursor, ping and clipboard pair in addition
        // to the control events. Neither can displace an accepted transition.
        let full = !update.cursor()
            && !update.clipboard()
            && !update.ping()
            && self.0.len() >= Self::LIMIT
            && self
                .0
                .iter()
                .filter(|u| !u.cursor() && !u.clipboard() && !u.ping())
                .count()
                >= Self::LIMIT;
        if full || too_large {
            self.0.push_back(Update::Overflow);
            return false;
        }
        self.0.push_back(update);
        true
    }
}

/// From the connection's task: video straight to the decoder, the rest to the main thread.
struct AppSink {
    decoder: Decoder,
    player: Player,
    stats: Arc<Stats>,
    pending: Arc<Mutex<Pending>>,
    wake: async_channel::Sender<()>,
    connection: OnceLock<Connection>,
    password: String,
}

/// The statistics outlive the password, so a host's words lose it on the way in.
fn kept_state(state: &ConnectionState, password: &str) -> ConnectionState {
    match state {
        ConnectionState::Refused(why) => ConnectionState::Refused(hide_password(why, password)),
        _ => state.clone(),
    }
}

fn kept_ping(ping: &Ping, password: &str) -> Ping {
    let mut ping = ping.clone();
    ping.encoder = ping.encoder.map(|e| hide_password(&e, password));
    ping
}

impl AppSink {
    fn queue(&self, update: Update) {
        if !self.pending.lock().push(update)
            && let Some(connection) = self.connection.get()
        {
            connection.stop();
        }
        let _ = self.wake.try_send(());
    }
}

impl Sink for AppSink {
    fn event(&self, event: Event) {
        match &event {
            Event::State(state) if *state != ConnectionState::Connected => {
                self.stats.state(&kept_state(state, &self.password));
                self.player.set_audible(false)
            }
            Event::ClipboardText(s)
                if s.is_empty() || s.len() > ClipboardItem::MAX_BYTES || s.contains('\0') =>
            {
                return;
            }
            Event::ClipboardImage(png) if !ClipboardItem::Png(png.clone()).is_valid() => return,
            Event::Ping(ping) => self.stats.ping(&kept_ping(ping, &self.password)),
            Event::State(state) => self.stats.state(&kept_state(state, &self.password)),
            _ => {}
        }
        self.queue(Update::Event(event));
    }
    fn stream_began(&self, stream: VideoStream) {
        let id = stream.id;
        self.decoder.begin(stream);
        self.queue(Update::Began(id));
    }
    fn stream_ended(&self, stream: u64) {
        self.decoder.end(stream);
    }
    fn wants_exact(&self) -> bool {
        self.decoder.wants_exact()
    }
    fn exact(&self, stream: u64, message: voxl_client_core::protocol::ServerMessage) {
        self.decoder.exact(stream, message);
    }
    fn video(&self, stream: u64, packet: VideoPacket) {
        self.stats.arrived(&packet);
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
    pub display: DisplayControl,
    pub stats: Arc<Stats>,
    player: RefCell<Player>,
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
    /// What the screen it's on can show; 0 until known.
    pub screen_rate: Cell<u32>,
    previewed: Cell<bool>,
    generation: Cell<u64>,
}

impl Session {
    pub fn new(machine: Machine) -> Rc<Self> {
        let stats = Arc::new(Stats::default());
        let session = Rc::new(Self {
            id: machine.id,
            changed: Notifier::default(),
            view: StreamView::new(stats.clone()),
            transfers: Transfers::new(),
            input: Input::default(),
            clipboard: ClipboardBridge::default(),
            display: DisplayControl::default(),
            stats,
            player: RefCell::new(Player::new()),
            machine: RefCell::new(machine),
            state: RefCell::new(ConnectionState::Connecting),
            readiness: RefCell::default(),
            hello: RefCell::default(),
            password: RefCell::default(),
            connection: RefCell::default(),
            was_live: Cell::default(),
            visible: Cell::default(),
            frame_rate: Cell::default(),
            screen_rate: Cell::default(),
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
        session.display.attach(&session);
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
    pub fn takes_camera(&self) -> bool {
        self.connected()
            && self
                .hello
                .borrow()
                .as_ref()
                .is_some_and(|h| h.camera.is_some())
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
    pub fn request_frame_rate(&self) {
        use gtk::prelude::*;
        let widget = self.view.widget();
        let Some(surface) = widget.native().and_then(|n| n.surface()) else {
            return;
        };
        let Some(monitor) = widget.display().monitor_at_surface(&surface) else {
            return;
        };
        // In thousandths of a hertz, 0 if unknown. 59.94 is a 60.
        let screen = (monitor.refresh_rate().max(0) as u32).div_ceil(1000);
        self.screen_rate.set(screen);
        let rate = crate::settings::session()
            .frame_rate
            .get(&self.id)
            .copied()
            .unwrap_or(screen);
        if rate > 0 && self.visible.get() && self.frame_rate.replace(rate) != rate {
            self.stats.rate(rate);
            self.send(Command::FrameRate(rate));
        }
    }

    /// Whether video and sound may go over UDP.
    pub fn set_direct(&self, on: bool) {
        if let Some(c) = &*self.connection.borrow() {
            c.set_direct(on);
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
        let (wake, incoming) = async_channel::bounded(1);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let decoder = Decoder::spawn(self.view.frames(), self.stats.clone());
        let sink = Arc::new(AppSink {
            decoder: decoder.clone(),
            player: self.player.borrow().clone(),
            stats: self.stats.clone(),
            pending: pending.clone(),
            wake,
            connection: OnceLock::new(),
            password: password.clone(),
        });
        let connection = Connection::new(
            rt,
            machine.clone(),
            password.clone(),
            Duration::from_secs(10),
            sink.clone(),
        );
        let _ = sink.connection.set(connection.clone());
        connection.set_direct(!crate::settings::session().direct_off);
        let commands = connection.clone();
        decoder.set_commands(move |c| commands.send(c));
        self.transfers.connect(rt, machine, password);

        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while incoming.recv().await.is_ok() {
                let batch = std::mem::take(&mut pending.lock().0);
                for update in batch {
                    let Some(s) = weak.upgrade() else { return };
                    if s.generation.get() != generation {
                        return;
                    }
                    s.handle(update);
                }
                // Keep servicing focus changes and input under continuous traffic.
                glib::timeout_future(Duration::ZERO).await;
            }
        });
        connection.set_video(self.visible.get());
        connection.set_preview(self.previewed.get());
        connection.start();
        *self.connection.borrow_mut() = Some(connection);
    }

    pub fn stop(&self) {
        self.generation.set(self.generation.get() + 1);
        *self.state.borrow_mut() = ConnectionState::Disconnected;
        self.readiness.borrow_mut().disconnected();
        self.password.take();
        self.changed
            .emit(&SessionChange::MicrophoneLost(MicrophoneLoss::Closed));
        self.changed
            .emit(&SessionChange::CameraLost(MicrophoneLoss::Closed));
        self.player.take().set_audible(false);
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
        self.player.borrow().set_audible(on && self.connected());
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
        if self.previewed.replace(on) != on
            && let Some(c) = &*self.connection.borrow()
        {
            c.set_preview(on);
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
        self.player
            .borrow()
            .set_audible(connected && self.visible.get());
        if new.needs_user() {
            self.transfers
                .stop(Some("The machine is no longer connected."));
        }
        *self.state.borrow_mut() = new;
        if !connected {
            self.readiness.borrow_mut().disconnected();
            self.input.release_all();
            self.clipboard.reset();
            self.display.disconnected();
            self.changed
                .emit(&SessionChange::MicrophoneLost(MicrophoneLoss::Disconnected));
            self.changed
                .emit(&SessionChange::CameraLost(MicrophoneLoss::Disconnected));
        }
        self.update();
    }

    fn handle(&self, update: Update) {
        match update {
            Update::Overflow => {
                self.stop();
                self.enter(ConnectionState::Refused(
                    "The machine sent too many updates. Try connecting again.".into(),
                ));
            }
            Update::Began(id) => {
                self.readiness.borrow_mut().began(id);
                self.update();
            }
            Update::Event(Event::State(new)) => self.enter(new),
            Update::Event(Event::Hello(hello)) => {
                // The next stream notification may be in a later GTK dispatch.
                // The current picture no longer matches this layout.
                self.readiness.borrow_mut().paused();
                self.frame_rate.set(0);
                self.request_frame_rate();
                self.send(Command::Audio(self.visible.get()));
                self.view.set_desktop(hello.width, hello.height);
                self.transfers.connected(&hello);
                self.stats.hello(&hello);
                let (os, mic, camera) = (hello.os.clone(), hello.microphone, hello.camera);
                // Display listeners read this hello for the new frame rate limit.
                *self.hello.borrow_mut() = Some(hello.clone());
                self.display.hello(&hello);
                if camera.is_none() {
                    self.changed
                        .emit(&SessionChange::CameraLost(MicrophoneLoss::Closed));
                }
                if !mic {
                    self.changed
                        .emit(&SessionChange::MicrophoneLost(MicrophoneLoss::Closed));
                }
                if let Some(os) = os {
                    self.machine.borrow_mut().os = Some(os.clone());
                    self.changed.emit(&SessionChange::Platform(os));
                }
                self.update();
            }
            Update::Event(Event::Cursor(image)) => self.view.set_cursor(&image),
            Update::Event(Event::ClipboardText(text)) => self.clipboard.receive_text(text),
            Update::Event(Event::ClipboardImage(png)) => self.clipboard.receive_image(png),
            Update::Event(Event::ClipboardRich(rich)) => self.clipboard.receive_rich(rich),
            Update::Event(
                event @ (Event::Camera { .. }
                | Event::CameraKeyframe
                | Event::MediaKey { .. }
                | Event::Ping(_)
                | Event::DisplayError(_)),
            ) => {
                if let Event::DisplayError(why) = &event {
                    self.display.failed(why);
                }
                self.changed.emit(&SessionChange::Server(event));
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use voxl_client_core::protocol::CursorImage;

    #[test]
    fn statistics_never_keep_an_echoed_password() {
        let ping = Ping {
            encoder: Some("nvenc pa ss".into()),
            ..Ping::default()
        };
        let kept = kept_ping(&ping, "pa ss");
        assert_eq!(kept.encoder.as_deref(), Some("nvenc <secret>"));
        let refused = ConnectionState::Refused("no pa%20ss".into());
        assert_eq!(
            kept_state(&refused, "pa ss"),
            ConnectionState::Refused("no <secret>".into())
        );
    }

    #[test]
    #[ignore = "requires ./test-desktop.sh"]
    fn hello_invalidates_input_before_the_next_stream_and_stop_clears_readiness() {
        let root = std::env::var("VOXL_TEST_ROOT").expect("private desktop");
        assert_eq!(std::env::var("HOME").as_deref(), Ok(root.as_str()));
        adw::init().unwrap();
        let s = Session::new(Machine {
            id: Uuid::new_v4(),
            name: "Test".into(),
            url: "http://127.0.0.1:1".parse().unwrap(),
            certificate: None,
            os: None,
        });
        let mut hello = Hello {
            width: 640,
            height: 480,
            stripes: Vec::new(),
            os: Some("macos".into()),
            read_only: false,
            files: None,
            microphone: true,
            ..Hello::default()
        };
        s.set_visible(true);
        s.handle(Update::Event(Event::Hello(hello.clone())));
        s.handle(Update::Began(1));
        s.enter(ConnectionState::Connected);
        s.readiness.borrow_mut().presented(1);
        assert!(s.takes_input() && s.takes_microphone());
        let lost = Rc::new(Cell::new(false));
        let check = lost.clone();
        s.changed.connect(move |change| {
            if *change == SessionChange::CameraLost(MicrophoneLoss::Closed) {
                check.set(true);
            }
        });
        hello.camera = Some(voxl_client_core::protocol::CameraFormat {
            width: 640,
            height: 480,
            fps: 30,
            flexible: false,
        });
        s.handle(Update::Event(Event::Hello(hello.clone())));
        assert!(s.takes_camera() && !lost.get());
        hello.camera = None;
        s.handle(Update::Event(Event::Hello(hello.clone())));
        assert!(lost.get() && s.takes_microphone());
        hello.width = 800;
        hello.os = None;
        hello.microphone = false;
        s.handle(Update::Event(Event::Hello(hello)));
        assert!(s.is_live() && !s.takes_input() && !s.takes_microphone());
        assert_eq!(s.os().as_deref(), Some("macos"));
        s.readiness.borrow_mut().presented(2);
        s.handle(Update::Began(2));
        assert!(s.takes_input());
        s.stop();
        assert!(!s.is_live() && !s.takes_input() && !s.takes_microphone());
        assert_eq!(s.state(), ConnectionState::Disconnected);
    }

    #[test]
    fn stalled_ui_keeps_only_the_latest_cursor_and_clipboard_in_event_order() {
        let mut pending = Pending::default();
        assert!(pending.push(Update::Event(Event::ClipboardImage(bytes::Bytes::new()))));
        assert!(pending.push(Update::Event(Event::State(ConnectionState::Connected))));
        for i in 0..1000 {
            assert!(pending.push(Update::Event(Event::Cursor(CursorImage {
                width: 0,
                height: 0,
                hot_x: i,
                hot_y: 0,
                rgba: bytes::Bytes::new(),
            }))));
            assert!(pending.push(Update::Event(Event::ClipboardText(i.to_string()))));
        }
        assert!(pending.push(Update::Began(7)));
        assert!(pending.push(Update::Event(Event::ClipboardImage(
            bytes::Bytes::from_static(b"latest")
        ))));
        assert!(matches!(pending.0.make_contiguous(), [
            Update::Event(Event::State(ConnectionState::Connected)),
            Update::Event(Event::Cursor(CursorImage { hot_x: 999, .. })),
            Update::Began(7),
            Update::Event(Event::ClipboardImage(image))
        ] if image.as_ref() == b"latest"));
    }

    #[test]
    fn rich_clipboard_keeps_its_plain_copy_until_the_next_copy() {
        let mut pending = Pending::default();
        pending.push(Update::Event(Event::ClipboardText("one".into())));
        for _ in 0..100 {
            pending.push(Update::Event(Event::ClipboardRich(
                voxl_client_core::protocol::RichText {
                    text: "one".into(),
                    html: "<b>one</b>".into(),
                    png: bytes::Bytes::new(),
                },
            )));
        }
        assert!(matches!(
            pending.0.make_contiguous(),
            [
                Update::Event(Event::ClipboardText(_)),
                Update::Event(Event::ClipboardRich(_))
            ]
        ));
        pending.push(Update::Event(Event::ClipboardText("two".into())));
        assert!(
            matches!(pending.0.make_contiguous(), [Update::Event(Event::ClipboardText(t))] if t == "two")
        );
    }

    #[test]
    fn overflowing_a_stalled_ui_disconnects_once_after_the_accepted_updates() {
        let mut pending = Pending::default();
        for i in 0..Pending::LIMIT {
            assert!(pending.push(Update::Began(i as u64)));
        }
        for i in 0..100 {
            assert!(pending.push(Update::Event(Event::ClipboardText(i.to_string()))));
        }
        assert!(!pending.push(Update::Began(1000)));
        for _ in 0..1000 {
            assert!(pending.push(Update::Event(Event::Microphone(true))));
        }
        for i in 0..Pending::LIMIT {
            assert!(matches!(pending.0.pop_front(), Some(Update::Began(n)) if n == i as u64));
        }
        assert!(matches!(pending.0.pop_front(),
            Some(Update::Event(Event::ClipboardText(s))) if s == "99"));
        assert!(matches!(pending.0.pop_front(), Some(Update::Overflow)));
        assert!(pending.0.is_empty());
    }
}
