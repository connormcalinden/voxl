//! A PipeWire source, without echo cancellation. Nothing here runs on GTK.
use async_channel::{Receiver, Sender};
use bytes::Bytes;
use opus::{Application, Bitrate, Channels};
use pipewire as pw;
use pw::properties::properties;
use pw::spa::{self, param::audio, pod};
use pw::stream::{StreamBox, StreamFlags, StreamState};
use std::cell::Cell;
use std::io::Cursor;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};
use std::time::{Duration, Instant};

const RATE: u32 = 48_000;
const FRAME: usize = 960;
const DEVICE_DELAY: Duration = Duration::from_millis(300);
const NO_INPUT: &str = "No Microphone Found\n\nConnect a microphone, or choose one in System Settings under Sound, then turn it on again.";
const DENIED: &str = "voxl Can’t Use the Microphone\n\nAllow microphone access in System Settings, then turn it on again.";
const FAILED: &str = "The Microphone Didn’t Start";

type Packet = Result<(Bytes, Instant), String>;

pub(super) struct Input {
    pub packets: Receiver<Packet>,
    pub level: Arc<AtomicU32>,
    quit: pw::channel::Sender<()>,
}

impl Input {
    pub fn stop(&self) {
        self.packets.close();
        let _ = self.quit.send(());
    }
}

pub(super) fn channel() -> (Input, Sender<Packet>, pw::channel::Receiver<()>) {
    // If the UI falls behind, replace the oldest sound instead of adding latency.
    let (tx, packets) = async_channel::bounded(3);
    let (quit, stop) = pw::channel::channel();
    (
        Input {
            packets,
            quit,
            level: Arc::default(),
        },
        tx,
        stop,
    )
}

pub(super) fn start() -> Input {
    let (input, tx, stop) = channel();
    let level = input.level.clone();
    let selected = crate::settings::session().microphone;
    let worker = std::thread::Builder::new()
        .name("voxl-microphone".into())
        .spawn(move || {
            // A switch releases the old device before the next capture starts.
            static DEVICE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
            let _guard = DEVICE.lock();
            if !tx.is_closed()
                && let Err(problem) = run(tx.clone(), stop, level, selected)
            {
                let _ = tx.force_send(Err(problem));
            }
        });
    if worker.is_err() {
        log::warn!("Couldn’t start the microphone thread");
    }
    input
}

fn failed(error: impl std::fmt::Display) -> String {
    format!("{FAILED}\n\n{error}")
}

fn run(
    tx: Sender<Packet>,
    stop: pw::channel::Receiver<()>,
    level: Arc<AtomicU32>,
    selected: Option<String>,
) -> Result<(), String> {
    let main = pw::main_loop::MainLoopRc::new(None).map_err(failed)?;
    // Wake iterate immediately, including while waiting for the first device.
    let _wake = stop.attach(main.loop_(), |_| {});
    let mut retries = None;
    let mut target = selected.filter(|name| {
        crate::camera::sources()
            .is_some_and(|nodes| nodes.microphones.iter().any(|(n, _)| n == name))
    });
    while !tx.is_closed() {
        let last = Rc::new(Cell::new(None));
        let Err(reason) = capture(
            &main,
            &tx,
            last.clone(),
            retries.is_some(),
            level.clone(),
            target.as_deref(),
        ) else {
            break;
        };
        // The session manager usually moves the existing stream. If it died,
        // let the device settle, then try opening again, with five retries.
        // Never retry a denied request or a device that never started.
        if target.take().is_some() && reason != DENIED {
            continue;
        }
        retries = reopen(retries, last.get().is_some(), &reason);
        if retries.is_none() {
            return Err(reason);
        }
        let until = Instant::now() + DEVICE_DELAY;
        while !tx.is_closed() && Instant::now() < until {
            iterate(&main, until.saturating_duration_since(Instant::now()))?;
        }
    }
    Ok(())
}

fn reopen(remaining: Option<u8>, received: bool, reason: &str) -> Option<u8> {
    if reason == DENIED {
        None
    } else if received {
        Some(5)
    } else {
        remaining?.checked_sub(1)
    }
}

fn iterate(main: &pw::main_loop::MainLoopRc, wait: Duration) -> Result<(), String> {
    let result = main.loop_().iterate(pw::loop_::Timeout::Finite(wait));
    if result < 0 && result != -libc::EINTR {
        return Err(failed("Lost the connection to PipeWire."));
    }
    Ok(())
}

