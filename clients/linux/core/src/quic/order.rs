//! As in web/src/quic/order.ts. All times are milliseconds on the link's clock.
//! Only a gap in video warrants a resend. Audio skips a gap after a short wait.
use super::Output;
use super::wire::{AUDIO, HEAD, Header, Lane, VIDEO, distance};
use bytes::Bytes;

const WINDOW: usize = 1024;
const LOOK_BACK: u32 = 128;
const FAR: i32 = 1 << 15;
const NEVER: u64 = u64::MAX;

#[derive(Default)]
struct Track {
    next: u32,
    high: u32,
    counted: u32,
}

impl Track {
    fn start(seq: u32) -> Self {
        Self {
            next: seq,
            high: seq.wrapping_sub(1),
            counted: seq,
        }
    }
    fn advance(&mut self, lane: &mut Lane, seq: u32, now: u64) {
        let newer = distance(seq, self.high);
        if newer <= 0 {
            return;
        }
        for i in 1..=newer.min(lane.window() as i32 - 1) {
            let id = seq.wrapping_sub(i as u32);
            if distance(id, self.next) >= 0 || lane.peek(id).is_some() {
                lane.slot(id).late.get_or_insert(now);
            }
        }
        self.high = seq;
    }
    fn count(&mut self, lane: &Lane, now: u64, patience: u64) -> u64 {
        let mut lost = 0;
        if distance(self.high, self.counted) >= lane.window() as i32 {
            self.counted = self.high.wrapping_sub(lane.window() as u32 - 1)
        }
        for _ in 0..lane.window() {
            if distance(self.high, self.counted) < 0 {
                break;
            }
            if let Some(s) = lane.peek(self.counted) {
                if s.late.is_none_or(|t| now < t + patience) {
                    break;
                }
                lost += s.missing();
            }
            self.counted = self.counted.wrapping_add(1);
        }
        lost
    }
}

#[derive(Default)]
pub struct Counts {
    pub received: u64,
    pub lost: u64,
    pub recovered: u64,
}

pub struct Order {
    v: Lane,
    a: Lane,
    video: Option<Track>,
    audio: Option<Track>,
    early: Vec<Bytes>,
    // After a break, wait for the first keyframe at or above next.
    lost: bool,
    needs: [bool; 256],
    stripes: usize,
    tries: u32,
    key_asked: Option<u64>,
    key_at: u64,
    check_at: u64,
    audio_at: u64,
    report_at: u64,
    last: u64,
    hold: u64,
    rtt: f64,
    jitter: f64,
    measured: bool,
    pub totals: Counts,
    pub overflow: bool,
    pub out: Vec<Output>,
}

impl Default for Order {
    fn default() -> Self {
        Self {
            v: Lane::new(WINDOW),
            a: Lane::new(64),
            video: None,
            audio: None,
            early: vec![],
            lost: false,
            needs: [true; 256],
            stripes: 0,
            tries: 0,
            key_asked: None,
            key_at: NEVER,
            check_at: NEVER,
            audio_at: NEVER,
            report_at: NEVER,
            last: 0,
            hold: 0,
            rtt: 50.,
            jitter: 5.,
            measured: false,
            totals: Counts::default(),
            overflow: false,
            out: vec![],
        }
    }
}

