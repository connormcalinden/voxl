//! The sender, the rate control and a viewer that keeps to the contract, over a simulated
//! link: a rate, a queue that drops what doesn't fit, a delay and random loss, all from a
//! seed. Only what comes from the viewer never gets lost: that is the WebSocket.

use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Copy)]
struct Link {
    rtt: f64,
    kbps: fn(f64) -> f64,
    loss: fn(f64) -> f64,
    /// Bytes the slowest router holds.
    queue: usize,
    seed: u64,
}

const LINK: Link = Link {
    rtt: 40.0,
    kbps: |_| 60_000.0,
    loss: |_| 0.0,
    queue: 256 * 1024,
    seed: 1,
};

/// IP, UDP, QUIC and WebTransport around each datagram.
const AROUND: usize = 64;
const FPS: f64 = 60.0;
const STEP: f64 = 0.25;

/// A number from 0 to 1 (splitmix64).
fn random(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (z ^ (z >> 31)) as f64 / u64::MAX as f64
}

#[derive(Clone)]
enum Cargo {
    Datagram([u8; wire::HEADER]),
    /// A piece of a message sent again, which QUIC repeats until it is there.
    Piece(u32),
}

struct Shown {
    at: f64,
    delay: f64,
}

#[derive(Default)]
struct Outcome {
    /// Frames there were to send, those sent, and those that the viewer saw.
    due: usize,
    sent: Vec<f64>,
    shown: Vec<Shown>,
    targets: Vec<(f64, f64)>,
    keyframes: usize,
    again: usize,
    parity: f64,
}

impl Outcome {
    fn delays(&self, from: f64, to: f64) -> Vec<f64> {
        let within = self.shown.iter().filter(|s| (from..to).contains(&s.at));
        let mut v: Vec<f64> = within.map(|s| s.delay).collect();
        v.sort_by(f64::total_cmp);
        v
    }
    fn delay(&self, from: f64, to: f64, share: f64) -> f64 {
        let v = self.delays(from, to);
        v.get(((v.len() as f64 - 1.0) * share).round() as usize)
            .copied()
            .unwrap_or(9999.0)
    }
    /// Of the frames there were to show in that time.
    fn share_shown(&self, from: f64, to: f64) -> f64 {
        self.delays(from, to).len() as f64 / ((to - from) * FPS / 1000.0)
    }
    fn longest_gap(&self, from: f64, to: f64) -> f64 {
        let at = self.shown.iter().map(|s| s.at);
        let at: Vec<f64> = at.filter(|t| (from..to).contains(t)).collect();
        at.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max)
    }
    fn target(&self, from: f64, to: f64) -> f64 {
        let within = self.targets.iter().filter(|t| (from..to).contains(&t.0));
        let v: Vec<f64> = within.map(|t| t.1).collect();
        v.iter().sum::<f64>() / v.len().max(1) as f64
    }
}

/// What the viewer has of a message.
#[derive(Default)]
struct Partial {
    have: HashSet<(u8, u8)>,
    groups: HashMap<u8, usize>,
    whole: usize,
    done: bool,
    got: u32,
    /// When a later one came, when something of it did, and when it was asked for.
    late: Option<f64>,
    touched: f64,
    asked: Option<f64>,
}

/// Puts messages in order as web/src/quic/order.ts does.
struct Viewer {
    next: Option<u32>,
    parts: BTreeMap<u32, Partial>,
    highest: u32,
    awaits_key: bool,
    /// When to ask for a keyframe (again).
    key_at: f64,
    asked_key: f64,
    /// Messages before it were looked at for lost datagrams.
    counted: u32,
    received: u32,
    lost: u32,
}