fn capture(
    main: &pw::main_loop::MainLoopRc,
    tx: &Sender<Packet>,
    last: Rc<Cell<Option<Instant>>>,
    reopening: bool,
    level: Arc<AtomicU32>,
    target: Option<&str>,
) -> Result<(), String> {
    let context = pw::context::ContextRc::new(main, None).map_err(failed)?;
    let core = context
        .connect_rc(None)
        .map_err(|_| failed("Couldn’t connect to PipeWire."))?;
    let problem = Rc::new(Cell::new(None));
    let error = problem.clone();
    let _errors = core
        .add_listener_local()
        .error(move |id, _, code, message| {
            if code == -libc::EACCES || code == -libc::EPERM {
                error.set(Some(DENIED.into()));
            } else if code == -libc::ENOENT {
                error.set(Some(NO_INPUT.into()));
            } else if id == pw::core::PW_ID_CORE {
                error.set(Some(failed(message)));
            }
        })
        .register();

    // Without a target, the session manager moves this stream as
    // the default source changes. PipeWire mixes down and resamples for us.
    // The Communication role can lower other apps' volume during capture.
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::NODE_NAME => "voxl.microphone",
        *pw::keys::NODE_LATENCY => "480/48000",
    };
    if let Some(target) = target {
        props.insert("target.object", target);
    }
    let stream = StreamBox::new(&core, "voxl microphone", props).map_err(failed)?;
    let opened = Instant::now();
    let received = last.clone();
    let packets = tx.clone();
    let error = problem.clone();
    let mut encoder = Encoder::new().map_err(failed)?;
    let _listener = stream
        .add_local_listener::<()>()
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let chunk = data.chunk();
            let offset = chunk.offset() as usize;
            let size = chunk.size() as usize;
            let silent = chunk.as_raw().flags != 0;
            let Some(bytes) = data.data() else { return };
            let mut peak = 0f32;
            let samples = samples(bytes, offset, size, silent)
                .inspect(|sample| peak = peak.max(sample.abs()));
            let result = encoder.encode(samples, |packet| {
                received.set(Some(Instant::now()));
                let _ = packets.force_send(Ok((packet, Instant::now())));
            });
            level.store((peak.min(1.) * 1000.) as u32, Ordering::Relaxed);
            if let Err(e) = result {
                error.set(Some(failed(e)));
            }
        })
        .register()
        .map_err(failed)?;

    let format = format()?;
    let pod = pod::Pod::from_bytes(&format)
        .ok_or_else(|| failed("The input device has no usable format."))?;
    if tx.is_closed() {
        return Ok(());
    }
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [pod],
        )
        .map_err(failed)?;

    // A headset can take a moment to take over. Don't stay on indefinitely
    // if the last device goes away or no source is available at startup.
    while !tx.is_closed() {
        if let Some(reason) = problem.take() {
            return Err(reason);
        }
        match stream.state() {
            StreamState::Error(reason) => return Err(failed(reason)),
            StreamState::Unconnected => return Err(NO_INPUT.into()),
            _ => {}
        }
        let timeout = if reopening || last.get().is_some() {
            DEVICE_DELAY
        } else {
            Duration::from_millis(1800)
        };
        let Some(wait) = timeout.checked_sub(last.get().unwrap_or(opened).elapsed()) else {
            return Err(NO_INPUT.into());
        };
        iterate(main, wait)?;
    }
    Ok(())
}

/// The valid region can wrap. An empty or corrupt chunk may still hold old sound.
fn samples(bytes: &[u8], offset: usize, size: usize, silent: bool) -> impl Iterator<Item = f32> {
    let (pcm, _) = bytes.as_chunks::<4>();
    let start = (offset / 4) % pcm.len().max(1);
    pcm[start..]
        .iter()
        .chain(&pcm[..start])
        .take(size / 4)
        .map(move |&sample| {
            if silent {
                0.
            } else {
                f32::from_le_bytes(sample)
            }
        })
}

