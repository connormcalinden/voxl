//! The virtual display's life (virtual_display.rs makes the display itself): it's created
//! when a viewer asks for one that matches its window, captured instead of the display from
//! before, resized with the window, and removed once nobody wants it.
//!
//! Capture changes displays the way it does when a viewer picks another one (`ds`): input is
//! drained, every viewer's connection is closed and they come back under new IDs. So who wants
//! the display is only known again once they have asked again, and until then it's kept
//! (`GRACE`). A resize doesn't close anything: the video thread changes the display between
//! two captures, and viewers get a new `hello`.
//!
//! `Life` decides, on a thread of its own, and is plain Rust; `host` does it on the Mac.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long the display is kept after the last viewer that wanted it has gone.
const GRACE: Duration = Duration::from_secs(30);
/// A window being resized asks many times; the display follows once it stops.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// How often leaving is tried again while it isn't possible.
const RETRY: Duration = Duration::from_secs(2);
/// Most time between tries to go back to a real display that can't be captured. Each closes
/// every connection.
const RETRY_MAX: Duration = Duration::from_secs(600);
/// A page asks again by itself when it's back after a switch. For `REFUSE` after a failure, or
/// after someone chose another display, whoever connected within `FRESH` is told so instead:
/// the pages would undo that choice, or switch back and forth for ever.
const REFUSE: Duration = Duration::from_secs(15);
const FRESH: Duration = Duration::from_secs(5);

/// The display's size limits in points.
const MIN: (u32, u32) = (640, 480);
const MAX: (u32, u32) = (3840, 2400);

/// The display a viewer wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub points: (u32, u32),
    pub hidpi: bool,
}

impl Want {
    /// For a Mac without any display, and for --virtual-display=on until a viewer's window
    /// says otherwise.
    pub const DEFAULT: Want = Want {
        points: (1920, 1200),
        hidpi: true,
    };

    /// What virtual_display.rs makes of it: within the limits, and even, as video needs.
    fn clamped(self) -> Want {
        Want {
            points: (
                self.points.0.clamp(MIN.0, MAX.0) & !1,
                self.points.1.clamp(MIN.1, MAX.1) & !1,
            ),
            hidpi: self.hidpi,
        }
    }
}

/// What follows `vd,`: `1,<w>,<h>,<hidpi>` for a display in points, `0` to leave it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Show(Want),
    Leave,
}

pub fn parse(args: &str) -> Option<Command> {
    let mut it = args.split(',').map(str::trim);
    match it.next()? {
        "0" => Some(Command::Leave),
        "1" => {
            let points = (it.next()?.parse().ok()?, it.next()?.parse().ok()?);
            let hidpi = it.next() == Some("1");
            Some(Command::Show(Want { points, hidpi }))
        }
        _ => None,
    }
}

/// --virtual-display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Made when a viewer asks, or at the start on a Mac without any display.
    Auto,
    /// Made as soon as a viewer connects.
    On,
    Off,
}

impl Mode {
    pub fn from_flag(v: Option<&str>) -> Mode {
        match v {
            None | Some("auto") => Mode::Auto,
            Some("on" | "true" | "yes" | "1") => Mode::On,
            Some("off" | "false" | "no" | "0") => Mode::Off,
            Some(other) => {
                log::warn!("unknown --virtual-display={other}; using auto");
                Mode::Auto
            }
        }
    }
}

/// What `Life` needs done. Displays go by their IDs.
trait Mac {
    /// Adds the display, ready to be captured.
    fn create(&mut self, want: Want) -> Result<u32, String>;
    /// Has the video thread resize it, which answers with `Life::resized`.
    fn resize(&mut self, want: Want);
    /// Removes it. Capture must be elsewhere.
    fn remove(&mut self);
    /// The display captured now.
    fn shown(&self) -> u32;
    /// A real display that can be captured: `prefer` if possible.
    fn real(&self, prefer: u32) -> Option<u32>;
    /// Starts moving capture to `id` for `client`, which answers with `Life::switched`.
    /// False if that is captured already.
    fn show(&mut self, id: u32, client: u64) -> Result<bool, String>;
    /// Connections older than this were closed by a switch.
    fn floor(&self) -> u64;
    fn tell(&mut self, client: u64, error: &str);
    /// Sends `client` how things are.
    fn hello(&mut self, client: u64);
}

/// For `Mac::show` when it's for no viewer in particular.
const NOBODY: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// There is no virtual display.
    Off,
    /// It's there and capture is on its way to it.
    Entering,
    /// It's captured.
    On,
    /// Capture is on its way back.
    Leaving,
}

struct Viewer {
    since: Instant,
    wants: bool,
}

/// Whether --virtual-display=on applies now.
#[derive(Clone, Copy, PartialEq)]
enum Unasked {
    Ready,
    /// Someone chose another display. That holds until every viewer has left.
    Paused,
    /// It didn't work, and trying whenever a viewer connects would keep them from watching.
    Never,
}

