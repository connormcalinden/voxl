use super::*;
use crate::video::{Colour, Frames, Matrix, Pixels};
use bytes::{Buf, Bytes};
use std::path::Path;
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
    let decoder = Decoder::spawn(sink.clone(), Arc::default());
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
            pipeline: 0,
            frame: 3,
            payload: Bytes::new(),
            ..packets[0].clone()
        },
    );
    decoder.decode(
        7,
        VideoPacket {
            pipeline: 0,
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
                pipeline: 0,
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

#[test]
#[ignore = "requires ffmpeg with libx264 and VAAPI render nodes"]
fn measure_decode() {
    // Match src/video.rs::stripe_layout, including its short final stripe. Encode
    // once, then time complete updates of the same moving picture on every backend.
    for count in [1u32, 4, 8, 16] {
        let step = 1440u32.div_ceil(count).next_multiple_of(16);
        let mut bands = Vec::new();
        for y in (0..1440).step_by(step as usize) {
            let h = (1440 - y).min(step);
            let output = std::process::Command::new("ffmpeg")
                .args([
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc2=size=2560x1440:rate=60,crop=2560:{h}:0:{y}"),
                    "-frames:v",
                    "72",
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-preset",
                    "ultrafast",
                    "-crf",
                    "23",
                    "-tune",
                    "zerolatency",
                    "-x264-params",
                    "aud=1:keyint=90",
                    "-f",
                    "h264",
                    "-",
                ])
                .output()
                .expect("ffmpeg");
            assert!(output.status.success());
            let data = Bytes::from(output.stdout);
            let mut offsets: Vec<_> = data
                .windows(5)
                .enumerate()
                .filter(|(_, w)| *w == [0, 0, 0, 1, 9])
                .map(|(i, _)| i)
                .collect();
            offsets.push(data.len());
            assert_eq!(offsets.len(), 73);
            let packets: Vec<_> = offsets.windows(2).map(|p| data.slice(p[0]..p[1])).collect();
            bands.push((h, packets));
        }
        eprintln!(
            "2560x1440, {} stripes {}..{}",
            bands.len(),
            step,
            bands.last().unwrap().0
        );
        for name in ["software", "/dev/dri/renderD128", "/dev/dri/renderD129"] {
            let device = if name == "software" {
                None
            } else {
                let Some(device) = vaapi::Device::open(Path::new(name)) else {
                    continue;
                };
                Some(device)
            };
            let mut codecs = Vec::new();
            let mut samples = Vec::new();
            let mut last = Vec::new();
            'frames: for frame in 0..72 {
                let start = Instant::now();
                let mut pictures = Vec::new();
                for (i, (h, packets)) in bands.iter().enumerate() {
                    if frame == 0 {
                        let Some(codec) = Codec::open(2560, *h, device.as_ref()) else {
                            eprintln!("{name} cannot open stripe {i}");
                            break 'frames;
                        };
                        codecs.push(codec);
                    }
                    let Some(picture) = codecs[i].decode(&packets[frame]) else {
                        eprintln!("{name} failed at stripe {i} frame {frame}");
                        break 'frames;
                    };
                    assert_eq!(
                        matches!(picture.pixels, Pixels::Dmabuf { .. }),
                        device.is_some()
                    );
                    pictures.push(picture);
                }
                last = pictures;
                samples.push(start.elapsed().as_micros());
            }
            if samples.len() == 72 {
                let first = samples[0];
                samples.drain(..8);
                samples.sort_unstable();
                eprintln!(
                    "{name} first {first} us; median {} us; p95 {} us",
                    samples[32], samples[60]
                );
            }
            drop(last);
        }
    }
}

#[test]
fn full_range_444_crops_to_the_visible_band() {
    // A 64x48 solid red x264 IDR with full range and BT.709 signalled in the SPS.
    let idr = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0xf4, 0x00, 0x0a, 0x91, 0x96, 0x84, 0x7b, 0x01, 0x6e, 0x04,
        0x04, 0x02, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x03, 0x01, 0x47, 0x89, 0x13,
        0x50, 0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x0f, 0x19, 0x20, 0x00, 0x00, 0x01, 0x65, 0x88,
        0x84, 0x3a, 0x24, 0x50, 0x00, 0x11, 0x4b, 0x8a, 0x00, 0x02, 0x05, 0x31, 0x40, 0x00, 0x44,
        0x5a, 0x4f, 0x27, 0x93, 0xd7, 0xaf, 0x5e, 0xbd, 0x7a, 0xf5, 0xeb, 0xe0,
    ];
    let mut codec = Codec::open(58, 42, None).expect("H.264");
    let picture = codec.decode(&idr).expect("High 4:4:4");
    assert_eq!(
        picture.colour,
        Colour {
            matrix: Matrix::Bt709,
            full_range: true
        }
    );
    assert_eq!((picture.width, picture.height), (58, 42));
    let Pixels::Planar {
        planes,
        chroma_444: true,
    } = picture.pixels
    else {
        panic!("expected 4:4:4")
    };
    for plane in &planes {
        assert_eq!(plane.stride, 58);
        assert_eq!(plane.data.len(), 58 * 42);
    }
    assert!(planes[2].data[0] > planes[1].data[0]);
}

