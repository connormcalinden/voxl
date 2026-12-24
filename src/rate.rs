//! How much to send a viewer, and when: what its path carries (`Path`), the bitrate cap that
//! follows from it (`RateCtl`) and whether the next frame should wait (`Pipe::full`).
//! Everything is measured end to end from the viewer's receipts (`g`), so it works the same
//! through proxies and tunnels, whose queues the host can't see.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Frames that arrived since the receipt before.
pub struct Batch {
    pub first_sent: Instant,
    pub last_sent: Instant,
    pub frames: usize,
    pub bytes: usize,
}

/// One receipt: the frames up to one have arrived.
struct Receipt {
    at: Instant,
    /// When its newest frame was sent.
    sent: Instant,
    frames: usize,
    bytes: usize,
    /// How long the path took for those bytes (ms), from the later of the previous receipt
    /// and the earliest moment the first of them could have come: an idle screen's gaps
    /// don't count, and no queue has to build before the path's speed shows.
    took: f64,
    /// Sent to received (ms).
    delay: f64,
}

/// What a viewer's `qf` says of the datagrams since the one before.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Arrivals {
    pub received: u32,
    /// Lost on the way, whether or not parity made up for them.
    pub lost: u32,
    /// Message bytes in those received, headers and parity left out.
    pub bytes: usize,
}

/// The network between the host and one viewer.
pub struct Path {
    last: Instant,
    receipts: VecDeque<Receipt>,
    /// Shortest delay (ms) in the current five seconds and in the five before.
    low: [f64; 2],
    low_since: Instant,
    /// Delay (ms) that sending less didn't take away: a queue others keep filled.
    standing: f64,
    /// While video goes there in datagrams.
    wire: Option<Wire>,
}

/// What became of the datagrams, over the last `Path::KEEP`.
#[derive(Default)]
struct Wire {
    new: VecDeque<(Instant, Arrivals)>,
    /// The loss (0 to 1) that sending less didn't take away: the link's own.
    floor: f64,
}

impl Wire {
    /// Share lost over the last `window`, and the kbit/s of messages that got through.
    /// `None` without enough to go by.
    fn over(&self, now: Instant, window: Duration) -> Option<(f64, f64)> {
        let recent = self.new.iter().rev();
        let recent = recent.take_while(|(at, _)| now.saturating_duration_since(*at) < window);
        let (got, lost, bytes) = recent.fold((0u64, 0u64, 0usize), |(g, l, b), (_, a)| {
            let bytes = b.saturating_add(a.bytes);
            (g + a.received as u64, l + a.lost as u64, bytes)
        });
        let sent = got as f64 + lost as f64;
        (sent >= 15.0).then(|| (lost as f64 / sent, bytes as f64 * 8.0 / millis(window)))
    }

    /// Whether more is lost than a bad link explains: more than `JAM` on top of its own, with
    /// room for chance where there are few to count.
    fn jammed(&self, now: Instant) -> Option<(f64, f64)> {
        let (got, lost) = (self.new.iter().rev())
            .take_while(|(at, _)| now.saturating_duration_since(*at) < JAM_WINDOW)
            .fold((0.0, 0.0), |(g, l), (_, a)| {
                (g + a.received as f64, l + a.lost as f64)
            });
        let (sent, most) = (got + lost, (JAM + self.floor).min(1.0));
        let chance = 2.5 * (sent * most * (1.0 - most)).sqrt();
        (lost > sent * most + chance)
            .then(|| self.over(now, JAM_WINDOW))
            .flatten()
    }
}

impl Path {
    const KEEP: Duration = ms(1000);

    pub fn new(now: Instant) -> Self {
        Path {
            last: now,
            receipts: VecDeque::new(),
            low: [f64::MAX; 2],
            low_since: now,
            standing: 0.0,
            wire: None,
        }
    }

    /// `new` has arrived. `rtt` is the shortest round trip seen lately (ms).
    pub fn received(&mut self, now: Instant, mut new: Batch, rtt: f64) {
        if self.wire.is_some() && new.frames > 1 {
            // Only the last one is here. The viewer gave the others up.
            new.bytes /= new.frames;
            new.frames = 1;
            new.first_sent = new.last_sent;
        }
        let could = new.first_sent + Duration::from_secs_f64(rtt.min(self.base()) / 1000.0);
        let delay = millis(now.saturating_duration_since(new.last_sent));
        self.receipts.push_back(Receipt {
            at: now,
            sent: new.last_sent,
            frames: new.frames,
            bytes: new.bytes,
            took: millis(now.saturating_duration_since(self.last.max(could))),
            delay,
        });
        self.last = now;
        while (self.receipts.front()).is_some_and(|r| now - r.at > Self::KEEP) {
            self.receipts.pop_front();
        }
        // Others' queue isn't part of the path, however long it stays.
        if now - self.low_since >= Duration::from_secs(5) && self.standing == 0.0 {
            self.low = [f64::MAX, self.low[0]];
            self.low_since = now;
        }
        self.low[0] = self.low[0].min(delay);
    }