struct Life {
    phase: Phase,
    id: u32,
    size: Want,
    /// The display from before.
    home: u32,
    viewers: HashMap<u64, Viewer>,
    /// The size to take on next, and when.
    next: Option<(Want, Instant)>,
    /// The size the video thread is changing it to.
    resizing: Option<Want>,
    /// Someone chose to leave, or it can't be captured any more.
    leave: bool,
    /// Since when nobody has wanted the display, or no viewer has been there if there is none.
    idle: Option<Instant>,
    /// When leaving can be tried again, and how much longer the wait after that is.
    retry: Option<Instant>,
    failures: u32,
    refuse: Option<(Instant, String)>,
    unasked: Unasked,
}

impl Life {
    /// `existing`: the display made at the start, which is captured already.
    fn new(mode: Mode, existing: Option<(u32, Want)>) -> Life {
        Life {
            phase: if existing.is_some() {
                Phase::On
            } else {
                Phase::Off
            },
            id: existing.map_or(0, |e| e.0),
            size: existing.map_or(Want::DEFAULT, |e| e.1),
            home: 0,
            viewers: HashMap::new(),
            next: None,
            resizing: None,
            leave: false,
            idle: None,
            retry: None,
            failures: 0,
            refuse: None,
            unasked: if mode == Mode::On {
                Unasked::Ready
            } else {
                Unasked::Never
            },
        }
    }

    fn viewer(&mut self, client: u64, now: Instant) -> &mut Viewer {
        self.viewers.entry(client).or_insert(Viewer {
            since: now,
            wants: false,
        })
    }

    fn connected(&mut self, client: u64, now: Instant, mac: &mut impl Mac) {
        if client < mac.floor() {
            return;
        }
        self.viewer(client, now);
        if self.phase == Phase::Off && self.unasked == Unasked::Ready {
            self.start(Want::DEFAULT, client, mac);
        }
    }

    fn gone(&mut self, client: u64) {
        self.viewers.remove(&client);
    }

    fn request(&mut self, client: u64, want: Want, now: Instant, mac: &mut impl Mac) {
        // A switch closed this connection. Its page asks again on the next one.
        if client < mac.floor() {
            return;
        }
        let want = want.clamped();
        let fresh = now.duration_since(self.viewer(client, now).since) < FRESH;
        if let Some((until, reason)) = &self.refuse {
            if fresh && now < *until {
                mac.tell(client, reason);
                return;
            }
        }
        let first = !std::mem::replace(&mut self.viewer(client, now).wants, true);
        match self.phase {
            Phase::Off => self.start(want, client, mac),
            Phase::Entering | Phase::Leaving => self.next = Some((want, now)),
            Phase::On => {
                self.leave = false;
                if want != self.resizing.unwrap_or(self.size) {
                    self.next = Some((want, now + DEBOUNCE));
                } else {
                    self.next = None;
                    // Nothing changes, but a viewer that just asked waits for an answer.
                    if first && self.resizing.is_none() {
                        mac.hello(client);
                    }
                }
            }
        }
    }

    fn start(&mut self, want: Want, client: u64, mac: &mut impl Mac) {
        let result = mac.create(want).and_then(|id| {
            self.id = id;
            self.size = want;
            self.home = mac.shown();
            mac.show(id, client).inspect_err(|_| mac.remove())
        });
        match result {
            Ok(switching) => {
                self.next = None;
                self.leave = false;
                self.failures = 0;
                self.refuse = None;
                self.phase = if switching {
                    Phase::Entering
                } else {
                    Phase::On
                };
            }
            Err(e) => {
                log::warn!("virtual display: {e}");
                self.unasked = Unasked::Never;
                if let Some(v) = self.viewers.get_mut(&client) {
                    v.wants = false;
                }
                mac.tell(client, &e);
            }
        }
    }

    /// A viewer chose the display from before.
    fn left(&mut self, client: u64, now: Instant, mac: &mut impl Mac) {
        match self.phase {
            Phase::Off => mac.hello(client),
            Phase::Leaving => {}
            Phase::Entering | Phase::On => {
                if mac.real(self.home).is_none() {
                    return mac.tell(client, "this Mac has no other display");
                }
                self.give_up(
                    "the display was just changed; try again in a few seconds",
                    now,
                );
                self.leave = true;
                self.retry = None;
            }
        }
    }

    /// Nobody's wish for the display counts any more, for `reason`.
    fn give_up(&mut self, reason: &str, now: Instant) {
        self.refuse = Some((now + REFUSE, reason.into()));
        self.next = None;
        for v in self.viewers.values_mut() {
            v.wants = false;
        }
        if self.unasked == Unasked::Ready {
            self.unasked = Unasked::Paused;
        }
    }

    /// The display doesn't work: as `give_up`, and those still connected hear of it.
    fn failed(&mut self, error: &str, now: Instant, mac: &mut impl Mac) {
        for (&client, _) in self.viewers.iter().filter(|(_, v)| v.wants) {
            mac.tell(client, error);
        }
        self.give_up(error, now);
        self.unasked = Unasked::Never;
    }

    /// The virtual display can no longer be captured, though it's still selected.
    fn unusable(&mut self, error: &str, now: Instant, mac: &mut impl Mac) {
        if self.phase == Phase::On && !self.leave {
            self.failed(error, now, mac);
            self.leave = true;
        }
    }

