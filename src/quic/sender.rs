//! What goes out as datagrams, and when: message numbers, as much parity as the link loses,
//! a pace that routers with small queues can take, and one more try for what got lost.
//!
//! Nothing old is worth sending. If a frame finds the one before still waiting to go out, the
//! link is stuck: what waits is dropped, and the stream goes on with a keyframe. The numbers
//! of messages dropped before any of them went out are used again, so the viewer sees no gap.

use super::wire;
use crate::rate::Arrivals;
use bytes::{BufMut, Bytes, BytesMut};
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How far apart the message numbers of two epochs are, at least (see mod.rs).
pub const EPOCH_GAP: u32 = 1 << 16;

/// A session that takes datagrams. It is called from the threads that send, and from one of
/// the sender's own that isn't part of the async runtime.
pub trait Datagrams: Send + Sync {
    /// The largest datagram it takes now.
    fn max_size(&self) -> usize;
    /// `Err` when it can't take one right now (no room in its send buffer); the sender keeps
    /// the datagram and tries again. It must never drop an older one to make room.
    #[allow(clippy::result_unit_err)]
    fn send(&self, datagram: Bytes) -> Result<(), ()>;
    /// Sends a whole message on a stream of its own, as only small ones are. The bytes are ready to go: the 18-byte
    /// datagram header (one data shard, no parity) and then the message, however long.
    fn reliable(&self, message: Bytes);
    fn rtt(&self) -> Duration;
    /// The sender dropped video: the stream goes on with a keyframe, please.
    fn need_keyframe(&self) {}
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sent {
    Quic,
    UseWebSocket,
}

/// Longest that a lost message is worth sending again.
const RESEND_AGE: Duration = Duration::from_millis(250);
/// The share of the bitrate that messages sent again may take, and what they may in any case.
const RESEND_SHARE: f64 = 0.25;
const RESEND_LEAST: f64 = 48.0 * 1024.0;
/// Sent at once, however slow the pace: what TCP starts with, too.
const BURST: f64 = 12_000.0;
/// The pace, as a multiple of the bitrate cap: a frame that fills the cap takes half the time
/// between two.
const PACE: f64 = 2.0;
/// The same where datagrams get lost, perhaps in a router with little room.
const PACE_LOSSY: f64 = 1.5;
/// The same for a viewer on this network, which has no slow link to overrun.
const PACE_NEAR: f64 = 8.0;
const NEAR: Duration = Duration::from_millis(4);
/// The sender's own thread sends this much at a time, or more at a high pace.
const TICK: Duration = Duration::from_micros(500);
/// How often a group may be beyond repair, so that the message needs a second trip.
const TOLERATED: f64 = 0.003;
/// The most parity, per data shard. Small groups may have up to `SMALL_PARITY` shards: chance
/// plays a larger part in them, and they cost little.
const MOST_PARITY: f64 = 0.4;
const SMALL_PARITY: usize = 4;
/// The bitrate cap fell below this share of itself: what was lost just before was too much for
/// the link, and more parity would only add to that.
const CUT: f64 = 0.75;
/// The loss to reckon with from then on, until there is news.
const AFTER_CUT: f64 = 0.03;
/// Messages of no more datagrams than this are sent again on a stream. Of larger ones all
/// datagrams go out again: the viewer lacks but a few, where a stream would have to get
/// every piece through before the viewer gives up.
const STREAMED: usize = 3;
/// Ask again for a keyframe that hasn't come by then.
const ASK_AGAIN: Duration = Duration::from_millis(500);

/// How long after a round trip to wait for the viewer's word that something of the last
/// message came: it reports every 50 ms.
const PROBE_AFTER: Duration = Duration::from_millis(80);
const PROBES: u32 = 5;
/// Enough to tell the viewer that it lacks the rest.
const PROBE: usize = 3;

pub struct Sender {
    shared: Arc<Shared>,
}

struct Shared {
    core: Mutex<Core>,
    /// The thread has something to do, or the sender is gone.
    wake: Condvar,
}

impl Sender {
    pub fn new(to: Arc<dyn Datagrams>) -> Self {
        let shared = Arc::new(Shared {
            core: Mutex::new(Core::new(to, Instant::now())),
            wake: Condvar::new(),
        });
        let thread = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("quic-pace".into())
            .spawn(move || thread.run());
        if let Err(e) = spawned {
            // Every message still sends what is due of those before it.
            log::warn!("quic: no thread to pace with: {e}");
        }
        Sender { shared }
    }