    /// Video goes to this viewer in datagrams, and `new` is what became of them.
    pub fn datagrams(&mut self, now: Instant, new: Arrivals) {
        let wire = self.wire.get_or_insert_default();
        // A viewer reports every 50 ms. One that floods must not make this list long.
        match wire.new.back_mut() {
            Some((at, last)) if now.saturating_duration_since(*at) < ms(20) => {
                last.received = last.received.saturating_add(new.received);
                last.lost = last.lost.saturating_add(new.lost);
                last.bytes = last.bytes.saturating_add(new.bytes);
            }
            _ => wire.new.push_back((now, new)),
        }
        while (wire.new.front()).is_some_and(|(at, _)| now - *at > Self::KEEP) {
            wire.new.pop_front();
        }
        if let Some((loss, _)) = wire.over(now, Self::KEEP) {
            wire.floor = wire.floor.min(loss);
        }
    }

    /// Video is back on the WebSocket, which loses nothing.
    pub fn websocket(&mut self) {
        self.wire = None;
    }

    fn base(&self) -> f64 {
        self.low[0].min(self.low[1])
    }

    /// The queue (ms): what even the quickest of the last few frames waited. Frames that
    /// come in clumps, as over Wi-Fi, are late one by one but not all at once.
    fn queue(&self, now: Instant) -> f64 {
        let recent = self.receipts.iter().rev().enumerate();
        let low = recent
            .take_while(|(i, r)| *i < 2 || now - r.at <= ms(150))
            .fold(f64::MAX, |low, (_, r)| low.min(r.delay));
        if low == f64::MAX {
            return 0.0;
        }
        low - self.base()
    }

    /// The queue as frames sent since `since` found it, `None` while none has arrived that
    /// was sent `after` or later.
    fn queue_since(&self, since: Instant, after: Instant) -> Option<f64> {
        (self.receipts.back()?.sent >= after).then(|| {
            let sent = self.receipts.iter().filter(|r| r.sent >= since);
            sent.fold(f64::MAX, |low, r| low.min(r.delay)) - self.base()
        })
    }

    /// kbit/s the path carried over the last `window`, `None` without enough to go by.
    fn kbps(&self, now: Instant, window: Duration) -> Option<f64> {
        let rate = |receipts: &mut dyn Iterator<Item = &Receipt>, enough: usize| {
            let (bytes, took) = receipts.fold((0, 0.0), |(b, t), r| (b + r.bytes, t + r.took));
            (bytes >= enough).then(|| bytes as f64 * 8.0 / f64::max(took, 10.0))
        };
        let from = self.receipts.partition_point(|r| now - r.at > window);
        let all = rate(&mut self.receipts.range(from..), 32 * 1024)?;
        // An outage says nothing about the speed before and after it. If the path has been
        // much faster again since the longest gap, that gap was one.
        let gap = (from..self.receipts.len())
            .max_by(|&a, &b| self.receipts[a].took.total_cmp(&self.receipts[b].took))
            .filter(|&i| self.receipts[i].took >= 150.0);
        let since = gap.and_then(|i| rate(&mut self.receipts.range(i + 1..), 16 * 1024));
        Some(since.filter(|r| *r > all * 3.0).unwrap_or(all))
    }

    /// kbit/s that arrived over the last 600 ms, gaps included.
    fn arrived(&self, now: Instant) -> f64 {
        let recent = self.receipts.iter().rev();
        let recent = recent.take_while(|r| now - r.at <= ms(600));
        recent.map(|r| r.bytes).sum::<usize>() as f64 * 8.0 / 600.0
    }

    /// How big recent frames were for a cap of `target`: 1 fills it.
    fn fills(&self, now: Instant, target: f64, interval: f64) -> f64 {
        let recent = self.receipts.iter().rev();
        let recent = recent.take_while(|r| now - r.at <= ms(300));
        let (bytes, frames) = recent.fold((0, 0), |(b, n), r| (b + r.bytes, n + r.frames));
        bytes as f64 * 8.0 / (target * interval * frames.max(1) as f64)
    }

