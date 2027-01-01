//! Numbers about a session. The connection, decoder and GTK threads only
//! record times and counts. Percentiles are calculated after releasing the lock.

use crate::{session::Session, settings};
use gtk::{glib, prelude::*};
use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use voxl_client_core::connection::{ConnectionState, Transport};
use voxl_client_core::protocol::{Hello, Ping, VideoPacket};
use voxl_client_core::report::{Snapshot, ms};
use voxl_client_core::timing::FrameTiming;

#[derive(Default)]
pub struct Stats(Mutex<Data>);

#[derive(Default)]
struct Period {
    bytes: u64,
    frames: u32,
    decode: f64,
    pipeline: f64,
}

struct Pending {
    id: u32,
    first: f64,
    pipeline: f64,
    missing: usize,
}

struct Event {
    at: String,
    text: String,
    times: u32,
}

struct Data {
    start: Instant,
    second: u64,
    period: Period,
    timing: FrameTiming,
    pending: VecDeque<Pending>,
    latest: Snapshot,
    max_rate: u32,
    asked: u32,
    connected: bool,
    events: VecDeque<Event>,
}

impl Default for Data {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            second: 0,
            period: Period::default(),
            timing: FrameTiming::default(),
            pending: VecDeque::new(),
            latest: Snapshot {
                since: clock(),
                ..Snapshot::default()
            },
            max_rate: 0,
            asked: 0,
            connected: false,
            events: VecDeque::new(),
        }
    }
}

fn clock() -> String {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{:02}:{:02}:{:02}", t / 3600 % 24, t / 60 % 60, t % 60)
}

impl Data {
    // Roll counters on traffic (there are pings even when the desktop is still).
    // No timer on a hidden tab and no double counting when two views are open.
    fn tick(&mut self) -> f64 {
        let elapsed = self.start.elapsed();
        let second = elapsed.as_secs();
        if second > self.second && self.connected {
            let mut p = std::mem::take(&mut self.period);
            if second > self.second + 1 {
                p = Period::default();
            }
            let s = &mut self.latest;
            s.fps = p.frames as f64;
            s.mbps = p.bytes as f64 * 8. / 1e6;
            s.decode = (p.frames > 0).then(|| p.decode / s.fps);
            s.pipeline = (p.frames > 0).then(|| p.pipeline / s.fps);
            if let Some(rtt) = s.rtt {
                if s.history.len() == 30 {
                    s.history.remove(0);
                }
                s.history.push(rtt);
            }
            self.second = second;
        }
        elapsed.as_secs_f64() * 1000.
    }

    fn note(&mut self, text: String) {
        if let Some(last) = self.events.back_mut().filter(|e| e.text == text) {
            last.times = last.times.saturating_add(1);
            last.at = clock();
            return;
        }
        if self.events.len() == 50 {
            self.events.pop_front();
        }
        self.events.push_back(Event {
            at: clock(),
            text,
            times: 1,
        });
    }
}

fn status(state: &ConnectionState) -> &'static str {
    use ConnectionState::*;
    match state {
        Disconnected => "Disconnected",
        Connecting => "Connecting",
        Connected => "Connected",
        Reconnecting => "Reconnecting",
        Unreachable => "Unreachable",
        NotRunning => "Host not running",
        WrongPassword => "Wrong password",
        UnknownCertificate(_) => "Unknown certificate",
        PasswordUnavailable(_) => "Password unavailable",
        Refused(_) => "Connection refused",
    }
}

impl Stats {
    pub fn state(&self, state: &ConnectionState) {
        let mut d = self.0.lock();
        let connected = *state == ConnectionState::Connected;
        if d.connected != connected {
            d.latest.since = clock();
            if connected {
                d.start = Instant::now();
                d.second = 0;
                d.period = Period::default();
                d.latest.history.clear();
                d.latest.rtt = None;
                d.latest.dropped = 0;
                d.latest.encoder = None;
                d.latest.codec = None;
            } else {
                d.latest.disconnects = d.latest.disconnects.saturating_add(1);
            }
            d.pending.clear();
            d.timing.reset();
            d.connected = connected;
        }
        let mut text = status(state).to_string();
        if let ConnectionState::Refused(why) = state
            && why.len() <= 512
        {
            text.push_str(&format!(" ({why})"));
        }
        d.note(text);
    }

    pub fn hello(&self, hello: &Hello) {
        let mut d = self.0.lock();
        d.max_rate = hello.max_frame_rate;
        d.timing.reset();
        let asked = d.asked;
        d.timing.rate(hello.max_frame_rate, asked);
        d.latest.stripes = hello.stripes.len();
        d.latest.resolution = format!("{} × {}", hello.width, hello.height);
        d.note(format!(
            "Desktop {} × {}, {} stripes{}",
            hello.width,
            hello.height,
            hello.stripes.len(),
            if hello.read_only { ", read-only" } else { "" }
        ));
    }

    pub fn rate(&self, asked: u32) {
        let mut d = self.0.lock();
        d.asked = asked;
        let max = d.max_rate;
        d.timing.rate(max, asked);
    }

    pub fn ping(&self, ping: &Ping) {
        let mut d = self.0.lock();
        d.tick();
        if let Some(ms) = ping.rtt.filter(|&ms| ms > 0. && ms <= 60_000.) {
            d.latest.rtt = Some(ms);
            d.timing.rtt(ms);
        }
        d.latest.encoder = ping
            .encoder
            .as_ref()
            .filter(|s| s.len() <= 64 && !s.chars().any(char::is_control))
            .cloned();
    }