    /// A message as the WebSocket would carry it, type byte included. Video goes there until
    /// the first `reset`, and again after a message that is too large for datagrams, up to
    /// the next one.
    pub fn send(&self, message: Bytes) -> Sent {
        let mut core = self.shared.core.lock();
        let sent = core.send(Instant::now(), message);
        let wake = core.wakes();
        let to = std::mem::take(&mut core.ask).then(|| core.to.clone());
        drop(core);
        if wake {
            self.shared.wake.notify_one();
        }
        if let Some(to) = to {
            to.need_keyframe();
        }
        sent
    }

    /// How fast frames come and what the path carries, before each video message
    /// (`Hub::frame_rate`, `Hub::target_kbps`): it sets the pace.
    pub fn pace(&self, frame_rate: u32, target_kbps: u32) {
        self.shared
            .core
            .lock()
            .pace(Instant::now(), frame_rate, target_kbps);
    }

    /// The viewer's `qf`: counts since the one before. Give the result to
    /// `Path::datagrams` (`c.path.lock().datagrams(Instant::now(), arrivals)`), and call
    /// `Path::websocket` when video goes back there.
    pub fn feedback(&self, highest: u32, received: u32, lost: u32, recovered: u32) -> Arrivals {
        let now = Instant::now();
        let mut core = self.shared.core.lock();
        core.feedback(now, highest, received, lost, recovered)
    }

    /// Datagrams lost lately, before any were recovered (0 to 1).
    pub fn loss(&self) -> f32 {
        self.shared.core.lock().loss.now() as f32
    }

    /// The viewer's `qn`.
    pub fn nack(&self, seq: u32) {
        let mut core = self.shared.core.lock();
        let again = core.nack(Instant::now(), seq);
        let to = core.to.clone();
        let wake = core.wakes();
        drop(core);
        if wake {
            self.shared.wake.notify_one();
        }
        if let Some(message) = again {
            to.reliable(message);
        }
    }

    /// Starts a new epoch: forgets what is queued, and returns the seq of the next video
    /// message, which has to be a keyframe's.
    pub fn reset(&self) -> u32 {
        self.shared.core.lock().reset()
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.shared.core.lock().closed = true;
        self.shared.wake.notify_one();
    }
}

impl Shared {
    fn run(&self) {
        crate::rt::promote();
        let mut core = self.core.lock();
        while !core.closed {
            let now = Instant::now();
            let after = core.pump(now).or_else(|| core.probe(now));
            core.idle = after.is_none();
            match after {
                Some(after) => {
                    self.wake.wait_for(&mut core, after);
                }
                None => self.wake.wait(&mut core),
            }
        }
    }
}

/// Datagrams lost of those sent, over the last moments and the last seconds.
struct Loss {
    at: Instant,
    /// Received and lost, each fading with its own time (s).
    counts: [(f64, f64); 2],
}

impl Loss {
    const FADE: [f64; 2] = [0.4, 4.0];
    /// Datagrams it takes to believe in a loss.
    const DOUBT: f64 = 20.0;

    fn at_most(&mut self, share: f64) {
        for (r, l) in &mut self.counts {
            *l = l.min(*r * share);
        }
    }

    fn add(&mut self, now: Instant, received: u32, lost: u32) {
        let since = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        for ((r, l), fade) in self.counts.iter_mut().zip(Self::FADE) {
            let left = (-since / fade).exp();
            *r = *r * left + received as f64;
            *l = *l * left + lost as f64;
        }
    }

