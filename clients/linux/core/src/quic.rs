//! A second connection for video and desktop audio, scoped to one WebSocket.
//! As in web/src/quic/session.ts, the WebSocket sets the boundaries between
//! epochs. An epoch can arrive even before the one-use key is acknowledged.
mod fec;
mod order;
mod transport;
mod wire;

use crate::protocol::{Ping, QuicOffer};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use order::Order;
use std::{future::pending, time::Duration};
use tokio::time::{Instant, sleep_until, timeout};
use transport::Link;
use wire::{Header, VIDEO, distance};

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum Transport {
    #[default]
    Websocket,
    Quic {
        /// Percentage of datagrams lost over the most recent second.
        loss_pct: f64,
        /// Data shards reconstructed since this direct connection opened.
        recovered: u64,
    },
}

pub(crate) enum Output {
    Send(String),
    Media(Bytes),
}

pub(crate) struct Session {
    wanted: bool,
    live: bool,
    requested: bool,
    retry: Option<Instant>,
    failed_once: bool,
    dial: Option<BoxFuture<'static, Option<Link>>>,
    link: Option<Link>,
    since: Instant,
    rtt: f64,
    order: Order,
    sent: Option<u32>,
    heard: Option<u32>,
    behind: Option<u64>,
    nudged: bool,
    checked: u64,
    samples: [(u64, u64); 10],
    sample: usize,
    loss_pct: f64,
    #[cfg(test)]
    drop_one: bool,
    #[cfg(test)]
    drop_all: bool,
}