fn format() -> Result<Vec<u8>, String> {
    let mut info = audio::AudioInfoRaw::new();
    info.set_format(audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(1);
    let mut positions = [0; audio::MAX_CHANNELS];
    positions[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(positions);
    let format = pod::Value::Object(pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    });
    let (bytes, _) = pod::serialize::PodSerializer::serialize(Cursor::new(Vec::new()), &format)
        .map_err(|_| failed("The input device has no usable format."))?;
    Ok(bytes.into_inner())
}

/// PipeWire's buffers needn't be a whole number of 20 ms frames.
struct Encoder {
    opus: opus::Encoder,
    frame: [f32; FRAME],
    used: usize,
}

impl Encoder {
    fn new() -> Result<Self, opus::Error> {
        let mut opus = opus::Encoder::new(RATE, Channels::Mono, Application::Audio)?;
        opus.set_bitrate(Bitrate::Bits(32_000))?;
        Ok(Self {
            opus,
            frame: [0.; FRAME],
            used: 0,
        })
    }

    fn encode(
        &mut self,
        samples: impl IntoIterator<Item = f32>,
        mut send: impl FnMut(Bytes),
    ) -> Result<(), opus::Error> {
        for sample in samples {
            self.frame[self.used] = sample;
            self.used += 1;
            if self.used == FRAME {
                self.used = 0;
                let mut packet = [0; 1500];
                let size = self.opus.encode_float(&self.frame, &mut packet)?;
                send(Bytes::copy_from_slice(&packet[..size]));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_only_a_lost_input_and_stop_after_five_failed_retries() {
        assert_eq!(reopen(None, false, NO_INPUT), None);
        assert_eq!(reopen(None, true, DENIED), None);
        let mut retries = reopen(None, true, NO_INPUT);
        for _ in 0..5 {
            retries = reopen(retries, false, NO_INPUT);
            assert!(retries.is_some());
        }
        assert_eq!(reopen(retries, false, NO_INPUT), None);
        assert_eq!(reopen(retries, true, NO_INPUT), Some(5));
        assert_eq!(reopen(retries, true, DENIED), None);
    }

    #[test]
    fn capture_reads_only_the_current_chunk_and_respects_silence() {
        let bytes = [1f32, 2., 3., 4.].map(f32::to_le_bytes).concat();
        assert!(samples(&bytes, 12, 8, false).eq([4., 1.]));
        assert!(samples(&bytes, 20, 8, true).eq([0., 0.]));
        assert!(samples(&bytes, 0, usize::MAX, false).eq([1., 2., 3., 4.]));
        assert!(samples(&[], 0, 4, false).next().is_none());
    }

    #[test]
    fn a_second_of_tone_in_uneven_buffers_round_trips_in_fifty_packets() -> Result<(), opus::Error>
    {
        let mut encoder = Encoder::new()?;
        let mut decoder = opus::Decoder::new(RATE, Channels::Mono)?;
        let tone = (0..RATE)
            .map(|i| (std::f32::consts::TAU * 440. * i as f32 / RATE as f32).sin() * 0.5)
            .collect::<Vec<_>>();
        let mut packets = Vec::new();
        for chunk in tone.chunks(471) {
            encoder.encode(chunk.iter().copied(), |packet| packets.push(packet))?;
        }
        assert_eq!(packets.len(), 50);
        assert!(packets.iter().map(Bytes::len).sum::<usize>() < 6000);
        let mut heard = Vec::new();
        for packet in packets {
            let mut frame = [0.; FRAME];
            assert_eq!(decoder.decode_float(&packet, &mut frame, false)?, FRAME);
            heard.extend(frame);
        }
        let heard = &heard[4800..];
        let crossings = heard.windows(2).filter(|p| p[0] < 0. && p[1] >= 0.).count();
        let pitch = crossings as f32 * RATE as f32 / heard.len() as f32;
        let level = (heard.iter().map(|x| x * x).sum::<f32>() / heard.len() as f32).sqrt();
        assert!((pitch - 440.).abs() < 5., "{pitch} Hz");
        assert!((0.25..0.45).contains(&level), "{level}");
        Ok(())
    }
}

#[test]
#[ignore = "private desktop with PipeWire audiotestsrc and policy-only WirePlumber"]
fn private_pipewire_microphone() {
    let root = std::env::var("VOXL_TEST_ROOT").unwrap();
    assert_eq!(
        std::env::var("XDG_RUNTIME_DIR").unwrap(),
        format!("{root}/run")
    );
    let sources = crate::camera::sources().unwrap();
    assert_eq!(sources.microphones.len(), 1);
    assert_eq!(sources.microphones[0].0, "voxl-test-audio");
    for name in ["voxl-test-audio", "missing"] {
        let (input, tx, stop) = channel();
        let level = input.level.clone();
        let handle = std::thread::spawn(move || run(tx, stop, level, Some(name.into())));
        if input.packets.recv_blocking().is_err() {
            panic!("{:?}", handle.join())
        }
        assert!(input.level.load(Ordering::Relaxed) > 0);
        input.stop();
        handle.join().unwrap().unwrap();
    }
}
