//! Vectors and timing rules shared with tests/quic-wire.mjs.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use wire::{AUDIO, HEAD, Lane};

fn shard(kind: u8, seq: u32, key: bool, data: &[u8]) -> Bytes {
    let mut d = vec![0; HEAD];
    d[0] = kind;
    d[1] = u8::from(key);
    d[2..6].copy_from_slice(&seq.to_be_bytes());
    d[11] = 1;
    d[14..18].copy_from_slice(&(data.len() as u32).to_be_bytes());
    d.extend_from_slice(data);
    d.into()
}

fn video(seq: u32, key: bool) -> Bytes {
    let mut data = [0; 17];
    data[0] = VIDEO;
    data[1] = u8::from(key);
    data[2..6].copy_from_slice(&seq.to_be_bytes());
    data[11] = 1;
    data[12] = 1;
    shard(VIDEO, seq, key, &data)
}

fn feed(o: &mut Order, d: Bytes, now: u64, resent: bool) {
    o.datagram(Header::read(&d, resent).unwrap(), d, resent, now);
    o.tick(now);
}

fn take(o: &mut Order) -> Vec<String> {
    o.out
        .drain(..)
        .map(|output| match output {
            Output::Media(d) if d[0] == AUDIO => format!("a{}", d[1]),
            Output::Media(d) => format!("v{}", d[5]),
            Output::Send(s) => s,
        })
        .collect()
}

fn advance(o: &mut Order, until: u64) {
    for _ in 0..1000 {
        if o.due() > until {
            return;
        }
        o.tick(o.due());
    }
    panic!("timer did not advance")
}

fn start(seq: u32) -> Order {
    let mut o = Order::default();
    o.rtt(10.);
    o.epoch(seq, 0);
    o
}

#[test]
fn wrap_and_early_epochs() {
    let mut o = Order::default();
    for seq in [u32::MAX - 1, 1, u32::MAX, 0, 0] {
        feed(&mut o, video(seq, seq == u32::MAX - 1), 0, false);
    }
    assert!(take(&mut o).is_empty());
    o.epoch(u32::MAX - 1, 1);
    assert_eq!(take(&mut o), ["v254", "v255", "v0", "v1"]);
    feed(&mut o, video(70000, true), 2, false);
    feed(&mut o, video(3, false), 3, false);
    o.epoch(70000, 4);
    feed(&mut o, video(2, false), 5, false);
    assert_eq!(take(&mut o), ["v112"]);
    o.stop_video();
    feed(&mut o, video(70001, true), 6, false);
    advance(&mut o, 2000);
    assert!(take(&mut o).iter().all(|s| s.starts_with("qf,")));
    assert_eq!(o.due(), u64::MAX);
}

#[test]
fn one_nack_then_a_reliable_answer_releases_waiters_once() {
    let mut o = start(0);
    feed(&mut o, video(0, true), 0, false);
    feed(&mut o, video(2, false), 10, false);
    feed(&mut o, video(3, false), 15, false);
    advance(&mut o, 21);
    assert_eq!(take(&mut o), ["v0"]);
    advance(&mut o, 49);
    assert_eq!(take(&mut o), ["qn,1"]);
    feed(&mut o, video(1, false), 49, true);
    feed(&mut o, video(1, false), 49, true);
    feed(&mut o, video(1, false), 49, false);
    assert_eq!(take(&mut o), ["v1", "v2", "v3"]);
    advance(&mut o, 5000);
    assert_eq!(take(&mut o), ["qf,3,4,0,0"]);
}

