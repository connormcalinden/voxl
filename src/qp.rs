//! A QP for every frame of a hardware encoder that takes one, in place of its own rate
//! control: the configured quality while the link has room, coarser once frames outrun it.

/// Bits that may wait for the link, in ms of the cap. One frame may take half of it.
const WINDOW_MS: f64 = 200.0;

/// QP steps that halve a frame. Text takes 10-12, video 4-6.
const HALVING: f64 = 8.0;

/// The coarsest QP: past this text can't be read, and it saves little.
const MAX_QP: f64 = 44.0;

/// Bits per macroblock of a screen of text at QP 0, until a frame has shown its own.
const FIRST_COST: f64 = 1000.0;

/// Frames whose sizes say nothing about each other.
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Motion,
    /// A paint-over or refinement pass.
    Sharpen,
    Key,
}

pub struct FrameQp {
    /// Bits sent that the link hasn't had time for.
    waiting: f64,
    at_ms: i64,
    /// What a frame of each `Kind` costs at QP 0, in bits.
    cost: [f64; 3],
    /// The last motion frame: when, its QP and its bits.
    motion: (i64, f64, f64),
}

/// A motion frame's QP moves from the last one's by at most this many steps, up and down. A
/// frame after a coarse one is nearly free or has its error to make up for, so its size
/// says little about other QPs; jumping to where it points alternates sharp and frozen.
const STEP: (f64, f64) = (4.0, 1.0);

/// What a frame after a pause gets at the coarsest: text can still be read.
const READABLE_QP: f64 = 30.0;

/// Bits that may wait while motion goes on, in ms of the cap.
const MOTION_WAIT_MS: f64 = 60.0;

impl FrameQp {
    pub fn new(width: usize, height: usize) -> Self {
        let mbs = (width.div_ceil(16) * height.div_ceil(16)) as f64;
        FrameQp {
            waiting: 0.0,
            at_ms: 0,
            cost: [0.0, 0.0, mbs * FIRST_COST],
            motion: (i64::MIN / 2, 0.0, 0.0),
        }
    }

    /// The QP for a frame at `ts_ms` that would like `quality`, under a cap of `kbps`.
    pub fn pick(&mut self, quality: f32, kbps: u32, ts_ms: i64, kind: Kind) -> i32 {
        // A kbit/s is a bit per ms.
        let kbps = kbps.max(1) as f64;
        // Not clamp, which keeps a NaN (--crf=nan) and then panics below.
        let quality = quality.max(1.0).min(MAX_QP as f32) as f64;
        let window = kbps * WINDOW_MS;
        let passed = (ts_ms - self.at_ms).max(0) as f64 * kbps;
        // At most a window: the capture loop holds frames back when the link is worse off.
        self.waiting = (self.waiting.min(window) - passed).max(0.0);
        self.at_ms = ts_ms;
        let room = (window / 2.0 - self.waiting).max(window / 64.0);
        let mut fits = HALVING * (self.cost[kind as usize].max(1.0) / room).log2();
        if kind == Kind::Motion {
            let (at, qp, bits) = self.motion;
            let gap = (ts_ms - at) as f64;
            fits = if gap > 150.0 {
                // After a pause: likely new content, so keep it readable.
                fits.min(qp.max(READABLE_QP))
            } else {
                let gap = gap.clamp(1.0, 100.0);
                let ms = gap + (MOTION_WAIT_MS - self.waiting / kbps) / 4.0;
                let room = kbps * ms.max(gap / 4.0);
                qp + (HALVING * (bits.max(1.0) / room).log2()).clamp(-STEP.1, STEP.0)
            }
            .clamp(quality, MAX_QP);
            self.motion = (ts_ms, fits, bits);
        }
        fits.clamp(quality, MAX_QP).round() as i32
    }

    /// Notes how big the frame came out at `qp`.
    pub fn note(&mut self, qp: i32, bytes: usize, kind: Kind) {
        let bits = bytes as f64 * 8.0;
        self.waiting += bits;
        if kind == Kind::Motion {
            self.motion.2 = bits;
        }
        let cost = &mut self.cost[kind as usize];
        let now = bits * (qp as f64 / HALVING).exp2();
        // Up at once, down over a few frames.
        *cost = now.max(*cost * 0.7 + now * 0.3);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_while_it_fits_and_coarser_when_it_does_not() {
        let mut q = FrameQp::new(2560, 1600);
        assert_eq!(q.pick(21.0, 32_000, 0, Kind::Key), 21);
        q.note(21, 285_000, Kind::Key);
        // Typing, once the keyframe has drained.
        for f in 0..60 {
            let qp = q.pick(21.0, 8000, 400 + f * 16, Kind::Motion);
            assert_eq!(qp, 21, "frame {f}");
            q.note(qp, 500, Kind::Motion);
        }
        // A paint-over gets its quality and doesn't disturb what follows.
        assert_eq!(q.pick(13.0, 16_000, 1500, Kind::Sharpen), 13);
        q.note(13, 100_000, Kind::Sharpen);
        assert_eq!(q.pick(21.0, 8000, 1700, Kind::Motion), 21);
        // Video that costs 60 KB a frame at QP 21 settles near the cap: 16.7 KB a frame.
        let (mut sent, mut last) = (0.0, 0);
        for f in 0..300 {
            let qp = q.pick(21.0, 8000, 2000 + f * 50 / 3, Kind::Motion);
            let bytes = 60_000.0 * ((21 - qp) as f64 / 6.0).exp2();
            q.note(qp, bytes as usize, Kind::Motion);
            if f >= 60 {
                sent += bytes;
                last = qp;
            }
        }
        let kbps = sent * 8.0 / 4000.0;
        assert!(
            (6000.0..8800.0).contains(&kbps),
            "{kbps:.0} kbit/s at QP {last}"
        );
    }

    /// Real video at a fine QP is mostly grain: a few steps coarser and little is left (x264:
    /// 110 KB at QP 21, 13 KB at 28, 17 bytes at 44). The QP must not swing back and forth.
    #[test]
    fn video_does_not_alternate_between_sharp_and_frozen() {
        let mut q = FrameQp::new(2560, 1600);
        let (mut last, mut steps, mut frozen) = (21, 0, 0);
        for f in 0..300 {
            let qp = q.pick(21.0, 10_000, f * 100 / 3, Kind::Motion);
            let bytes = 110_000.0 * ((21 - qp) as f64 / 2.3).exp2();
            q.note(qp, bytes as usize, Kind::Motion);
            steps += (qp - last).abs();
            frozen += (bytes < 1000.0) as i32;
            last = qp;
        }
        assert!(
            frozen == 0 && steps < 900,
            "{frozen} of 300 frozen, {steps} QP steps"
        );
    }
}
