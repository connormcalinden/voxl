//! Which of a viewer's two connections its video and desktop audio take (mod.rs has the
//! rules). One `Link` per WebSocket, made with it. Until a session is attached everything
//! passes through to the WebSocket as if this weren't here.

use super::sender::{Datagrams, Sender, Sent};
use crate::hub::{Client, Hub, Out};
use bytes::Bytes;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;

/// No message number.
pub const NONE: u64 = u64::MAX;

#[derive(Default)]
pub struct Link(Mutex<State>);

#[derive(Default)]
struct State {
    session: Option<Session>,
    /// Video goes over QUIC. Otherwise it's on the WebSocket, until the next keyframe if
    /// there is a session.
    on_quic: bool,
    /// The viewer can't use video before a new keyframe.
    skip: bool,
    /// Frame id of the last video message.
    last: Option<u32>,
    sessions: u64,
}

struct Session {
    number: u64,
    sender: Sender,
    client: Weak<Client>,
    hub: Arc<Hub>,
    sent: Arc<AtomicU64>,
    close: Box<dyn Fn() + Send + Sync>,
}

/// Asks the encoder for a keyframe and sends this viewer nothing before it.
pub fn need_keyframe(hub: &Hub, client: &Weak<Client>) {
    if let Some(c) = client.upgrade() {
        c.started.store(false, Ordering::Relaxed);
        c.needs_keyframe.store(true, Ordering::Relaxed);
        hub.wake();
    }
}

impl State {
    /// Whether `m` is the first message of a frame that needs none before it. A frame is a
    /// message per stripe, all with its id.
    fn keyframe_starts(&mut self, m: &[u8]) -> bool {
        let Some(id) = m.get(2..6) else { return false };
        let id = Some(u32::from_be_bytes(id.try_into().unwrap()));
        let new = std::mem::replace(&mut self.last, id) != id;
        let whole = m.len() > 12 && m[11] == m[12];
        new && whole && m[1] & 1 != 0
    }

    /// Back to the WebSocket. If QUIC had the video, the viewer may lack some of it.
    fn leave(&mut self) -> Option<Session> {
        let old = self.session.take()?;
        if std::mem::take(&mut self.on_quic) {
            self.skip = true;
            old.to_websocket();
        }
        Some(old)
    }
}

impl Session {
    fn to_websocket(&self) {
        if let Some(c) = self.client.upgrade() {
            c.path.lock().websocket();
        }
        need_keyframe(&self.hub, &self.client);
    }
}

impl Link {
    /// Takes a message for the viewer. `ws` puts one in the WebSocket's queue; it runs under
    /// the lock, so what the viewer gets there is in the order it was decided.
    pub fn video(&self, m: Bytes, ws: impl Fn(Out)) {
        let mut guard = self.0.lock();
        let s = &mut *guard;
        let start = s.keyframe_starts(&m);
        if start {
            s.skip = false;
        }
        if s.skip {
            return;
        }
        let Some(session) = &s.session else {
            return ws(Out::Bin(m));
        };
        if !s.on_quic && !start {
            return ws(Out::Bin(m));
        }
        let epoch = (!s.on_quic).then(|| session.sender.reset());
        session.sender.pace(
            session.hub.frame_rate.load(Ordering::Relaxed),
            session.hub.target_kbps.load(Ordering::Relaxed),
        );
        match (session.sender.send(m.clone()), epoch) {
            (Sent::Quic, None) => {}
            (Sent::Quic, Some(seq)) => {
                s.on_quic = true;
                ws(Out::Text(
                    serde_json::json!({"t":"quicEpoch","seq":seq}).to_string(),
                ));
            }
            (Sent::UseWebSocket, Some(_)) => ws(Out::Bin(m)),
            (Sent::UseWebSocket, None) => {
                s.on_quic = false;
                if start {
                    if let Some(c) = session.client.upgrade() {
                        c.path.lock().websocket();
                    }
                    return ws(Out::Bin(m));
                }
                // The frames before this one may still be on their way over QUIC.
                s.skip = true;
                session.to_websocket();
            }
        }
    }

