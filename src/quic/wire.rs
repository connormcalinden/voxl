//! The datagrams that carry video and audio over QUIC: a message is cut into equal shards,
//! in groups that each get their own parity (`fec`). The viewer's half is
//! web/src/quic/wire.ts; tests/fixtures/quic-wire.json holds both to the same bytes.
//!
//! Big endian: `kind u8 | flags u8 | seq u32 | group u32 | index u8 | data_count u8 |
//! parity_count u8 | place u8 | total_len u32 | shard`. `index` counts the data shards, then
//! the parity ones. All groups of a message but the last hold `GROUP` data shards, and all
//! its shards have one length, so a shard's place follows from any one datagram.

use super::fec;
use bytes::{BufMut, Bytes, BytesMut};

pub const VIDEO: u8 = 1;
pub const AUDIO: u8 = 2;

pub const HEADER: usize = 18;
/// The largest datagram, header included.
pub const MAX_DATAGRAM: usize = 1200;
/// Most data shards in a group, and most parity shards.
pub const GROUP: usize = 32;
/// Most groups in a message: `place` is a byte.
const GROUPS: usize = 256;

const KEY: u8 = 1;
const PARITY: u8 = 2;

/// Append the datagrams for message `seq` to `out`, each at most `max` bytes. `parity` is
/// how many parity shards to add for each data shard, rounded up in every group: 0 is none,
/// and anything above it at least one. `group` numbers the groups and moves on by those
/// used. False, with nothing changed, if the message has to go another way: it is empty, or
/// too large.
#[allow(clippy::too_many_arguments)]
pub fn split(
    kind: u8,
    key: bool,
    seq: u32,
    group: &mut u32,
    msg: &[u8],
    parity: f32,
    max: usize,
    out: &mut Vec<Bytes>,
) -> bool {
    let room = max.min(MAX_DATAGRAM).saturating_sub(HEADER);
    if msg.is_empty() || room == 0 || msg.len().div_ceil(room) > GROUPS * GROUP {
        return false;
    }
    let shards = msg.len().div_ceil(room);
    // Spread evenly, for less padding than filling all but the last.
    let len = msg.len().div_ceil(shards);
    let size = HEADER + len;
    // Slightly less, as 5 * 0.4 may come out just above 2.
    let parity_for = |k: usize| ((k as f32 * parity - 1e-3).ceil() as usize).min(GROUP);

    for (place, data) in msg.chunks(GROUP * len).enumerate() {
        let k = data.len().div_ceil(len);
        // A share too small to survive the rounding above still asks for a shard.
        let m = parity_for(k).max((parity > 0.0) as usize);
        let header = |buf: &mut BytesMut, index: usize| {
            buf.put_u8(kind);
            buf.put_u8(if key { KEY } else { 0 } | if index < k { 0 } else { PARITY });
            buf.put_u32(seq);
            buf.put_u32(*group);
            buf.put_u8(index as u8);
            buf.put_u8(k as u8);
            buf.put_u8(m as u8);
            buf.put_u8(place as u8);
            buf.put_u32(msg.len() as u32);
        };
        // One allocation for the group, which its datagrams share.
        let mut buf = BytesMut::with_capacity((k + m) * size);
        for (index, shard) in data.chunks(len).enumerate() {
            header(&mut buf, index);
            buf.put_slice(shard);
            buf.put_bytes(0, len - shard.len());
        }
        for index in k..k + m {
            header(&mut buf, index);
            buf.put_bytes(0, len);
        }
        let (data, sums) = buf.split_at_mut(k * size);
        let mut sums: Vec<&mut [u8]> = sums.chunks_mut(size).map(|d| &mut d[HEADER..]).collect();
        fec::encode(data.chunks(size).map(|d| &d[HEADER..]), &mut sums);

        let buf = buf.freeze();
        out.extend((0..k + m).map(|i| buf.slice(i * size..(i + 1) * size)));
        *group = group.wrapping_add(1);
    }
    true
}