    /// Capture is on `id` after a switch, whoever asked for it; `error` if it should have
    /// become another. All connections from before are closed.
    fn switched(&mut self, id: u32, error: Option<&str>, now: Instant, mac: &mut impl Mac) {
        let floor = mac.floor();
        self.viewers.retain(|&client, _| client >= floor);
        match self.phase {
            Phase::Off => {}
            Phase::Entering | Phase::Leaving if id == self.id => {
                if self.phase == Phase::Leaving {
                    log::warn!("could not go back to a real display; keeping the virtual one");
                    self.failures += 1;
                    let wait = GRACE * 2u32.saturating_pow(self.failures.min(8) - 1);
                    self.retry = Some(now + wait.min(RETRY_MAX));
                }
                self.phase = Phase::On;
                self.idle = None;
            }
            Phase::Entering => {
                self.failed(
                    error.unwrap_or("the virtual display could not be shown"),
                    now,
                    mac,
                );
                self.end(mac);
            }
            Phase::On if id != self.id => {
                self.give_up(
                    "the display was just changed; try again in a few seconds",
                    now,
                );
                self.end(mac);
            }
            Phase::On => {}
            Phase::Leaving => self.end(mac),
        }
    }

    /// Capture went to `id` by itself: the display it was on is gone, or didn't work.
    fn moved(&mut self, id: u32, error: Option<&str>, now: Instant, mac: &mut impl Mac) {
        // While a switch is under way its result is what counts.
        if self.phase == Phase::On && id != self.id {
            self.failed(error.unwrap_or("the virtual display is gone"), now, mac);
            self.end(mac);
        }
    }

    fn resized(&mut self, id: u32, error: Option<&str>, mac: &mut impl Mac) {
        let Some(size) = self.resizing.take() else {
            return;
        };
        self.id = id;
        match error {
            None => self.size = size,
            // It keeps the size it has, and wasn't asked for this one a second time.
            Some(e) => {
                for (&client, _) in self.viewers.iter().filter(|(_, v)| v.wants) {
                    mac.tell(client, e);
                }
            }
        }
    }

    fn end(&mut self, mac: &mut impl Mac) {
        mac.remove();
        self.phase = Phase::Off;
        self.id = 0;
        self.next = None;
        self.resizing = None;
        self.leave = false;
        self.idle = None;
        self.retry = None;
    }

    /// Does what is due.
    fn tick(&mut self, now: Instant, mac: &mut impl Mac) {
        match self.phase {
            Phase::Off => {
                let empty = self.viewers.is_empty();
                self.idle = empty.then(|| self.idle.unwrap_or(now));
                let over = self.idle.is_some_and(|t| now >= t + GRACE);
                if over && self.unasked == Unasked::Paused {
                    self.unasked = Unasked::Ready;
                }
            }
            Phase::Entering | Phase::Leaving => {}
            Phase::On => {
                let wanted = self.viewers.values().any(|v| v.wants)
                    || (self.unasked == Unasked::Ready && !self.viewers.is_empty());
                self.idle = (!wanted).then(|| self.idle.unwrap_or(now));
                let unwanted = self.idle.is_some_and(|t| now >= t + GRACE);
                // The video thread may be at work on the display.
                if self.resizing.is_some() {
                    return;
                }
                if (self.leave || unwanted) && self.retry.is_none_or(|t| now >= t) {
                    return self.go_back(now, mac);
                }
                if let Some((want, _)) = self.next.filter(|(_, at)| now >= *at) {
                    self.next = None;
                    if want != self.size {
                        self.resizing = Some(want);
                        mac.resize(want);
                    }
                }
            }
        }
    }

    fn go_back(&mut self, now: Instant, mac: &mut impl Mac) {
        self.retry = Some(now + RETRY);
        // Without a real display (none connected, or asleep) this one is all there is.
        let Some(id) = mac.real(self.home) else {
            return;
        };
        match mac.show(id, NOBODY) {
            Ok(true) => {
                self.leave = false;
                self.phase = Phase::Leaving;
            }
            Ok(false) => self.end(mac),
            Err(e) => log::debug!("leaving the virtual display: {e}"),
        }
    }