    /// The worse of the two: parity comes at once and goes slowly.
    fn now(&self) -> f64 {
        let share = |&(r, l): &(f64, f64)| {
            let l = if l < 0.5 { 0.0 } else { l };
            l / (r + l + Self::DOUBT)
        };
        self.counts.iter().map(share).fold(0.0, f64::max)
    }
}

/// How many parity shards a group of `k` needs so that hardly any of `groups` is lost.
fn parity_shards(k: usize, groups: usize, loss: f64, key: bool) -> usize {
    let least = (key || k >= 3) as usize;
    if loss < 0.0005 {
        return least;
    }
    let most = ((k as f64 * MOST_PARITY).round() as usize).max(SMALL_PARITY.min(k + 1));
    let tolerated = TOLERATED / groups as f64;
    (least..most)
        .find(|&m| too_many_lost(k + m, m, loss) <= tolerated)
        .unwrap_or(most)
}

/// The chance that more than `m` of `n` datagrams are lost.
fn too_many_lost(n: usize, m: usize, loss: f64) -> f64 {
    let loss = loss.min(0.5);
    let mut p = (1.0 - loss).powi(n as i32);
    let mut fine = p;
    for i in 1..=m {
        p *= (n + 1 - i) as f64 / i as f64 * loss / (1.0 - loss);
        fine += p;
    }
    1.0 - fine
}

/// Video that hasn't all gone out.
struct Queued {
    seq: u32,
    frame: u32,
    at: Instant,
    datagrams: VecDeque<Bytes>,
    started: bool,
}

/// Video the viewer might ask for again.
struct Kept {
    seq: u32,
    at: Instant,
    key: bool,
    message: Bytes,
    datagrams: Vec<Bytes>,
    again: bool,
}

/// What a frame does with its messages. All parts of one go the same way.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    Quic,
    WebSocket,
    /// Useless without the frames dropped before it.
    Drop,
}

/// The sender without its thread and clock.
struct Core {
    to: Arc<dyn Datagrams>,
    closed: bool,
    /// The thread waits to be woken.
    idle: bool,
    /// Call `need_keyframe`, once nothing is locked.
    ask: bool,
    asked: Option<Instant>,
    /// The next message.
    seq: u32,
    audio_seq: u32,
    group: u32,
    frame: Option<u32>,
    way: Way,
    /// The current frame is a keyframe, by its first part.
    starts: bool,
    awaits_key: bool,
    queue: VecDeque<Queued>,
    queued: usize,
    kept: VecDeque<Kept>,
    /// The viewer has something of all messages before this one, or could tell.
    seen: u32,
    /// Times it was reminded of the last one.
    probes: u32,
    /// Datagrams to send again, ahead of the rest.
    repeats: VecDeque<Bytes>,
    /// Bytes sent again lately, fading.
    again: f64,
    again_at: Instant,
    interval: Duration,
    target_kbps: f64,
    /// Bytes per second that get what is queued out in time.
    speed: f64,
    /// The session had no room for the last datagram.
    refused: bool,
    /// Bytes that may go out now, as of `paced`.
    credit: f64,
    paced: Instant,
    loss: Loss,
    /// Until then, the viewer's counts are of datagrams from before the cap fell.
    outdated: Instant,
    /// Message bytes per datagram lately, without parity and headers.
    useful: f64,
}

impl Core {
    fn new(to: Arc<dyn Datagrams>, now: Instant) -> Self {
        Core {
            to,
            closed: false,
            idle: false,
            ask: false,
            asked: None,
            seq: 0,
            audio_seq: 0,
            group: 0,
            frame: None,
            way: Way::WebSocket,
            starts: false,
            awaits_key: true,
            queue: VecDeque::new(),
            queued: 0,
            kept: VecDeque::new(),
            seen: 0,
            probes: 0,
            repeats: VecDeque::new(),
            again: 0.0,
            again_at: now,
            interval: Duration::from_micros(16_667),
            target_kbps: 8000.0,
            speed: 0.0,
            refused: false,
            credit: BURST,
            paced: now,
            loss: Loss {
                at: now,
                counts: [(0.0, 0.0); 2],
            },
            outdated: now,
            useful: 1000.0,
        }
    }

