//! Authenticated media sockets for one desktop connection. See web/src/uplink.ts.
//! Only the desktop can start a share. A retry asks for a fresh, single-use key.

use crate::connection::{Connection, connect};
use crate::library::Machine;
use crate::protocol::{Command, TIMED_MEDIA};
use bytes::{BufMut, Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::mpsc, task::JoinHandle, time::timeout};
use tokio_tungstenite::tungstenite::Message;

const HANDSHAKE: Duration = Duration::from_secs(4);
const WAIT: Duration = Duration::from_millis(1500);
const RETRY: Duration = Duration::from_millis(500);

/// Both devices on one desktop use the desktop worker's runtime, clock and bandwidth.
pub(crate) struct Media {
    rt: Option<Handle>,
    epoch: Instant,
    rate: Mutex<Rate>,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            rt: Handle::try_current().ok(),
            epoch: Instant::now(),
            rate: Mutex::new(Rate {
                quality: 1.,
                changed: None,
                pause: None,
                healthy: true,
            }),
        }
    }
}

struct Rate {
    quality: f64,
    changed: Option<Instant>,
    pause: Option<Instant>,
    healthy: bool,
}

enum Signal {
    Feedback,
    Backlog,
    Clear,
}

impl Rate {
    fn adapt(&mut self, now: Instant, signal: Signal) {
        let cooldown = match signal {
            Signal::Feedback => 1250,
            Signal::Backlog => 700,
            Signal::Clear => 5000,
        };
        if self
            .changed
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(cooldown))
        {
            return;
        }
        if matches!(signal, Signal::Clear) {
            if !self.healthy || self.quality >= 1. {
                return;
            }
            self.quality = (self.quality + 0.1).min(1.);
        } else {
            self.quality = (self.quality * 0.65).max(0.1);
        }
        self.changed = Some(now);
    }

    fn protect_voice(&mut self, now: Instant) {
        if self.pause.is_none_or(|end| now >= end) {
            self.pause =
                Some(now + Duration::from_millis(if self.quality <= 0.15 { 8000 } else { 800 }));
        }
    }
}

struct Timing {
    samples: VecDeque<(Instant, u32)>,
    interval: Instant,
    floor: u32,
    previous: u32,
    rises: u32,
    high: u32,
}

impl Timing {
    fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            interval: Instant::now(),
            floor: u32::MAX,
            previous: u32::MAX,
            rises: 0,
            high: 0,
        }
    }

    // A single keyframe may delay a voice ACK. Look for sustained excess or
    // a rising floor, and let a new route replace the baseline after a second.
    fn voice(&mut self, rate: &mut Rate, now: Instant, rtt: u32, late: bool) {
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= Duration::from_secs(1))
            || self.samples.len() >= 128
        {
            self.samples.pop_front();
        }
        while self.samples.back().is_some_and(|(_, v)| *v >= rtt) {
            self.samples.pop_back();
        }
        self.samples.push_back((now, rtt));
        let excess = rtt.saturating_sub(self.samples[0].1);
        self.high = if excess > 100 {
            self.high.saturating_add(1)
        } else {
            0
        };
        self.floor = self.floor.min(rtt);
        let elapsed = now.saturating_duration_since(self.interval).as_millis();
        if elapsed >= 400 {
            self.rises = if elapsed < 1000 && self.floor > self.previous.saturating_add(2) {
                self.rises.saturating_add(1)
            } else {
                0
            };
            self.previous = self.floor;
            self.floor = u32::MAX;
            self.interval = now;
        }
        rate.healthy = self.rises == 0 && excess < 50;
        if (rtt > 850 && (self.high >= 2 || late)) || (rate.quality <= 0.15 && late && excess > 150)
        {
            rate.protect_voice(now)
        }
        if self.high >= 2 || self.rises >= 4 {
            rate.adapt(now, Signal::Feedback)
        }
    }
}

enum Reply {
    Ready,
    Sent(usize),
    Ack(Instant, u32, u32),
}

struct Route {
    task: JoinHandle<()>,
    packets: mpsc::Sender<Bytes>,
    replies: mpsc::Receiver<Reply>,
    ready: bool,
    queued: usize,
    deadline: Option<Instant>,
    due: Option<u32>,
    phase: u8,
    dropped: u32,
    timing: Timing,
}