    /// When `tick` has something to do next, if nothing else happens.
    fn wake(&self) -> Option<Instant> {
        let grace = self.idle.map(|t| t + GRACE);
        match self.phase {
            Phase::Off => grace.filter(|_| self.unasked == Unasked::Paused),
            // The video thread answers.
            Phase::Entering | Phase::Leaving => None,
            Phase::On if self.resizing.is_some() => None,
            Phase::On => {
                let leave = if self.leave { self.retry } else { grace };
                let leave = leave.map(|t| self.retry.map_or(t, |r| r.max(t)));
                let resize = self.next.map(|(_, at)| at);
                [leave, resize].into_iter().flatten().min()
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use host::*;

#[cfg(target_os = "macos")]
mod host {
    use super::super::virtual_display::{Spec, VirtualDisplay};
    use super::*;
    use crate::hub::{Hub, Out};
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{mpsc, Arc};

    enum Event {
        Connected(u64),
        Gone(u64),
        Request(u64, Want),
        Leave(u64),
        Switched(u32, Option<String>),
        Moved(u32, Option<String>),
        Resized(u32, Option<String>),
        Unusable(String),
    }

    static MODE: Mutex<Mode> = Mutex::new(Mode::Off);
    /// Viewers may ask for it.
    static OFFERED: AtomicBool = AtomicBool::new(false);
    static DISPLAY: Mutex<Option<VirtualDisplay>> = Mutex::new(None);
    /// Its ID, or 0. Read without waiting for whoever is changing the display.
    static ID: AtomicU32 = AtomicU32::new(0);
    /// Whether it has two pixels per point.
    static SHARP: AtomicBool = AtomicBool::new(false);
    /// A size for the video thread to give it. Locked after DISPLAY.
    static RESIZE: Mutex<Option<Want>> = Mutex::new(None);
    static EVENTS: Mutex<Option<mpsc::Sender<Event>>> = Mutex::new(None);

    /// How long ScreenCaptureKit may take to know a display that was just added.
    const LISTED: Duration = Duration::from_secs(3);

    fn send(e: Event) {
        if let Some(tx) = EVENTS.lock().as_ref() {
            let _ = tx.send(e);
        }
    }

    /// Reads --virtual-display, and finds out whether this macOS can do it.
    pub fn init(mode: Mode, read_only: bool) {
        *MODE.lock() = mode;
        let offered = mode != Mode::Off
            && !read_only
            && VirtualDisplay::available()
                .inspect_err(|e| log::info!("virtual display unavailable: {e}"))
                .is_ok();
        OFFERED.store(offered, Ordering::Relaxed);
    }

    /// For a Mac without any display: there would be nothing to stream.
    pub fn create_at_start() {
        if *MODE.lock() == Mode::Off {
            return;
        }
        match VirtualDisplay::available().and_then(|_| create(Want::DEFAULT)) {
            Ok(id) => log::info!("this Mac has no display; made a virtual one ({id})"),
            Err(e) => log::warn!("this Mac has no display, and a virtual one failed: {e}"),
        }
    }

    /// Starts looking after the display.
    pub fn start(hub: &Arc<Hub>) {
        let id = ID.load(Ordering::Relaxed);
        if id == 0 && !OFFERED.load(Ordering::Relaxed) {
            return;
        }
        let mode = if OFFERED.load(Ordering::Relaxed) {
            *MODE.lock()
        } else {
            Mode::Off
        };
        let (tx, rx) = mpsc::channel();
        *EVENTS.lock() = Some(tx);
        let mut mac = Host { hub: hub.clone() };
        let mut life = Life::new(mode, (id != 0).then_some((id, Want::DEFAULT)));
        std::thread::Builder::new()
            .name("virtual-display".into())
            .spawn(move || loop {
                life.tick(Instant::now(), &mut mac);
                let event = match life.wake() {
                    None => rx.recv().ok(),
                    Some(at) => {
                        match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            r => r.ok(),
                        }
                    }
                };
                let Some(event) = event else { return };
                let now = Instant::now();
                match event {
                    Event::Connected(c) => life.connected(c, now, &mut mac),
                    Event::Gone(c) => life.gone(c),
                    Event::Request(c, want) => life.request(c, want, now, &mut mac),
                    Event::Leave(c) => life.left(c, now, &mut mac),
                    Event::Switched(id, e) => life.switched(id, e.as_deref(), now, &mut mac),
                    Event::Moved(id, e) => life.moved(id, e.as_deref(), now, &mut mac),
                    Event::Resized(id, e) => life.resized(id, e.as_deref(), &mut mac),
                    Event::Unusable(e) => life.unusable(&e, now, &mut mac),
                }
            })
            .unwrap();
    }

    pub fn viewer_connected(client: u64) {
        send(Event::Connected(client));
    }

    pub fn viewer_gone(client: u64) {
        send(Event::Gone(client));
    }

    /// `vd` from a viewer.
    pub fn command(hub: &Hub, client: u64, command: Command) {
        if !OFFERED.load(Ordering::Relaxed) {
            return tell(hub, client, "this Mac can't add a virtual display");
        }
        send(match command {
            Command::Show(want) => Event::Request(client, want),
            Command::Leave => Event::Leave(client),
        });
    }

    fn note(display: &VirtualDisplay) {
        SHARP.store(display.spec().hidpi, Ordering::Relaxed);
        ID.store(display.id(), Ordering::Relaxed);
    }

    /// Pixels per point if `id` is the virtual display. macOS often won't tell the process
    /// that made it.
    pub fn native_scale(id: u32) -> Option<f64> {
        let sharp = SHARP.load(Ordering::Relaxed);
        is_virtual(id).then_some(if sharp { 2.0 } else { 1.0 })
    }

    /// Whether `id` is the virtual display.
    pub fn is_virtual(id: u32) -> bool {
        id != 0 && id == ID.load(Ordering::Relaxed)
    }

    /// `virtual` in hello's `displays`, if viewers may ask for one.
    pub fn info(shown: u32) -> Option<serde_json::Value> {
        OFFERED
            .load(Ordering::Relaxed)
            .then(|| serde_json::json!({ "on": is_virtual(shown) }))
    }

    /// The video thread switched displays, and captures `shown`.
    pub fn switched(shown: u32, error: Option<String>) {
        send(Event::Switched(shown, error));
    }

    /// The video thread had to capture another display.
    pub fn moved(shown: u32, error: Option<String>) {
        send(Event::Moved(shown, error));
    }

    /// The display is there but its picture isn't.
    pub fn unusable(error: String) {
        send(Event::Unusable(error));
    }

    /// Whether the video thread has to stop capturing for `apply_resize`.
    pub fn resize_waiting() -> bool {
        RESIZE.lock().is_some()
    }

    /// Resizes the display if that was asked for. Only the video thread calls this, while it
    /// captures nothing.
    pub fn apply_resize() {
        // Held throughout, so the display isn't removed meanwhile.
        let mut display = DISPLAY.lock();
        let Some(want) = RESIZE.lock().take() else {
            return;
        };
        let Some(d) = display.as_mut() else { return };
        let shown = super::super::display() == d.id();
        let result = if shown {
            d.resize(spec(want))
        } else {
            Err("the virtual display isn't shown any more".into())
        };
        note(d);
        match &result {
            Ok(()) => log::info!(
                "virtual display resized to {}x{} points",
                want.points.0,
                want.points.1
            ),
            Err(e) => log::warn!("resizing the virtual display failed: {e}"),
        }
        if shown {
            // If it's gone, capture fails next and moves to a real display.
            if let Err(e) = super::super::select_display(d.id()) {
                log::warn!("virtual display: {e}");
            }
        }
        send(Event::Resized(d.id(), result.err()));
    }

    fn spec(want: Want) -> Spec {
        Spec {
            points: want.points,
            hidpi: want.hidpi,
            hz: super::super::fps().clamp(60, 120),
        }
    }

    fn create(want: Want) -> Result<u32, String> {
        let display = VirtualDisplay::create(spec(want))?;
        let id = display.id();
        note(&display);
        // Viewers keep the picture they have until this one can be captured.
        let until = Instant::now() + LISTED;
        while let Err(e) = super::super::stream::shareable_display(id) {
            if Instant::now() >= until {
                drop(display);
                ID.store(0, Ordering::Relaxed);
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        *DISPLAY.lock() = Some(display);
        Ok(id)
    }

    fn tell(hub: &Hub, client: u64, error: &str) {
        let m = serde_json::json!({ "t": "vdisp", "error": error }).to_string();
        if let Some(c) = hub.clients.lock().iter().find(|c| c.id == client) {
            c.send(Out::Text(m));
        }
    }

    struct Host {
        hub: Arc<Hub>,
    }

    impl Mac for Host {
        fn create(&mut self, want: Want) -> Result<u32, String> {
            create(want)
        }

        fn resize(&mut self, want: Want) {
            *RESIZE.lock() = Some(want);
            self.hub.wake();
        }

        fn remove(&mut self) {
            let mut display = DISPLAY.lock();
            RESIZE.lock().take();
            if display.take().is_some() {
                log::info!("virtual display removed");
            }
            ID.store(0, Ordering::Relaxed);
        }

        fn shown(&self) -> u32 {
            super::super::display()
        }

        fn real(&self, prefer: u32) -> Option<u32> {
            super::super::real_display(prefer)
        }

        fn show(&mut self, id: u32, client: u64) -> Result<bool, String> {
            super::super::request_display(&self.hub, id, client)
        }

        fn floor(&self) -> u64 {
            self.hub.input_floor.load(Ordering::Relaxed)
        }

        fn tell(&mut self, client: u64, error: &str) {
            tell(&self.hub, client, error);
        }

        fn hello(&mut self, client: u64) {
            let c = self
                .hub
                .clients
                .lock()
                .iter()
                .find(|c| c.id == client)
                .cloned();
            if let Some(c) = c {
                self.hub.repeat_hello(&c);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: u32 = 1;
    const OTHER: u32 = 2;
    const VIRTUAL: u32 = 9;

    /// A Mac whose video thread finishes a switch when the test says so (`Bench::settle`).
    struct Fake {
        real: Vec<u32>,
        shown: u32,
        display: Option<Want>,
        created: u32,
        resizes: Vec<Want>,
        pending: Option<u32>,
        switches: u32,
        /// Connections so far, and the oldest that is still open.
        clients: u64,
        floor: u64,
        no_create: bool,
        told: Vec<(u64, String)>,
        hellos: Vec<u64>,
    }

    impl Mac for Fake {
        fn create(&mut self, want: Want) -> Result<u32, String> {
            assert!(self.display.is_none(), "a second virtual display");
            if self.no_create {
                return Err("no".into());
            }
            self.created += 1;
            self.display = Some(want);
            Ok(VIRTUAL)
        }
        fn resize(&mut self, want: Want) {
            assert_eq!(self.shown, VIRTUAL);
            self.resizes.push(want);
        }
        fn remove(&mut self) {
            assert_ne!(self.shown, VIRTUAL, "removed the display being streamed");
            self.display = None;
        }
        fn shown(&self) -> u32 {
            self.shown
        }
        fn real(&self, prefer: u32) -> Option<u32> {
            let found = self.real.iter().find(|&&r| r == prefer);
            found.or(self.real.first()).copied()
        }
        fn show(&mut self, id: u32, client: u64) -> Result<bool, String> {
            if self.pending.is_some() || client < self.floor {
                return Err("display switch already in progress".into());
            }
            if id == self.shown {
                return Ok(false);
            }
            self.pending = Some(id);
            self.switches += 1;
            self.floor = self.clients + 1;
            Ok(true)
        }
        fn floor(&self) -> u64 {
            self.floor
        }
        fn tell(&mut self, client: u64, error: &str) {
            self.told.push((client, error.into()));
        }
        fn hello(&mut self, client: u64) {
            self.hellos.push(client);
        }
    }

    struct Bench {
        mac: Fake,
        life: Life,
        now: Instant,
    }

    fn size(w: u32, h: u32) -> Want {
        Want {
            points: (w, h),
            hidpi: true,
        }
    }

    impl Bench {
        fn new(mode: Mode) -> Bench {
            Bench {
                mac: Fake {
                    real: vec![REAL, OTHER],
                    shown: REAL,
                    display: None,
                    created: 0,
                    resizes: Vec::new(),
                    pending: None,
                    switches: 0,
                    clients: 0,
                    floor: 0,
                    no_create: false,
                    told: Vec::new(),
                    hellos: Vec::new(),
                },
                life: Life::new(mode, None),
                now: Instant::now(),
            }
        }
        /// Time passes, with every wake-up `Life` asked for.
        fn wait(&mut self, d: Duration) {
            let end = self.now + d;
            for _ in 0..2000 {
                self.life.tick(self.now, &mut self.mac);
                match self.life.wake() {
                    Some(at) if at <= end => {
                        // Due at once would be a busy loop.
                        assert!(at > self.now, "woken for nothing");
                        self.now = at;
                    }
                    _ => {
                        self.now = end;
                        self.life.tick(end, &mut self.mac);
                        return;
                    }
                }
            }
            panic!("too many wake-ups");
        }
        fn secs(&mut self, s: u64) {
            self.wait(Duration::from_secs(s));
        }
        fn connect(&mut self) -> u64 {
            assert!(self.mac.pending.is_none(), "refused during a switch");
            self.mac.clients += 1;
            let id = self.mac.clients;
            self.life.connected(id, self.now, &mut self.mac);
            self.life.tick(self.now, &mut self.mac);
            id
        }
        fn ask(&mut self, client: u64, want: Want) {
            self.life.request(client, want, self.now, &mut self.mac);
            self.life.tick(self.now, &mut self.mac);
        }
        fn leave(&mut self, client: u64) {
            self.life.left(client, self.now, &mut self.mac);
            self.life.tick(self.now, &mut self.mac);
        }
        fn gone(&mut self, client: u64) {
            self.life.gone(client);
            self.life.tick(self.now, &mut self.mac);
        }
        /// The pending switch ends on its display, or on the one from before.
        fn settle(&mut self, works: bool) {
            let id = self.mac.pending.take().expect("a switch");
            if works {
                self.mac.shown = id;
            }
            let (shown, error) = (self.mac.shown, (!works).then_some("no picture"));
            self.life.switched(shown, error, self.now, &mut self.mac);
            self.life.tick(self.now, &mut self.mac);
        }
        /// A viewer asks and comes back, as its page does.
        fn matched(&mut self, want: Want) -> u64 {
            let c = self.connect();
            self.ask(c, want);
            self.settle(true);
            self.gone(c);
            self.secs(1);
            let c = self.connect();
            self.ask(c, want);
            c
        }
        fn resized(&mut self, error: Option<&str>) {
            if error.is_none() {
                self.mac.display = self.mac.resizes.last().copied();
            }
            self.life.resized(VIRTUAL, error, &mut self.mac);
            self.life.tick(self.now, &mut self.mac);
        }
        fn is_off(&self) -> bool {
            self.life.phase == Phase::Off && self.mac.display.is_none() && self.mac.shown != VIRTUAL
        }
    }

    #[test]
    fn commands() {
        let show = |points, hidpi| Some(Command::Show(Want { points, hidpi }));
        assert_eq!(parse("0"), Some(Command::Leave));
        assert_eq!(parse("1,1512,945,1"), show((1512, 945), true));
        assert_eq!(parse("1,800,600,0"), show((800, 600), false));
        for bad in ["", "1", "1,800", "1,-5,600,1", "1,a,b,1", "2,800,600,1"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn sizes_are_kept_within_the_limits() {
        assert_eq!(size(10, 9000).clamped(), size(640, 2400));
        assert_eq!(size(1513, 945).clamped(), size(1512, 944));
    }

    #[test]
    fn the_flag() {
        assert_eq!(Mode::from_flag(None), Mode::Auto);
        assert_eq!(Mode::from_flag(Some("on")), Mode::On);
        assert_eq!(Mode::from_flag(Some("off")), Mode::Off);
        assert_eq!(Mode::from_flag(Some("false")), Mode::Off);
        assert_eq!(Mode::from_flag(Some("bogus")), Mode::Auto);
    }

    #[test]
    fn it_outlives_the_reconnect_that_comes_with_the_switch() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        assert_eq!(b.life.phase, Phase::On);
        assert_eq!(b.mac.hellos, [c], "an answer, though nothing changes");
        // Asking for the same again, as a page does when it gets the focus.
        b.ask(c, size(1500, 900));
        b.secs(3600);
        assert_eq!((b.mac.created, b.mac.switches), (1, 1));
        assert!(b.mac.resizes.is_empty() && b.mac.told.is_empty());
        assert_eq!(b.mac.hellos.len(), 1);
    }

    #[test]
    fn it_goes_half_a_minute_after_the_last_viewer_that_wanted_it() {
        let mut b = Bench::new(Mode::Auto);
        let one = b.matched(size(1500, 900));
        let two = b.connect();
        b.ask(two, size(1500, 900));
        let _watching = b.connect();
        b.gone(one);
        b.secs(100);
        assert_eq!(b.life.phase, Phase::On, "one still wants it");
        b.gone(two);
        b.secs(29);
        assert_eq!(b.life.phase, Phase::On);
        b.secs(2);
        assert_eq!(b.life.phase, Phase::Leaving);
        assert!(b.mac.display.is_some(), "kept until capture has moved");
        b.settle(true);
        assert!(b.is_off());
        assert_eq!(b.mac.shown, REAL);
        // Whoever comes back later gets it again.
        let one = b.connect();
        b.ask(one, size(1500, 900));
        assert_eq!(b.life.phase, Phase::Entering);
        assert!(b.mac.told.is_empty());
    }

    #[test]
    fn a_short_break_doesnt_end_it() {
        let mut b = Bench::new(Mode::Auto);
        for _ in 0..5 {
            let c = if b.life.phase == Phase::Off {
                b.matched(size(1500, 900))
            } else {
                let c = b.connect();
                b.ask(c, size(1500, 900));
                c
            };
            b.secs(40);
            b.gone(c);
            b.secs(20);
        }
        assert_eq!((b.mac.created, b.mac.switches), (1, 1));
    }

    #[test]
    fn a_resize_waits_for_the_window_and_closes_nothing() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        for w in 0..10 {
            b.ask(c, size(1500 + 2 * w, 900));
            b.wait(Duration::from_millis(200));
        }
        assert!(b.mac.resizes.is_empty());
        b.wait(Duration::from_millis(101));
        assert_eq!(b.mac.resizes, [size(1518, 900)]);
        // The next one waits for the video thread.
        b.ask(c, size(1000, 900));
        b.secs(5);
        assert_eq!(b.mac.resizes.len(), 1);
        b.resized(None);
        assert_eq!(b.mac.resizes.len(), 2);
        b.resized(None);
        // Asked for what it is by now: that ends it.
        b.ask(c, size(1200, 900));
        b.ask(c, size(1000, 900));
        b.secs(60);
        assert_eq!((b.mac.resizes.len(), b.mac.switches), (2, 1));
    }

    #[test]
    fn a_failed_resize_keeps_the_display_and_isnt_repeated() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        b.ask(c, size(1000, 900));
        b.secs(1);
        b.resized(Some("no such mode"));
        b.secs(60);
        assert_eq!(b.mac.told, [(c, "no such mode".to_string())]);
        assert_eq!((b.mac.resizes.len(), b.life.phase), (1, Phase::On));
    }

    #[test]
    fn the_last_viewer_to_ask_sets_the_size() {
        let mut b = Bench::new(Mode::Auto);
        let one = b.matched(size(1500, 900));
        let two = b.connect();
        b.ask(two, size(1000, 700));
        b.secs(1);
        b.resized(None);
        b.ask(one, size(1500, 900));
        b.secs(1);
        b.resized(None);
        b.secs(60);
        assert_eq!(b.mac.resizes, [size(1000, 700), size(1500, 900)]);
        assert_eq!(b.mac.switches, 1);
    }

    #[test]
    fn leaving_goes_back_to_the_display_from_before() {
        let mut b = Bench::new(Mode::Auto);
        b.mac.shown = OTHER;
        let c = b.matched(size(1500, 900));
        let other = b.connect();
        b.ask(other, size(1500, 900));
        b.secs(10);
        b.leave(c);
        assert_eq!(b.life.phase, Phase::Leaving);
        b.settle(true);
        assert!(b.is_off());
        assert_eq!(b.mac.shown, OTHER);
        // The other page asks again by itself, which doesn't undo the choice.
        let other = b.connect();
        b.ask(other, size(1500, 900));
        assert!(b.is_off());
        assert_eq!(b.mac.told.len(), 1);
        // Its user may.
        b.secs(6);
        b.ask(other, size(1500, 900));
        assert_eq!(b.life.phase, Phase::Entering);
    }

    #[test]
    fn choosing_another_display_removes_it() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        b.ask(c, size(1000, 900));
        assert!(b.mac.show(OTHER, c).unwrap());
        b.settle(true);
        assert!(b.is_off());
        b.secs(60);
        assert_eq!(b.mac.shown, OTHER);
        assert!(b.mac.resizes.is_empty(), "a resize from before the switch");
    }

    #[test]
    fn a_switch_that_fails_isnt_tried_again_by_pages_coming_back() {
        for mode in [Mode::Auto, Mode::On] {
            let mut b = Bench::new(mode);
            let c = b.connect();
            b.ask(c, size(1500, 900));
            b.settle(false);
            assert!(b.is_off());
            for _ in 0..5 {
                let c = b.connect();
                b.ask(c, size(1500, 900));
                assert_eq!(b.mac.told.pop(), Some((c, "no picture".into())));
                b.gone(c);
                b.secs(2);
            }
            assert_eq!((b.mac.created, b.mac.switches), (1, 1));
        }
    }

    #[test]
    fn a_page_back_before_the_failure_is_known_hears_of_it() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.connect();
        b.ask(c, size(1500, 900));
        b.mac.clients += 1;
        let back = b.mac.clients;
        b.life.connected(back, b.now, &mut b.mac);
        b.ask(back, size(1500, 900));
        b.settle(false);
        assert_eq!(b.mac.told, [(back, "no picture".to_string())]);
        assert!(b.is_off());
    }

    #[test]
    fn not_being_able_to_create_one_changes_nothing() {
        let mut b = Bench::new(Mode::Auto);
        b.mac.no_create = true;
        let c = b.connect();
        b.ask(c, size(1500, 900));
        assert_eq!(b.mac.told, [(c, "no".to_string())]);
        assert!(b.is_off());
        assert_eq!(b.mac.switches, 0);
        // Another switch was quicker: the display made for nothing goes again.
        b.mac.no_create = false;
        b.mac.pending = Some(OTHER);
        b.ask(c, size(1500, 900));
        assert!(b.is_off());
        assert_eq!(b.mac.told.len(), 2);
    }

    #[test]
    fn capture_moving_away_by_itself_ends_it() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        b.mac.shown = REAL;
        b.life.moved(REAL, None, b.now, &mut b.mac);
        assert!(b.is_off());
        assert_eq!(b.mac.told[0].0, c);
    }

    #[test]
    fn a_display_without_a_picture_is_left() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        for _ in 0..3 {
            b.life.unusable("asleep", b.now, &mut b.mac);
        }
        b.secs(1);
        assert_eq!(b.mac.told, [(c, "asleep".to_string())]);
        b.settle(true);
        assert!(b.is_off());
    }

    #[test]
    fn the_display_from_before_was_unplugged() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        b.mac.real = vec![OTHER];
        b.leave(c);
        b.settle(true);
        assert!(b.is_off());
        assert_eq!(b.mac.shown, OTHER);
    }

    #[test]
    fn it_stays_while_there_is_no_other_display() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        b.mac.real.clear();
        b.leave(c);
        assert_eq!(b.mac.told.len(), 1);
        assert_eq!(b.life.phase, Phase::On);
        b.gone(c);
        b.secs(300);
        assert_eq!((b.life.phase, b.mac.switches), (Phase::On, 1));
        b.mac.real.push(OTHER);
        b.secs(3);
        b.settle(true);
        assert!(b.is_off());
    }

    #[test]
    fn a_way_back_that_fails_is_tried_ever_more_rarely() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.matched(size(1500, 900));
        b.gone(c);
        for _ in 0..3600 {
            b.secs(1);
            if b.mac.pending.is_some() {
                b.settle(false);
                assert_eq!(b.life.phase, Phase::On);
            }
        }
        let tries = b.mac.switches - 1;
        assert!((3..=11).contains(&tries), "{tries} tries in an hour");
    }

