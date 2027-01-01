use super::*;
use crate::video::{Colour, Frames, Matrix, Pixels};
use bytes::{Buf, Bytes};
use std::sync::mpsc;
use voxl_client_core::protocol::{ServerMessage, Stripe};

const ONE: &[u8] =
    include_bytes!("../../../../../macos/VoxlKit/Tests/VoxlKitTests/Fixtures/one-stripe.bin");
const TWO: &[u8] =
    include_bytes!("../../../../../macos/VoxlKit/Tests/VoxlKitTests/Fixtures/two-stripes.bin");

fn recording(data: &'static [u8]) -> Vec<VideoPacket> {
    let mut data = Bytes::from_static(data);
    let mut packets = Vec::new();
    while !data.is_empty() {
        let len = data.get_u32() as usize;
        if let Some(ServerMessage::Video(packet)) = ServerMessage::parse_binary(data.split_to(len))
        {
            packets.push(packet);
        }
    }
    packets
}

fn stream(id: u64, count: u32) -> VideoStream {
    let height = 480 / count;
    VideoStream {
        id,
        width: 640,
        height: 480,
        stripes: (0..count)
            .map(|i| Stripe {
                y: i * height,
                height,
            })
            .collect(),
    }
}

type Updates = Vec<(usize, Picture)>;

#[derive(Default)]
struct Sink {
    frames: Mutex<Vec<(u64, Updates)>>,
}

impl Frames for Sink {
    fn began(&self, _: VideoStream) {}
    fn frame(&self, id: u64, parts: Updates) {
        self.frames.lock().push((id, parts));
    }
    fn ended(&self, _: u64) {}
}

fn setup(count: u32) -> (Decoder, Arc<Sink>, mpsc::Receiver<Command>) {
    let sink = Arc::new(Sink::default());
    let decoder = Decoder::spawn(sink.clone());
    let (send, received) = mpsc::channel();
    decoder.set_commands(move |c| {
        let _ = send.send(c);
    });
    decoder.begin(stream(7, count));
    (decoder, sink, received)
}

fn expect(received: &mpsc::Receiver<Command>, expected: Command) {
    assert_eq!(received.recv_timeout(Duration::from_secs(5)), Ok(expected));
}

#[test]
fn recorded_sessions() {
    for (data, count) in [(ONE, 1), (TWO, 2)] {
        let (decoder, sink, received) = setup(count);
        for packet in recording(data) {
            decoder.decode(7, packet);
        }
        for id in 1..=8 {
            expect(&received, Command::Ack(id));
        }
        let frames = sink.frames.lock();
        assert_eq!(frames.len(), 8);
        assert!(
            frames
                .iter()
                .all(|(id, p)| *id == 7 && p.len() == count as usize)
        );
        let latest = &frames[7].1;
        for (x, y, expected) in [
            (160, 120, 210u8),
            (480, 120, 145),
            (160, 360, 41),
            (480, 360, 235),
        ] {
            let h = 480 / count as usize;
            let picture = &latest.iter().find(|(i, _)| *i == y / h).unwrap().1;
            assert_eq!(
                picture.colour,
                Colour {
                    matrix: Matrix::Bt601,
                    full_range: false
                }
            );
            assert_eq!((picture.width, picture.height), (640, h as u32));
            let plane = match &picture.pixels {
                Pixels::Planar { planes, .. } => &planes[0],
                Pixels::Nv12(planes) => &planes[0],
                _ => panic!("expected ordinary memory"),
            };
            assert!(plane.data[(y % h) * plane.stride + x].abs_diff(expected) <= 4);
        }
    }
}

#[test]
fn missing_reference_and_bad_keyframe_recover_on_next_idr() {
    let (decoder, sink, received) = setup(1);
    let packets = recording(ONE);
    decoder.decode(7, packets[1].clone());
    expect(&received, Command::Keyframe);
    expect(&received, Command::Ack(2));
    decoder.decode(
        7,
        VideoPacket {
            frame: 3,
            payload: Bytes::new(),
            ..packets[0].clone()
        },
    );
    decoder.decode(
        7,
        VideoPacket {
            frame: 4,
            ..packets[0].clone()
        },
    );
    expect(&received, Command::Ack(3));
    expect(&received, Command::Ack(4));
    assert_eq!(sink.frames.lock().len(), 1);
}

#[test]
fn restart_discards_old_packets_and_acks_outstanding_frames() {
    let (decoder, sink, received) = setup(2);
    let packets = recording(TWO);
    decoder.decode(7, packets[0].clone());
    decoder.begin(stream(8, 2));
    decoder.decode(7, packets[1].clone());
    decoder.end(7);
    // Second frame ready first, across the wrap of the frame counter.
    for i in [0, 2, 1] {
        let mut packet = packets[i].clone();
        packet.frame = if i == 2 { 0 } else { u32::MAX };
        if i == 2 {
            packet.parts = 1;
        }
        decoder.decode(8, packet);
    }
    for id in [1, u32::MAX, 0] {
        expect(&received, Command::Ack(id));
    }
    let frames = sink.frames.lock();
    assert_eq!(frames.len(), 2);
    assert_eq!(
        (frames[0].0, frames[0].1.len(), frames[1].1.len()),
        (8, 2, 1)
    );
}

#[test]
fn bounded_even_if_the_first_frame_never_finishes() {
    let (decoder, _, received) = setup(2);
    let packet = recording(TWO).remove(0);
    for id in 1..=MAX_FRAMES as u32 + 1 {
        decoder.decode(
            7,
            VideoPacket {
                frame: id,
                ..packet.clone()
            },
        );
    }
    for id in 1..=MAX_FRAMES as u32 {
        expect(&received, Command::Ack(id));
    }
    expect(&received, Command::Keyframe);
}