    fn pace(&mut self, now: Instant, frame_rate: u32, target_kbps: u32) {
        self.interval = Duration::from_secs(1) / frame_rate.clamp(10, 1000);
        let target = target_kbps.max(500) as f64;
        if target < self.target_kbps * CUT {
            self.loss.at_most(AFTER_CUT);
            self.outdated = now + self.to.rtt().min(RESEND_AGE) + Duration::from_millis(60);
        }
        self.target_kbps = target;
    }

    fn send(&mut self, now: Instant, message: Bytes) -> Sent {
        match message.first() {
            Some(&0x02) => self.send_audio(message),
            // As video.rs writes it.
            Some(&0x01) if message.len() >= 16 => self.send_video(now, message),
            _ => Sent::UseWebSocket,
        }
    }

    /// Goes out at once, ahead of video that waits.
    fn send_audio(&mut self, message: Bytes) -> Sent {
        let mut out = Vec::new();
        if !self.split(wire::AUDIO, false, self.audio_seq, &message, &mut out) {
            return Sent::UseWebSocket;
        }
        self.audio_seq = self.audio_seq.wrapping_add(1);
        for datagram in out {
            // Late sound is no use: what doesn't fit now is lost.
            let _ = self.to.send(datagram);
        }
        Sent::Quic
    }

    fn send_video(&mut self, now: Instant, message: Bytes) -> Sent {
        let key = message[1] & 1 != 0;
        let frame = u32::from_be_bytes(message[2..6].try_into().unwrap());
        if self.frame != Some(frame) {
            self.frame = Some(frame);
            // Of all stripes, that is: one alone doesn't start a viewer.
            self.begin(now, key && message[11] == message[12]);
        } else if self.way == Way::Quic && self.starts && !key {
            // The encoder left a stripe out of its keyframe, and will be asked again.
            self.awaits_key = true;
            self.way = Way::Drop;
        }
        match self.way {
            Way::WebSocket => return Sent::UseWebSocket,
            Way::Drop => {
                self.ask_for_key(now);
                return Sent::Quic;
            }
            Way::Quic => {}
        }
        let mut datagrams = Vec::new();
        if !self.split(wire::VIDEO, key, self.seq, &message, &mut datagrams) {
            // The viewer changes over with it, so what is queued no longer matters.
            self.way = Way::WebSocket;
            self.drop_unsent();
            self.ask = true;
            return Sent::UseWebSocket;
        }
        let useful = message.len() as f64 / datagrams.len() as f64;
        self.useful += (useful - self.useful) * 0.1;
        self.queued += datagrams.iter().map(Bytes::len).sum::<usize>();
        self.queue.push_back(Queued {
            seq: self.seq,
            frame,
            at: now,
            datagrams: datagrams.clone().into(),
            started: false,
        });
        self.kept.push_back(Kept {
            seq: self.seq,
            at: now,
            key,
            message,
            datagrams,
            again: false,
        });
        self.seq = self.seq.wrapping_add(1);
        self.probes = 0;
        self.forget_old(now);
        // Even what is far over the cap is out before the next frame. The speed stays at that
        // when the link holds things up: to make up for lost time would fill the queue that did.
        let repeats: usize = self.repeats.iter().map(Bytes::len).sum();
        self.speed = (self.queued + repeats) as f64 / self.interval.as_secs_f64();
        self.pump(now);
        Sent::Quic
    }

