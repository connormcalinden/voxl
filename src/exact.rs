//! Exact pixels for settled text: once a part of the screen has stopped changing, its blocks
//! go to the viewer as lossless PNG patches, which it shows over the video until they change.
//! Text packs into fewer bytes that way than H.264 needs to make it sharp, and keeps the full
//! colour resolution 4:2:0 video can't carry. Pictures stay with the video.
//!
//! A patch must never cover something newer. All of this runs on the capture thread, which
//! notes every change (`changed`) before the frame with it is encoded and tells the viewers
//! right away to drop the blocks; until the frame arrives they show the video as it was.
//! Patches are packed on a thread of their own, and blocks that changed meanwhile are left out
//! when the patch goes out, so on the wire no patch follows the clear that overtook it.

use crate::hub::{Client, Hub, Out};
use bytes::Bytes;
use std::borrow::Cow;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Take back exact blocks: type, 0, then runs of blocks (first u32, count u16). None: all.
pub const CLEAR: u8 = 0x06;
/// Exact blocks: type, 0, frame id (u32), column, row, columns, rows (u16 each), a bit per
/// block that counts, and the PNG.
pub const PATCH: u8 = 0x07;

/// Rows of blocks in a patch at most, so that packing one takes a few ms.
const MAX_ROWS: usize = 8;
/// How long the link may be busy (at the bitrate cap) with one patch: what a change on screen
/// may find ahead of it.
const PATCH_MS: usize = 12;
/// More colours than this make a block a picture. Smoothed text on a coloured background has
/// some dozens.
const TEXT_COLOURS: usize = 128;
/// Blocks that take more bytes than this are left to the video, which needs about as many
/// for dense text.
const MAX_BLOCK_BYTES: usize = 170;
/// On top of that for a patch: a few blocks have little to repeat, and the PNG's own framing.
const SPARE_BYTES: usize = 1024;
/// How long to wait for a capturer that hasn't the settled pixels, before the video sharpens
/// the screen without.
const PATIENCE: Duration = Duration::from_millis(1500);
/// Reading the settled pixels holds up the capture thread. Longer than this is too long.
const SLOW: Duration = Duration::from_millis(5);
/// Failed or slow reads in a row after which exact text takes a break, and how far apart they
/// are: a game that has the GPU busy for a moment mustn't end it.
const MAX_STRIKES: u32 = 5;
const RETRY: Duration = Duration::from_millis(200);
/// How long a break is. Each that follows without a good read between is twice as long.
const BREAK: Duration = Duration::from_secs(30);
const LONGEST_BREAK: Duration = Duration::from_secs(15 * 60);
/// The longest that packing may take: it's a matter of a few ms.
const STUCK: Duration = Duration::from_secs(3);

/// What a capturer has of the rows asked for. None: not now, ask again. An error counts
/// against exact text, which takes a break after a few.
pub type Read<'a> = Result<Option<Rows<'a>>, String>;

/// Rows of the last captured frame in full colour.
pub struct Rows<'a> {
    /// BGRX, starting with the first row asked for.
    pub px: Cow<'a, [u8]>,
    pub stride: usize,
    /// Blocks (counted from the first asked for, row by row; ascending) whose pixels aren't
    /// the frame's, for the video to sharpen.
    pub unsure: Vec<usize>,
    /// Blocks to ask for again (ascending).
    pub later: Vec<usize>,
}

impl Rows<'_> {
    /// Whether there are `h` rows of `w` pixels.
    fn holds(&self, w: usize, h: usize) -> bool {
        self.stride >= w * 4 && self.px.len() >= (h - 1) * self.stride + w * 4
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    /// As the video has it.
    Video,
    /// The viewers show it exactly: any change has to be announced.
    Exact,
    /// Not text: the video's to sharpen, until it changes.
    Picture,
}

/// Blocks to pack, or packed.
struct Patch {
    /// First column and row, columns and rows, in blocks.
    at: (usize, usize),
    size: (usize, usize),
    /// Width and height in pixels.
    px: (usize, usize),
    /// The blocks that count, and which of their changes they show.
    blocks: Vec<(usize, u32)>,
    rgb: Vec<u8>,
    png: Vec<u8>,
}

pub struct Exact {
    enabled: bool,
    /// Every viewer shows patches, and has a picture to put them on.
    on: bool,
    w: usize,
    h: usize,
    cols: usize,
    rows: usize,
    state: Vec<State>,
    /// When each block changed last, and how often it has.
    since: Vec<Instant>,
    changes: Vec<u32>,
    /// The exact blocks' pixels (RGB): apps often draw the same again.
    sent: Vec<u8>,
    /// The packer has a patch, since then.
    packing: Option<Instant>,
    ready: Option<Patch>,
    /// Bytes a block took lately.
    cost: usize,
    /// Rows of blocks in the next patch at most: fewer after one that came out too big.
    most_rows: usize,
    /// Since when there are no pixels to be had, or no room to send them.
    refused: Option<Instant>,
    /// Failed or slow reads in a row, and when to read again after one.
    strikes: u32,
    retry: Option<Instant>,
    /// Taking a break until then, and how long the next is.
    rests: Option<Instant>,
    rest: Duration,
    /// Something in here doesn't work: no more patches. Those shown are still cleared.
    stopped: bool,
    tx: mpsc::Sender<Patch>,
    rx: mpsc::Receiver<Patch>,
}