#[test]
#[ignore = "requires a private Wayland desktop, VAAPI and ffmpeg"]
fn decoded_desktop() {
    use crate::video::view::StreamView;
    use gtk::{glib, prelude::*};
    use std::{cell::Cell, rc::Rc};

    assert!(std::env::var_os("VOXL_TEST_ROOT").is_some());
    gtk::init().expect("private desktop");
    let _ = env_logger::try_init();
    let view = StreamView::new(Arc::default());
    view.set_desktop(1280, 720);
    view.set_shown(true);
    let window = gtk::Window::builder()
        .default_width(640)
        .default_height(360)
        .child(view.widget())
        .build();
    let presented = Rc::new(Cell::new(0));
    let seen = presented.clone();
    view.connect_presented(move |stream| seen.set(stream));
    window.present();
    let output = std::process::Command::new("ffmpeg")
        .args("-v error -f lavfi -i testsrc2=s=1280x720 -frames:v 1 -c:v libx264 -threads 1 -preset ultrafast -tune zerolatency -f h264 -".split_whitespace())
        .output().expect("ffmpeg");
    assert!(output.status.success());
    let packet = VideoPacket {
        pipeline: 0,
        keyframe: true,
        frame: 1,
        stripe: 0,
        parts: 1,
        y: 0,
        payload: output.stdout.into(),
    };
    let decoder = Decoder::spawn(view.frames(), Arc::default());
    let (send, rx) = mpsc::channel();
    decoder.set_commands(move |c| {
        let _ = send.send(c);
    });
    decoder.begin(VideoStream {
        id: 7,
        width: 1280,
        height: 720,
        stripes: vec![(0, 720).into()],
    });
    decoder.decode(7, packet.clone());
    let start = Instant::now();
    while presented.get() != 7 {
        assert!(start.elapsed() < Duration::from_secs(10), "no picture");
        glib::MainContext::default().iteration(false);
        if let Ok(command) = rx.try_recv() {
            eprintln!("{command:?}");
            if command == Command::Keyframe {
                decoder.decode(
                    7,
                    VideoPacket {
                        pipeline: 0,
                        frame: 2,
                        ..packet.clone()
                    },
                );
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    eprintln!(
        "Presented. DMA-BUF rejected: {}",
        decoder.inbox.lock().no_dmabuf
    );
    window.close();
    shutdown();
}

#[test]
fn repeated_packet_cannot_complete_a_frame_twice() {
    let (decoder, sink, received) = setup(2);
    let packets = recording(TWO);
    for i in [0, 0, 1, 1, 2, 3] {
        decoder.decode(7, packets[i].clone());
    }
    expect(&received, Command::Ack(1));
    expect(&received, Command::Ack(2));
    let frames = sink.frames.lock();
    assert_eq!(frames.len(), 2);
    assert!(
        frames
            .iter()
            .all(|(_, parts)| parts.len() == 2 && parts[0].0 != parts[1].0)
    );
}

#[test]
fn slow_hardware_requests_a_software_restart() {
    let (decoder, _, received) = setup(1);
    let mut probe = probe::Probe::default();
    let current = stream(7, 1);
    for packet in recording(ONE).iter().cycle().take(10) {
        probe.observe(&decoder.inbox, &current, packet, Duration::from_secs(1));
    }
    expect(&received, Command::Keyframe);
    assert!(decoder.inbox.lock().slow);
    decoder.begin(stream(8, 1));
    assert!(!decoder.inbox.lock().slow);
}

#[test]
fn software_planes_outlive_the_decoder_and_later_deltas() {
    let mut codec = Codec::open(640, 480, None).expect("H.264");
    let packets = recording(ONE);
    let picture = codec.decode(&packets[0].payload).unwrap();
    let Pixels::Planar { planes, .. } = picture.pixels else {
        panic!("software planes")
    };
    let first = planes.each_ref().map(|plane| plane.data.to_vec());
    for packet in packets.iter().cycle().take(32) {
        codec.decode(&packet.payload).unwrap();
    }
    drop(codec);
    for (plane, original) in planes.into_iter().zip(first) {
        assert_eq!(plane.data, original);
    }
}

#[test]
fn overflow_requires_a_new_keyframe_even_with_an_open_codec() {
    let stream = stream(1, 1);
    let packets = recording(ONE);
    let mut stripe = super::Stripe::default();
    assert!(stripe.decode(&stream, &packets[0], None).is_some());
    stripe.waiting = true;
    assert!(stripe.decode(&stream, &packets[1], None).is_none());
    assert!(stripe.codec.is_some());
    assert!(stripe.decode(&stream, &packets[0], None).is_some());
    assert!(stripe.decode(&stream, &packets[1], None).is_some());
}

#[test]
fn large_bands_prefer_hardware_unless_overridden() {
    for (width, height, count, automatic) in [
        (2560, 1440, 1, true),
        (2560, 1440, 2, true),
        (2560, 1440, 4, false),
        (3840, 2160, 4, true),
    ] {
        let mut s = stream(1, count);
        s.width = width;
        s.height = height;
        assert_eq!(prefer_hardware(&s, ""), automatic);
        assert!(prefer_hardware(&s, "vaapi"));
        assert!(!prefer_hardware(&s, "software"));
    }
}

#[test]
fn import_failure_and_stream_restart_respect_the_keyframe_limit() {
    let (decoder, _, received) = setup(1);
    {
        let mut q = decoder.inbox.lock();
        q.request();
        assert!(q.import_failed(6).is_none());
        assert!(!q.no_dmabuf);
        assert!(q.import_failed(7).is_some());
        assert!(q.no_dmabuf);
        assert!(q.import_failed(7).is_none());
    }
    decoder.begin(stream(8, 1));
    let mut q = decoder.inbox.lock();
    q.request();
    assert_eq!(received.try_iter().collect::<Vec<_>>(), [Command::Keyframe]);
    q.asked = Some(Instant::now() - KEYFRAME_INTERVAL);
    q.request();
    assert_eq!(received.try_recv(), Ok(Command::Keyframe));
}

#[test]
fn patches_are_received_immediately_but_acked_after_older_stripes() {
    let (decoder, sink, received) = setup(2);
    let packets = recording(TWO);
    decoder.decode(7, packets[0].clone());
    // Even an in-flight patch after opting out needs its ack. Frame 1
    // still lacks a stripe when 2 and 3 arrive.
    for id in [2, 3] {
        let patch = ServerMessage::Patch(Bytes::from(vec![7, 0, 0, 0, 0, id]));
        decoder.exact(7, patch);
        expect(&received, Command::Received(id.into()));
    }
    decoder.decode(7, packets[1].clone());
    for id in 1..=3 {
        expect(&received, Command::Ack(id));
    }
    assert_eq!(sink.frames.lock().len(), 1);
    decoder.exact(7, ServerMessage::ClearPatches(Bytes::from_static(&[6, 0])));
    decoder.exact(
        7,
        ServerMessage::Patch(Bytes::from_static(&[7, 0, 0, 0, 0, 4])),
    );
    expect(&received, Command::Received(4));
    expect(&received, Command::Ack(4));
}

#[test]
fn bad_patch_falls_back_once_and_does_not_interrupt_video() {
    let (decoder, sink, received) = setup(1);
    decoder.inbox.lock().exact = true;
    let broken = ServerMessage::Patch(Bytes::from_static(&[7, 0, 0, 0, 0, 1]));
    decoder.exact(6, broken.clone());
    decoder.exact(7, broken);
    expect(&received, Command::Received(1));
    expect(&received, Command::Ack(1));
    expect(&received, Command::Exact(false));
    expect(&received, Command::Keyframe);
    decoder.exact(7, ServerMessage::ClearPatches(Bytes::from_static(&[6])));
    let mut packet = recording(ONE).remove(0);
    packet.frame = 2;
    decoder.decode(7, packet);
    expect(&received, Command::Ack(2));
    assert_eq!(sink.frames.lock().len(), 1);
}

#[test]
fn a_patch_on_the_socket_cannot_discard_an_earlier_direct_keyframe() {
    let (decoder, sink, received) = setup(1);
    decoder.exact(
        7,
        ServerMessage::Patch(Bytes::from_static(&[7, 0, 0, 0, 0, 2])),
    );
    expect(&received, Command::Received(2));
    expect(&received, Command::Ack(2));
    decoder.decode(7, recording(ONE).remove(0));
    expect(&received, Command::Ack(1));
    assert_eq!(sink.frames.lock().len(), 1);
}

#[test]
fn shutdown_joins_even_with_live_connections_and_recently_closed_tabs() {
    let (open, first, _) = setup(1);
    let (closed, second, _) = setup(1);
    drop(closed);
    shutdown();
    assert!(open.wake.is_closed());
    assert_eq!(Arc::strong_count(&first), 1);
    assert_eq!(Arc::strong_count(&second), 1);
    shutdown();
}