    /// A new frame: does it follow from what was sent?
    fn begin(&mut self, now: Instant, key: bool) {
        if self.way == Way::WebSocket {
            return;
        }
        let stuck = |q: &Queued| now.saturating_duration_since(q.at) > self.interval;
        if key {
            // Nobody needs what is still waiting.
            self.drop_unsent();
            self.awaits_key = false;
            self.asked = None;
        } else if self.refused && !self.awaits_key && self.queue.front().is_some_and(stuck) {
            log::debug!("quic: {} bytes waited too long, dropped", self.queued);
            self.drop_unsent();
            self.awaits_key = true;
        }
        self.way = if self.awaits_key {
            Way::Drop
        } else {
            Way::Quic
        };
        self.starts = key;
    }

    fn ask_for_key(&mut self, now: Instant) {
        if (self.asked).is_none_or(|at| now.saturating_duration_since(at) >= ASK_AGAIN) {
            self.asked = Some(now);
            self.ask = true;
        }
    }

    /// Takes back frames none of which has gone out yet, and their numbers.
    fn drop_unsent(&mut self) {
        let started = self.queue.iter().rposition(|q| q.started);
        let begun = started.map(|i| self.queue[i].frame);
        while self.queue.back().is_some_and(|q| Some(q.frame) != begun) {
            let Some(q) = self.queue.pop_back() else {
                break;
            };
            self.queued -= q.datagrams.iter().map(Bytes::len).sum::<usize>();
            if self.kept.back().is_some_and(|k| k.seq == q.seq) {
                self.kept.pop_back();
            }
            self.seq = q.seq;
        }
    }

    /// Cuts a message into datagrams, with the parity it needs now.
    fn split(&mut self, kind: u8, key: bool, seq: u32, msg: &[u8], out: &mut Vec<Bytes>) -> bool {
        let max = self.to.max_size();
        let room = max.min(wire::MAX_DATAGRAM).saturating_sub(wire::HEADER);
        // Below what QUIC guarantees, it takes none.
        if room < 256 {
            return false;
        }
        let shards = msg.len().div_ceil(room).max(1);
        let k = shards.min(wire::GROUP);
        let m = parity_shards(k, shards.div_ceil(wire::GROUP), self.loss.now(), key);
        let parity = m as f32 / k as f32;
        wire::split(kind, key, seq, &mut self.group, msg, parity, max, out)
    }

    fn wakes(&self) -> bool {
        self.waits() || self.idle
    }

    /// If all of the last message got lost, nothing after it tells the viewer so, and none
    /// may come: a still screen, or a host that waits for the viewer's word before it sends
    /// more. How long until something is to be done about that, `None` if all is well.
    fn probe(&mut self, now: Instant) -> Option<Duration> {
        let last = self.kept.back()?;
        if (self.seen.wrapping_sub(last.seq) as i32) > 0 || self.probes >= PROBES {
            return None;
        }
        let rtt = self.to.rtt().min(Duration::from_secs(1));
        let left =
            (last.at + (rtt + PROBE_AFTER) * (1 << self.probes)).saturating_duration_since(now);
        if left.is_zero() {
            self.probes += 1;
            let few = last.datagrams.iter().take(PROBE);
            self.repeats.extend(few.cloned());
            return Some(self.pump(now).unwrap_or(TICK));
        }
        Some(left)
    }

    fn waits(&self) -> bool {
        !self.queue.is_empty() || !self.repeats.is_empty()
    }

    /// The pace at least, bytes per second.
    fn least_speed(&self) -> f64 {
        let pace = if self.loss.now() > 0.0 {
            PACE_LOSSY
        } else if self.to.rtt() <= NEAR {
            PACE_NEAR
        } else {
            PACE
        };
        self.target_kbps * 125.0 * pace
    }