impl Exact {
    pub fn new(enabled: bool, w: usize, h: usize, hub: &Arc<Hub>) -> Self {
        let enabled = enabled && !hub.exact_off.load(Ordering::Relaxed);
        let (tx, jobs) = mpsc::channel::<Patch>();
        let (done, rx) = mpsc::channel();
        if enabled {
            let hub = hub.clone();
            // Without the thread, the first patch finds the channel closed.
            let _ = std::thread::Builder::new()
                .name("exact".into())
                .spawn(move || {
                    // The capture thread's priority isn't for this.
                    crate::rt::normal();
                    while let Ok(mut p) = jobs.recv() {
                        p.png = pack(&p.rgb, p.px).unwrap_or_default();
                        if done.send(p).is_err() {
                            return;
                        }
                        hub.wake();
                    }
                });
        }
        let (cols, rows) = (w.div_ceil(16), h.div_ceil(16));
        let n = cols * rows;
        Exact {
            enabled,
            on: false,
            w,
            h,
            cols,
            rows,
            state: vec![State::Video; n],
            since: vec![Instant::now(); n],
            changes: vec![0; n],
            sent: if enabled { vec![0; w * h * 3] } else { vec![] },
            packing: None,
            ready: None,
            cost: 40,
            most_rows: MAX_ROWS,
            refused: None,
            strikes: 0,
            retry: None,
            rests: None,
            rest: BREAK,
            stopped: false,
            tx,
            rx,
        }
    }