/// `secs` of a screen whose changes take `content` kbit/s to show.
fn run(link: Link, secs: f64, content: f64) -> Outcome {
    let start = Instant::now() + Duration::from_secs(20);
    let time = |t: f64| start + Duration::from_secs_f64(t / 1000.0);
    let mut state = link.seed;
    let to = Arc::new(Fake::default());
    let mut core = Core::new(to.clone(), start);
    let first = core.reset();
    let mut path = Path::new(start);
    path.datagrams(start, core.feedback(start, 0, 0, 0, 0));
    let mut rc = RateCtl::new(start, 100_000.0, 2000.0);
    let mut out = Outcome::default();

    // The host: frame, when sent, bytes, and those of the messages in flight.
    let mut inflight: VecDeque<(u32, f64, usize)> = VecDeque::new();
    let mut messages: HashMap<u32, (u32, bool)> = HashMap::new();
    let mut sizes: HashMap<u32, u32> = HashMap::new();
    let (mut frame, mut due, mut key) = (0u32, 0.0, true);
    let mut pings: VecDeque<f64> = VecDeque::new();
    // The link: what waits, what is on its way, and what QUIC sends once more at a time.
    let mut waits: VecDeque<(Cargo, f64)> = VecDeque::new();
    let mut waiting = 0;
    let mut way: VecDeque<(f64, Cargo)> = VecDeque::new();
    let mut repeats: Vec<(f64, u32)> = Vec::new();
    let mut pieces: HashMap<u32, usize> = HashMap::new();
    let (mut bytes, mut useful) = (0, 0);
    let mut viewer = Viewer {
        next: None,
        parts: BTreeMap::new(),
        highest: 0,
        awaits_key: true,
        key_at: f64::MAX,
        asked_key: f64::MIN,
        counted: 0,
        received: 0,
        lost: 0,
    };
    enum Up {
        Ack(u32),
        Nack(u32),
        Key,
        Feedback(u32, u32, u32),
    }
    let mut up: VecDeque<(f64, Up)> = VecDeque::new();

    for step in 0..(secs * 1000.0 / STEP) as u64 {
        let t = step as f64 * STEP;
        let now = time(t);
        let kbps = (link.kbps)(t);
        if t % 500.0 == 0.0 {
            pings.push_back(link.rtt + waiting as f64 * 8.0 / kbps);
            if pings.len() > 20 {
                pings.pop_front();
            }
        }
        let rtt = pings.iter().copied().fold(f64::MAX, f64::min).round();

        // What the viewer said.
        while up.front().is_some_and(|u| u.0 <= t) {
            match up.pop_front().unwrap().1 {
                Up::Ack(id) => {
                    let mut new: Option<Batch> = None;
                    while inflight.front().is_some_and(|f| f.0 <= id) {
                        let (_, sent, bytes) = inflight.pop_front().unwrap();
                        let new = new.get_or_insert(Batch {
                            first_sent: time(sent),
                            last_sent: time(sent),
                            frames: 0,
                            bytes: 0,
                        });
                        new.last_sent = time(sent);
                        new.frames += 1;
                        new.bytes += bytes;
                    }
                    if let Some(new) = new {
                        path.received(now, new, rtt);
                    }
                }
                Up::Nack(seq) => {
                    out.again += 1;
                    if let Some(b) = core.nack(now, seq) {
                        let n = b.len().div_ceil(1100);
                        pieces.insert(seq, n);
                        repeats.extend((0..n).map(|_| (t, seq)));
                    }
                }
                Up::Key => key = true,
                Up::Feedback(highest, received, lost) => {
                    path.datagrams(now, core.feedback(now, highest, received, lost, 0));
                }
            }
        }

        // The host.
        let pipe = Pipe {
            frames: inflight.len(),
            age: inflight.front().map_or(0.0, |f| t - f.1),
            bytes: inflight.iter().map(|f| f.2).sum(),
            bytes_age: inflight.front().map_or(0.0, |f| t - f.1),
            ..Default::default()
        };
        if t.fract() == 0.0 {
            let mut view = [View {
                path: &mut path,
                pipe,
                rtt,
            }];
            rc.update(now, 1000.0 / FPS, &mut view);
            out.targets.push((t, rc.target));
        }
        if t >= due {
            let free = !pipe.full(path.trip(rtt), rc.target, 1000.0 / FPS);
            if key || free {
                let interval = 1000.0 / FPS;
                let bits = if key {
                    (content * 100.0).min(rc.target * 20.0)
                } else {
                    let varies = 0.7 + 0.6 * random(&mut state);
                    (content * varies).min(rc.target) * interval
                };
                frame += 1;
                core.pace(now, FPS as u32, rc.target as u32);
                let seq = core.seq;
                let message = video(frame, key, (bits / 8.0) as usize);
                useful += message.len();
                inflight.push_back((frame, t, message.len()));
                assert_eq!(core.send(now, message), Sent::Quic);
                if core.seq != seq || key {
                    messages.insert(core.seq - 1, (frame, key));
                    let sent = core.kept.back().unwrap().datagrams.len();
                    sizes.insert(core.seq - 1, sent as u32);
                }
                out.keyframes += key as usize;
                out.sent.push(t);
                key = std::mem::take(&mut core.ask);
                out.due += 1;
                due += interval;
            } else if t >= due + 1000.0 / FPS {
                out.due += 1;
                due += 1000.0 / FPS;
            }
        }
        if core.pump(now).is_none() {
            core.probe(now);
        }

        // The link.
        let mut enter = |cargo: Cargo, len: usize| {
            if waiting + len > link.queue {
                return Some(cargo);
            }
            waiting += len;
            waits.push_back((cargo, len as f64 * 8.0));
            None
        };
        for d in to.sent.lock().drain(..) {
            bytes += d.len();
            let header = d[..wire::HEADER].try_into().unwrap();
            enter(Cargo::Datagram(header), d.len() + AROUND);
        }
        let mut lost = Vec::new();
        repeats.retain(|&(at, seq)| {
            if at > t {
                return true;
            }
            lost.extend(enter(Cargo::Piece(seq), 1200));
            false
        });
        let mut room = kbps * STEP;
        while let Some(w) = waits.front_mut() {
            let part = room.min(w.1);
            room -= part;
            w.1 -= part;
            if w.1 > 0.0 {
                break;
            }
            let (cargo, _) = waits.pop_front().unwrap();
            waiting -= match &cargo {
                Cargo::Datagram(h) => {
                    // All shards of a message are one size.
                    let total = u32::from_be_bytes(h[14..18].try_into().unwrap()) as usize;
                    total.div_ceil(total.div_ceil(1200 - wire::HEADER)) + wire::HEADER + AROUND
                }
                Cargo::Piece(_) => 1200,
            };
            if random(&mut state) < (link.loss)(t) {
                lost.push(cargo);
            } else {
                way.push_back((t + link.rtt / 2.0, cargo));
            }
        }
        for cargo in lost {
            if let Cargo::Piece(seq) = cargo {
                // Acks of what came after tell, or a timeout.
                repeats.push((t + link.rtt * 1.25 + 10.0, seq));
            }
        }

        // The viewer.
        let v = &mut viewer;
        let patience = f64::max(12.0, link.rtt / 2.0 + 5.0);
        while way.front().is_some_and(|w| w.0 <= t) {
            let (_, cargo) = way.pop_front().unwrap();
            let seq = match cargo {
                Cargo::Datagram(h) => {
                    v.received += 1;
                    let u32_at = |i: usize| u32::from_be_bytes(h[i..i + 4].try_into().unwrap());
                    let (seq, index, k, place) = (u32_at(2), h[10], h[11] as usize, h[13]);
                    let shards = (u32_at(14) as usize).div_ceil(1200 - wire::HEADER);
                    let p = v.parts.entry(seq).or_default();
                    // One sent again only counts if the first didn't come.
                    if p.have.insert((place, index)) {
                        let have = p.groups.entry(place).or_default();
                        *have += 1;
                        p.got += 1;
                        p.whole += (*have == k) as usize;
                        p.done |= p.whole == shards.div_ceil(wire::GROUP);
                    }
                    seq
                }
                Cargo::Piece(seq) => {
                    let left = pieces.get_mut(&seq).unwrap();
                    *left -= 1;
                    v.parts.entry(seq).or_default().done |= *left == 0;
                    seq
                }
            };
            v.parts.get_mut(&seq).unwrap().touched = t;
            if v.next.is_none() {
                (v.next, v.highest, v.counted) = (Some(first), first, first);
            }
            v.highest = v.highest.max(seq);
        }
        let Some(mut next) = v.next else { continue };
        for seq in v.counted..v.highest {
            if seq >= next {
                v.parts.entry(seq).or_default();
            }
            if let Some(p) = v.parts.get_mut(&seq) {
                p.late.get_or_insert(t);
            }
        }
        loop {
            if v.awaits_key {
                // Something of a keyframe is enough to wait for the rest, and to ask for it.
                let some = |(s, p): (&u32, &Partial)| {
                    (*s >= next && (p.got > 0 || p.done) && messages[s].1).then_some(*s)
                };
                match v.parts.iter().find_map(some) {
                    Some(s) => next = s,
                    None => break,
                }
                v.awaits_key = false;
                v.key_at = v.key_at.max(t + 500.0);
            }
            if !v.parts.get(&next).is_some_and(|p| p.done) {
                break;
            }
            v.key_at = f64::MAX;
            let id = messages[&next].0;
            let sent = out.sent[id as usize - 1];
            out.shown.push(Shown {
                at: t,
                delay: t - sent,
            });
            up.push_back((t + link.rtt / 2.0, Up::Ack(id)));
            next += 1;
        }
        v.next = Some(next);
        if !v.awaits_key {
            let limit = f64::max(60.0, 2.0 * link.rtt);
            for (&seq, p) in v.parts.range_mut(next..).filter(|(_, p)| !p.done) {
                let from = p.late.unwrap_or(p.touched);
                let asked = match p.asked {
                    Some(at) => at,
                    None if t < from + patience => continue,
                    None => {
                        up.push_back((t + link.rtt / 2.0, Up::Nack(seq)));
                        *p.asked.insert(t)
                    }
                };
                let end = (p.touched + patience).min(asked + 2.0 * limit);
                if seq == next && t >= end.max(asked + limit) {
                    v.awaits_key = true;
                    v.next = Some(next + 1);
                    let again = v.asked_key + f64::max(100.0, 2.0 * link.rtt);
                    v.key_at = v.key_at.min(t.max(again));
                    break;
                }
            }
        }
        if t >= v.key_at {
            v.asked_key = t;
            v.key_at = t + 500.0;
            up.push_back((t + link.rtt / 2.0, Up::Key));
        }
        if t % 50.0 == 0.0 {
            // As the viewer counts: of a message of which nothing came, it only knows that.
            while v.counted < v.highest {
                let Some(p) = v.parts.get(&v.counted) else {
                    v.counted += 1;
                    continue;
                };
                if p.late.is_none_or(|at| t < at + patience) {
                    break;
                }
                v.lost += match p.got {
                    0 => 1,
                    got => sizes[&v.counted].saturating_sub(got),
                };
                v.counted += 1;
            }
            let keep = v.counted.min(v.next.unwrap());
            v.parts = v.parts.split_off(&keep);
            let (received, lost) = (std::mem::take(&mut v.received), std::mem::take(&mut v.lost));
            if received + lost > 0 {
                let said = Up::Feedback(v.highest, received, lost);
                up.push_back((t + link.rtt / 2.0, said));
            }
        }
    }
    let unique: HashSet<_> = messages.values().map(|m| m.0).collect();
    assert!(out.shown.len() <= unique.len(), "no frame twice");
    out.parity = bytes as f64 / useful as f64 - 1.0;
    out
}