    /// Sends what is due. How long until there is more, `None` if nothing waits.
    fn pump(&mut self, now: Instant) -> Option<Duration> {
        let speed = self.speed.max(self.least_speed());
        let most = BURST.max(speed * TICK.as_secs_f64() * 2.0);
        let since = now.saturating_duration_since(self.paced).as_secs_f64();
        self.credit = (self.credit + speed * since).min(most);
        self.paced = now;
        while self.credit > 0.0 {
            if let Some(datagram) = self.repeats.front() {
                let len = datagram.len();
                self.refused = self.to.send(datagram.clone()).is_err() && len <= self.to.max_size();
                if self.refused {
                    return Some(TICK * 2);
                }
                self.credit -= len as f64;
                self.repeats.pop_front();
                continue;
            }
            let q = self.queue.front_mut()?;
            // Taken out with its last one.
            let datagram = q.datagrams.front()?;
            let len = datagram.len();
            let sent = self.to.send(datagram.clone()).is_ok();
            self.refused = !sent && len <= self.to.max_size();
            if self.refused {
                return Some(TICK * 2);
            }
            if sent {
                self.credit -= len as f64;
            }
            // Else the path takes smaller ones now, and this one is as good as lost.
            q.started = true;
            q.datagrams.pop_front();
            if q.datagrams.is_empty() {
                self.queue.pop_front();
            }
            self.queued -= len;
        }
        (self.waits()).then_some(TICK)
    }

    fn forget_old(&mut self, now: Instant) {
        let old = |k: &Kept| now.saturating_duration_since(k.at) >= RESEND_AGE;
        // The last one stays: a probe may be how the viewer hears of it.
        while self.kept.len() > 1 && self.kept.front().is_some_and(old) {
            self.kept.pop_front();
        }
    }

    fn feedback(
        &mut self,
        now: Instant,
        highest: u32,
        received: u32,
        lost: u32,
        _recovered: u32,
    ) -> Arrivals {
        if self.seq.wrapping_sub(highest) <= EPOCH_GAP / 2 {
            self.seen = highest.wrapping_add(1);
        }
        // From the viewer: more than any link carries in that time is nonsense.
        let (received, lost) = (received.min(100_000), lost.min(100_000));
        if now >= self.outdated {
            self.loss.add(now, received, lost);
        }
        Arrivals {
            received,
            lost,
            bytes: (received as f64 * self.useful) as usize,
        }
    }

    /// Sends a message again, if it is still worth it. What it returns goes on a stream.
    fn nack(&mut self, now: Instant, seq: u32) -> Option<Bytes> {
        self.forget_old(now);
        let since = now.saturating_duration_since(self.again_at).as_secs_f64();
        self.again *= (-since / RESEND_AGE.as_secs_f64()).exp();
        self.again_at = now;
        let most =
            (self.target_kbps * 125.0 * RESEND_AGE.as_secs_f64() * RESEND_SHARE).max(RESEND_LEAST);
        let k = self.kept.iter_mut().find(|k| k.seq == seq && !k.again)?;
        let len = k.message.len();
        // Where most of it got lost, all of it again would only add to the jam. The viewer
        // will want a keyframe, which costs less.
        if self.again > 1.0 && self.again + len as f64 > most {
            return None;
        }
        k.again = true;
        self.again += len as f64;
        if k.datagrams.len() > STREAMED {
            self.repeats.extend(k.datagrams.iter().cloned());
            self.pump(now);
            return None;
        }
        let mut out = BytesMut::with_capacity(wire::HEADER + len);
        out.put_u8(wire::VIDEO);
        out.put_u8(k.key as u8);
        out.put_u32(seq);
        out.put_u32(self.group);
        out.put_slice(&[0, 1, 0, 0]);
        out.put_u32(len as u32);
        out.put_slice(&k.message);
        self.group = self.group.wrapping_add(1);
        Some(out.freeze())
    }

    fn reset(&mut self) -> u32 {
        self.queue.clear();
        self.queued = 0;
        self.kept.clear();
        self.repeats.clear();
        self.frame = None;
        self.way = Way::Drop;
        self.awaits_key = true;
        self.asked = None;
        self.seq = self.seq.wrapping_add(EPOCH_GAP);
        self.seen = self.seq;
        self.seq
    }
}

#[cfg(test)]
mod tests;
