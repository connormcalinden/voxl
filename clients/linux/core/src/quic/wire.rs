//! The viewer's half of src/quic/wire.rs. A ring per kind retains shard masks
//! after delivery so reordered parity and duplicates don't inflate the loss count.
use super::fec;
use bytes::Bytes;

pub const HEAD: usize = 18;
const GROUP: usize = 32;
const MEMORY: usize = 32 << 20;
pub const VIDEO: u8 = 1;
pub const AUDIO: u8 = 2;

pub fn distance(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

#[derive(Clone, Copy, PartialEq)]
struct Shape {
    total: usize,
    size: usize,
    group: u32,
    key: bool,
}
impl Shape {
    fn shards(self) -> usize {
        self.total.div_ceil(self.size)
    }
    fn k(self, place: usize) -> usize {
        GROUP.min(self.shards() - place * GROUP)
    }
    // At most k shards stored per group, even when all of them are parity.
    fn cost(self) -> usize {
        self.shards() * (self.size + 128) + 256
    }
}

#[derive(Clone, Copy)]
pub struct Header {
    pub seq: u32,
    pub kind: u8,
    shape: Shape,
    index: usize,
    place: usize,
    m: usize,
}

impl Header {
    pub fn read(d: &[u8], resent: bool) -> Option<Self> {
        if d.len() <= HEAD || d.len() > if resent { 32 << 20 } else { 1200 } {
            return None;
        }
        let word = |i: usize| u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
        let [index, k, m, place] = [10, 11, 12, 13].map(|i| d[i] as usize);
        let shape = Shape {
            total: word(14) as usize,
            size: d.len() - HEAD,
            group: word(6).wrapping_sub(place as u32),
            key: d[1] & 1 != 0,
        };
        let n = shape.shards();
        if !matches!(d[0], VIDEO | AUDIO)
            || d[1] & !3 != 0
            || (d[1] & 2 != 0) != (index >= k)
            || index >= k + m
            || m > GROUP
            || shape.size > shape.total
            || n > 256 * GROUP
            || place * GROUP >= n
            || k != shape.k(place)
            || (resent && (n != 1 || index != 0 || d[0] != VIDEO))
        {
            return None;
        }
        Some(Self {
            seq: word(2),
            kind: d[0],
            shape,
            index,
            place,
            m,
        })
    }
    pub fn key(self) -> bool {
        self.shape.key
    }
    pub fn total(self) -> usize {
        self.shape.total
    }
}

#[derive(Default)]
struct Group {
    have: u64,
    parity: Option<usize>,
    shards: Vec<Option<Vec<u8>>>,
}

#[derive(Default)]
pub struct Slot {
    seq: u32,
    shape: Option<Shape>,
    groups: Vec<Group>,
    whole: usize,
    pub done: bool,
    pub key: bool,
    pub data: Option<Bytes>,
    pub late: Option<u64>,
    pub touched: Option<u64>,
    pub asked: Option<u64>,
}

impl Slot {
    fn cost(&self) -> usize {
        if self.done {
            0
        } else {
            self.shape.map_or(0, Shape::cost)
        }
    }
    fn close(&mut self) {
        if !self.done {
            for g in &mut self.groups {
                g.shards = Vec::new()
            }
            self.done = true;
        }
    }

    pub fn missing(&self) -> u64 {
        let Some(shape) = self.shape else { return 1 };
        let share = self
            .groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| Some(g.parity? as f64 / shape.k(i) as f64))
            .fold(0.0, f64::max);
        self.groups
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let k = shape.k(i);
                let m = g
                    .parity
                    .unwrap_or_else(|| (share * k as f64).ceil() as usize);
                (k + m) as u64 - u64::from(g.have.count_ones())
            })
            .sum()
    }
}

pub struct Lane {
    slots: Vec<Slot>,
    memory: usize,
    pub held: usize,
    pub received: u64,
    pub recovered: u64,
}