fn report(name: &str, o: &Outcome, from: f64, to: f64) {
    println!(
        "{name:<26} {:>5.1}% shown, delay p50 {:>5.1} p95 {:>5.1} max {:>5.1} ms, gap {:>4.0} ms, cap {:>6.0} kbps, {} keyframes, {} again, {:.0}% extra",
        o.share_shown(from, to) * 100.0,
        o.delay(from, to, 0.5),
        o.delay(from, to, 0.95),
        o.delay(from, to, 1.0),
        o.longest_gap(from, to),
        o.target(from, to),
        o.keyframes,
        o.again,
        o.parity * 100.0
    );
}

const LOSSES: [fn(f64) -> f64; 6] = [|_| 0.0, |_| 0.01, |_| 0.03, |_| 0.05, |_| 0.10, |_| 0.15];

/// 60 Mbit/s, but 6 from 4 s to 10 s.
fn dipping(t: f64) -> f64 {
    if (4000.0..10_000.0).contains(&t) {
        6000.0
    } else {
        60_000.0
    }
}

fn with_loss(content: f64, loss: fn(f64) -> f64, seed: u64, secs: f64) -> Outcome {
    let o = run(Link { loss, seed, ..LINK }, secs, content);
    let name = format!("{content} kbps, {:.0}% loss", loss(0.0) * 100.0);
    report(&name, &o, 2000.0, secs * 1000.0);
    o
}

