//! Which of a machine's displays is streamed, and its size. Mirrors web/src/client/
//! {resize,virtual}.ts.
//!
//! A machine can offer to resize its desktop to this window, or (a Mac) to add a display with
//! exactly this window's shape and sharpness. With several clients the one in use sets the size.

use crate::notify::Notifier;
use crate::session::Session;
use crate::settings;
use gtk::{glib, prelude::*};
use std::cell::{OnceCell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};
use voxl_client_core::protocol::{Command, Display, Hello};

/// Look at the window this often, and act once its size has held still that long.
const POLL: Duration = Duration::from_millis(250);
/// Creating a display and switching to it takes a few seconds at most.
const ANSWER: Duration = Duration::from_secs(25);
/// Connections that ask without ever getting the display.
const TRIES: u32 = 3;
/// A Mac's limits for a display, in points.
const MIN: [f64; 2] = [640., 480.];
const MAX: [f64; 2] = [3840., 2400.];

#[derive(Debug, Clone, Copy, PartialEq)]
struct View {
    width: f64,
    height: f64,
    scale: f64,
}

/// The display whose pixels are this window's. A Mac draws at 1x or 2x only, so in between
/// take the nearer one and fit the points to it.
fn matching(view: View) -> Command {
    let hidpi = view.scale >= 1.5;
    let scale = view.scale / if hidpi { 2. } else { 1. };
    let (w, h) = (view.width * scale, view.height * scale);
    // Past the limits keep the shape; only a very long, thin window can't.
    let grow = f64::max(1., f64::max(MIN[0] / w, MIN[1] / h));
    let fit = grow.min(MAX[0] / w).min(MAX[1] / h);
    // Video needs even sizes; HiDPI ones always are.
    let whole = |n: f64, i: usize| {
        let n = if hidpi {
            n.round()
        } else {
            (n / 2.).round() * 2.
        };
        n.clamp(MIN[i], MAX[i]) as u32
    };
    Command::MatchDisplay {
        width: whole(w * fit, 0),
        height: whole(h * fit, 1),
        hidpi,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayChange {
    /// The list, the selection or the sizes on offer.
    Updated,
    Problem(String),
}

#[derive(Default)]
struct State {
    connected: bool,
    hello: Hello,
    /// A display for this window was asked for.
    wanted: bool,
    /// Its ID, once it has been on.
    id: Option<u32>,
    /// The display to go back to.
    before: Option<u32>,
    tries: u32,
    answer: Option<Instant>,
    /// What was asked for last.
    last: Option<Command>,
    seen: Option<View>,
    active: bool,
}

impl State {
    fn offered(&self) -> bool {
        self.connected
            && !self.hello.read_only
            && self.hello.os.as_deref() == Some("macos")
            && self
                .hello
                .displays
                .as_ref()
                .is_some_and(|d| d.matching.is_some())
    }

    fn virtual_on(&self) -> bool {
        self.hello
            .displays
            .as_ref()
            .is_some_and(|d| d.matching.is_some_and(|m| m.on))
    }

    fn selected(&self) -> Option<u32> {
        self.hello.displays.as_ref().map(|d| d.selected)
    }

    /// This client matches the display that is streamed.
    fn on(&self) -> bool {
        self.wanted && self.virtual_on() && self.id.is_some() && self.selected() == self.id
    }

    fn forget(&mut self) {
        self.wanted = false;
        self.id = None;
        self.before = None;
        self.tries = 0;
        self.answer = None;
        self.last = None;
    }

    /// What this window wants now, if it wants anything.
    fn command(&self, view: View, percent: Option<u32>) -> Option<Command> {
        if !self.connected || self.hello.read_only || view.width < 1. || view.height < 1. {
            return None;
        }
        if self.wanted {
            return Some(matching(view));
        }
        // A display made for a window, whoever's it is, has the size that client gave it.
        if self.virtual_on() {
            return None;
        }
        let scale = percent.map_or(self.hello.resize?, |p| f64::from(p) / 100.);
        let pixels = |n: f64| (n * scale).round().clamp(1., 16384.) as u32;
        Some(Command::Resize {
            width: pixels(view.width),
            height: pixels(view.height),
        })
    }

    /// Asks again only for a new connection or a change here: every size brings all clients a
    /// hello, and two windows would otherwise take turns forever.
    fn next(&mut self, view: View, percent: Option<u32>, now: Instant) -> Option<Command> {
        let command = self.command(view, percent)?;
        if self.last.as_ref() == Some(&command) {
            return None;
        }
        self.last = Some(command.clone());
        if self.wanted && !self.on() && self.answer.is_none() {
            self.answer = Some(now + ANSWER);
        }
        Some(command)
    }

    /// Why the display for this window was given up, if it was.
    fn hello(&mut self, hello: &Hello) -> Option<&'static str> {
        let first = !self.connected;
        if first || self.hello.resize != hello.resize {
            self.last = None;
        }
        self.connected = true;
        self.hello = hello.clone();
        if !self.wanted {
            return None;
        }
        // Another client chose a different display: don't take it back from them.
        let displays = self.hello.displays.as_ref();
        let switched = self.id.is_some_and(|id| {
            displays.is_some_and(|d| d.selected != id && d.available.iter().any(|d| d.id == id))
        });
        if !self.offered() || switched {
            self.forget();
        } else if self.virtual_on() && self.selected() != self.before {
            self.id = self.selected();
            self.tries = 0;
            self.answer = None;
        } else if first {
            self.tries += 1;
            if self.tries > TRIES {
                self.forget();
                return Some("The Mac couldn’t keep the matching display");
            }
        }
        None
    }

    fn failed(&mut self) {
        // A resize that failed leaves the display as it was, still this client's.
        self.answer = None;
        if !self.on() {
            self.forget();
        }
    }
}

#[derive(Default)]
pub struct DisplayControl {
    pub changed: Notifier<DisplayChange>,
    session: OnceCell<Weak<Session>>,
    state: RefCell<State>,
}

impl DisplayControl {
    pub fn attach(&self, session: &Rc<Session>) {
        let weak = Rc::downgrade(session);
        let _ = self.session.set(weak.clone());
        glib::timeout_add_local(POLL, move || match weak.upgrade() {
            Some(s) => {
                s.display.poll(&s);
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
    }

    fn poll(&self, session: &Session) {
        {
            let mut state = self.state.borrow_mut();
            // Nothing to do for most machines.
            if !state.connected || (!state.wanted && state.hello.resize.is_none()) {
                state.seen = None;
                return;
            }
            if state.answer.is_some_and(|at| Instant::now() >= at) {
                drop(state);
                return self.failed("The Mac didn’t make a matching display");
            }
        }
        if !session.is_visible() {
            self.state.borrow_mut().active = false;
            return;
        }
        let widget = session.view.widget();
        let Some(window) = widget.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let view = View {
            width: widget.width().into(),
            height: widget.height().into(),
            scale: window
                .surface()
                .map_or(widget.scale_factor().into(), |s| s.scale()),
        };
        let command = {
            let mut state = self.state.borrow_mut();
            // Coming back to this window takes the size from another client that set it since.
            let active = window.is_active();
            if !active {
                state.active = false;
                return;
            }
            if !state.active {
                state.last = None;
                state.active = true;
            }
            if state.seen.replace(view) != Some(view) {
                return;
            }
            let percent = settings::session().scale.get(&session.id).copied();
            state.next(view, percent, Instant::now())
        };
        if let Some(command) = command {
            session.send(command);
        }
    }

    pub fn hello(&self, hello: &Hello) {
        let problem = self.state.borrow_mut().hello(hello);
        if let Some(why) = problem {
            self.changed.emit(&DisplayChange::Problem(why.into()));
        }
        self.changed.emit(&DisplayChange::Updated);
    }

    pub fn failed(&self, why: &str) {
        self.state.borrow_mut().failed();
        self.changed.emit(&DisplayChange::Problem(why.to_owned()));
        self.changed.emit(&DisplayChange::Updated);
    }

    pub fn disconnected(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.connected = false;
            state.answer = None;
            state.last = None;
        }
        self.changed.emit(&DisplayChange::Updated);
    }

    /// Avoid resizing the window in response to a desktop that follows it.
    pub fn follows_window(&self) -> bool {
        let state = self.state.borrow();
        state.wanted || state.hello.resize.is_some()
    }

    /// The machine resizes its desktop to this window.
    pub fn resizes(&self) -> bool {
        let state = self.state.borrow();
        state.connected && state.hello.resize.is_some()
    }

    /// The displays to choose from, without one made for this window.
    pub fn available(&self) -> Vec<Display> {
        let state = self.state.borrow();
        if !state.connected || state.hello.read_only {
            return Vec::new();
        }
        let on = state.on();
        state.hello.displays.as_ref().map_or(Vec::new(), |d| {
            d.available
                .iter()
                .filter(|display| !on || display.id != d.selected)
                .cloned()
                .collect()
        })
    }

    /// It can make a display for this window.
    pub fn can_match(&self) -> bool {
        self.state.borrow().offered()
    }

    /// None while it's a display made for this window.
    pub fn selected(&self) -> Option<u32> {
        let state = self.state.borrow();
        if state.wanted { None } else { state.selected() }
    }

    pub fn show(&self, id: u32) {
        let Some(session) = self.session.get().and_then(Weak::upgrade) else {
            return;
        };
        let command = {
            let mut state = self.state.borrow_mut();
            if !state.wanted && state.selected() == Some(id) {
                return;
            }
            // Going back removes the extra display at once. On the way to another one it's
            // left to go once nobody wants it: the host allows one switch at a time.
            let back = state.wanted && state.before == Some(id);
            state.forget();
            if back {
                Command::LeaveMatchingDisplay
            } else {
                Command::ShowDisplay(id)
            }
        };
        session.send(command);
        self.changed.emit(&DisplayChange::Updated);
    }

    pub fn match_window(&self) {
        {
            let mut state = self.state.borrow_mut();
            if !state.offered() || state.wanted {
                return;
            }
            if !state.virtual_on() {
                state.before = state.selected();
            }
            state.wanted = true;
            state.last = None;
        }
        self.changed.emit(&DisplayChange::Updated);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voxl_client_core::protocol::{Displays, MatchingDisplay};

    fn view(width: f64, height: f64, scale: f64) -> View {
        View {
            width,
            height,
            scale,
        }
    }

    fn mac(selected: u32, on: bool) -> Hello {
        Hello {
            os: Some("macos".into()),
            displays: Some(Displays {
                selected,
                available: [1, 2, selected]
                    .map(|id| Display {
                        id,
                        name: id.to_string(),
                    })
                    .to_vec(),
                matching: Some(MatchingDisplay { on }),
            }),
            ..Hello::default()
        }
    }

    #[test]
    fn a_matching_display_has_this_windows_pixels_within_the_limits() {
        for (from, to) in [
            (view(1280., 721., 1.), "vd,1,1280,722,0"),
            (view(1280., 721., 2.), "vd,1,1280,721,1"),
            (view(1200., 900., 1.25), "vd,1,1500,1126,0"),
            (view(320., 240., 1.), "vd,1,640,480,0"),
            (view(7680., 4320., 1.), "vd,1,3840,2160,0"),
        ] {
            assert_eq!(matching(from).text(), to);
        }
    }

    #[test]
    fn a_size_is_asked_for_once_per_connection_and_change() {
        let (now, mut s) = (Instant::now(), State::default());
        let linux = Hello {
            resize: Some(1.),
            ..Hello::default()
        };
        assert_eq!(s.next(view(800., 600., 1.), None, now), None);
        s.hello(&linux);
        let text = |c: Option<Command>| c.map(|c| c.text());
        assert_eq!(
            text(s.next(view(800., 600., 1.), None, now)).as_deref(),
            Some("sz,800,600")
        );
        // Another window's size brings a hello, which mustn't start a fight.
        s.hello(&linux);
        assert_eq!(s.next(view(800., 600., 1.), None, now), None);
        let double = s.next(view(800., 600., 1.), Some(200), now);
        assert_eq!(text(double).as_deref(), Some("sz,1600,1200"));
    }

    #[test]
    fn only_a_fixed_desktop_should_change_the_window_shape() {
        let display = DisplayControl::default();
        display.hello(&Hello {
            resize: Some(1.),
            ..Hello::default()
        });
        assert!(display.follows_window());
        display.hello(&mac(1, false));
        assert!(!display.follows_window());
        display.match_window();
        assert!(display.follows_window());
        display.hello(&mac(9, true));
        assert!(display.follows_window());
    }

    #[test]
    fn matching_survives_a_reconnect_but_not_another_choice() {
        let (now, mut s) = (Instant::now(), State::default());
        let window = view(1000., 700., 1.);
        s.hello(&mac(1, false));
        s.before = s.selected();
        s.wanted = true;
        assert!(s.next(window, None, now).is_some() && s.answer.is_some());
        // Switching displays closes the connection.
        s.connected = false;
        s.hello(&mac(9, true));
        assert!(s.on() && s.answer.is_none());
        assert!(s.next(window, None, now).is_some());
        s.hello(&mac(9, true));
        assert_eq!(s.next(window, None, now), None);
        // A failed resize keeps it.
        s.failed();
        assert!(s.on());
        let mut other = mac(2, false);
        other.displays.as_mut().unwrap().available.push(Display {
            id: 9,
            name: "9".into(),
        });
        s.hello(&other);
        assert!(!s.wanted);
    }

    #[test]
    fn it_gives_up_on_a_mac_that_never_makes_the_display() {
        let mut s = State::default();
        s.hello(&mac(1, false));
        s.before = s.selected();
        s.wanted = true;
        let mut given_up = None;
        for _ in 0..=TRIES {
            s.connected = false;
            given_up = s.hello(&mac(1, false));
        }
        assert!(given_up.is_some() && !s.wanted);
    }
}