impl Order {
    pub fn rtt(&mut self, rtt: f64) {
        if !rtt.is_finite() || rtt <= 0. {
            return;
        }
        let ms = rtt.min(2000.);
        if self.measured {
            self.jitter += ((ms - self.rtt).abs() - self.jitter) / 4.;
            self.rtt += (ms - self.rtt) / 8.;
        } else {
            self.rtt = ms;
            self.jitter = ms / 4.;
            self.measured = true;
        }
    }
    fn patience(&self) -> u64 {
        (self.rtt / 2. + self.jitter).ceil().max(12.) as u64
    }
    pub fn due(&self) -> u64 {
        self.check_at
            .min(self.audio_at)
            .min(self.key_at)
            .min(self.report_at)
            .max(self.hold)
    }
    pub fn stop_video(&mut self) {
        if self.video.take().is_some() {
            let mut fresh = Lane::new(WINDOW);
            fresh.received = self.v.received;
            fresh.recovered = self.v.recovered;
            self.v = fresh;
        }
        self.check_at = NEVER;
        self.key_at = NEVER;
    }
    pub fn epoch(&mut self, seq: u32, now: u64) {
        self.stop_video();
        self.video = Some(Track::start(seq));
        self.lost = false;
        self.needs.fill(true);
        self.stripes = 0;
        self.tries = 0;
        self.key_at = now + 500;
        self.last = now;
        for d in std::mem::take(&mut self.early) {
            if let Some(h) = Header::read(&d, false)
                && distance(h.seq, seq) >= 0
            {
                self.datagram(h, d, false, now)
            }
        }
    }
    pub fn datagram(&mut self, h: Header, d: Bytes, resent: bool, now: u64) {
        self.last = now;
        self.report_at = self.report_at.min(now + 50);
        if h.kind == AUDIO {
            if h.total() <= 4001 {
                self.audio(h, &d, now)
            }
            return;
        }
        let patience = self.patience();
        if !resent
            && self
                .video
                .as_ref()
                .is_none_or(|v| distance(h.seq, v.next) >= FAR)
        {
            if self.early.len() < 8192 {
                // A tiny datagram may share a much larger UDP receive buffer.
                self.early.push(Bytes::copy_from_slice(&d));
            }
            return;
        }
        let Some(v) = &mut self.video else { return };
        let ahead = distance(h.seq, v.next);
        if ahead < 0 {
            if !resent && self.v.peek(h.seq).is_some() {
                self.v.add(h, &d);
            }
            return;
        }
        if resent {
            if distance(h.seq, v.high) > 0
                || self
                    .v
                    .peek(h.seq)
                    .is_none_or(|s| s.data.is_some() || s.asked.is_none())
            {
                return;
            }
            self.v.finish(h.seq, h.key(), d.slice(HEAD..));
        } else {
            if ahead >= WINDOW as i32 {
                self.lost = true;
                self.needs.fill(true);
                self.key_at = self.key_at.min(now);
            }
            if self.lost && ahead > LOOK_BACK as i32 {
                let floor = h.seq.wrapping_sub(LOOK_BACK);
                for i in 0..distance(floor, v.next).min(WINDOW as i32) {
                    self.v.take(v.next.wrapping_add(i as u32));
                }
                v.next = floor;
            }
            v.advance(&mut self.v, h.seq, now);
            let before = self.v.received;
            let whole = self.v.add(h, &d);
            // Duplicates cannot keep an incomplete last frame alive indefinitely.
            if self.v.received == before {
                return;
            }
            let slot = self.v.slot(h.seq);
            slot.touched = Some(now);
            self.check_at = self.check_at.min(now + patience);
            if !whole {
                return;
            }
        }
        self.pump(now);
        if self.v.held > 64 << 20 {
            self.skip(now);
            self.pump(now);
            if self.v.held > 64 << 20 {
                self.stop_video();
                self.overflow = true;
            }
        }
    }
    fn skip(&mut self, now: u64) {
        let Some(v) = &mut self.video else { return };
        self.v.take(v.next);
        v.next = v.next.wrapping_add(1);
        self.needs.fill(true);
        self.lost = true;
        self.check_at = NEVER;
        self.want_key(now);
    }
    fn want_key(&mut self, now: u64) {
        let wait = if self.tries > 0 {
            500
        } else {
            (self.rtt * 2.).max(100.) as u64
        };
        self.key_at = self
            .key_at
            .min(self.key_asked.map_or(now, |at| now.max(at + wait)));
    }
    fn pump(&mut self, now: u64) {
        for _ in 0..WINDOW {
            let Some(v) = &mut self.video else { return };
            if self.lost {
                let mut first = None;
                for i in 0..=distance(v.high, v.next).min(WINDOW as i32 - 1) {
                    let seq = v.next.wrapping_add(i as u32);
                    if let Some(s) = self.v.peek(seq)
                        && s.key
                        && (!s.done || s.data.is_some())
                    {
                        let Some(d) = s.data.as_ref() else {
                            self.check_at = self.check_at.min(now + self.patience());
                            return;
                        };
                        // An all-stripe keyframe may arrive bottom first.
                        let offset = if d.len() >= 16 && d[11] == d[12] && i >= d[10] as i32 {
                            d[10] as u32
                        } else {
                            0
                        };
                        first = Some(seq.wrapping_sub(offset));
                        break;
                    }
                }
                let Some(first) = first else { return };
                while v.next != first {
                    self.v.take(v.next);
                    v.next = v.next.wrapping_add(1);
                }
                self.lost = false;
                self.check_at = now;
            }
            let Some(s) = self.v.peek(v.next) else { return };
            if s.data.is_none() {
                if s.asked.is_some() {
                    self.check_at = self.check_at.min(now)
                }
                return;
            }
            let key = s.key;
            let Some(data) = self.v.take(v.next) else {
                return;
            };
            v.next = v.next.wrapping_add(1);
            if data.len() <= 16 || data[0] != VIDEO || data[12] == 0 || (data[1] & 1 != 0) != key {
                self.needs.fill(true);
                self.want_key(now);
                continue;
            }
            let stripe = data[10] as usize;
            let stripes = data[11].max(1) as usize;
            if stripes != self.stripes {
                self.needs.fill(true);
                self.stripes = stripes;
            }
            if stripe >= stripes || (self.needs[stripe] && !key) {
                self.want_key(now);
                continue;
            }
            self.needs[stripe] = false;
            if !self.needs[..stripes].contains(&true) {
                self.key_at = NEVER;
                self.tries = 0;
            }
            self.out.push(Output::Media(data));
        }
    }