#[cfg(test)]
pub use join::Joiner;

/// The viewer's half, for tests.
#[cfg(test)]
mod join {
    use super::*;

    /// Messages of one kind that can be on their way at once; older ones are given up.
    pub const WINDOW: u32 = 64;
    /// Most memory for the unfinished messages of one kind, room for the largest message.
    pub const MEMORY: usize = 32 << 20;
    /// Counted for a shard on top of its bytes, and for each shard a group could have.
    const OVERHEAD: usize = 32;

    /// A datagram that makes sense on its own.
    struct Datagram<'a> {
        seq: u32,
        index: usize,
        k: usize,
        m: usize,
        place: usize,
        message: Shape,
        shard: &'a [u8],
    }

    /// What all datagrams of a message must agree on.
    #[derive(Clone, Copy, PartialEq)]
    struct Shape {
        key: bool,
        total: usize,
        shard: usize,
        /// Number of the message's first group.
        group: u32,
    }

    impl Shape {
        fn shards(&self) -> usize {
            self.total.div_ceil(self.shard)
        }
    }

    fn parse(d: &[u8]) -> Option<Datagram<'_>> {
        if d.len() <= HEADER || d.len() > MAX_DATAGRAM {
            return None;
        }
        let (h, shard) = d.split_at(HEADER);
        let u32_at = |at: usize| u32::from_be_bytes(h[at..at + 4].try_into().unwrap());
        let [index, k, m, place] = [10, 11, 12, 13].map(|at| h[at] as usize);
        let message = Shape {
            key: h[1] & KEY != 0,
            total: u32_at(14) as usize,
            shard: shard.len(),
            group: u32_at(6).wrapping_sub(place as u32),
        };
        let shards = message.shards();
        let sound = matches!(h[0], VIDEO | AUDIO)
            && h[1] & !(KEY | PARITY) == 0
            && (h[1] & PARITY != 0) == (index >= k)
            && index < k + m
            && m <= GROUP
            // Also rules out an empty message.
            && message.shard <= message.total
            && shards <= GROUPS * GROUP
            && place * GROUP < shards
            && k == GROUP.min(shards - place * GROUP);
        sound.then_some(Datagram {
            seq: u32_at(2),
            index,
            k,
            m,
            place,
            message,
            shard,
        })
    }

    struct Group {
        /// Data, then parity; only the data once `k` have come.
        shards: Vec<Option<Vec<u8>>>,
        m: usize,
        have: usize,
        whole: bool,
    }

    struct Message {
        seq: u32,
        shape: Shape,
        groups: Vec<Option<Group>>,
        whole: usize,
        memory: usize,
    }

    impl Message {
        /// Take a shard in; true once the message is whole.
        fn add(&mut self, d: Datagram) -> bool {
            if d.message != self.shape {
                return false;
            }
            let slot = &mut self.groups[d.place];
            if slot.is_none() {
                self.memory += (d.k + d.m) * OVERHEAD;
            }
            let group = slot.get_or_insert_with(|| Group {
                shards: vec![None; d.k + d.m],
                m: d.m,
                have: 0,
                whole: false,
            });
            // What came first is right.
            if group.whole || group.m != d.m || group.shards[d.index].is_some() {
                return false;
            }
            group.shards[d.index] = Some(d.shard.to_vec());
            group.have += 1;
            self.memory += d.shard.len() + OVERHEAD;
            if group.have == d.k {
                group.whole = fec::reconstruct(&mut group.shards, d.k);
                group.shards.truncate(d.k);
                self.whole += 1;
            }
            self.whole == self.groups.len()
        }

        fn bytes(self) -> Bytes {
            let mut all = Vec::with_capacity(self.shape.shards() * self.shape.shard);
            for shard in self.groups.into_iter().flatten().flat_map(|g| g.shards) {
                all.extend(shard.unwrap());
            }
            all.truncate(self.shape.total);
            all.into()
        }
    }

    /// The messages of one kind.
    #[derive(Default)]
    struct Lane {
        newest: Option<u32>,
        /// Bit n: message `newest - n` was handed on or given up.
        done: u64,
        pending: Vec<Message>,
    }

    impl Lane {
        fn push(&mut self, d: Datagram) -> Option<Bytes> {
            let seq = d.seq;
            let newest = *self.newest.get_or_insert(seq);
            // Below 0 if this one is newer. The numbers may wrap.
            let ahead = seq.wrapping_sub(newest) as i32;
            if ahead > 0 {
                self.newest = Some(seq);
                self.done = self.done.checked_shl(ahead as u32).unwrap_or(0);
                self.pending.retain(|m| seq.wrapping_sub(m.seq) < WINDOW);
            }
            let age = self.newest?.wrapping_sub(seq);
            if age >= WINDOW || self.done >> age & 1 == 1 {
                return None;
            }
            let at = match self.pending.iter().position(|m| m.seq == seq) {
                Some(at) => at,
                None => {
                    let groups = d.message.shards().div_ceil(GROUP);
                    self.pending.push(Message {
                        seq,
                        shape: d.message,
                        groups: (0..groups).map(|_| None).collect(),
                        whole: 0,
                        memory: groups * OVERHEAD,
                    });
                    self.pending.len() - 1
                }
            };
            if self.pending[at].add(d) {
                self.done |= 1 << age;
                return Some(self.pending.swap_remove(at).bytes());
            }
            while self.memory() > MEMORY {
                self.give_up_oldest();
            }
            None
        }

        fn memory(&self) -> usize {
            self.pending.iter().map(|m| m.memory).sum()
        }

        fn give_up_oldest(&mut self) {
            let newest = self.newest.unwrap_or(0);
            let age = |m: &Message| newest.wrapping_sub(m.seq);
            let oldest = (0..self.pending.len()).max_by_key(|&i| age(&self.pending[i]));
            if let Some(at) = oldest {
                let message = self.pending.swap_remove(at);
                self.done |= 1 << age(&message);
            }
        }
    }

    /// Puts datagrams back together, in whatever order and however often they come. Each
    /// message comes out once, as soon as enough of it is there: not in order, and not at
    /// all if too much was lost.
    #[derive(Default)]
    pub struct Joiner {
        video: Lane,
        audio: Lane,
    }

    impl Joiner {
        pub fn push(&mut self, datagram: &[u8]) -> Option<(u8, u32, Bytes)> {
            let d = parse(datagram)?;
            let (kind, seq) = (datagram[0], d.seq);
            let lane = if kind == VIDEO {
                &mut self.video
            } else {
                &mut self.audio
            };
            Some((kind, seq, lane.push(d)?))
        }

        /// Bytes held for unfinished messages.
        pub fn memory(&self) -> usize {
            self.video.memory() + self.audio.memory()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fec::tests::{times, weights, Rng};
    use super::join::{MEMORY, WINDOW};
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::{json, Value};
    use std::collections::{HashMap, HashSet};

    /// A message and the datagrams `split` makes of it.
    #[derive(Clone)]
    struct Sent {
        name: &'static str,
        kind: u8,
        key: bool,
        seq: u32,
        group: u32,
        next: u32,
        parity: f32,
        max: usize,
        msg: Vec<u8>,
        datagrams: Vec<Bytes>,
    }

    fn sent(
        name: &'static str,
        (kind, key, seq, group): (u8, bool, u32, u32),
        msg: Vec<u8>,
        parity: f32,
        max: usize,
    ) -> Sent {
        let (mut next, mut datagrams) = (group, Vec::new());
        assert!(split(
            kind,
            key,
            seq,
            &mut next,
            &msg,
            parity,
            max,
            &mut datagrams
        ));
        Sent {
            name,
            kind,
            key,
            seq,
            group,
            next,
            parity,
            max,
            msg,
            datagrams,
        }
    }

    /// Change one byte.
    fn with(d: &[u8], at: usize, to: u8) -> Vec<u8> {
        let mut d = d.to_vec();
        assert_ne!(d[at], to);
        d[at] = to;
        d
    }

    fn messages() -> Vec<Sent> {
        let mut rng = Rng(14);
        let mut m = |name, head, len, parity, max| {
            let mut msg = rng.bytes(len);
            msg[0] = 1;
            sent(name, head, msg, parity, max)
        };
        vec![
            m("tiny", (VIDEO, false, 7, 100), 1, 0.0, 1200),
            m("tiny with parity", (VIDEO, true, 8, 101), 5, 0.01, 1200),
            m("exactly one", (VIDEO, false, 9, 102), 1182, 0.0, 1200),
            m("one byte over", (VIDEO, false, 10, 103), 1183, 0.5, 1200),
            m("small", (VIDEO, false, 11, 104), 200, 0.4, 60),
            m("uneven", (VIDEO, true, 12, 105), 333, 0.4, 60),
            m("audio", (AUDIO, false, 11, 5), 150, 0.4, 60),
            m("full group", (VIDEO, false, 13, 106), 32 * 12, 0.25, 30),
            m("three groups", (VIDEO, true, 14, 107), 70 * 22 - 9, 0.1, 40),
            m(
                "group wraps",
                (VIDEO, false, 15, u32::MAX),
                40 * 22,
                0.1,
                40,
            ),
            m("before wrap", (VIDEO, false, u32::MAX, 0), 90, 0.4, 60),
            m("after wrap", (VIDEO, false, 0, 1), 90, 0.4, 60),
            m("window 0", (VIDEO, false, 1000, 200), 90, 0.4, 60),
            m("window 1", (VIDEO, false, 1001, 201), 90, 0.4, 60),
            m("window 64", (VIDEO, false, 1064, 202), 90, 0.4, 60),
        ]
    }

    struct Case {
        name: &'static str,
        joiner: Joiner,
        steps: Vec<Value>,
        /// The messages that came out.
        out: Vec<&'static str>,
    }

    impl Case {
        fn new(name: &'static str) -> Self {
            Case {
                name,
                joiner: Joiner::default(),
                steps: Vec::new(),
                out: Vec::new(),
            }
        }

        fn step(&mut self, all: &[Sent], datagram: &[u8], mut step: Value) {
            let out = self.joiner.push(datagram).map(|(kind, seq, msg)| {
                let m = all.iter().find(|m| (m.kind, m.seq) == (kind, seq)).unwrap();
                assert!(msg == m.msg, "{}: {} came out wrong", self.name, m.name);
                m.name
            });
            self.out.extend(out);
            step["out"] = json!(out);
            self.steps.push(step);
        }

        fn push(&mut self, all: &[Sent], name: &str, which: impl IntoIterator<Item = usize>) {
            let m = all.iter().find(|m| m.name == name).unwrap();
            for i in which {
                self.step(all, &m.datagrams[i], json!({"of": name, "i": i}));
            }
        }

        fn raw(&mut self, all: &[Sent], why: &str, datagram: &[u8]) {
            let step = json!({"raw": STANDARD.encode(datagram), "why": why});
            self.step(all, datagram, step);
        }

        fn end(self, out: &[&str]) -> Value {
            assert_eq!(self.out, out, "{}", self.name);
            json!({"name": self.name, "steps": self.steps})
        }
    }

    fn cases(all: &[Sent]) -> Vec<Value> {
        let named = |name: &str| all.iter().find(|m| m.name == name).unwrap();
        let count = |name: &str| named(name).datagrams.len();
        let mut cases = Vec::new();

        for (name, backwards) in [("in order", false), ("backwards", true)] {
            let mut c = Case::new(name);
            let mut want = Vec::new();
            for m in all.iter().filter(|m| !m.name.contains("wrap")) {
                let n = m.datagrams.len();
                if backwards {
                    c.push(all, m.name, (0..n).rev());
                } else {
                    c.push(all, m.name, 0..n);
                }
                want.push(m.name);
            }
            cases.push(c.end(&want));
        }

        // 5 data and 2 parity shards.
        let mut c = Case::new("as many lost as there is parity");
        c.push(all, "small", [0, 2, 4, 5, 6]);
        c.push(all, "uneven", 2..count("uneven"));
        c.push(all, "audio", [0, 1, 4, 5]);
        cases.push(c.end(&["small", "uneven", "audio"]));

        let mut c = Case::new("one more lost");
        c.push(all, "small", [0, 2, 5, 6]);
        c.push(all, "exactly one", []);
        c.push(all, "one byte over", [2]);
        cases.push(c.end(&[]));

        // Groups of 32 + 4, 32 + 4 and 6 + 1.
        let mut c = Case::new("losses in every group, last group first");
        c.push(all, "three groups", [72, 73, 74, 76, 77, 78]);
        c.push(
            all,
            "three groups",
            (36..72).filter(|i| ![36, 50, 67, 70].contains(i)),
        );
        c.push(
            all,
            "three groups",
            (0..36).filter(|i| ![1, 2, 30, 31].contains(i)),
        );
        cases.push(c.end(&["three groups"]));

        let mut c = Case::new("one group short");
        c.push(all, "three groups", 0..72);
        c.push(all, "three groups", 74..79);
        cases.push(c.end(&[]));

        let mut c = Case::new("mixed, and each datagram twice");
        for i in 0..7 {
            c.push(all, "uneven", [i, i]);
            c.push(all, "small", [6 - i, 6 - i]);
            c.push(
                all,
                "audio",
                (i < count("audio")).then_some([i, i]).into_iter().flatten(),
            );
        }
        c.push(all, "small", 0..7);
        // Its last shards.
        c.push(all, "uneven", 7..count("uneven"));
        c.push(all, "uneven", 0..count("uneven"));
        cases.push(c.end(&["audio", "small", "uneven"]));

        let mut c = Case::new("numbers that wrap");
        c.push(all, "before wrap", [0]);
        c.push(all, "after wrap", 0..count("after wrap"));
        c.push(all, "before wrap", [1, 2, 3]);
        c.push(all, "group wraps", (0..count("group wraps")).rev());
        cases.push(c.end(&["after wrap", "before wrap", "group wraps"]));

        let mut c = Case::new("too old");
        c.push(all, "window 0", [0]);
        c.push(all, "window 1", [0]);
        c.push(all, "window 64", 0..count("window 64"));
        c.push(all, "window 0", 0..count("window 0"));
        c.push(all, "window 1", 1..count("window 1"));
        c.push(all, "small", 0..count("small"));
        cases.push(c.end(&["window 64", "window 1"]));

        let good = &named("small").datagrams;
        let (data, parity) = (&good[1], &good[5]);
        let mut c = Case::new("malformed");
        c.raw(all, "empty", &[]);
        c.raw(all, "cut header", &data[..HEADER - 1]);
        c.raw(all, "no shard", &data[..HEADER]);
        c.raw(all, "too long", &[&data[..], &[0; MAX_DATAGRAM]].concat());
        c.raw(all, "kind 0", &with(data, 0, 0));
        c.raw(all, "kind 3", &with(data, 0, 3));
        c.raw(all, "unknown flag", &with(data, 1, 4));
        c.raw(all, "data called parity", &with(data, 1, 2));
        c.raw(all, "parity called data", &with(parity, 1, 0));
        c.raw(all, "index past the end", &with(parity, 10, 7));
        c.raw(all, "no data shards", &with(parity, 11, 0));
        c.raw(all, "wrong number of data shards", &with(data, 11, 6));
        c.raw(all, "33 parity shards", &with(data, 12, 33));
        c.raw(all, "group outside the message", &with(data, 13, 1));
        c.raw(all, "total of 0", &with(data, 17, 0));
        c.raw(all, "total too large", &with(data, 14, 255));
        c.raw(
            all,
            "shard longer than the message",
            &with(&good[0], 17, 39),
        );
        // None of it got in the way.
        c.push(all, "small", 0..5);
        cases.push(c.end(&["small"]));

        let mut c = Case::new("contradictions: the first one counts");
        c.push(all, "small", [0]);
        c.raw(all, "other keyframe flag", &with(data, 1, 1));
        c.raw(all, "other group", &with(data, 9, 105));
        c.raw(all, "other parity count", &with(data, 12, 3));
        c.raw(all, "other total", &with(data, 17, 199));
        c.raw(all, "other shard length", &[&data[..], &[1]].concat());
        c.raw(
            all,
            "same index, other bytes",
            &with(&good[0], 30, !good[0][30]),
        );
        c.push(all, "small", 1..5);
        cases.push(c.end(&["small"]));
        cases
    }

    /// The vectors both this file and the viewer's are tested with. Rewrite them with
    /// VOXL_WRITE_FIXTURES=1 after a change to the format.
    #[test]
    fn the_shared_vectors_hold() {
        let all = messages();
        let vectors = json!({
            "about": "Written by src/quic/wire.rs (VOXL_WRITE_FIXTURES=1). Bytes are base64. Joins: push each step's datagram (raw, or number i of a message) into one new Joiner; `out` names the message that comes out, if any.",
            "header": HEADER,
            "max_datagram": MAX_DATAGRAM,
            "group": GROUP,
            "window": WINDOW,
            "products": (0..40u32).map(|n| {
                let (a, b) = ((n * 37 + 2) as u8, (n * 91 + 128) as u8);
                [a, b, times(a, b)]
            }).collect::<Vec<_>>(),
            "weights": ([(1, 1), (5, 2), (32, 32)]).map(|(k, m)| {
                json!({"data_count": k, "parity_count": m, "rows": weights(k, m)})
            }),
            "messages": all.iter().map(|m| json!({
                "name": m.name,
                "kind": m.kind,
                "key": m.key,
                "seq": m.seq,
                "group": m.group,
                "next_group": m.next,
                "parity": m.parity as f64,
                "max": m.max,
                "message": STANDARD.encode(&m.msg),
                "datagrams": m.datagrams.iter().map(|d| STANDARD.encode(d)).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "joins": cases(&all),
        });
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/quic-wire.json");
        if std::env::var_os("VOXL_WRITE_FIXTURES").is_some() {
            let mut text = serde_json::to_string_pretty(&vectors).unwrap();
            text.push('\n');
            std::fs::write(path, text).unwrap();
        }
        let file: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(file == vectors, "{path} is out of date");
    }

    #[test]
    fn splits_as_asked() {
        let head = (VIDEO, false, 1, 0);
        for (len, parity, k, m) in [
            (1, 0.0, 1, 0),
            (1, 0.001, 1, 1),
            (5 * 1182, 0.4, 5, 2),
            (5 * 1182, 0.41, 5, 3),
            (32 * 1182, 0.01, 32, 1),
            (32 * 1182, 9.0, 32, 32),
            (5 * 1182, f32::NAN, 5, 0),
            (5 * 1182, -1.0, 5, 0),
        ] {
            // Never above 1200, whatever the session reports.
            let s = sent("", head, vec![3; len], parity, 9000);
            assert_eq!(s.datagrams.len(), k + m, "{len} bytes, {parity}");
            assert!(s.datagrams.iter().all(|d| d.len() <= MAX_DATAGRAM));
            assert_eq!((s.datagrams[0][11], s.datagrams[0][12]), (k as u8, m as u8));
        }
    }

    #[test]
    fn leaves_what_does_not_fit_alone() {
        let most = GROUPS * GROUP;
        for (len, max, fits) in [
            (0, 1200, false),
            (1, 0, false),
            (1, HEADER, false),
            (1, HEADER + 1, true),
            (most, HEADER + 1, true),
            (most + 1, HEADER + 1, false),
            (most * 1182, 1200, true),
            (most * 1182 + 1, 1200, false),
        ] {
            let (mut group, mut out) = (3, Vec::new());
            let msg = vec![1; len];
            let did = split(VIDEO, false, 1, &mut group, &msg, 0.0, max, &mut out);
            assert_eq!(did, fits, "{len} bytes in {max}");
            assert_eq!(out.is_empty(), !fits);
            assert_eq!(group, 3 + out.len().div_ceil(GROUP) as u32);
        }
    }

    /// The largest message fits the joiner's memory.
    #[test]
    fn the_largest_message_comes_through() {
        let msg = Rng(5).bytes(GROUPS * GROUP * 1182);
        let s = sent("", (VIDEO, true, 1, 0), msg, 0.0, 1200);
        let mut joiner = Joiner::default();
        let out: Vec<_> = (s.datagrams.iter().rev())
            .filter_map(|d| joiner.push(d))
            .collect();
        assert_eq!(out.len(), 1);
        assert!(out[0].2 == s.msg);
        assert_eq!(joiner.memory(), 0);
    }

    #[test]
    fn holds_only_so_much() {
        let mut joiner = Joiner::default();
        let mut last = None;
        for seq in 0..12 {
            let s = sent(
                "",
                (VIDEO, false, seq, 0),
                vec![seq as u8; 5_000_000],
                0.0,
                1200,
            );
            // All but one of each.
            for d in &s.datagrams[1..] {
                assert!(joiner.push(d).is_none());
                assert!(joiner.memory() <= MEMORY);
            }
            last = Some(s);
        }
        assert!(joiner.memory() > MEMORY / 2);
        // The oldest were given up, not the newest.
        let last = last.unwrap();
        assert!(joiner.push(&last.datagrams[0]).unwrap().2 == last.msg);
    }

    /// Tiny shards may not cost more memory than they are counted for.
    #[test]
    fn many_unfinished_messages_stay_within_the_window() {
        let mut joiner = Joiner::default();
        let mut most = 0;
        for seq in 0..1000 {
            let s = sent("", (AUDIO, false, seq, 0), vec![1; 100], 0.0, HEADER + 10);
            assert!(joiner.push(&s.datagrams[0]).is_none());
            if seq == WINDOW {
                most = joiner.memory();
            }
        }
        assert_eq!(joiner.memory(), most);
    }

    /// Random loss, copies and order: what can be put together is, exactly once.
    #[test]
    fn random_links() {
        for seed in 0..60 {
            let mut rng = Rng(seed);
            let mut joiner = Joiner::default();
            let (mut want, mut got) = (HashMap::new(), HashMap::new());
            let mut link: Vec<(usize, Bytes)> = Vec::new();
            let (start, loss) = (rng.draw() as u32, rng.below(30));
            let (mut groups, mut sent_so_far) = (rng.draw() as u32, 0);
            for n in 0..80 {
                let seq = start.wrapping_add(n);
                let kind = 1 + rng.below(2) as u8;
                let most = if n % 10 == 0 { 9000 } else { 400 };
                let len = 1 + rng.below(most);
                let msg = rng.bytes(len);
                let (parity, max) = (rng.below(6) as f32 / 10.0, 30 + rng.below(100));
                let mut out = Vec::new();
                let first = groups;
                let key = rng.below(9) == 0;
                assert!(split(
                    kind,
                    key,
                    seq,
                    &mut groups,
                    &msg,
                    parity,
                    max,
                    &mut out
                ));

                let mut arrived: HashMap<u32, usize> = HashMap::new();
                let mut needed: HashMap<u32, usize> = HashMap::new();
                for d in out {
                    let group = u32::from_be_bytes(d[6..10].try_into().unwrap());
                    needed.insert(group, d[11] as usize);
                    sent_so_far += 1;
                    if rng.below(100) < loss {
                        continue;
                    }
                    *arrived.entry(group).or_default() += 1;
                    for _ in 0..1 + rng.below(8) / 7 {
                        link.push((sent_so_far + rng.below(60), d.clone()));
                    }
                }
                assert_eq!(needed.len() as u32, groups.wrapping_sub(first));
                if needed.iter().all(|(g, k)| arrived.get(g) >= Some(k)) {
                    want.insert((kind, seq), msg);
                }
            }
            link.sort_by_key(|(at, _)| *at);
            for (_, d) in &link {
                if let Some((kind, seq, msg)) = joiner.push(d) {
                    let again = got.insert((kind, seq), msg.to_vec());
                    assert!(again.is_none(), "seed {seed}: {seq} twice");
                }
            }
            assert!(got == want, "seed {seed}");
        }
    }

    /// Damaged, made-up and contradictory datagrams: no panic, bounded memory, no number
    /// twice, and other messages still come through.
    #[test]
    fn random_rubbish() {
        for seed in 0..60 {
            let mut rng = Rng(1000 + seed);
            let mut joiner = Joiner::default();
            let mut seen = HashSet::new();
            let mut take = |out: Option<(u8, u32, Bytes)>| {
                if let Some((kind, seq, msg)) = out {
                    assert!(!msg.is_empty());
                    assert!(seen.insert((kind, seq)), "seed {seed}: {seq} twice");
                }
            };
            let mut group = 0;
            for seq in 0..60 {
                let mut out = Vec::new();
                let len = 1 + rng.below(3000);
                let msg = rng.bytes(len);
                assert!(split(
                    VIDEO, false, seq, &mut group, &msg, 0.3, 80, &mut out
                ));
                for d in &out {
                    let mut bad = d.to_vec();
                    match rng.below(4) {
                        0 => {
                            // Leaves the kind and number, so that it meets the real ones.
                            for _ in 0..1 + rng.below(3) {
                                let at = 6 + rng.below(12);
                                bad[at] = rng.draw() as u8;
                            }
                        }
                        1 => {
                            let to = rng.below(bad.len());
                            bad.truncate(to);
                        }
                        2 => {
                            let len = rng.below(1300);
                            bad = rng.bytes(len);
                            if len > 5 {
                                bad[0] = AUDIO;
                                bad[1] &= 3;
                            }
                        }
                        // One bit anywhere but in the high bytes of the number: a single
                        // jump there makes everything after it look old, as it should.
                        _ => {
                            let at = rng.below(bad.len());
                            if !(2..5).contains(&at) {
                                bad[at] ^= 1 << rng.below(8);
                            }
                        }
                    }
                    take(joiner.push(&bad));
                    take(joiner.push(d));
                    assert!(joiner.memory() <= MEMORY);
                }
            }
            // Well past everything the rubbish may have claimed.
            let s = sent("", (VIDEO, true, 1000, group), rng.bytes(3000), 0.3, 80);
            let out: Vec<_> = s.datagrams.iter().filter_map(|d| joiner.push(d)).collect();
            assert!(out.len() == 1 && out[0].2 == s.msg, "seed {seed}");
        }
    }

    /// Prints how fast it is: `cargo test --release wire::tests::speed -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn speed() {
        for (len, parity) in [
            (30_000, 0.0),
            (30_000, 0.1),
            (200_000, 0.05),
            (200_000, 0.4),
            (2_000_000, 0.4),
        ] {
            let msg = Rng(1).bytes(len);
            let (mut out, mut group) = (Vec::new(), 0);
            let mut times: Vec<f64> = (0..400)
                .map(|seq| {
                    out.clear();
                    let start = std::time::Instant::now();
                    split(VIDEO, true, seq, &mut group, &msg, parity, 1200, &mut out);
                    start.elapsed().as_secs_f64() * 1e6
                })
                .collect();
            times.sort_by(f64::total_cmp);
            let (p50, p99) = (times[200], times[396]);
            println!(
                "{len} bytes, parity {parity}: p50 {p50:.1} us, p99 {p99:.1} us, {:.2} GB/s",
                len as f64 / p50 / 1000.0
            );
        }
    }
}
