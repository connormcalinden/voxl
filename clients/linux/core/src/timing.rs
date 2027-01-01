//! Frame delay, as in web/src/timing.ts. The clocks on the two computers aren't
//! comparable. Estimate transit from the shortest round trip and any visible stalls.

use std::collections::VecDeque;

const SLOTS: usize = 2048;
const WINDOW: f64 = 10_000.;
const EARLY: f64 = 0.95;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    pub p50: f64,
    pub p95: f64,
}

fn part(values: &mut [f64]) -> Part {
    values.sort_unstable_by(f64::total_cmp);
    Part {
        p50: values[values.len().div_ceil(2) - 1],
        p95: values[(values.len() * 95).div_ceil(100) - 1],
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Delay {
    pub host: Part,
    pub network: Part,
    pub decode: Part,
    pub display: Part,
    pub total: Part,
}

impl Delay {
    pub const LABELS: [&'static str; 5] =
        ["Host", "Network (estimated)", "Decode", "Display", "Total"];

    pub fn parts(self) -> [Part; 5] {
        [
            self.host,
            self.network,
            self.decode,
            self.display,
            self.total,
        ]
    }
}

#[derive(Clone, Copy)]
struct Frame {
    id: u32,
    host: f64,
    arrival: f64,
    decode: Option<f64>,
    show: Option<f64>,
}

/// All times in milliseconds. Clone under the session lock, then compute the
/// percentiles on the copy, away from the decoder.
#[derive(Clone)]
pub struct FrameTiming {
    frames: Vec<Option<Frame>>,
    newest: Option<u32>,
    trips: VecDeque<f64>,
    pace: f64,
}

impl Default for FrameTiming {
    fn default() -> Self {
        Self {
            frames: vec![None; SLOTS],
            newest: None,
            trips: VecDeque::with_capacity(20),
            pace: 1000. / 60.,
        }
    }
}

impl FrameTiming {
    pub fn reset(&mut self) {
        self.frames.fill(None);
        self.newest = None;
        self.trips.clear();
    }

    pub fn rate(&mut self, max: u32, asked: u32) {
        let max = if max == 0 { 60 } else { max };
        let pace = 1000. / if asked == 0 { max } else { max.min(asked) } as f64;
        if self.pace != pace {
            self.pace = pace;
            self.reset();
        }
    }

    pub fn arrived(&mut self, id: u32, host: f64, now: f64) {
        if self
            .newest
            .is_some_and(|last| id.wrapping_sub(last) as i32 <= 0)
        {
            self.reset();
        }
        self.newest = Some(id);
        self.frames[id as usize % SLOTS] = Some(Frame {
            id,
            host,
            arrival: now,
            decode: None,
            show: None,
        });
    }

    fn frame(&mut self, id: u32) -> Option<&mut Frame> {
        self.frames[id as usize % SLOTS]
            .as_mut()
            .filter(|f| f.id == id)
    }

    pub fn decoded(&mut self, id: u32, now: f64) {
        if let Some(f) = self.frame(id) {
            f.decode = Some(now);
        }
    }

    pub fn shown(&mut self, id: u32, now: f64) {
        if let Some(f) = self.frame(id) {
            f.show = Some(now);
        }
    }

    pub fn rtt(&mut self, ms: f64) {
        if ms > 0. && ms.is_finite() {
            if self.trips.len() == 20 {
                self.trips.pop_front();
            }
            self.trips.push_back(ms);
        }
    }

    pub fn report(&self, now: f64) -> Option<Delay> {
        let newest = self.newest?;
        // Longer trips may have waited behind the video, counted below.
        let trip = self.trips.iter().copied().reduce(f64::min)?;
        let frames: Vec<_> = (0..SLOTS as u32)
            .filter_map(|i| {
                let id = newest.wrapping_sub(i);
                self.frames[id as usize % SLOTS]
                    .as_ref()
                    .filter(|f| f.id == id)
            })
            .take_while(|f| now - f.arrival <= WINDOW)
            .collect();
        if frames.len() < 20 {
            return None;
        }
        // Another viewer can make the host run faster. Exclude pauses, and
        // guard against pairs of close arrivals biasing the median.
        let mut gaps: Vec<_> = frames
            .windows(2)
            .map(|w| w[0].arrival - w[1].arrival)
            .filter(|&d| d < self.pace * 4.)
            .collect();
        let mut gap = self.pace;
        if !gaps.is_empty() {
            let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
            gap = gap.min(mean.max(part(&mut gaps).p50));
        }
        gap *= EARLY;
        let mut by_arrival = 0_f64;
        let mut by_change = 0_f64;
        let mut values = [const { Vec::new() }; 5];
        for (i, f) in frames.iter().enumerate() {
            // Work backwards. A pair closer together than the host's pace
            // implies a wait, but only if encoding time can't explain it.
            if i > 0 {
                let after = frames[i - 1];
                let missing = gap - (after.arrival - f.arrival);
                by_arrival = (by_arrival + missing).max(0.);
                by_change = (by_change + missing + after.host - f.host).max(0.);
            }
            let (Some(decode), Some(show)) = (f.decode, f.show) else {
                continue;
            };
            if f.host > 60_000. {
                continue;
            } // A debug host sends time of day.
            let network = trip / 2. + by_change.min(by_arrival);
            let display = (show - decode).max(0.);
            let decode = (decode - f.arrival).max(0.);
            let total = f.host + network + decode + display;
            for (v, ms) in values
                .iter_mut()
                .zip([f.host, network, decode, display, total])
            {
                v.push(ms);
            }
        }
        if values[0].len() < 20 {
            return None;
        }
        let [host, network, decode, display, total] = values.map(|mut v| part(&mut v));
        Some(Delay {
            host,
            network,
            decode,
            display,
            total,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PACE: f64 = 1000. / 60.;

    // The host's changes, encoding times, extra waits, ids and losses.
    fn run(
        n: u32,
        rate: (u32, u32),
        mut frame: impl FnMut(u32) -> (f64, f64, f64, u32, bool),
    ) -> (FrameTiming, f64) {
        let mut t = FrameTiming::default();
        t.rate(rate.0, rate.1);
        t.rtt(4.);
        let mut last = 0_f64;
        for i in 0..n {
            let (at, host, wait, id, lost) = frame(i);
            last = last.max(1000. + at + host + 2. + wait);
            t.arrived(id, host, last);
            if !lost {
                t.decoded(id, last + 3.);
                t.shown(id, last + 4.);
            }
        }
        (t, last + 4.)
    }
    fn steady(i: u32) -> (f64, f64, f64, u32, bool) {
        (i as f64 * PACE, 5., 0., i, false)
    }
    fn near(value: f64, expected: f64, by: f64) {
        assert!(
            (value - expected).abs() <= by,
            "{value} instead of {expected}"
        );
    }

    #[test]
    fn steady_paused_and_reset() {
        let (mut t, now) = run(20, (60, 0), steady);
        for (v, ms) in t
            .report(now)
            .unwrap()
            .parts()
            .iter()
            .zip([5., 2., 3., 1., 11.])
        {
            near(v.p50, ms, 0.01);
            near(v.p95, ms, 0.01);
        }
        assert!(t.report(now + 5000.).is_some());
        assert!(t.report(now + 12000.).is_none());
        t.reset();
        t.shown(19, now);
        assert!(t.report(now).is_none());
        let (mut t, now) = run(19, (60, 0), steady);
        assert!(t.report(now).is_none());
        let now = now + PACE - 4.;
        t.trips.clear();
        t.rtt(0.);
        t.arrived(19, 5., now);
        t.decoded(19, now);
        t.shown(19, now);
        assert!(t.report(now).is_none());
        t.rtt(2.);
        for _ in 0..19 {
            t.rtt(8.);
        }
        near(t.report(now).unwrap().network.p50, 1., 0.01);
        t.rtt(8.);
        near(t.report(now).unwrap().network.p50, 4., 0.01);
    }

    #[test]
    fn stalls_every_second() {
        let (t, now) = run(300, (60, 0), |i| {
            let mut f = steady(i);
            f.2 = (200. - (i % 60) as f64 * PACE).max(0.);
            f
        });
        let d = t.report(now).unwrap();
        near(d.network.p50, 2., 0.5);
        near(d.network.p95, 152., 25.);
        near(d.total.p95, 161., 25.);
    }

    #[test]
    fn typing_early_capture_and_slow_encoding_are_not_network_stalls() {
        let mut at = 0.;
        let (t, now) = run(150, (60, 0), |i| {
            at += [40., 170., 90., 33., 600.][i as usize % 5];
            (at, 5., 0., i, false)
        });
        near(t.report(now).unwrap().network.p95, 2., 0.01);
        let (t, now) = run(100, (60, 0), |i| {
            let early = (i % 2) as f64 * 12.;
            (i as f64 * PACE - early, 5. + early, 0., i, false)
        });
        near(t.report(now).unwrap().network.p95, 2., 0.01);
        let (t, now) = run(200, (60, 0), |i| {
            let mut f = steady(i);
            if i % 10 == 0 {
                f.1 = 20.;
            }
            f
        });
        let d = t.report(now).unwrap();
        near(d.network.p95, 2., 1.);
        assert_eq!(d.host.p95, 20.);
    }

    #[test]
    fn faster_viewer_and_rate_changes() {
        for (fps, asked) in [(120., 60), (30., 30), (500., 500)] {
            let (mut t, now) = run(9000, (500, asked), |i| {
                (i as f64 * 1000. / fps, 5., 0., i, false)
            });
            t.rate(500, asked);
            near(t.report(now).unwrap().total.p95, 11., 0.5);
            t.rate(120, 12);
            assert!(t.report(now).is_none());
        }
    }

    #[test]
    fn patches_losses_wrap_restart_and_debug_host() {
        let (mut t, now) = run(100, (60, 0), |i| (steady(i).0, 5., 0., i * 3, i % 4 == 0));
        near(t.report(now).unwrap().total.p95, 11., 0.01);
        t.arrived(5, 5., now);
        assert!(t.report(now).is_none());
        let (t, now) = run(30, (60, 0), |i| {
            (steady(i).0, 5., 0., i.wrapping_sub(15), false)
        });
        assert!(t.report(now).is_some());
        let (t, now) = run(40, (60, 0), |i| (steady(i).0, 5., 0., i, i % 3 != 0));
        assert!(t.report(now).is_none());
        let (t, now) = run(60, (60, 0), |i| (steady(i).0, 1.7e8, 0., i, false));
        assert!(t.report(now).is_none());
    }
}