    pub fn audio(&self, m: Bytes, ws: impl Fn(Out)) {
        let sent = match &self.0.lock().session {
            Some(s) => s.sender.send(m.clone()),
            None => Sent::UseWebSocket,
        };
        if sent == Sent::UseWebSocket {
            ws(Out::Bin(m));
        }
    }

    /// The picture changes its size: frames of the old one are void, and the new ones go to
    /// QUIC again with the first keyframe after this.
    pub fn hello(&self, text: String, ws: impl Fn(Out)) {
        let mut s = self.0.lock();
        if s.on_quic {
            s.on_quic = false;
            s.skip = true;
            if let Some(session) = &s.session {
                session.sender.reset();
                session.to_websocket();
            }
        }
        ws(Out::Text(text));
    }

    /// The viewer's `qf`.
    pub fn feedback(&self, highest: u32, received: u32, lost: u32, recovered: u32) {
        let s = self.0.lock();
        let Some(session) = s.session.as_ref() else {
            return;
        };
        let arrivals = session.sender.feedback(highest, received, lost, recovered);
        if let Some(c) = session.client.upgrade().filter(|_| s.on_quic) {
            c.path.lock().datagrams(Instant::now(), arrivals);
        }
    }

    /// The viewer's `qn`.
    pub fn nack(&self, seq: u32) {
        if let Some(session) = &self.0.lock().session {
            session.sender.nack(seq);
        }
    }

    /// The viewer took this session: video moves there with the next keyframe, which is asked
    /// for. Returns its number for `detach`. `sent` has the last video message that went out,
    /// `NONE` before the first, and `close` ends the session.
    pub fn attach(
        &self,
        to: Arc<dyn Datagrams>,
        client: &Arc<Client>,
        hub: &Arc<Hub>,
        sent: Arc<AtomicU64>,
        close: impl Fn() + Send + Sync + 'static,
    ) -> u64 {
        let mut s = self.0.lock();
        let old = s.leave();
        s.sessions += 1;
        let number = s.sessions;
        let client = Arc::downgrade(client);
        // Only a keyframe of all stripes comes next, so the change can't split a frame.
        need_keyframe(hub, &client);
        s.session = Some(Session {
            number,
            sender: Sender::new(to),
            client,
            hub: hub.clone(),
            sent,
            close: Box::new(close),
        });
        drop(s);
        end(old);
        number
    }

    /// The session `number` has ended, or with `None` whichever there is.
    pub fn detach(&self, number: Option<u64>) {
        let mut s = self.0.lock();
        let current = s.session.as_ref().map(|s| s.number);
        if number.is_none() || number == current {
            let old = s.leave();
            drop(s);
            end(old);
        }
    }

    /// The last video message sent, while video goes over QUIC: with the ping, it tells the
    /// viewer that datagrams should be arriving.
    pub fn sent(&self) -> Option<u32> {
        let s = self.0.lock();
        let session = s.session.as_ref().filter(|_| s.on_quic)?;
        u32::try_from(session.sent.load(Ordering::Relaxed)).ok()
    }

    /// The share of datagrams lost lately, while video goes over QUIC.
    pub fn loss(&self) -> Option<f32> {
        let s = self.0.lock();
        s.session
            .as_ref()
            .filter(|_| s.on_quic)
            .map(|s| s.sender.loss())
    }
}