#[test]
fn after_loss_wait_for_the_top_stripe_and_never_use_a_broken_reference() {
    let mut o = start(0);
    let stripe = |seq, key, index| {
        let mut d = video(seq, key).to_vec();
        d[HEAD + 10..HEAD + 13].copy_from_slice(&[index, 2, 2]);
        d.into()
    };
    feed(&mut o, stripe(0, true, 0), 0, false);
    feed(&mut o, stripe(1, true, 1), 0, false);
    feed(&mut o, stripe(3, false, 1), 1, false);
    advance(&mut o, 100);
    assert_eq!(take(&mut o), ["v0", "v1", "qn,2", "qf,3,3,1,0", "kf"]);
    feed(&mut o, stripe(5, true, 1), 101, false);
    assert!(take(&mut o).is_empty());
    feed(&mut o, stripe(4, true, 0), 102, false);
    assert_eq!(take(&mut o), ["v4", "v5"]);
}

#[test]
fn audio_reorders_then_skips_lost_packets_without_nacks() {
    let mut o = Order::default();
    for (seq, at) in [(5, 0), (7, 10), (6, 12), (9, 30)] {
        feed(
            &mut o,
            shard(AUDIO, seq, false, &[AUDIO, seq as u8]),
            at,
            false,
        );
    }
    assert_eq!(take(&mut o), ["a5", "a6", "a7"]);
    advance(&mut o, 36);
    for seq in [8, 9, 200] {
        feed(
            &mut o,
            shard(AUDIO, seq, false, &[AUDIO, seq as u8]),
            40,
            false,
        )
    }
    assert_eq!(take(&mut o), ["a9", "a200"]);
}

#[test]
fn busy_reader_checks_queued_data_first() {
    let mut o = start(0);
    feed(&mut o, video(0, true), 0, false);
    feed(&mut o, video(2, false), 0, false);
    o.tick(400);
    assert_eq!(take(&mut o), ["v0"]);
    feed(&mut o, video(1, false), 400, false);
    assert_eq!(take(&mut o), ["v1", "v2"]);
}

#[test]
fn duplicates_and_two_missing_shards_before_wrap() {
    // "before wrap", tests/fixtures/quic-wire.json. Only one data shard arrives.
    let mut lane = Lane::new(64);
    for (i, s) in [
        "AQL/////AAAAAAQDAgAAAABaWSnwF45r1TlsPL7XoW8XBZQ1kwWfHPyUNf4a7iel",
        "AQL/////AAAAAAQDAgAAAABaWSnwF45r1TlsPL7XoW8XBZQ1kwWfHPyUNf4a7iel",
        "AQD/////AAAAAAEDAgAAAABa5TGAvyTzWDaAjmgSN/M9D06bBp5RZh8Y1I4jlhS8",
        "AQL/////AAAAAAMDAgAAAABaAaTMi8HuZqej/xMsW8R8QaASAZJ5un4mayyh0yGk",
    ]
    .into_iter()
    .enumerate()
    {
        let d = STANDARD.decode(s).unwrap();
        assert_eq!(lane.add(Header::read(&d, false).unwrap(), &d), i == 3);
    }
    assert_eq!(lane.received, 3);
    assert_eq!(lane.recovered, 2);
    assert_eq!(lane.peek(u32::MAX).unwrap().missing(), 2);
    assert_eq!(
        STANDARD.encode(lane.take(u32::MAX).unwrap()),
        "AcR8CnEmEgx86DYEs8wxJkbdgCZJsply+JpAlXv+5TGAvyTzWDaAjmgSN/M9D06bBp5RZh8Y1I4jlhS8CYVTXPzwRLg84DXSVHcIIU6aiTQT54gEoh316wJb"
    );
}

