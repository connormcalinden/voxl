//! How much may be on its way over QUIC. What quinn brings takes every lost packet for a full
//! link and sends less, which on a link that just loses some is what makes a stream stutter.
//! Here the encoder's bitrate follows the delay (rate.rs), the sender spreads frames out, and
//! this only keeps voxl from flooding a link that drops much of what it's sent.

use quinn::congestion::{Controller, ControllerFactory};
use quinn_proto::RttEstimator;
use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Up to this much loss is a bad link rather than a full one.
const TOLERATED: f64 = 0.10;
/// Loss is counted over this long, and this many bytes at least.
const PERIOD: Duration = Duration::from_millis(200);
const ENOUGH: u64 = 32 * 1200;
const START: u64 = 1 << 20;
/// 100 Mbit/s for a third of a second.
const MOST: u64 = 4 << 20;
/// 10 Mbit/s at 50 ms.
const LEAST: u64 = 64 << 10;

#[derive(Clone)]
pub struct Steady {
    window: u64,
    since: Instant,
    acked: u64,
    lost: u64,
}

impl Steady {
    fn new(now: Instant) -> Self {
        Steady {
            window: START,
            since: now,
            acked: 0,
            lost: 0,
        }
    }

    fn count(&mut self, now: Instant) {
        let total = self.acked + self.lost;
        if now.saturating_duration_since(self.since) < PERIOD || total < ENOUGH {
            return;
        }
        self.window = if self.lost as f64 > total as f64 * TOLERATED {
            self.window * 7 / 10
        } else {
            self.window * 5 / 4
        }
        .clamp(LEAST, MOST);
        (self.since, self.acked, self.lost) = (now, 0, 0);
    }
}

impl Controller for Steady {
    fn on_ack(&mut self, now: Instant, _: Instant, bytes: u64, _: bool, _: &RttEstimator) {
        self.acked += bytes;
        self.count(now);
    }

    fn on_congestion_event(&mut self, now: Instant, _: Instant, persistent: bool, lost: u64) {
        self.lost += lost;
        if persistent {
            // Nothing got through for a while.
            self.window = LEAST;
            (self.since, self.acked, self.lost) = (now, 0, 0);
        }
        self.count(now);
    }

    fn on_mtu_update(&mut self, _: u16) {}

    fn window(&self) -> u64 {
        self.window
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        START
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

pub struct Factory;

impl ControllerFactory for Factory {
    fn build(self: Arc<Self>, now: Instant, _: u16) -> Box<dyn Controller> {
        Box::new(Steady::new(now))
    }
}
