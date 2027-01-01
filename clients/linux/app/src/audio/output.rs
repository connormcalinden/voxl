//! A private PipeWire loop on the decoder thread. Leave RT_PROCESS off:
//! PipeWire delivers process on this loop too, so its real-time thread never
//! touches the decoder or the packet queue.
use super::buffer::{FRAME, Jitter, RATE, STRIDE};
use super::{MAX_AGE, PACKETS, Packet};
use async_channel::Receiver;
use pipewire as pw;
use pw::properties::properties;
use pw::spa::{self, pod};
use pw::stream::{Stream, StreamBox, StreamFlags, StreamState};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

fn format() -> Result<Vec<u8>, pw::Error> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(2);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let format = pod::Value::Object(pod::Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Format,
        id: spa::sys::SPA_PARAM_EnumFormat,
        properties: info.into(),
    });
    let (buf, _) =
        pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &format)
            .map_err(|_| pw::Error::CreationFailed)?;
    Ok(buf.into_inner())
}

fn process(stream: &Stream, audio: &mut Jitter, audible: bool) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let requested = buffer.requested() as usize;
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let mut size = 0;
    if let Some(dst) = data.data() {
        let count = if requested == 0 { FRAME } else { requested };
        size = count.min(dst.len() / STRIDE) * STRIDE;
        if audible {
            audio.render(&mut dst[..size]);
        } else {
            dst[..size].fill(0);
        }
    }
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = STRIDE as i32;
    *chunk.size_mut() = size as u32;
}

pub(super) fn play(
    packets: &Receiver<Packet>,
    visible: &Arc<AtomicUsize>,
    generation: usize,
    audio: Jitter,
) -> Result<(), pw::Error> {
    let main = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main, None)?;
    let core = context.connect_rc(None)?;
    let failed = Rc::new(Cell::new(false));
    let error = failed.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |_, _, _, _| error.set(true))
        .register();

    let stream = StreamBox::new(
        &core,
        "voxl",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Playback",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::MEDIA_NAME => "voxl",
            *pw::keys::NODE_NAME => "voxl.playback",
            *pw::keys::NODE_LATENCY => "480/48000",
        },
    )?;
    let audio = Rc::new(RefCell::new(audio));
    let current = visible.clone();
    let _listener = stream
        .add_local_listener_with_user_data(audio.clone())
        .process(move |stream, audio| {
            process(
                stream,
                &mut audio.borrow_mut(),
                current.load(Relaxed) == generation,
            );
        })
        .register()?;
    let bytes = format()?;
    let format = pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?;
    stream.connect(
        spa::utils::Direction::Output,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut [format],
    )?;

    let mut last_packet = Instant::now();
    let mut last_sound = last_packet;
    while visible.load(Relaxed) == generation && !packets.is_closed() {
        // Bound work per iteration, even on a connection flooding us with data.
        for _ in 0..PACKETS {
            let Ok(packet) = packets.try_recv() else {
                break;
            };
            if packet.generation != generation || packet.at.elapsed() > MAX_AGE {
                continue;
            }
            let mut audio = audio.borrow_mut();
            if audio.push(&packet.bytes) {
                last_packet = packet.at;
                if !audio.quiet() {
                    last_sound = packet.at;
                }
            }
        }
        if last_packet.elapsed() >= Duration::from_millis(500)
            || last_sound.elapsed() >= Duration::from_millis(1500)
        {
            break;
        }
        if main
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(50)))
            < 0
            || failed.get()
            || matches!(
                stream.state(),
                StreamState::Error(_) | StreamState::Unconnected
            )
        {
            return Err(pw::Error::CreationFailed);
        }
    }
    Ok(())
}