    /// Notes the blocks that changed in this capture (None: a keyframe, or all of them) and
    /// tells the viewers. `px` is the frame if it's at hand.
    pub fn changed(&mut self, map: Option<&[u8]>, px: Option<(&[u8], usize)>, hub: &Hub) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        let mut gone: Vec<(u32, u16)> = Vec::new();
        for i in 0..self.state.len() {
            if map.is_some_and(|m| m[i] == 0) {
                continue;
            }
            let was = self.state[i];
            if was == State::Exact && map.is_some() && px.is_some_and(|px| self.same(i, px)) {
                continue;
            }
            self.since[i] = now;
            self.changes[i] = self.changes[i].wrapping_add(1);
            self.state[i] = State::Video;
            if was == State::Exact {
                match gone.last_mut() {
                    Some((s, n)) if *s as usize + *n as usize == i && *n < u16::MAX => *n += 1,
                    _ => gone.push((i as u32, 1)),
                }
            }
        }
        let mut m = vec![CLEAR, 0];
        match map {
            // Whatever they show: a viewer may have missed clears while its page was hidden.
            None => {}
            Some(_) if gone.is_empty() => return,
            Some(_) => {
                for (s, n) in gone {
                    m.extend(s.to_be_bytes());
                    m.extend(n.to_be_bytes());
                }
            }
        }
        let m = Bytes::from(m);
        for c in hub.video_clients() {
            if c.exact.load(Ordering::Relaxed) {
                c.send(Out::Bin(m.clone()));
            }
        }
    }

    /// Whether the viewers' pixels of block `i` are the frame's.
    fn same(&self, i: usize, (px, stride): (&[u8], usize)) -> bool {
        let (x, y) = (i % self.cols * 16, i / self.cols * 16);
        let n = (self.w - x).min(16);
        (y..(y + 16).min(self.h)).all(|r| {
            let a = px[r * stride + x * 4..][..n * 4].chunks_exact(4);
            let b = self.sent[(r * self.w + x) * 3..][..n * 3].chunks_exact(3);
            a.zip(b)
                .all(|(a, b)| [a[2], a[1], a[0]] == [b[0], b[1], b[2]])
        })
    }

    /// Whether the video leaves block `i` alone while other parts of the screen move.
    pub fn takes(&self, i: usize) -> bool {
        self.on && self.patient() && self.state[i] != State::Picture
    }

    /// Whether nearly all of these blocks are exact, so that the video under them only has to
    /// be good enough to start from once they move.
    pub fn covers(&self, map: &[u8]) -> bool {
        let of = |s: Option<State>| {
            let picked = map.iter().zip(&self.state).filter(|(&m, _)| m != 0);
            picked.filter(|(_, &x)| s.is_none_or(|s| s == x)).count()
        };
        self.on && of(Some(State::Exact)) * 10 >= of(None) * 9
    }

    /// Whether the capturer has the pixels, or may have them soon.
    fn patient(&self) -> bool {
        self.refused.is_none_or(|t| t.elapsed() < PATIENCE)
    }

    /// Whether there is text left that will be sent exactly.
    pub fn waiting(&self) -> bool {
        self.on && self.patient() && self.state.contains(&State::Video)
    }

    /// Gets on with sending blocks that haven't changed for `still`. `room` tells whether the
    /// link has room for more than what is on the way, and `rows` reads the last captured
    /// frame, if nothing has changed since it.
    pub fn step<'a>(
        &mut self,
        still: Duration,
        hub: &Hub,
        clients: &[Arc<Client>],
        room: bool,
        rows: impl FnOnce(usize, usize) -> Read<'a>,
    ) {
        let shows = |c: &Arc<Client>| {
            c.exact.load(Ordering::Relaxed)
                && c.started.load(Ordering::Relaxed)
                && !c.needs_keyframe.load(Ordering::Relaxed)
        };
        let now = Instant::now();
        self.rests.take_if(|t| *t <= now);
        self.retry.take_if(|t| *t <= now);
        self.on = self.enabled
            && !self.stopped
            && self.rests.is_none()
            && !clients.is_empty()
            && clients.iter().all(shows);
        let budget = hub.target_kbps.load(Ordering::Relaxed) as usize * PATCH_MS / 8;
        if let Some(since) = self.packing {
            match self.rx.try_recv() {
                Ok(p) => {
                    self.packing = None;
                    self.packed(p, budget);
                }
                Err(mpsc::TryRecvError::Empty) if since.elapsed() < STUCK => {}
                Err(_) => return self.stop(hub, "packing it doesn't work"),
            }
        }
        if !self.on {
            self.ready = None;
            return;
        }
        if room {
            if let Some(p) = self.ready.take() {
                self.refused = None;
                self.send(p, hub, clients);
                return;
            }
        }
        if self.ready.is_some() {
            // The video doesn't wait for this one for good.
            self.refused.get_or_insert(now);
        }
        if self.packing.is_some() || self.ready.is_some() || self.retry.is_some() {
            return;
        }
        let due = |s: &Self, i: usize| {
            s.state[i] == State::Video && now.saturating_duration_since(s.since[i]) >= still
        };
        let Some(first) = (0..self.state.len()).find(|&i| due(self, i)) else {
            return;
        };
        // Whole rows of blocks, as many as should fit.
        let (r0, most) = (first / self.cols, (budget / self.cost.max(1)).max(1));
        let (mut r1, mut n) = (r0, 0);
        while r1 < self.rows && r1 - r0 < self.most_rows && (n == 0 || n < most) {
            n += (0..self.cols)
                .filter(|c| due(self, r1 * self.cols + c))
                .count();
            r1 += 1;
        }
        let y1 = (r1 * 16).min(self.h);
        let reading = Instant::now();
        let read = rows(r0 * 16, y1);
        let took = reading.elapsed();
        let rows = match read {
            // Everything below goes by these.
            Ok(Some(r)) if !r.holds(self.w, y1 - r0 * 16) => {
                return self.strike("the pixels read are too few");
            }
            Ok(Some(r)) => r,
            Ok(None) => {
                self.refused.get_or_insert(now);
                return;
            }
            Err(e) => return self.strike(&e),
        };
        let (mut c0, mut c1) = (self.cols, 0);
        let mut blocks = Vec::new();
        let picked: Vec<usize> = (r0 * self.cols..r1 * self.cols)
            .filter(|&i| due(self, i))
            .collect();
        let mut unlike = 0;
        for &i in &picked {
            let k = i - r0 * self.cols;
            if rows.later.binary_search(&k).is_ok() {
                continue;
            }
            let unsure = rows.unsure.binary_search(&k).is_ok();
            unlike += unsure as usize;
            if unsure || !self.is_text(k, &rows, r0) {
                self.state[i] = State::Picture;
                continue;
            }
            let c = i % self.cols;
            (c0, c1) = (c0.min(c), c1.max(c + 1));
            blocks.push((i, self.changes[i]));
        }
        if took > SLOW {
            // Sent all the same, as the time is spent.
            self.strike(&format!("reading the screen takes {} ms", took.as_millis()));
            if self.rests.is_some() {
                return;
            }
        } else if unlike == picked.len() {
            return self.strike("the pixels read aren't those of the video");
        } else if !blocks.is_empty() {
            (self.strikes, self.rest) = (0, BREAK);
        }
        if blocks.is_empty() {
            if !rows.later.is_empty() {
                self.refused.get_or_insert(now);
            }
            return;
        }
        self.refused = None;
        let (x, y) = (c0 * 16, r0 * 16);
        let (w, h) = ((c1 * 16).min(self.w) - x, (r1 * 16).min(self.h) - y);
        let mut rgb = vec![0u8; w * h * 3];
        for &(i, _) in &blocks {
            let (bx, by) = (i % self.cols * 16 - x, i / self.cols * 16 - y);
            for r in by..(by + 16).min(h) {
                let n = (w - bx).min(16);
                let from = rows.px[r * rows.stride + (x + bx) * 4..][..n * 4].chunks_exact(4);
                let to = rgb[(r * w + bx) * 3..][..n * 3].chunks_exact_mut(3);
                for (to, p) in to.zip(from) {
                    to.copy_from_slice(&[p[2], p[1], p[0]]);
                }
            }
        }
        let patch = Patch {
            at: (c0, r0),
            size: (c1 - c0, r1 - r0),
            px: (w, h),
            blocks,
            rgb,
            png: Vec::new(),
        };
        // One at a time, so nothing piles up. A thread that's gone shows in the next step.
        self.packing = Some(now);
        let _ = self.tx.send(patch);
    }

    /// A read that failed or took too long. After a few in a row the video sharpens everything
    /// for a while, as with --exact-text=off; then a single one tells whether it's better.
    fn strike(&mut self, why: &str) {
        let now = Instant::now();
        self.refused.get_or_insert(now);
        self.retry = Some(now + RETRY);
        self.strikes += 1;
        if self.strikes < MAX_STRIKES {
            return;
        }
        let s = self.rest.as_secs();
        if self.rest == BREAK {
            log::warn!("exact text pauses for {s} s: {why}");
        } else {
            log::debug!("exact text pauses for another {s} s: {why}");
        }
        (self.strikes, self.on) = (MAX_STRIKES - 1, false);
        self.rests = Some(now + self.rest);
        self.rest = (self.rest * 2).min(LONGEST_BREAK);
    }

    /// The video sharpens everything from here on, as with --exact-text=off.
    fn stop(&mut self, hub: &Hub, why: &str) {
        (self.stopped, self.on) = (true, false);
        (self.ready, self.packing) = (None, None);
        // Also for the pipeline that follows a resize.
        if !hub.exact_off.swap(true, Ordering::Relaxed) {
            log::warn!("exact text is off until voxl restarts: {why}");
        }
    }

    /// Takes in a packed patch, unless it came out too big.
    fn packed(&mut self, p: Patch, budget: usize) {
        let (n, bytes) = (p.blocks.len(), p.png.len());
        if bytes == 0 || bytes > SPARE_BYTES + n * MAX_BLOCK_BYTES {
            for (i, change) in p.blocks {
                if self.changes[i] == change {
                    self.state[i] = State::Picture;
                }
            }
            return;
        }
        // A few blocks say little about many.
        if n >= 64 {
            self.cost = (bytes / n).max(4);
        }
        // Too much for the link in one go: again, with as many as fit going by this, and fewer
        // rows in any case. Going by the cost alone could make the same patch for ever.
        if bytes * 2 > budget * 3 && p.size.1 > 1 {
            self.most_rows = p.size.1 / 2;
            return;
        }
        self.most_rows = (self.most_rows + 1).min(MAX_ROWS);
        self.ready = Some(p);
    }

    /// Sends what hasn't changed of a patch.
    fn send(&mut self, mut p: Patch, hub: &Hub, clients: &[Arc<Client>]) {
        p.blocks
            .retain(|&(i, change)| self.changes[i] == change && self.state[i] == State::Video);
        if p.blocks.is_empty() {
            return;
        }
        let ((c0, r0), (cols, rows), (w, h)) = (p.at, p.size, p.px);
        let mut mask = vec![0u8; (cols * rows).div_ceil(8)];
        for &(i, _) in &p.blocks {
            let (c, r) = (i % self.cols - c0, i / self.cols - r0);
            mask[(r * cols + c) / 8] |= 1 << ((r * cols + c) % 8);
            self.state[i] = State::Exact;
            let n = (w - c * 16).min(16) * 3;
            for y in r * 16..(r * 16 + 16).min(h) {
                self.sent[((r0 * 16 + y) * self.w + (c0 + c) * 16) * 3..][..n]
                    .copy_from_slice(&p.rgb[(y * w + c * 16) * 3..][..n]);
            }
        }
        hub.send_frame(clients, |id| {
            let mut m = Vec::with_capacity(14 + mask.len() + p.png.len());
            m.extend([PATCH, 0]);
            m.extend(id.to_be_bytes());
            for v in [c0, r0, cols, rows] {
                m.extend((v as u16).to_be_bytes());
            }
            m.extend(&mask);
            m.extend(&p.png);
            Bytes::from(m)
        });
    }

    /// Few enough colours to be text or interface rather than a picture. `k` counts from the
    /// first block of `rows`.
    fn is_text(&self, k: usize, rows: &Rows, r0: usize) -> bool {
        let (x, y) = (k % self.cols * 16, k / self.cols * 16);
        let end = (y + 16).min(self.h - r0 * 16);
        let mut seen = [0u32; 512];
        let (mut n, mut last) = (0, 0);
        for r in y..end {
            let row = &rows.px[r * rows.stride + x * 4..][..(self.w - x).min(16) * 4];
            for p in row.chunks_exact(4) {
                // Never 0, which marks a free place.
                let v = u32::from_le_bytes([p[0], p[1], p[2], 1]);
                if v == last {
                    continue;
                }
                last = v;
                let mut at = (v.wrapping_mul(0x9E37_79B1) >> 23) as usize;
                while seen[at] != 0 && seen[at] != v {
                    at = (at + 1) % seen.len();
                }
                if seen[at] == 0 {
                    seen[at] = v;
                    n += 1;
                    if n > TEXT_COLOURS {
                        return false;
                    }
                }
            }
        }
        true
    }
}