    #[test]
    fn the_one_made_at_the_start_goes_when_there_is_a_real_display() {
        let mut b = Bench::new(Mode::Auto);
        b.mac.real.clear();
        b.mac.display = Some(Want::DEFAULT);
        b.mac.shown = VIRTUAL;
        b.life = Life::new(Mode::Auto, Some((VIRTUAL, Want::DEFAULT)));
        let c = b.connect();
        b.secs(600);
        assert_eq!((b.life.phase, b.mac.switches), (Phase::On, 0));
        // A viewer can fit it to its window, and then has it for good.
        b.ask(c, size(1500, 900));
        b.secs(1);
        b.resized(None);
        b.mac.real.push(REAL);
        b.secs(600);
        assert_eq!(b.life.phase, Phase::On);
        b.gone(c);
        b.secs(32);
        b.settle(true);
        assert!(b.is_off());
    }

    #[test]
    fn on_makes_one_for_whoever_connects_unless_they_chose_otherwise() {
        let mut b = Bench::new(Mode::On);
        b.connect();
        assert_eq!(b.mac.display, Some(Want::DEFAULT));
        b.settle(true);
        let c = b.connect();
        b.secs(600);
        assert_eq!((b.life.phase, b.mac.switches), (Phase::On, 1));
        b.leave(c);
        b.settle(true);
        let c = b.connect();
        b.secs(60);
        assert!(b.is_off(), "it came back against the viewer's choice");
        b.gone(c);
        b.secs(31);
        b.connect();
        assert_eq!(b.life.phase, Phase::Entering);
    }

    #[test]
    fn auto_makes_none_unasked() {
        let mut b = Bench::new(Mode::Auto);
        let c = b.connect();
        b.secs(100);
        b.leave(c);
        assert!(b.is_off());
        assert_eq!(b.mac.hellos, [c]);
        assert_eq!(b.mac.created, 0);
    }
}