impl Session {
    pub fn new(wanted: bool) -> Self {
        Self {
            wanted,
            live: false,
            requested: false,
            retry: None,
            failed_once: false,
            dial: None,
            link: None,
            since: Instant::now(),
            rtt: 0.,
            order: Order::default(),
            sent: None,
            heard: None,
            behind: None,
            nudged: false,
            checked: 0,
            samples: [(0, 0); 10],
            sample: 0,
            loss_pct: 0.,
            #[cfg(test)]
            drop_one: false,
            #[cfg(test)]
            drop_all: false,
        }
    }
    #[cfg(test)]
    pub fn lose_video(&mut self, all: bool) {
        self.drop_one = !all;
        self.drop_all = all;
    }
    fn now(&self) -> u64 {
        self.since.elapsed().as_millis() as u64
    }
    pub fn transport(&self) -> Transport {
        if self.link.is_none() || self.sent.is_none() {
            return Transport::Websocket;
        }
        Transport::Quic {
            loss_pct: self.loss_pct,
            recovered: self.order.totals.recovered,
        }
    }
    fn send(&mut self, text: &str) {
        self.order.out.push(Output::Send(text.into()))
    }
    pub fn drain(&mut self) -> std::vec::Drain<'_, Output> {
        if self.order.overflow {
            self.failed()
        }
        self.order.out.drain(..)
    }
    fn ask(&mut self) {
        if self.live && self.wanted && self.link.is_none() && self.dial.is_none() {
            self.requested = true;
            self.send("qt,1")
        }
    }
    pub fn hello(&mut self) {
        self.websocket();
        if !self.live {
            self.live = true;
            self.ask()
        }
    }
    pub fn allow(&mut self, wanted: bool) {
        if self.wanted == wanted {
            return;
        }
        self.wanted = wanted;
        if wanted {
            self.failed_once = false;
            self.ask();
            // The server limits offers to one per second.
            if self.live {
                self.retry = Some(Instant::now() + Duration::from_millis(1200))
            }
        } else {
            self.close()
        }
    }
    fn close(&mut self) {
        let tell = self.requested || self.link.is_some() || self.dial.is_some();
        self.link = None;
        self.dial = None;
        self.requested = false;
        self.retry = None;
        self.sent = None;
        self.heard = None;
        self.behind = None;
        self.nudged = false;
        self.order = Order::default();
        self.samples.fill((0, 0));
        self.loss_pct = 0.;
        if tell {
            self.send("qt,0")
        }
    }
    fn failed(&mut self) {
        if self.link.is_some() && self.now() > 60000 {
            self.failed_once = false
        }
        self.close();
        self.retry =
            Some(Instant::now() + Duration::from_secs(if self.failed_once { 300 } else { 30 }));
        self.failed_once = true;
    }
    pub fn offer(&mut self, host: &str, offer: QuicOffer) {
        if !self.requested || !self.wanted {
            return;
        }
        self.requested = false;
        self.retry = None;
        self.since = Instant::now();
        self.checked = 0;
        self.order.rtt(self.rtt);
        let host = host.to_owned();
        self.dial = Some(Box::pin(async move {
            timeout(Duration::from_secs(3), Link::open(host, offer))
                .await
                .ok()?
        }))
    }
    pub fn websocket(&mut self) {
        self.order.stop_video();
        self.sent = None;
        self.behind = None;
        self.nudged = false;
    }
    pub fn epoch(&mut self, seq: u32) {
        if self.link.is_none() && self.dial.is_none() {
            return;
        }
        self.sent = Some(seq);
        self.behind = None;
        self.nudged = false;
        self.order.epoch(seq, self.now());
    }
    pub fn ping(&mut self, p: &Ping) {
        if let Some(ms) = p.rtt
            && ms > 0.
        {
            self.rtt = ms;
            self.order.rtt(ms);
        }
        if let (Some(seq), Some(old)) = (p.quic, self.sent)
            && distance(seq, old) > 0
        {
            self.sent = Some(seq)
        }
    }
    fn check(&mut self, now: u64) {
        let busy = now > self.checked + 300;
        self.checked = now;
        let c = &self.order.totals;
        let (received, lost) = self.samples[self.sample];
        self.samples[self.sample] = (c.received, c.lost);
        self.sample = (self.sample + 1) % self.samples.len();
        let lost = c.lost - lost;
        self.loss_pct = 100. * lost as f64 / (c.received - received + lost).max(1) as f64;
        let Some(sent) = self.sent else { return };
        if self.heard.is_some_and(|h| distance(h, sent) >= 0) {
            self.behind = None;
            self.nudged = false;
            return;
        }
        if busy {
            self.behind = Some(now)
        }
        let since = *self.behind.get_or_insert(now);
        if now >= since + 1000 {
            self.failed()
        } else if now >= since + 300 && !self.nudged {
            self.nudged = true;
            self.send("kf")
        }
    }

    /// A select branch of the socket reader. Retain the dial and all partial
    /// stream reads across cancellation when another branch wins.
    pub async fn next(&mut self) {
        if let Some(dial) = &mut self.dial {
            self.link = dial.await;
            if self.link.is_none() {
                // The host may have accepted the key before the reply was lost.
                self.failed()
            } else {
                self.dial = None;
                self.checked = self.now()
            }
            return;
        }
        let Some(link) = self.link.as_mut() else {
            if let Some(retry) = self.retry {
                sleep_until(retry).await;
                self.retry = None;
                self.ask();
                return;
            }
            return pending().await;
        };
        let due = self.order.due().min(self.checked + 100);
        tokio::select! {
            _ = sleep_until(self.since + Duration::from_millis(due)) => {}
            packet = link.next() => {
                let Some((data, resent)) = packet else { return self.failed() };
                if let Some(h) = Header::read(&data, resent) {
                    #[cfg(test)]
                    if h.kind == VIDEO && (self.drop_all || (self.drop_one && h.key() && data[10] == 0 && !resent)) {
                        self.drop_one = false;
                        return;
                    }
                    if h.kind == VIDEO && self.heard.is_none_or(|high| distance(h.seq, high) > 0) {
                        self.heard = Some(h.seq);
                        self.behind = None;
                    }
                    self.order.datagram(h, data, resent, self.now());
                }
            }
        }
        let now = self.now();
        self.order.tick(now);
        if now >= self.checked + 100 {
            self.check(now)
        }
    }
}

#[cfg(test)]
mod tests;
