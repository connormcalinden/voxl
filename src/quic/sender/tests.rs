use super::*;
use crate::rate::{Batch, Path, Pipe, RateCtl, View};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Takes everything, unless told not to.
#[derive(Default)]
struct Fake {
    sent: Mutex<Vec<Bytes>>,
    again: Mutex<Vec<Bytes>>,
    full: AtomicBool,
    max: AtomicUsize,
    keys: AtomicUsize,
}

impl Datagrams for Fake {
    fn max_size(&self) -> usize {
        match self.max.load(Ordering::Relaxed) {
            0 => 1200,
            max => max,
        }
    }
    fn send(&self, datagram: Bytes) -> Result<(), ()> {
        if self.full.load(Ordering::Relaxed) || datagram.len() > self.max_size() {
            return Err(());
        }
        self.sent.lock().push(datagram);
        Ok(())
    }
    fn reliable(&self, message: Bytes) {
        self.again.lock().push(message);
    }
    fn rtt(&self) -> Duration {
        Duration::from_millis(40)
    }
    fn need_keyframe(&self) {
        self.keys.fetch_add(1, Ordering::Relaxed);
    }
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Part `part` of `parts` of a frame, as video.rs writes them.
fn part(frame: u32, key: bool, part: u8, parts: u8, len: usize) -> Bytes {
    let mut m = vec![part.wrapping_mul(37); len.max(16)];
    m[0] = 1;
    m[1] = key as u8;
    m[2..6].copy_from_slice(&frame.to_be_bytes());
    m[10..14].copy_from_slice(&[part, parts, parts, 0]);
    m.into()
}

fn video(frame: u32, key: bool, len: usize) -> Bytes {
    part(frame, key, 0, 1, len)
}

/// A core past its first keyframe, with an empty queue.
fn started() -> (Arc<Fake>, Core, Instant) {
    let to = Arc::new(Fake::default());
    let now = Instant::now();
    let mut core = Core::new(to.clone(), now);
    core.pace(now, 60, 20_000);
    core.reset();
    assert_eq!(core.send(now, video(0, true, 100)), Sent::Quic);
    (to, core, now)
}

fn seq_of(d: &Bytes) -> u32 {
    u32::from_be_bytes(d[2..6].try_into().unwrap())
}

#[test]
fn video_starts_with_a_reset_and_a_keyframe() {
    let to = Arc::new(Fake::default());
    let now = Instant::now();
    let mut core = Core::new(to.clone(), now);
    assert_eq!(core.send(now, video(1, true, 100)), Sent::UseWebSocket);
    assert_eq!(core.send(now, Bytes::from_static(&[2, 9])), Sent::Quic);
    assert_eq!(
        core.send(now, Bytes::from_static(&[7, 9])),
        Sent::UseWebSocket
    );
    assert_eq!(to.sent.lock().len(), 1);
    let first = core.reset();
    assert_eq!(core.send(now, video(2, false, 100)), Sent::Quic);
    assert!(std::mem::take(&mut core.ask), "a delta can't be the first");
    core.send(now, video(3, false, 100));
    assert!(!core.ask, "asked once");
    core.send(now, video(4, true, 100));
    core.send(now, video(5, false, 100));
    let seqs: Vec<u32> = to.sent.lock().iter().skip(1).map(seq_of).collect();
    assert_eq!(seqs, [first, first, first + 1]);
    assert!(core.reset() >= first + 2 + EPOCH_GAP);
}

#[test]
fn what_arrives_is_what_was_sent() {
    let (to, mut core, mut now) = started();
    core.feedback(now, 0, 900, 100, 0);
    let messages: Vec<Bytes> = [40, 1183, 5000, 90_000, 300_000]
        .iter()
        .enumerate()
        .map(|(i, &len)| video(i as u32 + 1, false, len))
        .collect();
    to.sent.lock().clear();
    for m in &messages {
        core.send(now, m.clone());
        while let Some(after) = core.pump(now) {
            now += after;
        }
        now += ms(17);
    }
    let mut joiner = wire::Joiner::default();
    let sent = std::mem::take(&mut *to.sent.lock());
    // Every eleventh is lost.
    let arrive = sent.iter().enumerate().filter(|(i, _)| i % 11 != 5);
    let got: Vec<Bytes> = arrive
        .filter_map(|(_, d)| Some(joiner.push(d)?.2))
        .collect();
    assert_eq!(got, messages);
}

#[test]
fn a_frame_is_out_in_time() {
    // One that fills the cap takes half the interval, one far over it all of it.
    for (kbps, len, most) in [(20_000, 41_000, 9), (2000, 60_000, 17)] {
        let (to, mut core, start) = started();
        core.pace(start, 60, kbps);
        to.sent.lock().clear();
        let start = start + ms(20);
        core.send(start, video(1, false, len));
        let burst = to.sent.lock().iter().map(Bytes::len).sum::<usize>();
        assert!(burst < len / 5 + 14_000, "{burst} of {len} at once");
        let mut now = start;
        while let Some(after) = core.pump(now) {
            now += after;
        }
        assert!(now - start <= ms(most), "{:?}", now - start);
    }
}

#[test]
fn a_stuck_link_drops_to_a_keyframe_without_a_gap() {
    let (to, mut core, mut now) = started();
    to.sent.lock().clear();
    let next = core.seq;
    core.send(now, part(1, false, 0, 2, 40_000));
    to.full.store(true, Ordering::Relaxed);
    core.send(now, part(1, false, 1, 2, 40_000));
    core.send(now + ms(10), video(2, false, 1000));
    assert!(!core.ask);
    // The first one has waited for more than an interval.
    now += ms(20);
    assert_eq!(core.send(now, video(3, false, 1000)), Sent::Quic);
    assert!(std::mem::take(&mut core.ask));
    assert!(
        core.queued < 90_000,
        "only the frame that had begun: {}",
        core.queued
    );
    to.full.store(false, Ordering::Relaxed);
    core.send(now, video(4, false, 1000));
    core.send(now, video(5, true, 1000));
    while let Some(after) = core.pump(now) {
        now += after;
    }
    let mut seqs: Vec<u32> = to.sent.lock().iter().map(seq_of).collect();
    seqs.dedup();
    assert_eq!(seqs, [next, next + 1, next + 2]);
    assert_eq!(core.queued, 0);
}

#[test]
fn a_keyframe_with_a_stripe_missing_does_not_count() {
    let (_, mut core, now) = started();
    core.send(now, part(1, true, 0, 2, 100));
    core.send(now, part(1, false, 1, 2, 100));
    assert!(core.ask && core.awaits_key);
    core.send(now, part(2, false, 0, 2, 100));
    assert!(core.awaits_key);
    core.send(now, part(3, true, 0, 2, 100));
    core.send(now, part(3, true, 1, 2, 100));
    assert!(!core.awaits_key);
}

#[test]
fn a_lost_message_goes_out_once_more_while_it_is_fresh() {
    let (_, mut core, now) = started();
    let seq = core.seq;
    let message = video(1, false, 1500);
    core.send(now, message.clone());
    let again = core.nack(now + ms(60), seq).unwrap();
    assert_eq!(again[..2], [1, 0]);
    assert_eq!(seq_of(&again), seq);
    assert_eq!(again[10..18], [0, 1, 0, 0, 0, 0, 0x05, 0xdc]);
    assert_eq!(again[wire::HEADER..], message);
    assert!(core.nack(now + ms(61), seq).is_none(), "once");
    core.send(now + ms(70), video(2, false, 100));
    core.send(now + ms(80), video(3, false, 100));
    assert!(core.nack(now + ms(330), seq + 1).is_none(), "too old");
    assert!(core.nack(now, 12345).is_none());
}

#[test]
fn a_large_message_is_completed_by_its_own_datagrams() {
    let (to, mut core, mut now) = started();
    to.sent.lock().clear();
    let (seq, message) = (core.seq, video(1, false, 60_000));
    core.send(now, message.clone());
    while let Some(after) = core.pump(now) {
        now += after;
    }
    // Every third one is lost: more than parity makes up for.
    let mut joiner = wire::Joiner::default();
    let first = std::mem::take(&mut *to.sent.lock());
    let there = first.iter().enumerate().filter(|(i, _)| i % 3 > 0);
    assert_eq!(there.filter_map(|(_, d)| joiner.push(d)).count(), 0);
    now += ms(60);
    assert!(core.nack(now, seq).is_none() && core.waits());
    while let Some(after) = core.pump(now) {
        now += after;
    }
    let again = std::mem::take(&mut *to.sent.lock());
    assert_eq!(again, first);
    let there = again.iter().enumerate().filter(|(i, _)| i % 17 != 16);
    let whole: Vec<_> = there.filter_map(|(_, d)| joiner.push(d)).collect();
    assert_eq!(whole, [(wire::VIDEO, seq, message)]);
}

#[test]
fn a_last_message_that_got_lost_is_noticed() {
    let (to, mut core, mut now) = started();
    core.feedback(now, core.seq - 1, 2, 0, 0);
    assert_eq!(core.probe(now), None);
    let seq = core.seq;
    core.send(now, video(1, false, 10_000));
    to.sent.lock().clear();
    let mut at = Vec::new();
    let start = now;
    while let Some(after) = core.probe(now) {
        now += after;
        for d in to.sent.lock().drain(..) {
            assert_eq!(seq_of(&d), seq);
            at.push((now - start).as_millis());
        }
    }
    assert_eq!(at.len(), 3 * PROBES as usize);
    assert!(
        (120..130).contains(&at[0]) && (240..250).contains(&at[3]),
        "{at:?}"
    );
    // The viewer has some of it now, and asks for the rest, however old.
    core.feedback(now, seq, 3, 0, 0);
    core.nack(now, seq);
    assert!(core.kept[0].again);
    core.send(now, video(2, false, 100));
    core.feedback(now, seq, 0, 0, 0);
    assert!(core.probe(now).is_some());
    core.feedback(now, seq + 1, 1, 0, 0);
    assert!(core.probe(now + ms(500)).is_none());
}

#[test]
fn a_flood_of_lost_messages_is_not_sent_again() {
    let (_, mut core, now) = started();
    let first = core.seq;
    for i in 1..11 {
        core.send(now, video(i, false, 60_000));
    }
    for seq in first..first + 10 {
        core.nack(now, seq);
    }
    // A quarter of what 20 Mbit/s are in a quarter of a second.
    assert_eq!(core.kept.iter().filter(|k| k.again).count(), 2);
}

#[test]
fn a_message_too_large_moves_the_stream_to_the_websocket() {
    let (to, mut core, now) = started();
    assert_eq!(
        core.send(now, video(1, false, 10 << 20)),
        Sent::UseWebSocket
    );
    assert_eq!(core.send(now, video(2, true, 100)), Sent::UseWebSocket);
    core.reset();
    assert_eq!(core.send(now, video(3, true, 100)), Sent::Quic);
    // A session without datagrams.
    to.max.store(1, Ordering::Relaxed);
    assert_eq!(core.send(now, video(4, false, 100)), Sent::UseWebSocket);
}

#[test]
fn a_path_that_shrinks_does_not_block_the_queue() {
    let (to, mut core, mut now) = started();
    core.send(now, video(1, false, 60_000));
    to.max.store(1100, Ordering::Relaxed);
    while let Some(after) = core.pump(now) {
        now += after;
    }
    assert!(core.queue.is_empty() && core.queued == 0);
    core.send(now, video(2, false, 60_000));
    assert!(to.sent.lock().last().unwrap().len() <= 1100);
}

#[test]
fn parity_follows_the_loss() {
    assert_eq!(
        [1, 2, 3, 32].map(|k| parity_shards(k, 1, 0.0, false)),
        [0, 0, 1, 1]
    );
    assert_eq!(
        [1, 2, 3, 32].map(|k| parity_shards(k, 1, 0.0, true)),
        [1; 4]
    );
    assert_eq!(
        [1, 2, 6, 32].map(|k| parity_shards(k, 1, 0.5, false)),
        [2, 3, 4, 13]
    );
    let mut last = 0;
    for loss in [0.0, 0.01, 0.03, 0.05, 0.1, 0.2] {
        let m = parity_shards(32, 1, loss, false);
        println!(
            "{loss}: {m} for 32, {} for 1",
            parity_shards(1, 1, loss, false)
        );
        assert!(m >= last && m <= 13);
        last = m;
    }
    assert_eq!(last, 13);
    let mut loss = Loss {
        at: Instant::now(),
        counts: [(0.0, 0.0); 2],
    };
    let start = loss.at;
    for i in 1..40 {
        loss.add(start + ms(50 * i), 190, 10);
    }
    assert!((0.04..0.06).contains(&loss.now()), "{}", loss.now());
    for i in 1..200 {
        loss.add(start + ms(2000 + 50 * i), 200, 0);
    }
    assert!(loss.now() < 0.005, "{}", loss.now());
}

#[test]
fn the_thread_sends_the_rest() {
    let to = Arc::new(Fake::default());
    let sender = Sender::new(to.clone());
    sender.pace(60, 20_000);
    sender.reset();
    assert_eq!(sender.send(video(1, false, 10)), Sent::Quic);
    assert_eq!(to.keys.load(Ordering::Relaxed), 1);
    sender.send(video(2, true, 300_000));
    let bytes = || to.sent.lock().iter().map(Bytes::len).sum::<usize>();
    assert!(bytes() < 250_000);
    let late = Instant::now() + Duration::from_secs(5);
    while bytes() < 300_000 && Instant::now() < late {
        std::thread::sleep(ms(1));
    }
    assert!(bytes() >= 300_000);
    let shared = Arc::downgrade(&sender.shared);
    drop(sender);
    while shared.strong_count() > 0 && Instant::now() < late {
        std::thread::sleep(ms(1));
    }
    assert_eq!(shared.strong_count(), 0, "the thread ends with the sender");
}

mod link;