impl Lane {
    pub fn new(window: usize) -> Self {
        Self {
            slots: (0..window).map(|_| Slot::default()).collect(),
            memory: 0,
            held: 0,
            received: 0,
            recovered: 0,
        }
    }
    pub fn window(&self) -> usize {
        self.slots.len()
    }
    pub fn peek(&self, seq: u32) -> Option<&Slot> {
        let s = &self.slots[seq as usize % self.window()];
        (s.seq == seq).then_some(s)
    }
    pub fn slot(&mut self, seq: u32) -> &mut Slot {
        let i = seq as usize % self.window();
        let s = &mut self.slots[i];
        if s.seq != seq {
            self.memory -= s.cost();
            self.held -= s.data.as_ref().map_or(0, Bytes::len);
            *s = Slot {
                seq,
                ..Default::default()
            };
        }
        s
    }
    pub fn take(&mut self, seq: u32) -> Option<Bytes> {
        self.peek(seq)?;
        let s = self.slot(seq);
        let data = s.data.take();
        let cost = s.cost();
        s.close();
        self.memory -= cost;
        self.held -= data.as_ref().map_or(0, Bytes::len);
        data
    }
    pub fn finish(&mut self, seq: u32, key: bool, data: Bytes) {
        self.take(seq);
        self.held += data.len();
        let s = self.slot(seq);
        s.key = key;
        s.done = true;
        s.data = Some(data);
    }
    pub fn add(&mut self, h: Header, d: &[u8]) -> bool {
        let seq = h.seq;
        let s = self.slot(seq);
        if let Some(shape) = s.shape {
            if h.shape != shape {
                return false;
            }
        } else {
            s.shape = Some(h.shape);
            if !s.done {
                s.key = h.key()
            }
            s.groups = (0..h.shape.shards().div_ceil(GROUP))
                .map(|_| Group::default())
                .collect();
            self.memory += s.cost();
            if self.memory > MEMORY {
                // Only unfinished messages can grow. Evict the oldest first.
                let mut pending: Vec<_> = self
                    .slots
                    .iter()
                    .filter(|s| s.seq != seq && s.cost() > 0)
                    .map(|s| s.seq)
                    .collect();
                pending.sort_by_key(|&other| distance(other, seq));
                for old in pending {
                    self.take(old);
                    if self.memory <= MEMORY {
                        break;
                    }
                }
            }
        }
        let i = seq as usize % self.window();
        let s = &mut self.slots[i];
        let g = &mut s.groups[h.place];
        if *g.parity.get_or_insert(h.m) != h.m || g.have & (1 << h.index) != 0 {
            return false;
        }
        g.have |= 1 << h.index;
        self.received += 1;
        let k = h.shape.k(h.place);
        let count = g.have.count_ones() as usize;
        if s.done || count > k {
            return false;
        }
        if h.shape.shards() == 1 && h.index == 0 {
            self.finish(seq, h.key(), Bytes::copy_from_slice(&d[HEAD..]));
            return true;
        }
        if g.shards.is_empty() {
            g.shards.resize(k + h.m, None)
        }
        g.shards[h.index] = Some(d[HEAD..].to_vec());
        if count < k {
            return false;
        }
        let missing = g.shards[..k].iter().filter(|s| s.is_none()).count();
        if missing > 0 {
            if !fec::reconstruct(&mut g.shards, k) {
                return false;
            }
            self.recovered += missing as u64;
        }
        g.shards.truncate(k);
        s.whole += 1;
        if s.whole != s.groups.len() {
            return false;
        }
        let mut bytes = Vec::with_capacity(h.shape.shards() * h.shape.size);
        for g in &s.groups {
            for shard in g.shards.iter().flatten() {
                bytes.extend_from_slice(shard)
            }
        }
        bytes.truncate(h.shape.total);
        self.finish(seq, h.key(), bytes.into());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_and_inconsistent_datagrams_cannot_grow_the_lane() {
        let mut lane = Lane::new(1024);
        let mut d = [0; 1200];
        d[0] = VIDEO;
        d[11] = 32;
        d[14..18].copy_from_slice(&(9u32 << 20).to_be_bytes());
        for seq in 0u32..3000 {
            d[2..6].copy_from_slice(&seq.to_be_bytes());
            assert!(!lane.add(Header::read(&d, false).unwrap(), &d));
            assert!(lane.memory <= MEMORY);
        }
        assert!(lane.memory > 0);
        for len in 0..=HEAD {
            assert!(Header::read(&d[..len], false).is_none())
        }
        d[14..18].fill(255);
        assert!(Header::read(&d, false).is_none());
        // A single-shard message still fits and comes out once.
        d[2..6].copy_from_slice(&3000u32.to_be_bytes());
        d[11] = 1;
        d[14..18].copy_from_slice(&1u32.to_be_bytes());
        let d = &d[..HEAD + 1];
        let h = Header::read(d, false).unwrap();
        assert!(lane.add(h, d));
        assert!(!lane.add(h, d));
        assert_eq!(lane.take(3000).unwrap().as_ref(), &[0]);
    }
}