fn with_dip(queue: usize, loss: fn(f64) -> f64, seed: u64) -> Outcome {
    let link = Link {
        kbps: dipping,
        loss,
        queue,
        seed,
        ..LINK
    };
    let o = run(link, 14.0, 80_000.0);
    let name = format!("{} KB, {:.0}% loss", queue >> 10, loss(0.0) * 100.0);
    for (part, from, to) in [
        ("before", 2000.0, 4000.0),
        ("1st s", 4000.0, 5000.0),
        ("rest", 5000.0, 10_000.0),
        ("after", 11_000.0, 14_000.0),
    ] {
        report(&format!("{name}, {part}"), &o, from, to);
    }
    o
}

/// Loss up to 10% is no congestion: the bitrate stays, and hardly any frame is late.
#[test]
fn random_loss_costs_neither_frames_nor_bitrate() {
    for loss in &LOSSES[..5] {
        let o = with_loss(20_000.0, *loss, 1, 6.0);
        let (from, to) = (2000.0, 6000.0);
        assert!(o.share_shown(from, to) > 0.97);
        assert!(o.delay(from, to, 0.5) < 32.0);
        assert!(o.delay(from, to, 0.95) < 60.0);
        assert!(o.longest_gap(from, to) < 200.0);
        assert!(o.target(from, to) > 30_000.0);
    }
}