/// Outside the lock: dropping the sender may wait for what it's sending.
fn end(session: Option<Session>) {
    if let Some(s) = session {
        (s.close)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::time::Duration;

    #[derive(Default)]
    struct Wire {
        datagrams: Mutex<Vec<Bytes>>,
        small: AtomicBool,
    }

    impl Datagrams for Wire {
        fn max_size(&self) -> usize {
            if self.small.load(Ordering::Relaxed) {
                0
            } else {
                1200
            }
        }
        fn send(&self, d: Bytes) -> Result<(), ()> {
            self.datagrams.lock().push(d);
            Ok(())
        }
        fn reliable(&self, _: Bytes) {}
        fn rtt(&self) -> Duration {
            Duration::from_millis(1)
        }
    }

    impl Wire {
        /// Video seqs seen so far, waiting for the sender's own pace.
        fn seqs(&self, n: usize) -> Vec<u32> {
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                let mut seqs: Vec<u32> = self
                    .datagrams
                    .lock()
                    .iter()
                    .filter(|d| d[0] == super::super::wire::VIDEO)
                    .map(|d| u32::from_be_bytes(d[2..6].try_into().unwrap()))
                    .collect();
                seqs.dedup();
                if seqs.len() >= n || Instant::now() > end {
                    return seqs;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// Stripe `stripe` of `of` of frame `id`.
    fn frame(id: u32, key: bool, stripe: u8, of: u8) -> Bytes {
        let mut m = vec![0u8; 400];
        (m[0], m[1]) = (1, key as u8);
        m[2..6].copy_from_slice(&id.to_be_bytes());
        (m[10], m[11], m[12]) = (stripe, of, of);
        m.into()
    }

    struct Viewer {
        link: Link,
        ws: Mutex<Vec<String>>,
        hub: Arc<Hub>,
        client: Arc<Client>,
        wire: Arc<Wire>,
        closed: Arc<AtomicUsize>,
    }

    impl Viewer {
        fn new() -> Self {
            let hub = Hub::new();
            Viewer {
                link: Link::default(),
                ws: Default::default(),
                client: hub.subscribe(|_| {}),
                hub,
                wire: Default::default(),
                closed: Default::default(),
            }
        }

        /// What the WebSocket got: a frame's id, or a text's type.
        fn note(&self, o: Out) {
            self.ws.lock().push(match o {
                Out::Bin(b) if b[0] == 2 => "audio".into(),
                Out::Bin(b) => u32::from_be_bytes(b[2..6].try_into().unwrap()).to_string(),
                Out::Text(t) => t,
            });
        }

        fn video(&self, m: Bytes) {
            self.link.video(m, |o| self.note(o));
        }

        fn attach(&self) -> u64 {
            let closed = self.closed.clone();
            self.link.attach(
                self.wire.clone(),
                &self.client,
                &self.hub,
                Arc::new(AtomicU64::new(7)),
                move || {
                    closed.fetch_add(1, Ordering::Relaxed);
                },
            )
        }

        fn ws(&self) -> Vec<String> {
            std::mem::take(&mut self.ws.lock())
        }

        /// Whether a keyframe was asked for since the last call.
        fn asked(&self) -> bool {
            self.client.started.store(true, Ordering::Relaxed);
            self.client.needs_keyframe.swap(false, Ordering::Relaxed)
        }
    }

    fn epoch(texts: &[String]) -> u32 {
        let v: serde_json::Value = serde_json::from_str(texts.last().unwrap()).unwrap();
        assert_eq!(v["t"], "quicEpoch");
        v["seq"].as_u64().unwrap() as u32
    }

    #[test]
    fn without_a_session_everything_is_on_the_websocket() {
        let v = Viewer::new();
        v.asked();
        v.video(frame(1, false, 0, 1));
        v.video(frame(2, true, 0, 1));
        v.link.audio(Bytes::from_static(&[2, 0]), |o| v.note(o));
        v.link.hello("hello".into(), |o| v.note(o));
        v.video(frame(3, false, 0, 1));
        v.link.detach(None);
        v.link.nack(1);
        v.link.feedback(1, 1, 0, 0);
        assert_eq!(v.ws(), ["1", "2", "audio", "hello", "3"]);
        assert!(!v.asked());
    }

    #[test]
    fn it_moves_at_a_keyframe_both_ways() {
        let v = Viewer::new();
        v.asked();
        v.video(frame(1, true, 0, 1));
        let n = v.attach();
        assert!(v.asked());
        assert_eq!(v.link.sent(), None);
        v.video(frame(2, false, 0, 1));
        v.video(frame(3, true, 0, 1));
        v.video(frame(4, false, 0, 1));
        let ws = v.ws();
        assert_eq!(ws[..2], ["1", "2"]);
        assert_eq!(ws.len(), 3);
        assert_eq!(v.link.sent(), Some(7));
        let first = epoch(&ws);
        assert_eq!(v.wire.seqs(2), [first, first + 1]);
        assert!(!v.asked());

        // The viewer goes back: nothing until a keyframe, then all of it.
        v.link.detach(Some(n));
        assert_eq!(v.closed.load(Ordering::Relaxed), 1);
        assert!(v.asked());
        v.video(frame(5, false, 0, 1));
        v.video(frame(6, true, 0, 1));
        v.video(frame(7, false, 0, 1));
        assert_eq!(v.ws(), ["6", "7"]);
    }

    #[test]
    fn a_frame_in_stripes_stays_together() {
        let v = Viewer::new();
        v.video(frame(1, true, 0, 2));
        v.attach();
        v.video(frame(1, true, 1, 2));
        assert_eq!(v.ws(), ["1", "1"]);
        // One stripe's own keyframe is no place to change, either.
        let mut part = frame(2, true, 0, 2).to_vec();
        part[12] = 1;
        v.video(part.into());
        assert_eq!(v.ws(), ["2"]);
        v.video(frame(3, true, 0, 2));
        v.video(frame(3, true, 1, 2));
        assert_eq!(v.ws().len(), 1);
    }

    #[test]
    fn a_new_size_starts_a_new_epoch() {
        let v = Viewer::new();
        v.attach();
        v.video(frame(1, true, 0, 1));
        let first = epoch(&v.ws());
        v.asked();
        v.link.hello("hello".into(), |o| v.note(o));
        assert!(v.asked());
        // One of the old size that was just being sent.
        v.video(frame(2, false, 0, 1));
        v.video(frame(3, true, 0, 1));
        let ws = v.ws();
        assert_eq!((ws.len(), ws[0].as_str()), (2, "hello"));
        let gap = epoch(&ws).wrapping_sub(first);
        assert!(gap >= super::super::sender::EPOCH_GAP, "{gap}");
    }

    #[test]
    fn what_quic_does_not_take_goes_on_over_the_websocket() {
        let v = Viewer::new();
        v.attach();
        v.wire.small.store(true, Ordering::Relaxed);
        v.asked();
        v.video(frame(1, true, 0, 1));
        v.video(frame(2, false, 0, 1));
        v.link.audio(Bytes::from_static(&[2, 0]), |o| v.note(o));
        assert_eq!(v.ws(), ["1", "2", "audio"]);
        v.wire.small.store(false, Ordering::Relaxed);
        v.video(frame(3, true, 0, 1));
        epoch(&v.ws());
        assert!(!v.asked());
        // Refused between keyframes: the viewer can't go on without one.
        v.wire.small.store(true, Ordering::Relaxed);
        v.video(frame(4, false, 0, 1));
        assert!(v.asked());
        v.video(frame(5, false, 0, 1));
        v.video(frame(6, true, 0, 1));
        assert_eq!(v.ws(), ["6"]);
    }

    #[test]
    fn only_the_last_session_counts() {
        let v = Viewer::new();
        let first = v.attach();
        let second = v.attach();
        assert_eq!(v.closed.load(Ordering::Relaxed), 1);
        v.link.detach(Some(first));
        v.video(frame(1, true, 0, 1));
        epoch(&v.ws());
        v.link.detach(Some(second));
        assert_eq!(v.closed.load(Ordering::Relaxed), 2);
    }
}