impl Drop for Route {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn socket(
    machine: Machine,
    password: String,
    path: &str,
    key: String,
    mut packets: mpsc::Receiver<Bytes>,
    replies: mpsc::Sender<Reply>,
) -> Option<()> {
    let mut socket = timeout(HANDSHAKE, async {
        let mut ws = connect(&machine, &password, path).await?;
        ws.send(Message::text(key)).await.ok()?;
        (ws.next().await?.ok()? == Message::text("ready")).then_some(ws)
    })
    .await
    .ok()??;
    replies.try_send(Reply::Ready).ok()?;
    loop {
        let reply = tokio::select! {
            packet=packets.recv()=>{
                let packet=packet?;
                let len=packet.len();
                timeout(WAIT,socket.send(Message::binary(packet))).await.ok()?.ok()?;
                Reply::Sent(len)
            }
            message=socket.next()=>match message?.ok()? {
                Message::Text(text) if text.len()<=21=>{
                    let (at,dropped)=text.split_once(',')?;
                    Reply::Ack(Instant::now(),at.parse().ok()?,dropped.parse().ok()?)
                }
                // Tungstenite answers the host's idle camera probes automatically.
                Message::Ping(_)|Message::Pong(_)=>continue,
                _=>return None,
            }
        };
        replies.try_send(reply).ok()?;
    }
}

/// Owned by the capture that requested the device. Dropping it closes its socket.
pub struct Uplink {
    desktop: Connection,
    media: Arc<Media>,
    camera: bool,
    supported: bool,
    route: Option<Route>,
    retry: Option<Instant>,
    delay: Duration,
    blocked: bool,
    last_key: Option<Instant>,
    key: bool,
}

impl Drop for Uplink {
    fn drop(&mut self) {
        if !self.camera {
            let mut rate = self.media.rate.lock();
            rate.healthy = true;
            rate.pause = None;
        }
    }
}

impl Uplink {
    pub fn new(desktop: Connection, camera: bool, supported: bool) -> Option<Self> {
        let desktop = desktop.current_socket()?;
        let media = desktop.media()?;
        Some(Self {
            desktop,
            media,
            camera,
            supported,
            route: None,
            retry: None,
            delay: RETRY,
            blocked: false,
            last_key: None,
            key: false,
        })
    }

    pub fn enable(&self, on: bool) {
        self.desktop.send(if self.camera {
            Command::Camera(on)
        } else {
            Command::Microphone(on)
        })
    }

    pub fn attach(&mut self, machine: Machine, password: String, key: String) {
        // There is only one outstanding ticket. Never let unsolicited keys
        // pile up connection attempts or displace a working route.
        if !self.supported || self.route.is_some() {
            return;
        }
        let Some(rt) = &self.media.rt else { return };
        let (tx, rx) = mpsc::channel(12);
        let (send, replies) = mpsc::channel(64);
        let path = if self.camera { "/camera" } else { "/voice" };
        let task = rt.spawn(async move {
            socket(machine, password, path, key, rx, send).await;
        });
        self.route = Some(Route {
            task,
            packets: tx,
            replies,
            ready: false,
            queued: 0,
            deadline: Some(Instant::now() + HANDSHAKE),
            due: None,
            phase: 0,
            dropped: 0,
            timing: Timing::new(),
        });
        self.retry = None;
    }

    pub fn resume(&mut self) {
        if let Some(route) = self.route.as_mut().filter(|r| r.ready) {
            route.deadline = None;
        }
    }

    fn request_key(&mut self, now: Instant) {
        self.blocked = true;
        if self
            .last_key
            .is_none_or(|last| now.saturating_duration_since(last) >= RETRY)
        {
            self.last_key = Some(now);
            self.key = true;
        }
    }

    pub fn take_key_request(&mut self) -> bool {
        std::mem::take(&mut self.key)
    }
    pub fn quality(&self) -> f64 {
        self.media.rate.lock().quality
    }

    fn failed(&mut self, now: Instant) {
        if self.route.take().is_some_and(|route| route.ready) && self.camera {
            self.request_key(now)
        }
        if !self.camera {
            self.media.rate.lock().healthy = true;
        }
        self.retry = Some(now + self.delay);
        self.delay = (self.delay * 2).min(Duration::from_secs(30));
    }

