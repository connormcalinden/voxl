//! Preview video can stay on for a still desktop. A moving one gets a short burst
//! every two seconds. Mirrors VoxlProtocol/PreviewPacer.swift.

use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Default)]
pub struct PreviewPacer {
    first: Option<Instant>,
    recent: VecDeque<Instant>,
    partial: Option<(u32, usize)>,
}

impl PreviewPacer {
    pub const REST: Duration = Duration::from_secs(2);
    // A still desktop sends the first picture and three that sharpen it.
    const PER_SECOND: usize = 5;
    // Give the server time to finish painting the bottom of the first picture.
    const SETTLING: Duration = Duration::from_millis(200);

    /// True only at the end of a whole frame, when it's time to rest.
    pub fn received(&mut self, frame: u32, parts: usize, now: Instant) -> bool {
        let have = match self.partial {
            Some((id, n)) if id == frame => n + 1,
            _ => 1,
        };
        if have < parts {
            self.partial = Some((frame, have));
            return false;
        }
        self.partial = None;
        let first = *self.first.get_or_insert(now);
        // Only the last five complete frames can affect the decision.
        if self.recent.len() == Self::PER_SECOND {
            self.recent.pop_front();
        }
        self.recent.push_back(now);
        self.recent.len() == Self::PER_SECOND
            && now - self.recent[0] < Duration::from_secs(1)
            && now - first >= Self::SETTLING
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(times: impl IntoIterator<Item = u64>, parts: usize) -> Option<usize> {
        let mut pacer = PreviewPacer::default();
        let start = Instant::now();
        for (i, ms) in times.into_iter().enumerate() {
            for part in 1..=parts {
                if pacer.received(i as u32, parts, start + Duration::from_millis(ms)) {
                    assert_eq!(part, parts);
                    return Some(i);
                }
            }
        }
        None
    }

    #[test]
    fn still_desktop_keeps_video() {
        let still = [0, 151, 168, 185];
        assert_eq!(frames([0], 1), None);
        assert_eq!(frames(still, 1), None);
        assert_eq!(
            frames(still.into_iter().chain((3..=40).map(|i| i * 500)), 1),
            None
        );
        assert_eq!(frames([0, 250, 500, 750, 1000], 1), None);
    }

    #[test]
    fn moving_desktop_rests_after_a_whole_picture() {
        for parts in [1, 3] {
            assert_eq!(frames((0..60).map(|i| i * 16), parts), Some(13));
        }
        assert_eq!(frames((0..60).map(|i| i * 100), 1), Some(4));
    }

    #[test]
    fn still_desktop_starts_moving() {
        let times = [0, 151, 168, 185]
            .into_iter()
            .chain((0..60).map(|i| 5000 + i * 16));
        assert_eq!(frames(times, 1), Some(8));
    }
}