#[test]
#[ignore = "needs repository tests/fixtures/quic-wire.json"]
fn shared_vectors() {
    use serde_json::Value;
    let path = std::env::var("VOXL_QUIC_FIXTURE")
        .unwrap_or_else(|_| "../../../tests/fixtures/quic-wire.json".into());
    let v: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for w in v["weights"].as_array().unwrap() {
        let k = w["data_count"].as_u64().unwrap() as usize;
        let m = w["parity_count"].as_u64().unwrap() as usize;
        assert_eq!(serde_json::json!(fec::tests::weights(k, m)), w["rows"]);
    }
    let message = |name: &Value| {
        v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == *name)
            .unwrap()
    };
    let decode = |x: &Value| STANDARD.decode(x.as_str().unwrap()).unwrap();
    let window = v["window"].as_u64().unwrap() as usize;
    for join in v["joins"].as_array().unwrap() {
        let mut lanes = [Lane::new(window), Lane::new(window)];
        let mut newest = [None, None];
        for step in join["steps"].as_array().unwrap() {
            let d = if step["of"].is_null() {
                decode(&step["raw"])
            } else {
                decode(&message(&step["of"])["datagrams"][step["i"].as_u64().unwrap() as usize])
            };
            let got = Header::read(&d, false).and_then(|h| {
                let i = h.kind as usize - 1;
                let high = newest[i].get_or_insert(h.seq);
                let ahead = distance(h.seq, *high);
                if ahead <= -(window as i32) {
                    return None;
                }
                if ahead > 0 {
                    *high = h.seq
                }
                if !lanes[i].add(h, &d) {
                    return None;
                }
                Some((h.kind, h.seq, h.key(), lanes[i].take(h.seq)?))
            });
            let expected = (!step["out"].is_null()).then(|| {
                let m = message(&step["out"]);
                (
                    m["kind"].as_u64().unwrap() as u8,
                    m["seq"].as_u64().unwrap() as u32,
                    m["key"].as_bool().unwrap(),
                    Bytes::from(decode(&m["message"])),
                )
            });
            assert_eq!(got, expected, "{} {step}", join["name"]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn disabled_at_start_and_backoff_after_failed_offers() {
    let mut session = Session::new(false);
    session.hello();
    assert!(session.drain().next().is_none());
    session.allow(true);
    for delay in [30, 300] {
        assert_eq!(take(&mut session.order), ["qt,1"]);
        let bad = QuicOffer {
            port: 0,
            hashes: vec![],
            addrs: vec![],
            key: String::new(),
        };
        session.offer("localhost", bad);
        session.next().await;
        assert_eq!(take(&mut session.order), ["qt,0"]);
        let start = Instant::now();
        session.next().await;
        assert_eq!(start.elapsed(), Duration::from_secs(delay));
    }
    session.allow(false);
    assert_eq!(session.transport(), Transport::Websocket);
    assert!(session.retry.is_none());
}

#[test]
fn feedback_counts_missing_shards_even_after_recovery() {
    let mut o = start(0);
    feed(&mut o, video(0, true), 0, false);
    let mut message = video(1, false).slice(HEAD..).to_vec();
    message.push(0);
    let mut parity = [vec![0; 6]];
    fec::encode(message.chunks(6), &mut parity);
    for index in [0u8, 0, 2, 3, 3] {
        let mut d = video(1, false)[..HEAD].to_vec();
        d[1] = if index == 3 { 2 } else { 0 };
        d[10..13].copy_from_slice(&[index, 3, 1]);
        d[17] = 18;
        if index == 3 {
            d.extend_from_slice(&parity[0])
        } else {
            let at = 6 * index as usize;
            d.extend_from_slice(&message[at..at + 6])
        }
        feed(&mut o, d.into(), 1, false);
    }
    feed(&mut o, video(2, false), 2, false);
    feed(&mut o, video(4, false), 3, false);
    advance(&mut o, 50);
    assert_eq!(take(&mut o), ["v0", "v1", "v2", "qn,3", "qf,4,6,2,1"]);
}

#[test]
fn the_last_incomplete_frame_expires_even_when_the_same_packet_keeps_arriving() {
    let mut o = start(0);
    let mut part = video(0, true).to_vec();
    part[11] = 2;
    part[17] = 34;
    for time in 0..80 {
        feed(&mut o, Bytes::copy_from_slice(&part), time, false)
    }
    assert_eq!(take(&mut o), ["qn,0", "qf,0,1,0,0", "kf"]);
}