    // Drive retries and ACK timeouts only while there is actual media.
    fn poll(&mut self, now: Instant) {
        let mut request = false;
        let mut failed = false;
        if let Some(r) = &mut self.route {
            // Bound work on the calling thread even if a peer floods us.
            for _ in 0..64 {
                match r.replies.try_recv() {
                    Ok(Reply::Ready) => {
                        r.ready = true;
                        r.deadline = None;
                        request = self.camera;
                    }
                    Ok(Reply::Sent(len)) => {
                        r.queued = r.queued.saturating_sub(len);
                        if r.queued == 0 && r.due.is_none() {
                            r.deadline = None;
                        }
                    }
                    Ok(Reply::Ack(at, sent, count)) => {
                        if r.due.is_some_and(|due| sent.wrapping_sub(due) as i32 >= 0) {
                            r.due = None;
                        }
                        r.deadline = (r.due.is_some() || r.queued > 0).then_some(now + WAIT);
                        self.delay = RETRY;
                        let late = count > r.dropped;
                        r.dropped = count;
                        let mut rate = self.media.rate.lock();
                        if !self.camera {
                            let stamp =
                                at.saturating_duration_since(self.media.epoch).as_millis() as u32;
                            r.timing
                                .voice(&mut rate, at, stamp.wrapping_sub(sent), late);
                        }
                        if late {
                            request |= self.camera;
                            rate.adapt(now, Signal::Feedback);
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if let Some(end) = r.deadline {
                if now > end {
                    failed = true;
                } else if !self.camera && r.ready && end - now < Duration::from_millis(650) {
                    self.media.rate.lock().protect_voice(now)
                }
            }
        }
        if request {
            self.request_key(now)
        }
        if failed {
            self.failed(now)
        }
        if self.retry.is_some_and(|at| now >= at) {
            self.desktop.send(if self.camera {
                Command::RenewCamera
            } else {
                Command::RenewMicrophone
            });
            self.retry = Some(now + HANDSHAKE);
        }
    }

    /// The type byte is included. Never hold up input waiting for bandwidth.
    pub fn send(&mut self, data: Bytes, captured: Instant) {
        let now = Instant::now();
        self.poll(now);
        let route = self.route.as_mut().filter(|r| r.ready);
        let queued = route
            .as_ref()
            .map_or_else(|| self.desktop.queued(), |r| r.queued);
        let age = now.saturating_duration_since(captured).as_millis();
        if self.camera {
            let mut rate = self.media.rate.lock();
            if rate.pause.is_some_and(|t| now < t)
                || queued > 48 * 1024
                || age > 180
                || data.len() > 1 << 20
            {
                rate.adapt(now, Signal::Backlog);
                self.blocked = true;
                return;
            }
            if self.blocked && data.get(1) != Some(&1) {
                drop(rate);
                self.request_key(now);
                return;
            }
            // The frame in hand may already repair the gap.
            self.key = false;
            self.blocked = false;
            if queued < 4096 {
                rate.adapt(now, Signal::Clear)
            }
        } else if age > 120
            || queued
                > if route.is_some() {
                    data.len().saturating_mul(3)
                } else {
                    8192
                }
        {
            self.media.rate.lock().adapt(now, Signal::Backlog);
            return;
        }
        if !self.supported {
            self.desktop.send_binary(data);
            return;
        }
        let stamp = now.duration_since(self.media.epoch).as_millis() as u32;
        let mut msg = BytesMut::with_capacity(data.len() + 5);
        if route.is_none() {
            msg.put_u8(TIMED_MEDIA);
        }
        msg.put_u32(stamp);
        msg.extend_from_slice(&data);
        if let Some(r) = route {
            let len = msg.len();
            if r.packets.try_send(msg.freeze()).is_err() {
                self.failed(now);
                return;
            }
            r.queued += len;
            if r.phase == 0 {
                r.due = Some(stamp)
            }
            r.phase = (r.phase + 1) % 5;
            r.deadline.get_or_insert(now + WAIT);
        } else {
            self.desktop.send_binary(msg.freeze())
        }
    }
}

#[cfg(test)]
mod tests;