    /// The queue others keep filled (ms).
    pub fn standing(&self) -> f64 {
        self.standing
    }

    /// A round trip as it is now, others' queue included (ms).
    pub fn trip(&self, rtt: f64) -> f64 {
        if self.standing > 0.0 {
            self.base() + self.standing
        } else {
            rtt
        }
    }

    /// The queue that sending less might shorten (ms).
    pub fn own_queue(&self, now: Instant) -> f64 {
        (self.queue(now) - self.standing).max(0.0)
    }
}

/// How fast a viewer's decoder is.
pub struct Decoder {
    /// When it was done with the last frame.
    last: Instant,
    /// What a frame takes it lately (ms). One that works on several at a time takes long for
    /// each, but this is how far apart they come out.
    pub took: f64,
}

impl Decoder {
    pub fn new(now: Instant) -> Self {
        Decoder {
            last: now,
            took: 0.0,
        }
    }

    /// `frames` frames are shown, the first of which arrived at `received`.
    pub fn shown(&mut self, now: Instant, received: Instant, frames: usize) {
        let since = now.saturating_duration_since(self.last.max(received));
        let took = millis(since) / frames.max(1) as f64;
        // A hidden page or a hiccup says nothing about the decoder.
        self.took += (took.min(self.took * 2.0 + 5.0) - self.took) * 0.15;
        self.last = now;
    }

    /// How long `frames` frames keep it busy from now on (ms), if the first of them that it
    /// has arrived at `received`.
    pub fn busy(&self, now: Instant, received: Option<Instant>, frames: usize) -> f64 {
        let done = received.map_or(0.0, |r| {
            millis(now.saturating_duration_since(self.last.max(r))).min(self.took)
        });
        frames as f64 * self.took - done
    }
}

/// What a viewer was sent and hasn't answered.
#[derive(Default, Clone, Copy)]
pub struct Pipe {
    /// Frames not shown yet, and how long ago the oldest was sent (ms).
    pub frames: usize,
    pub age: f64,
    /// Bytes that haven't arrived, and how long ago the oldest were sent (ms).
    pub bytes: usize,
    pub bytes_age: f64,
    /// Frames that have arrived but aren't shown, and how long ago the oldest arrived (ms).
    pub decoding: usize,
    pub decoding_age: f64,
    /// What a frame takes the viewer's decoder, and how long these will keep it busy (ms).
    pub decode: f64,
    pub decoder_busy: f64,
}

/// A frame that finds the decoder busy for this much longer than its own way there (ms) is
/// sent too early.
const DECODER_LEAD: f64 = 10.0;

impl Pipe {
    /// Whether the next frame should wait, and then show what's on screen by that time,
    /// rather than queue up behind these. `trip` is `Path::trip`.
    pub fn full(&self, trip: f64, target: f64, interval: f64) -> bool {
        if self.frames == 0 {
            return false;
        }
        // Enough frames to cover one plus decoding.
        let most = (((trip + 40.0) / interval).ceil() as usize + 2).clamp(3, 80);
        // What the path carries in that time and a few frames' more: after the cap fell,
        // what was sent before has to drain first.
        let drain = self.bytes as f64 * 8.0 / target.max(1.0);
        self.frames >= most
            || self.age > trip + 80.0
            || (self.frames > 1 && drain > trip + 60.0)
            // The decoder is behind: more frames would only wait there.
            || (self.decoding > 1 && self.decoding_age > 30.0)
            // It can't keep up with the frame rate: the next frame should be there when it is
            // done, and no earlier, so as to show the latest.
            || (self.decode > interval * 1.15
                && self.decoder_busy > trip / 2.0 + DECODER_LEAD)
    }
}

/// A viewer as `RateCtl` sees it.
pub struct View<'a> {
    pub path: &'a mut Path,
    pub pipe: Pipe,
    pub rtt: f64,
}

/// Bitrate adaptation. The cap drops to just under what the path was measured to carry as
/// soon as a queue shows, however far that is, and follows the path back up as soon as
/// frames come through faster. A queue that stays although less was sent is somebody
/// else's: then the cap goes back and takes its share, which TCP keeps fair.
pub struct RateCtl {
    pub target: f64,
    max: f64,
    min: f64,
    last_eval: Instant,
    last_cut: Instant,
    last_inc: Instant,
    /// The next step up past what the path has shown it carries; doubles while it stays clear.
    step: f64,
    trial: Option<Trial>,
    /// Others were found to fill the queue lately.
    shared_until: Instant,
    jam: Option<Jam>,
}