/// A full link is, whether its queue is long enough to show as delay or only as loss.
#[test]
fn a_link_that_gets_slower_is_followed_down_and_up() {
    for (queue, loss) in [(64 << 10, LOSSES[0]), (256 << 10, LOSSES[2])] {
        let o = with_dip(queue, loss, 1);
        let (from, to) = (5000.0, 10_000.0);
        assert!((2500.0..6000.0).contains(&o.target(from, to)));
        assert!(o.share_shown(from, to) > 0.85);
        assert!(o.delay(from, to, 0.5) < 70.0);
        assert!(o.longest_gap(4000.0, to) < 1000.0);
        assert!(o.share_shown(11_000.0, 14_000.0) > 0.85);
        assert!(o.target(11_000.0, 14_000.0) > 7000.0);
    }
}

/// All of it, for the numbers. Takes minutes.
#[test]
#[ignore]
fn table() {
    for seed in 1..=2 {
        println!("seed {seed}");
        for rtt in [2.0, 100.0] {
            for loss in LOSSES {
                let o = run(
                    Link {
                        rtt,
                        loss,
                        seed,
                        ..LINK
                    },
                    10.0,
                    20_000.0,
                );
                let name = format!("{rtt} ms RTT, {:.0}% loss", loss(0.0) * 100.0);
                report(&name, &o, 2000.0, 10_000.0);
            }
        }
        for content in [3000.0, 20_000.0, 80_000.0] {
            for loss in LOSSES {
                with_loss(content, loss, seed, 10.0);
            }
        }
        for queue in [64 << 10, 256 << 10, 1 << 20] {
            for loss in [LOSSES[0], LOSSES[2]] {
                with_dip(queue, loss, seed);
            }
        }
    }
}