/// Unfiltered rows leave repeated letters for deflate to find, which packs text smaller than
/// any filter and in about a ms for a screen's width of 128 rows.
fn pack(rgb: &[u8], (w, h): (usize, usize)) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, w as u32, h as u32);
    e.set_color(png::ColorType::Rgb);
    e.set_compression(png::Compression::Balanced);
    e.set_filter(png::Filter::NoFilter);
    let mut e = e.write_header()?;
    e.write_image_data(rgb)?;
    e.finish()?;
    Ok(out)
}

/// Whether block (`c`, `r`) of a BGRX picture is what an NV12 frame (BT.601, limited range)
/// shows there, up to rounding. Colour is compared over the whole block, as the two may place
/// the halved chroma samples differently.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn agrees(
    (px, stride): (&[u8], usize),
    (luma, luma_stride): (&[u8], usize),
    (chroma, chroma_stride): (&[u8], usize),
    (w, h): (usize, usize),
    (c, r): (usize, usize),
) -> bool {
    let (x0, y0) = (c * 16, r * 16);
    let (x1, y1) = ((x0 + 16).min(w), (y0 + 16).min(h));
    let (mut cb, mut cr) = (0i64, 0i64);
    for y in y0..y1 {
        for x in x0..x1 {
            let p = &px[y * stride + x * 4..][..3];
            let (b, g, r) = (p[0] as i64, p[1] as i64, p[2] as i64);
            let want = (16829 * r + 33039 * g + 6416 * b + (16 << 16) + 32768) >> 16;
            if (want - luma[y * luma_stride + x] as i64).abs() > 4 {
                return false;
            }
            cb += -9714 * r - 19070 * g + 28784 * b;
            cr += 28784 * r - 24103 * g - 4681 * b;
        }
    }
    let n = ((x1 - x0) * (y1 - y0)) as i64;
    let (mut u, mut v, mut m) = (0i64, 0i64, 0i64);
    for y in y0 / 2..y1.div_ceil(2) {
        for uv in chroma[y * chroma_stride + x0..][..(x1 - x0).div_ceil(2) * 2].chunks_exact(2) {
            u += uv[0] as i64 - 128;
            v += uv[1] as i64 - 128;
            m += 1;
        }
    }
    let near =
        |sum: i64, got: i64| ((sum / n) as f64 / 65536.0 - got as f64 / m as f64).abs() < 5.0;
    near(cb, u) && near(cr, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 200;
    const H: usize = 90;
    const COLS: usize = 13;
    const NOW: Duration = Duration::ZERO;

    /// A screen, and a viewer that puts patches over it.
    struct Rig {
        hub: Arc<Hub>,
        client: Arc<Client>,
        wire: tokio::sync::mpsc::UnboundedReceiver<Out>,
        exact: Exact,
        px: Vec<u8>,
        /// Pixels the viewer shows exactly (RGB), by block.
        shown: Vec<Option<Vec<u8>>>,
        last_id: u32,
        patches: usize,
    }

    fn block(i: usize) -> impl Iterator<Item = (usize, usize)> {
        let (x, y) = (i % COLS * 16, i / COLS * 16);
        (y..(y + 16).min(H)).flat_map(move |r| (x..(x + 16).min(W)).map(move |c| (c, r)))
    }

    impl Rig {
        fn new() -> Rig {
            let hub = Hub::new();
            hub.target_kbps.store(100_000, Ordering::Relaxed);
            let (tx, wire) = tokio::sync::mpsc::unbounded_channel();
            let client = hub.add_client(tx);
            client.video.store(true, Ordering::Relaxed);
            client.exact.store(true, Ordering::Relaxed);
            client.started.store(true, Ordering::Relaxed);
            client.needs_keyframe.store(false, Ordering::Relaxed);
            Rig {
                exact: Exact::new(true, W, H, &hub),
                hub,
                client,
                wire,
                px: vec![9; W * H * 4],
                shown: vec![None; COLS * H.div_ceil(16)],
                last_id: 0,
                patches: 0,
            }
        }

        fn draw(&mut self, i: usize, v: u8) {
            for (x, y) in block(i) {
                self.px[(y * W + x) * 4..][..3].copy_from_slice(&[v, v ^ (x as u8 & 3), 7]);
            }
        }

        /// A capture that found `blocks` changed.
        fn capture(&mut self, blocks: &[usize]) {
            let mut map = vec![0; self.shown.len()];
            for &i in blocks {
                map[i] = 1;
            }
            self.exact
                .changed(Some(&map), Some((&self.px, W * 4)), &self.hub);
        }

        fn step(&mut self, room: bool) {
            let clients = self.hub.video_clients();
            let px = &self.px;
            self.exact.step(NOW, &self.hub, &clients, room, |y0, _| {
                Ok(Some(Rows {
                    px: px[y0 * W * 4..].into(),
                    stride: W * 4,
                    unsure: Vec::new(),
                    later: Vec::new(),
                }))
            });
        }

        /// Waits for the packer, without sending what it made.
        fn packed(&mut self) {
            let t = Instant::now();
            while self.exact.packing.is_some() && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_micros(200));
                self.step(false);
            }
        }

        fn settle(&mut self) {
            for _ in 0..100 {
                self.step(true);
                self.packed();
            }
            self.watch();
        }

        /// Takes in what was sent, as web/src/exact.ts does.
        fn watch(&mut self) {
            while let Ok(m) = self.wire.try_recv() {
                let Out::Bin(b) = m else { continue };
                let u16 = |i: usize| u16::from_be_bytes([b[i], b[i + 1]]) as usize;
                let u32 = |i: usize| u32::from_be_bytes(b[i..i + 4].try_into().unwrap());
                if b[0] == CLEAR {
                    if b.len() == 2 {
                        self.shown.fill(None);
                    }
                    for at in (2..b.len()).step_by(6) {
                        let s = u32(at) as usize;
                        self.shown[s..s + u16(at + 4)].fill(None);
                    }
                    continue;
                }
                assert_eq!(b[0], PATCH);
                self.patches += 1;
                assert!(u32(2) > self.last_id);
                self.last_id = u32(2);
                let (c0, r0, cols, rows) = (u16(6), u16(8), u16(10), u16(12));
                let mask = &b[14..][..(cols * rows).div_ceil(8)];
                let data = std::io::Cursor::new(&b[14 + mask.len()..]);
                let mut png = png::Decoder::new(data).read_info().unwrap();
                let mut rgb = vec![0; png.output_buffer_size().unwrap()];
                let w = png.next_frame(&mut rgb).unwrap().width as usize;
                for k in (0..cols * rows).filter(|k| mask[k / 8] >> (k % 8) & 1 == 1) {
                    let i = (r0 + k / cols) * COLS + c0 + k % cols;
                    let of = |(x, y): (usize, usize)| {
                        rgb[((y - r0 * 16) * w + x - c0 * 16) * 3..][..3].to_vec()
                    };
                    self.shown[i] = Some(block(i).flat_map(of).collect());
                }
            }
        }

        fn screen(&self, i: usize) -> Vec<u8> {
            let of = |(x, y): (usize, usize)| {
                let p = &self.px[(y * W + x) * 4..];
                [p[2], p[1], p[0]]
            };
            block(i).flat_map(of).collect()
        }

        /// Blocks shown exactly; each has to be what the screen has.
        fn check(&self) -> usize {
            let mut n = 0;
            for (i, s) in self.shown.iter().enumerate() {
                if let Some(s) = s {
                    assert!(*s == self.screen(i), "block {i} is out of date");
                    n += 1;
                }
            }
            n
        }
    }

    #[test]
    fn settled_text_arrives_exactly() {
        let mut rig = Rig::new();
        rig.settle();
        assert_eq!(rig.check(), rig.shown.len());
        assert!(!rig.exact.waiting());
        // Drawn again as it was: nothing to send.
        let sent = rig.last_id;
        rig.capture(&[3, 4, 20]);
        rig.settle();
        assert_eq!((rig.check(), rig.last_id), (rig.shown.len(), sent));
    }

    #[test]
    fn change_while_a_patch_is_packed_or_held_back_is_left_out() {
        for held in [false, true] {
            let mut rig = Rig::new();
            rig.step(true);
            if held {
                rig.packed();
            }
            rig.draw(5, 77);
            rig.capture(&[5]);
            rig.packed();
            rig.step(true);
            rig.watch();
            assert!(rig.check() > 0 && rig.shown[5].is_none());
            rig.settle();
            assert_eq!(rig.check(), rig.shown.len());
        }
    }

    #[test]
    fn keyframe_takes_everything_back() {
        let mut rig = Rig::new();
        rig.settle();
        // As when a viewer whose page was hidden missed some clears.
        rig.exact.state.fill(State::Video);
        rig.exact.changed(None, None, &rig.hub);
        rig.watch();
        assert_eq!(rig.check(), 0);
        rig.settle();
        assert_eq!(rig.check(), rig.shown.len());
    }

    #[test]
    fn needs_every_viewer_and_a_picture_to_cover() {
        let mut rig = Rig::new();
        // One that joined and waits for its keyframe, then an old one or a recording.
        rig.client.started.store(false, Ordering::Relaxed);
        rig.settle();
        assert_eq!((rig.patches, rig.exact.waiting()), (0, false));
        rig.client.started.store(true, Ordering::Relaxed);
        let other = rig.hub.subscribe(|_| {});
        other.video.store(true, Ordering::Relaxed);
        other.started.store(true, Ordering::Relaxed);
        other.needs_keyframe.store(false, Ordering::Relaxed);
        rig.settle();
        assert_eq!((rig.patches, rig.exact.takes(0)), (0, false));
        rig.hub.remove_client(other.id);
        rig.settle();
        assert_eq!(rig.check(), rig.shown.len());
        // An old viewer that joins leaves the others' patches right.
        rig.hub.clients.lock().push(other);
        rig.draw(9, 50);
        rig.capture(&[9]);
        rig.settle();
        assert_eq!(rig.check(), rig.shown.len() - 1);
    }

    /// As when a letter is typed: smoothed strokes that take over 200 bytes on their own.
    #[test]
    fn a_single_block_of_text_is_sent_too() {
        let mut rig = Rig::new();
        rig.settle();
        let mut v = 3u32;
        for (x, y) in block(17) {
            v = v.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let shade = (v >> 27) as u8 * 8;
            rig.px[(y * W + x) * 4..][..3].copy_from_slice(&[shade, shade, 9]);
        }
        rig.capture(&[17]);
        rig.settle();
        assert_eq!(rig.check(), rig.shown.len());
    }

    #[test]
    fn pictures_are_left_to_the_video() {
        let mut rig = Rig::new();
        for (n, (x, y)) in block(30).enumerate() {
            rig.px[(y * W + x) * 4..][..3].copy_from_slice(&[n as u8, (n / 3) as u8, 0]);
        }
        rig.settle();
        assert_eq!(rig.check(), rig.shown.len() - 1);
        assert!(!rig.exact.takes(30) && rig.exact.takes(31) && !rig.exact.waiting());
    }

    #[test]
    fn patches_fit_the_link() {
        let mut rig = Rig::new();
        rig.settle();
        let whole = rig.patches;
        // 25 ms of 300 kbit/s: under a KB, which noise in few colours fills in a row or so.
        rig.hub.target_kbps.store(300, Ordering::Relaxed);
        let mut v = 1u32;
        for i in 0..rig.px.len() {
            v = v.wrapping_mul(1_103_515_245).wrapping_add(12345);
            rig.px[i] = (v >> 31) as u8 * 40;
        }
        rig.exact.changed(None, None, &rig.hub);
        rig.settle();
        assert!(
            rig.patches > whole * 2 + 2,
            "{} patches",
            rig.patches - whole
        );
    }

    /// Whatever a patch turns out to take, there is one that is small enough.
    #[test]
    fn text_gets_through_at_any_rate() {
        let mut v = 1u32;
        for kbps in (0..60).map(|i| (100.0 * 1.12f64.powi(i)) as u32) {
            let mut rig = Rig::new();
            rig.hub.target_kbps.store(kbps, Ordering::Relaxed);
            for i in 0..rig.px.len() {
                v = v.wrapping_mul(1_103_515_245).wrapping_add(12345);
                rig.px[i] = (v >> 31) as u8 * 40;
            }
            let end = Instant::now() + Duration::from_secs(5);
            rig.step(true);
            while rig.exact.waiting() && Instant::now() < end {
                rig.step(true);
                std::thread::sleep(Duration::from_micros(100));
            }
            rig.watch();
            assert_eq!(rig.check(), rig.shown.len(), "{kbps} kbit/s");
        }
    }

    /// The rate control goes by what is on its way, so patches have to be in there whole.
    #[test]
    fn patches_count_as_sent_and_wait_for_room() {
        let mut rig = Rig::new();
        for _ in 0..20 {
            rig.step(false);
            rig.packed();
        }
        assert!(rig.exact.ready.is_some() && rig.wire.try_recv().is_err());
        assert_eq!(rig.client.pipe().bytes, 0);
        let mut bytes = 0;
        for _ in 0..100 {
            rig.step(true);
            rig.packed();
            while let Ok(Out::Bin(b)) = rig.wire.try_recv() {
                bytes += b.len();
            }
        }
        let pipe = rig.client.pipe();
        assert!(pipe.frames > 0 && !rig.exact.waiting());
        assert_eq!(pipe.bytes, bytes);
        let last = *rig.hub.frame_id.lock();
        rig.client.on_received(last);
        rig.client.on_ack(last);
        assert_eq!((rig.client.pipe().bytes, rig.client.pipe().frames), (0, 0));
    }

    /// With what reading the rows comes to, until it's given up. Returns how often it was read.
    fn read_as(rig: &mut Rig, read: impl Fn() -> Read<'static>) -> usize {
        let clients = rig.hub.video_clients();
        let mut reads = 0;
        for _ in 0..30 {
            rig.exact.step(NOW, &rig.hub, &clients, true, |_, _| {
                reads += 1;
                read()
            });
            rig.packed();
            // Something is always due, and enough time goes by.
            rig.exact.changed(Some(&[1; 78]), None, &rig.hub);
            rig.exact.retry = None;
        }
        reads
    }

    #[test]
    fn takes_a_break_from_a_capturer_that_fails_or_is_slow() {
        let good = |sleep: u64| {
            std::thread::sleep(Duration::from_millis(sleep));
            Ok(Some(Rows {
                px: vec![9; W * H * 4].into(),
                stride: W * 4,
                unsure: Vec::new(),
                later: Vec::new(),
            }))
        };
        let bad: [&dyn Fn() -> Read<'static>; 5] = [
            &|| Err("no picture".into()),
            &|| good(12),
            // Pixels that stop short, or narrow rows, mustn't be read past their end.
            &|| {
                good(0).map(|r| {
                    r.map(|r| Rows {
                        px: vec![9; 100].into(),
                        ..r
                    })
                })
            },
            &|| good(0).map(|r| r.map(|r| Rows { stride: 8, ..r })),
            &|| {
                good(0).map(|r| {
                    r.map(|r| Rows {
                        unsure: (0..78).collect(),
                        ..r
                    })
                })
            },
        ];
        for (n, read) in bad.into_iter().enumerate() {
            let mut rig = Rig::new();
            rig.settle();
            let shown = rig.check();
            assert!(shown == 78 && !rig.exact.stopped);
            rig.exact.changed(Some(&[1; 78]), None, &rig.hub);
            assert_eq!(read_as(&mut rig, read), MAX_STRIKES as usize, "case {n}");
            assert!(rig.exact.rests.is_some() && !rig.exact.waiting() && !rig.exact.takes(0));
            // Then it's tried once, with a longer break if that's no better.
            rig.exact.rests = None;
            assert_eq!(read_as(&mut rig, read), 1, "case {n}");
            assert!(rig.exact.rests.is_some() && rig.exact.rest == BREAK * 4);
            // It takes a good one to go on.
            (rig.exact.rests, rig.exact.refused) = (None, None);
            rig.capture(&[]);
            rig.settle();
            assert_eq!((rig.check(), rig.exact.rest), (78, BREAK), "case {n}");
        }
        // Not having them now isn't a failure, and a good read makes up for bad ones.
        let mut rig = Rig::new();
        assert_eq!(read_as(&mut rig, || Ok(None)), 30);
        let turn = std::cell::Cell::new(0);
        read_as(&mut rig, || {
            turn.set(turn.get() + 1);
            if turn.get() % 5 == 0 {
                good(0)
            } else {
                Err("busy".into())
            }
        });
        assert!(rig.exact.rests.is_none());
    }

    /// Text that finds no room next to what moves is the video's to sharpen after a while.
    #[test]
    fn video_does_not_wait_for_room_for_good() {
        let mut rig = Rig::new();
        rig.step(false);
        rig.packed();
        rig.step(false);
        assert!(rig.exact.ready.is_some() && rig.exact.takes(0) && rig.exact.waiting());
        rig.exact.refused = rig.exact.refused.map(|t| t - PATIENCE);
        rig.step(false);
        assert!(!rig.exact.takes(0) && !rig.exact.waiting());
        // It still goes out once there is some.
        rig.settle();
        assert_eq!(rig.check(), rig.shown.len());
        assert!(rig.exact.refused.is_none());
    }

    #[test]
    fn blocks_shown_are_still_cleared_after_giving_up() {
        let mut rig = Rig::new();
        rig.settle();
        assert_eq!(rig.check(), 78);
        rig.exact.stop(&rig.hub, "test");
        // A resize makes a new one, which doesn't try again.
        assert!(!Exact::new(true, W, H, &rig.hub).enabled);
        rig.draw(7, 200);
        rig.capture(&[7]);
        rig.settle();
        assert_eq!(rig.check(), 77);
    }

    /// The video must not wait for a packer that died.
    #[test]
    fn gives_up_without_a_packer() {
        let mut rig = Rig::new();
        (rig.exact.tx, _) = mpsc::channel();
        let t = Instant::now();
        while !rig.exact.stopped && t.elapsed() < Duration::from_secs(5) {
            rig.step(true);
        }
        assert!(rig.exact.stopped && !rig.exact.waiting());
    }

    #[test]
    fn viewer_that_stalled_gets_its_text_again() {
        let mut rig = Rig::new();
        rig.settle();
        let shown = rig.check();
        rig.client.stall();
        // Nothing reaches it meanwhile, not even that this changed.
        rig.draw(4, 90);
        rig.capture(&[4]);
        rig.watch();
        assert!(rig.shown[4].is_some());
        assert!(rig.client.alive());
        // Nor before its keyframe, which takes everything back first.
        rig.settle();
        assert!(rig.shown[4].is_some() && !rig.exact.takes(4));
        rig.client.needs_keyframe.store(false, Ordering::Relaxed);
        rig.exact.changed(None, None, &rig.hub);
        rig.client.started.store(true, Ordering::Relaxed);
        rig.watch();
        assert_eq!(rig.check(), 0);
        rig.settle();
        assert_eq!(rig.check(), shown);
    }

    /// Random changes at random points of the packer's and the link's progress: whatever the
    /// viewer shows exactly is always the screen as last captured.
    #[test]
    fn never_shows_an_old_block() {
        let mut rig = Rig::new();
        let mut v = 7u32;
        let mut random = move |n: usize| {
            v = v.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (v >> 16) as usize % n
        };
        let (mut most, blocks) = (0, rig.shown.len());
        for _ in 0..2000 {
            match random(10) {
                0..=2 => {
                    let some: Vec<usize> = (0..1 + random(4)).map(|_| random(blocks)).collect();
                    for &i in &some {
                        rig.draw(i, random(5) as u8);
                    }
                    rig.capture(&some);
                }
                3 => std::thread::sleep(Duration::from_micros(random(300) as u64)),
                4 if random(20) == 0 => {
                    let some: Vec<usize> = (0..blocks).collect();
                    some.iter().for_each(|&i| rig.draw(i, random(200) as u8));
                    rig.exact.changed(None, None, &rig.hub);
                }
                5 => rig.packed(),
                _ => rig.step(random(3) > 0),
            }
            rig.watch();
            most = most.max(rig.check());
        }
        assert!(most > blocks / 2 && rig.patches > 30);
        rig.settle();
        assert_eq!(rig.check(), blocks);
    }

    #[test]
    fn a_still_has_to_be_the_frame_it_covers() {
        let (w, h) = (40, 34);
        let mut px = vec![0u8; w * h * 4];
        for (i, p) in px.chunks_exact_mut(4).enumerate() {
            // Coloured strokes.
            let on = i % w % 5 < 2;
            p[..3].copy_from_slice(if on { &[60, 200, 90] } else { &[30, 30, 30] });
        }
        let yuv = |p: &[u8]| {
            let (b, g, r) = (p[0] as f64, p[1] as f64, p[2] as f64);
            [
                16.0 + (65.481 * r + 128.553 * g + 24.966 * b) / 255.0,
                128.0 + (-37.797 * r - 74.203 * g + 112.0 * b) / 255.0,
                128.0 + (112.0 * r - 93.786 * g - 18.214 * b) / 255.0,
            ]
        };
        let at = |x: usize, y: usize| yuv(&px[(y * w + x) * 4..]);
        let luma: Vec<u8> = (0..w * h)
            .map(|i| at(i % w, i / w)[0].round() as u8)
            .collect();
        let mut chroma = vec![0u8; w * h / 2];
        for (i, c) in chroma.iter_mut().enumerate() {
            let (x, y) = (i % w / 2 * 2, i / w * 2);
            let k = 1 + i % 2;
            *c = ((at(x, y)[k] + at(x + 1, y)[k] + at(x, y + 1)[k] + at(x + 1, y + 1)[k]) / 4.0)
                .round() as u8;
        }
        let same = |px: &[u8], b| agrees((px, w * 4), (&luma, w), (&chroma, w), (w, h), b);
        for r in 0..3 {
            for c in 0..3 {
                assert!(same(&px, (c, r)), "block {c},{r}");
            }
        }
        // One letter's worth of difference, and the same brightness in another colour.
        let mut other = px.clone();
        for y in 3..9 {
            other[(y * w + 4) * 4..][..3].fill(120);
        }
        assert!(!same(&other, (0, 0)) && same(&other, (1, 0)) && same(&other, (0, 1)));
        let mut other = px.clone();
        for p in other.chunks_exact_mut(4) {
            let y = (at(0, 0)[0] - 16.0) * 255.0 / 219.0;
            if p[1] == 200 {
                p[..3].fill(y.round() as u8);
            }
        }
        assert!(!same(&other, (0, 0)));
    }
}