/// Sending less, to see whether datagrams stop getting lost.
struct Jam {
    at: Instant,
    loss: f64,
    /// Where the cap goes back to if they don't.
    before: f64,
}

/// Sending less, to see whether the queue goes away.
struct Trial {
    began: Instant,
    /// When less was sent indeed.
    at: Instant,
    /// The queue then (ms).
    queue: f64,
    /// Where the cap goes back to if it was for nothing.
    before: f64,
    /// The standing queue it checks, if there was one.
    checks: Option<f64>,
}

/// Starting point for a new session's bitrate cap (kbit/s).
const START_KBPS: f64 = 8000.0;
/// The share of the measured capacity to use, so that a queue drains.
const HEADROOM: f64 = 0.9;
/// The share of it to use when others fill the queue whatever is sent.
const SHARE: f64 = 0.95;
const FIRST_STEP: f64 = 0.02;
/// A queue worth reacting to (ms), and one that rules out sending more.
const QUEUE: f64 = 30.0;
const SOME_QUEUE: f64 = 15.0;
/// A trial's verdict comes from frames sent this long after the cut, once what was on its
/// way before has drained.
const SETTLE: Duration = ms(450);
const VERDICT: Duration = ms(750);
/// How long after a cut the measurement may still have some of the time before in it.
const SECOND_LOOK: Duration = ms(700);
/// How often to check that a standing queue is still somebody else's.
const RECHECK: Duration = ms(6000);
/// How long a path counts as shared after others were found to fill its queue.
const SHARED: Duration = ms(15_000);
/// This much loss may be a full link whose queue is too short to show. Less is made up for by
/// parity, and says nothing without a queue.
const JAM: f64 = 0.10;
const JAM_WINDOW: Duration = ms(250);

impl RateCtl {
    pub fn new(now: Instant, max: f64, min: f64) -> Self {
        let past = now.checked_sub(Duration::from_secs(10)).unwrap_or(now);
        RateCtl {
            target: START_KBPS.min(max),
            max,
            min,
            last_eval: past,
            last_cut: past,
            last_inc: past,
            // Double until the first sign of congestion, like TCP's slow start.
            step: 0.5,
            trial: None,
            shared_until: past,
            jam: None,
        }
    }

    /// Datagrams get lost where TCP would only be late, so a link that got slower may show
    /// no queue at all: no frame comes through whole. True while that's being found out and
    /// the cap must not move for another reason. Does nothing for viewers on the WebSocket.
    fn jammed(&mut self, now: Instant, views: &mut [View]) -> bool {
        if views.iter().all(|v| v.path.wire.is_none()) {
            self.jam = None;
            return false;
        }
        let worst = (views.iter())
            .filter_map(|v| v.path.wire.as_ref()?.jammed(now))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let Some(jam) = &mut self.jam else {
            let Some((loss, kbps)) = worst else {
                return false;
            };
            let old = self.target;
            // Just cut: these may be from before that.
            if now - self.last_cut < ms(400) && kbps > old * 0.6 {
                return false;
            }
            self.target = (kbps * HEADROOM).max(self.min).min(old);
            self.jam = Some(Jam {
                at: now,
                loss,
                before: old,
            });
            self.last_cut = now;
            self.step = FIRST_STEP;
            log::debug!(
                "rate: {:.0}% lost, target {old:.0} -> {:.0} kbps",
                loss * 100.0,
                self.target
            );
            return true;
        };
        if let Some((loss, kbps)) = worst.filter(|_| now - jam.at >= JAM_WINDOW) {
            // Far less gets through than is sent: that is no longer chance, and the first
            // look had some of the time before in it.
            if kbps < self.target * 0.6 && loss > 0.3 && self.target > self.min {
                self.target = (kbps * HEADROOM).max(self.min);
                (jam.at, jam.loss, jam.before) = (now, loss, self.target);
                self.last_cut = now;
                return true;
            }
        }
        let since = now - jam.at;
        // There is a queue after all, and it doesn't go away: that's the better measure.
        if since >= ms(400) && views.iter().any(|v| v.path.own_queue(now) > QUEUE) {
            self.jam = None;
            return false;
        }
        if since < VERDICT {
            return true;
        }
        let mut own = false;
        for wire in views.iter_mut().filter_map(|v| v.path.wire.as_mut()) {
            match wire.over(now, ms(300)) {
                Some((loss, _)) if loss > JAM && loss > jam.loss * 0.6 => {
                    wire.floor = loss;
                    own = true;
                }
                _ => {}
            }
        }
        if own {
            self.target = self.target.max(jam.before);
        }
        log::debug!(
            "rate: the loss {}, target {:.0} kbps",
            if own { "is the link's own" } else { "is gone" },
            self.target
        );
        self.jam = None;
        false
    }