    pub fn arrived(&self, packet: &VideoPacket) {
        let codec = (packet.keyframe && packet.stripe == 0).then(|| {
            packet.payload[..packet.payload.len().min(4096)]
                .windows(7)
                .find(|b| b[..3] == [0, 0, 1] && b[3] & 31 == 7)
                .map_or_else(
                    || "avc1.640034".into(),
                    |b| format!("avc1.{:02x}{:02x}{:02x}", b[4], b[5], b[6]),
                )
        });
        let mut d = self.0.lock();
        let now = d.tick();
        if codec.is_some() {
            d.latest.codec = codec;
        }
        d.period.bytes = d
            .period
            .bytes
            .saturating_add(packet.payload.len() as u64 + 16);
        let id = packet.frame;
        let pipeline = packet.pipeline as f64 / 10.;
        if d.pending.back().is_none_or(|p| p.id != id) {
            if d.pending.len() == 256 {
                d.pending.pop_front();
            }
            d.pending.push_back(Pending {
                id,
                first: now,
                pipeline,
                missing: packet.parts,
            });
        }
        if let Some(p) = d.pending.back_mut()
            && p.missing > 0
        {
            p.missing -= 1;
            if p.missing == 0 {
                d.timing.arrived(id, pipeline, now);
            }
        }
    }

    pub fn decoded(&self, frame: u32) {
        let mut d = self.0.lock();
        let now = d.tick();
        d.timing.decoded(frame, now);
        // Decodes finish in order. A restart can abandon earlier frames.
        if let Some(i) = d.pending.iter().position(|p| p.id == frame) {
            let Some(p) = d.pending.drain(..=i).next_back() else {
                return;
            };
            d.period.frames = d.period.frames.saturating_add(1);
            d.period.decode += now - p.first;
            d.period.pipeline += p.pipeline;
        }
    }
    pub fn shown(&self, frame: u32) {
        let mut d = self.0.lock();
        let now = d.tick();
        d.timing.shown(frame, now);
    }
    pub fn dropped(&self, updates: u32) {
        let mut d = self.0.lock();
        d.latest.dropped = d.latest.dropped.saturating_add(updates as u64);
    }
}

pub fn snapshot(session: &Session) -> Snapshot {
    let (mut s, timing, now) = {
        let mut d = session.stats.0.lock();
        let now = d.tick();
        let mut s = d.latest.clone();
        s.queue = d.pending.len();
        s.events = d
            .events
            .iter()
            .map(|e| {
                if e.times > 1 {
                    format!("{} {} ({} times)", e.at, e.text, e.times)
                } else {
                    format!("{} {}", e.at, e.text)
                }
            })
            .collect();
        (s, d.timing.clone(), now)
    };
    s.delay = timing.report(now);
    if let Some(delay) = s.delay {
        s.measured = Some((clock(), delay));
        session.stats.0.lock().latest.measured = s.measured.clone();
    }
    s.state = status(&session.state()).into();
    s.transport = match session.connection().map(|c| c.transport()) {
        Some(Transport::Quic {
            loss_pct,
            recovered,
        }) => {
            format!("QUIC ({loss_pct:.1}% lost, {recovered} recovered)")
        }
        Some(Transport::Websocket) => "WebSocket".into(),
        None => "—".into(),
    };
    s
}

/// Start on map, stop on unmap, even if the same settings dialog stays open.
pub fn while_mapped(widget: &impl IsA<gtk::Widget>, update: impl Fn() + 'static) {
    let timer = Rc::new(RefCell::new(None));
    let source = timer.clone();
    let update = Rc::new(update);
    widget.connect_map(move |_| {
        let update = update.clone();
        update();
        source.replace(Some(glib::timeout_add_local(
            Duration::from_secs(1),
            move || {
                update();
                glib::ControlFlow::Continue
            },
        )));
    });
    widget.connect_unmap(move |_| {
        if let Some(id) = timer.take() {
            id.remove();
        }
    });
}

thread_local! {
    static OVERLAYS: RefCell<Vec<glib::WeakRef<gtk::Label>>> = const { RefCell::new(Vec::new()) };
}

pub fn refresh_overlays() {
    let on = settings::session().show_stats;
    OVERLAYS.with_borrow_mut(|labels| {
        labels.retain(|weak| {
            if let Some(label) = weak.upgrade() {
                label.set_visible(on);
                true
            } else {
                false
            }
        })
    });
}

pub fn overlay(session: &Rc<Session>) -> gtk::Widget {
    let label = gtk::Label::builder()
        .can_target(false)
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Start)
        .margin_start(12)
        .margin_top(12)
        .visible(settings::session().show_stats)
        .css_classes(["monospace", "osd"])
        .build();
    let style = gtk::CssProvider::new();
    style.load_from_string("label { background: rgba(0,0,0,.72); color: white; padding: 6px 9px; border-radius: 6px; font-size: 12px; }");
    #[allow(deprecated)]
    label
        .style_context()
        .add_provider(&style, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    OVERLAYS.with_borrow_mut(|labels| {
        labels.retain(|l| l.upgrade().is_some());
        labels.push(label.downgrade());
    });
    let (weak, target) = (Rc::downgrade(session), label.downgrade());
    while_mapped(&label, move || {
        let (Some(session), Some(label)) = (weak.upgrade(), target.upgrade()) else {
            return;
        };
        let mut d = session.stats.0.lock();
        d.tick();
        let s = d.latest.clone();
        let queue = d.pending.len();
        drop(d);
        label.set_label(&format!(
            "{}  {}  RTT {}\ndecode {}  server {}\n{} q={} dropped={}",
            s.rate(),
            s.bitrate(),
            s.rtt(),
            ms(s.decode),
            ms(s.pipeline),
            s.codec.as_deref().unwrap_or(""),
            queue,
            s.dropped
        ));
    });
    label.upcast()
}