    fn check(&mut self, now: u64) {
        self.check_at = NEVER;
        let patience = self.patience();
        let limit = (2. * self.rtt).ceil().max(60.) as u64;
        let Some(v) = &mut self.video else { return };
        let mut asked = 0;
        for i in 0..=distance(v.high, v.next).min(WINDOW as i32 - 1) {
            let seq = v.next.wrapping_add(i as u32);
            let s = self.v.slot(seq);
            if s.data.is_some() || (self.lost && !s.key) {
                continue;
            }
            let from = s.late.or(s.touched).unwrap_or(now.saturating_sub(patience));
            if s.asked.is_none() {
                if now < from + patience {
                    self.check_at = self.check_at.min(from + patience);
                    continue;
                }
                if asked >= 32 {
                    self.check_at = self.check_at.min(now + 5);
                    break;
                }
                asked += 1;
                self.out.push(Output::Send(format!("qn,{seq}")));
                s.asked = Some(now);
            }
            let start = s.asked.unwrap_or(now);
            let end =
                (start + limit).max((s.touched.unwrap_or(0) + patience).min(start + 2 * limit));
            if now < end {
                self.check_at = self.check_at.min(end)
            } else if i == 0 || self.lost {
                v.next = seq;
                self.skip(now);
                self.pump(now);
                return;
            }
        }
    }

    fn audio(&mut self, h: Header, d: &[u8], now: u64) {
        let a = self.audio.get_or_insert_with(|| Track::start(h.seq));
        let ahead = distance(h.seq, a.next);
        if ahead < 0 {
            if self.a.peek(h.seq).is_some() {
                self.a.add(h, d);
            }
            return;
        }
        if ahead >= self.a.window() as i32 {
            *a = Track::start(h.seq)
        }
        a.advance(&mut self.a, h.seq, now);
        self.a.add(h, d);
        self.play(now);
    }
    fn play(&mut self, now: u64) {
        self.audio_at = NEVER;
        let Some(a) = &mut self.audio else { return };
        for _ in 0..self.a.window() {
            if distance(a.high, a.next) < 0 {
                return;
            }
            let Some(s) = self.a.peek(a.next) else { return };
            if s.data.is_none() {
                let Some(late) = s.late else { return };
                let due = late + self.jitter.clamp(5., 20.).ceil() as u64;
                if now < due {
                    self.audio_at = due;
                    return;
                }
            }
            if let Some(d) = self.a.take(a.next)
                && d.first() == Some(&AUDIO)
            {
                self.out.push(Output::Media(d));
            }
            a.next = a.next.wrapping_add(1);
        }
    }
    fn report(&mut self, now: u64) {
        let patience = self.patience();
        let mut lost = 0;
        let mut high = 0;
        if let Some(v) = &mut self.video {
            high = v.high;
            lost += v.count(&self.v, now, patience);
        }
        if let Some(a) = &mut self.audio {
            lost += a.count(&self.a, now, patience);
        }
        self.report_at = NEVER;
        let received = self.v.received + self.a.received - self.totals.received;
        let recovered = self.v.recovered + self.a.recovered - self.totals.recovered;
        if received + lost + recovered > 0 {
            self.totals.received += received;
            self.totals.lost += lost;
            self.totals.recovered += recovered;
            self.report_at = now + 50;
            self.out.push(Output::Send(format!(
                "qf,{high},{received},{lost},{recovered}"
            )));
        }
    }
    pub fn tick(&mut self, now: u64) {
        if now < self.due() {
            return;
        }
        if self.hold == 0 && now > self.due().saturating_add(10) && now > self.last + 10 {
            self.hold = now + 4;
            return;
        }
        self.hold = 0;
        self.last = now;
        if now >= self.check_at {
            self.check(now)
        }
        if now >= self.audio_at {
            self.play(now)
        }
        if now >= self.report_at {
            self.report(now)
        }
        if now >= self.key_at {
            self.key_asked = Some(now);
            self.key_at = now + (500 << self.tries.min(4));
            self.tries = self.tries.saturating_add(1);
            self.out.push(Output::Send("kf".into()));
        }
    }
}