    /// `interval` is the time between frames (ms).
    pub fn update(&mut self, now: Instant, interval: f64, views: &mut [View]) {
        // Without a viewer that's being sent frames there is nothing to go by.
        if views.is_empty() || now - self.last_eval < ms(50) {
            return;
        }
        self.last_eval = now;
        if self.jammed(now, views) {
            return;
        }
        // Nothing comes through at all: an outage, or a big frame after a sudden drop. What
        // comes next will tell which; until then `Pipe::full` holds everything back.
        let silent =
            |v: &View| v.pipe.bytes_age > v.path.trip(v.rtt) + 80.0 && now - v.path.last > ms(100);
        if views.iter().any(silent) {
            return;
        }
        let mut queue = 0f64;
        let mut standing = 0f64;
        // The slowest viewer's path decides.
        let mut congested = f64::MAX;
        let mut proven = f64::MAX;
        let mut arrived = 0f64;
        let mut fills = 0f64;
        for v in views.iter_mut() {
            let q = v.path.queue(now);
            if q < v.path.standing {
                v.path.standing = if q < 10.0 { 0.0 } else { q };
            }
            standing = standing.max(v.path.standing);
            let own = v.path.own_queue(now);
            queue = queue.max(own);
            fills = fills.max(v.path.fills(now, self.target, interval));
            if own > QUEUE {
                congested = congested.min(v.path.kbps(now, ms(300)).unwrap_or(f64::MAX));
            }
            proven = proven.min(v.path.kbps(now, ms(600)).unwrap_or(0.0));
            arrived = arrived.max(v.path.arrived(now));
        }
        // x264 holds back well before a frame is as big as it may be.
        let presses = fills > 0.5;
        let shared = now < self.shared_until;
        // Where the cap goes if sending less turns out to be for nothing. Frames as big as it
        // allows show what this stream's share is; smaller ones don't need less than before.
        let share = |before: f64| {
            if presses {
                before.min(congested * SHARE)
            } else {
                before
            }
        };
        // Among others a burst runs into TCP's window before it shows this stream's share, so
        // go down in steps, and not so far that the picture suffers for nothing.
        let (least, floor) = if shared {
            (self.target * 0.7, (self.min * 2.0).min(self.max))
        } else {
            (0.0, self.min)
        };
        if let Some(t) = &mut self.trial {
            // Frames from before the cut, or an encoder that takes its time to follow.
            let follows = fills < 1.15;
            if !follows {
                t.at = now;
            }
            let (since, after) = (t.at + SETTLE, t.at + VERDICT);
            if now - t.began < SECOND_LOOK
                && queue > t.queue + QUEUE
                && congested * HEADROOM < self.target * 0.95
            {
                // It still grows: the first measurement had some of the time before in it.
                self.target = (congested * HEADROOM).max(self.min);
                *t = Trial {
                    began: t.began,
                    at: now,
                    queue,
                    before: t.before,
                    checks: t.checks,
                };
                self.last_cut = now;
            } else {
                let mut others = false;
                let mut done = follows;
                for v in views.iter_mut() {
                    match v.path.queue_since(since, after) {
                        Some(q) if q > QUEUE => {
                            others |= t.checks.is_none_or(|was| q > was - SOME_QUEUE);
                            v.path.standing = q;
                        }
                        Some(_) => {}
                        None => done = false,
                    }
                }
                if done || now - t.began > ms(6000) {
                    if others {
                        if !shared {
                            // What was known about the path no longer holds: start over, from
                            // no less than what it shows now.
                            t.before = t.before.min(START_KBPS.max(arrived * 2.0));
                            self.target = self.target.min(t.before);
                        }
                        self.shared_until = now + SHARED;
                    }
                    // Their queue comes and goes, so that it's gone proves little.
                    if others || shared {
                        self.target = self.target.max(t.before).max(floor).min(self.max);
                    }
                    log::debug!(
                        "rate: queue {}, target {:.0} kbps",
                        if others { "not ours" } else { "gone" },
                        self.target
                    );
                    self.trial = None;
                    self.last_cut = now;
                }
            }
        } else if queue > QUEUE || (standing > 0.0 && now - self.last_cut >= RECHECK) {
            let old = self.target;
            let checks = (standing > 0.0).then_some(standing);
            // Frames smaller than the cap allows say little about what the path carries.
            // If it can't take even those, the queue goes on growing.
            let known = congested < f64::MAX && presses;
            let cut = if known {
                congested * HEADROOM
            } else {
                old * HEADROOM
            };
            let before = share(old).max(least);
            self.target = cut.max(least).max(floor).min(old.max(floor));
            self.trial = Some(Trial {
                began: now,
                at: now,
                queue,
                before,
                checks,
            });
            self.last_cut = now;
            self.step = FIRST_STEP;
            log::debug!(
                "rate: queue {queue:.0} ms (standing {standing:.0}), target {old:.0} -> {:.0} kbps",
                self.target
            );
        } else if shared {
            // Among others the path shows no more than what's asked of it, so ask for more.
            if presses && arrived >= self.target * 0.5 && now - self.last_inc >= ms(250) {
                self.target = (self.target * 1.05).min(self.max);
                self.last_inc = now;
            }
        } else if queue < SOME_QUEUE {
            let proven = proven.min(self.max / HEADROOM);
            if self.target < proven * HEADROOM {
                // Frames came through faster than the cap: go there, doubling at most.
                if now - self.last_inc >= ms(100) && now - self.last_cut >= ms(300) {
                    self.target = (proven * HEADROOM).min(self.target * 2.0);
                    self.last_inc = now;
                    log::debug!("rate: target {:.0} kbps (path {proven:.0})", self.target);
                }
            } else if presses
                && arrived >= self.target * 0.5
                && now - self.last_inc >= ms(250)
                && now - self.last_cut >= ms(1000)
            {
                // Only while the content uses it: an idle screen says nothing about the path.
                // Past what frames have been seen to manage, feel the way: a jittery path
                // measures low, but a steady one is about to build a queue.
                if proven > 0.0 && self.target * (1.0 + self.step) > proven {
                    self.step = FIRST_STEP;
                }
                self.target = (self.target * (1.0 + self.step)).min(self.max);
                self.step = (self.step * 2.0).min(0.5);
                self.last_inc = now;
            }
        } else {
            self.step = FIRST_STEP;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link simulated at 1 ms: a FIFO at `kbps(t)`, `others(t)` ms of other people's queue
    /// in front of it, `slot` ms between deliveries, `down(t)` for outages.
    struct Link {
        rtt: f64,
        slot: f64,
        kbps: fn(f64) -> f64,
        others: fn(f64) -> f64,
        down: fn(f64) -> bool,
        /// How long the encoder takes to follow the cap (ms), as hardware ones do, which
        /// keep to it on average.
        lag: f64,
    }

    const PLAIN: Link = Link {
        rtt: 20.0,
        slot: 0.0,
        kbps: |_| 60_000.0,
        others: |_| 0.0,
        down: |_| false,
        lag: 0.0,
    };

    struct Frame {
        at: f64,
        target: f64,
        delay: f64,
    }

    /// `secs` of content that wants `content` kbit/s at `fps`: each frame that arrived.
    fn run(link: &Link, secs: f64, fps: f64, content: f64, max: f64) -> Vec<Frame> {
        let start = Instant::now() + Duration::from_secs(20);
        let time = |t: f64| start + Duration::from_secs_f64(t / 1000.0);
        let mut path = Path::new(start);
        let mut rc = RateCtl::new(start, max, 2000.0);
        let mut shown = Vec::new();
        // Sent at, bytes, bits left, and when it can arrive once carried.
        let mut out: VecDeque<(f64, usize, f64, f64)> = VecDeque::new();
        let mut due = 0.0;
        let mut encodes_at = rc.target;
        // Pings twice a second, of which the server keeps ten seconds' worth.
        let mut pings = VecDeque::new();
        for t in 0..(secs * 1000.0) as u64 {
            let t = t as f64;
            if t % 500.0 == 0.0 {
                let ahead: f64 = out.iter().map(|f| f.2).sum();
                pings.push_back(link.rtt + (link.others)(t) + ahead / (link.kbps)(t));
                if pings.len() > 20 {
                    pings.pop_front();
                }
            }
            let rtt = pings.iter().fold(f64::MAX, |low, p| p.min(low));
            // Carry a millisecond's worth.
            let mut room = if (link.down)(t) { 0.0 } else { (link.kbps)(t) };
            for f in out.iter_mut().filter(|f| f.2 > 0.0) {
                let part = room.min(f.2);
                room -= part;
                f.2 -= part;
                if f.2 > 0.0 {
                    break;
                }
                let at = t + link.rtt + (link.others)(t);
                f.3 = if link.slot > 0.0 {
                    (at / link.slot).ceil() * link.slot
                } else {
                    at
                };
            }
            while out.front().is_some_and(|f| f.2 <= 0.0 && f.3 <= t) {
                let f = out.pop_front().unwrap();
                let new = Batch {
                    first_sent: time(f.0),
                    last_sent: time(f.0),
                    frames: 1,
                    bytes: f.1,
                };
                path.received(time(t), new, rtt);
                shown.push(Frame {
                    at: t / 1000.0,
                    target: rc.target,
                    delay: t - f.0,
                });
            }
            let pipe = Pipe {
                frames: out.len(),
                age: out.front().map_or(0.0, |f| t - f.0),
                bytes: out.iter().map(|f| f.1).sum(),
                bytes_age: out.front().map_or(0.0, |f| t - f.0),
                ..Default::default()
            };
            rc.update(
                time(t),
                1000.0 / fps,
                &mut [View {
                    path: &mut path,
                    pipe,
                    rtt,
                }],
            );
            if t >= due && !pipe.full(path.trip(rtt), rc.target, 1000.0 / fps) {
                encodes_at += (rc.target - encodes_at) * (1000.0 / fps / link.lag).min(1.0);
                let bits = encodes_at.min(content) * 1000.0 / fps;
                out.push_back((t, (bits / 8.0) as usize, bits, 0.0));
                due = t + 1000.0 / fps - 0.5;
            }
        }
        shown
    }

    fn mean(frames: &[Frame], from: f64, to: f64, of: fn(&Frame) -> f64) -> f64 {
        let v: Vec<f64> = frames
            .iter()
            .filter(|f| f.at >= from && f.at < to)
            .map(of)
            .collect();
        v.iter().sum::<f64>() / v.len().max(1) as f64
    }

    #[test]
    fn follows_a_link_down_and_up() {
        for fps in [30.0, 60.0, 144.0] {
            let link = Link {
                kbps: |t| {
                    if (8000.0..18000.0).contains(&t) {
                        6000.0
                    } else {
                        60_000.0
                    }
                },
                ..PLAIN
            };
            let f = run(&link, 26.0, fps, 80_000.0, 100_000.0);
            assert!(
                mean(&f, 5.0, 8.0, |f| f.target) > 45_000.0,
                "{fps} fps before"
            );
            let (rate, delay) = (
                mean(&f, 10.0, 18.0, |f| f.target),
                mean(&f, 10.0, 18.0, |f| f.delay),
            );
            assert!((4300.0..6300.0).contains(&rate), "{fps} fps during: {rate}");
            assert!(delay < 65.0, "{fps} fps during: {delay} ms");
            assert!(
                mean(&f, 19.5, 26.0, |f| f.target) > 45_000.0,
                "{fps} fps after"
            );
        }
    }

    #[test]
    fn keeps_its_share_of_a_queue_others_fill() {
        let link = Link {
            // A download arrives at 6 s and fills the router's queue; half the link is left.
            kbps: |t| if t < 6000.0 { 20_000.0 } else { 10_000.0 },
            others: |t| {
                if t < 6000.0 {
                    0.0
                } else {
                    110.0 + (t / 40.0) % 50.0
                }
            },
            ..PLAIN
        };
        for content in [6_000.0, 40_000.0] {
            let f = run(&link, 30.0, 60.0, content, 100_000.0);
            let rate = mean(&f, 9.0, 30.0, |f| f.target.min(1e6));
            assert!(rate > 6000.0, "{content}: target {rate}");
            let delay = mean(&f, 9.0, 30.0, |f| f.delay);
            assert!(delay < 230.0, "{content}: {delay} ms");
        }
    }

    #[test]
    fn jitter_does_not_pin_the_rate() {
        for slot in [15.0, 30.0, 60.0] {
            let link = Link { slot, ..PLAIN };
            let f = run(&link, 20.0, 60.0, 26_000.0, 100_000.0);
            let rate = mean(&f, 5.0, 20.0, |f| f.target);
            assert!(rate > 26_000.0, "slots of {slot} ms: {rate}");
        }
    }

    #[test]
    fn an_outage_is_not_a_slow_link() {
        for (name, down) in [
            (
                "250 ms",
                (|t| (8000.0..8250.0).contains(&t)) as fn(f64) -> bool,
            ),
            ("2 s", |t| (8000.0..10_000.0).contains(&t)),
        ] {
            let link = Link { down, ..PLAIN };
            let f = run(&link, 16.0, 60.0, 26_000.0, 100_000.0);
            let rate = mean(&f, 10.5, 16.0, |f| f.target);
            assert!(rate > 26_000.0, "{name}: {rate}");
        }
    }

    #[test]
    fn nobody_watching_changes_nothing() {
        let start = Instant::now();
        let mut rc = RateCtl::new(start, 100_000.0, 2000.0);
        for i in 1..20 {
            rc.update(start + ms(i * 100), 16.7, &mut []);
        }
        assert_eq!(rc.target, START_KBPS);
    }

    #[test]
    fn a_decoder_that_falls_behind_is_waited_for() {
        let pipe = Pipe {
            frames: 3,
            age: 55.0,
            decoding: 3,
            decoding_age: 50.0,
            ..Default::default()
        };
        assert!(pipe.full(1.0, 100_000.0, 16.7));
        assert!(!Pipe {
            decoding: 1,
            ..pipe
        }
        .full(1.0, 100_000.0, 16.7));
    }

    /// Frames sent every `interval` ms, each shown `latency` ms after it arrived but no sooner
    /// than `took` ms after the one before; what is known of the decoder then.
    fn decoder(interval: u64, took: u64, latency: u64) -> (Decoder, Instant) {
        let start = Instant::now();
        let (mut d, mut last) = (Decoder::new(start), start);
        for i in 1..200 {
            let received = start + ms(i * interval);
            last = (received + ms(latency)).max(last + ms(took));
            d.shown(last, received, 1);
        }
        (d, last)
    }

    #[test]
    fn a_slow_decoder_gets_the_next_frame_as_it_finishes() {
        let (d, now) = decoder(23, 22, 22);
        assert!((21.0..23.5).contains(&d.took), "{} ms", d.took);
        let full = |frames: usize, after: u64, trip: f64| {
            let at = now + ms(after);
            let pipe = Pipe {
                frames,
                decoding: 1,
                decode: d.took,
                decoder_busy: d.busy(at, Some(now), frames),
                ..Default::default()
            };
            pipe.full(trip, 100_000.0, 16.7)
        };
        // It has just begun with one; then it is nearly done.
        assert!(full(1, 1, 1.0));
        assert!(!full(1, 14, 1.0));
        // Another one waits.
        assert!(full(2, 14, 1.0));
        // One sent now is on its way for as long as the decoder needs.
        assert!(!full(1, 1, 40.0));
    }

    #[test]
    fn a_decoder_that_keeps_up_is_not_waited_for() {
        // A few frames at a time, or one by one.
        for (took, latency) in [(1, 40), (12, 12)] {
            let (d, now) = decoder(17, took, latency);
            let pipe = Pipe {
                frames: 3,
                decode: d.took,
                decoder_busy: d.busy(now, Some(now), 3),
                ..Default::default()
            };
            assert!(!pipe.full(1.0, 100_000.0, 16.7), "{latency}: {}", d.took);
        }
    }

    #[test]
    fn follows_a_link_with_an_encoder_that_lags() {
        // Slow ones still have too much to say for a few seconds; the cap is right at once.
        for (lag, most) in [(250.0, 90.0), (1000.0, 150.0)] {
            let link = Link {
                kbps: |t| {
                    if (8000.0..18000.0).contains(&t) {
                        6000.0
                    } else {
                        60_000.0
                    }
                },
                lag,
                ..PLAIN
            };
            let f = run(&link, 28.0, 60.0, 80_000.0, 100_000.0);
            // Once the encoder has come down, which takes it a few times its lag.
            let from = 9.0 + 4.0 * lag / 1000.0;
            let rate = mean(&f, from, 18.0, |f| f.target);
            let delay = mean(&f, from, 18.0, |f| f.delay);
            assert!((3500.0..7000.0).contains(&rate), "lag {lag}: {rate}");
            assert!(delay < most, "lag {lag}: {delay} ms");
            assert!(
                mean(&f, 21.0, 28.0, |f| f.target) > 40_000.0,
                "lag {lag} after"
            );
        }
    }

    /// A hardware encoder averages over a second or so. Each change restarts that, so the
    /// cap may not flutter on a link that doesn't change.
    #[test]
    fn a_steady_link_gets_a_steady_cap() {
        let link = Link {
            kbps: |_| 10_000.0,
            ..PLAIN
        };
        let f = run(&link, 30.0, 60.0, 40_000.0, 100_000.0);
        let late: Vec<&Frame> = f.iter().filter(|f| f.at > 5.0).collect();
        let changes = late
            .windows(2)
            .filter(|w| (w[1].target / w[0].target - 1.0).abs() > 0.04);
        assert!(changes.count() < 25, "changes of over 4% in 25 s");
        assert!(late.iter().all(|f| (7000.0..12_500.0).contains(&f.target)));
    }
}
