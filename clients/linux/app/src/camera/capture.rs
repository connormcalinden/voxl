//! PipeWire capture and encoding run on the same worker, outside GTK and
//! PipeWire's real-time thread. Drop stale frames instead of building latency.
use super::codec::{Encoder, Jpeg, Preview, Scaler, Source};
use async_channel::Sender;
use bytes::Bytes;
use parking_lot::Mutex;
use pipewire as pw;
use pw::{
    properties::properties,
    spa,
    stream::{StreamBox, StreamFlags, StreamState},
};
use spa::{
    param::{
        format::{FormatProperties as F, MediaSubtype, MediaType},
        video::{VideoFormat as V, VideoInfoRaw},
    },
    pod,
    utils::{Fraction, Rectangle},
};
use std::{
    cell::Cell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use voxl_client_core::protocol::CameraFormat;

const LOST: &str =
    "The camera stopped sending pictures. Check that it’s connected and available in PipeWire.";
const FAILED: &str =
    "Couldn’t start the camera. Check that it’s connected and no other app is using it.";

#[derive(Default)]
pub struct Control {
    pub want: bool,
    pub key: bool,
    pub quality: f64,
    pub preview: bool,
    pub image: Option<Preview>,
    pub generation: u64,
}

pub enum Update {
    Ready,
    Frame(Bytes, Instant, u64),
    Error(&'static str),
}

struct Worker {
    format: VideoInfoRaw,
    src: Source,
    jpeg: Option<Jpeg>,
    preview: Scaler,
    encoder: Option<Encoder>,
    fps: u32,
    last: Option<Instant>,
    control: Arc<Mutex<Control>>,
    tx: Sender<Update>,
}

impl Worker {
    fn picture(&mut self, stride: i32, bytes: &[u8], at: Instant) -> Result<bool, &'static str> {
        let (preview, encode, quality, key, generation) = {
            let mut c = self.control.lock();
            let quality = c.quality.clamp(0.1, 1.);
            let interval = 0.8 / (self.fps as f64 * quality.sqrt()).max(10.);
            let encode = c.want
                && self
                    .last
                    .is_none_or(|t| at.duration_since(t).as_secs_f64() >= interval);
            let key = encode && std::mem::take(&mut c.key);
            (
                std::mem::take(&mut c.preview),
                encode,
                quality,
                key,
                c.generation,
            )
        };
        if !preview && !encode {
            return Ok(true);
        }
        if let Some(jpeg) = &mut self.jpeg {
            if !jpeg.read(bytes, &mut self.src)? {
                let mut c = self.control.lock();
                c.preview |= preview;
                c.key |= key;
                return Ok(false);
            }
        } else {
            self.src.read(&self.format, stride, bytes)?;
        }
        if preview {
            let image = self.preview.preview(&self.src)?;
            self.control.lock().image = Some(image);
        }
        if encode && let Some(encoder) = &mut self.encoder {
            self.last = Some(at);
            let data = encoder.encode(&self.src, key, quality)?;
            if self
                .tx
                .try_send(Update::Frame(data, at, generation))
                .is_err()
            {
                self.control.lock().key = true;
            }
        }
        Ok(true)
    }
}

/// Webcams offer few sizes, and uncompressed ones often only at a few pictures a second.
/// In order: the wanted shape at a good rate, uncompressed and then JPEG, then anything.
fn formats(c: CameraFormat) -> Option<Vec<Vec<u8>>> {
    let mut sizes = vec![(c.width, c.height)];
    match c.height {
        ..=480 => sizes.extend([(848, 480), (864, 480), (640, 360), (1280, 720)]),
        481..=720 => sizes.push((1280, 720)),
        _ => sizes.extend([(1920, 1080), (1280, 720)]),
    }
    let mut all = Vec::new();
    for (w, h) in sizes {
        for jpeg in [false, true] {
            all.push(format(c, Some((w, h)), jpeg)?);
        }
    }
    for jpeg in [false, true] {
        all.push(format(c, None, jpeg)?);
    }
    Some(all)
}

fn serialize(object: pod::Object) -> Option<Vec<u8>> {
    Some(
        pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pod::Value::Object(object),
        )
        .ok()?
        .0
        .into_inner(),
    )
}

fn format(c: CameraFormat, size: Option<(u32, u32)>, jpeg: bool) -> Option<Vec<u8>> {
    let rect = |width, height| Rectangle { width, height };
    let (want, least, most) = match size {
        Some((w, h)) => (rect(w, h), rect(w, h), rect(w, h)),
        None => (rect(c.width, c.height), rect(16, 16), rect(4096, 4096)),
    };
    let slowest = if size.is_some() { c.fps.min(24) } else { 1 };
    let kind = if jpeg {
        MediaSubtype::Mjpg
    } else {
        MediaSubtype::Raw
    };
    let mut object = pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        pod::property!(F::MediaType, Id, MediaType::Video),
        pod::property!(F::MediaSubtype, Id, kind),
        pod::property!(F::VideoSize, Choice, Range, Rectangle, want, least, most),
        pod::property!(
            F::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction {
                num: c.fps,
                denom: 1
            },
            Fraction {
                num: slowest,
                denom: 1
            },
            Fraction { num: 240, denom: 1 }
        )
    );
    if !jpeg {
        object.properties.push(pod::property!(
            F::VideoFormat,
            Choice,
            Enum,
            Id,
            V::YUY2,
            V::YUY2,
            V::NV12,
            V::I420,
            V::UYVY,
            V::RGB,
            V::BGR,
            V::RGBA,
            V::BGRA,
            V::RGBx,
            V::BGRx
        ));
    }
    serialize(object)
}

/// The kinds of memory we read. Without this a webcam's driver uses its own memory,
/// which PipeWire can't pass on ("use input buffers: Invalid argument").
fn buffers() -> Option<Vec<u8>> {
    use spa::sys;
    let kinds = (1i32 << sys::SPA_DATA_DmaBuf)
        | (1i32 << sys::SPA_DATA_MemFd)
        | (1i32 << sys::SPA_DATA_MemPtr);
    serialize(pod::Object {
        type_: sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: sys::SPA_PARAM_Buffers,
        properties: vec![pod::Property::new(
            sys::SPA_PARAM_BUFFERS_dataType,
            pod::Value::Choice(pod::ChoiceValue::Int(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Flags {
                    default: kinds,
                    flags: vec![kinds],
                },
            ))),
        )],
    })
}

pub fn run(
    c: CameraFormat,
    selected: Option<String>,
    test: bool,
    control: Arc<Mutex<Control>>,
    tx: Sender<Update>,
) -> Result<(), &'static str> {
    static DEVICE: Mutex<()> = Mutex::new(());
    let _guard = DEVICE.lock();
    if tx.is_closed() {
        return Ok(());
    }
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE=>"Video",
        *pw::keys::MEDIA_CATEGORY=>"Capture",
        *pw::keys::MEDIA_ROLE=>"Camera",
        *pw::keys::NODE_NAME=>"voxl.camera",
    };
    if let Some(name) = selected {
        if !super::sources().is_some_and(|list| list.cameras.iter().any(|(n, _)| n == &name)) {
            return Err("Saved camera unavailable. Choose another in Session settings.");
        }
        props.insert("target.object", name);
        props.insert("node.dont-fallback", "true");
    }
    let main = pw::main_loop::MainLoopRc::new(None).map_err(|_| FAILED)?;
    let context = pw::context::ContextRc::new(&main, None).map_err(|_| FAILED)?;
    let core = context
        .connect_rc(None)
        .map_err(|_| "Couldn’t connect to PipeWire.")?;
    let stream = StreamBox::new(&core, "voxl camera", props).map_err(|_| FAILED)?;
    let worker = Worker {
        src: Source::default(),
        format: VideoInfoRaw::default(),
        jpeg: None,
        encoder: if test { None } else { Some(Encoder::new(c)?) },
        preview: Scaler::default(),
        control,
        tx: tx.clone(),
        last: None,
        fps: c.fps,
    };
    let last = Rc::new(Cell::new(None));
    let problem = Rc::new(Cell::new(None));
    let (received, error) = (last.clone(), problem.clone());
    let _listener = stream
        .add_local_listener_with_user_data(worker)
        .param_changed(|stream, w, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            w.format = VideoInfoRaw::default();
            w.jpeg = None;
            let Some(param) = param else { return };
            match spa::param::format_utils::parse_format(param) {
                Ok((_, MediaSubtype::Mjpg)) => w.jpeg = Jpeg::new(),
                _ => {
                    let _ = w.format.parse(param);
                }
            }
            let buffers = buffers();
            if let Some(pod) = buffers.as_deref().and_then(pod::Pod::from_bytes)
                && let Err(e) = stream.update_params(&mut [pod])
            {
                log::warn!("camera buffers: {e}");
            }
        })
        .process(move |stream, w| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let chunk = data.chunk();
            let (offset, len, stride) = (
                chunk.offset() as usize,
                chunk.size() as usize,
                chunk.stride(),
            );
            if chunk.as_raw().flags != 0 || len == 0 || w.tx.is_closed() {
                return;
            }
            let Some(bytes) = data
                .data()
                .and_then(|b| b.get(offset..offset.saturating_add(len)))
            else {
                return;
            };
            let at = Instant::now();
            if received.get().is_none() {
                w.control.lock().preview = true;
            }
            match w.picture(stride, bytes, at) {
                Ok(true) => {}
                Ok(false) => return,
                Err(e) => {
                    error.set(Some(e));
                    return;
                }
            }
            if received.replace(Some(at)).is_none() {
                let _ = w.tx.try_send(Update::Ready);
            }
        })
        .register()
        .map_err(|_| FAILED)?;
    let formats = formats(c).ok_or(FAILED)?;
    let mut pods = formats
        .iter()
        .map(|f| pod::Pod::from_bytes(f))
        .collect::<Option<Vec<_>>>()
        .ok_or(FAILED)?;
    if tx.is_closed() {
        return Ok(());
    }
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::DONT_RECONNECT,
            &mut pods,
        )
        .map_err(|_| FAILED)?;
    let start = Instant::now();
    while !tx.is_closed() {
        if let Some(e) = problem.take() {
            return Err(e);
        }
        let state = stream.state();
        if let StreamState::Error(e) = &state {
            log::warn!("camera: {e}");
        }
        if matches!(state, StreamState::Unconnected | StreamState::Error(_))
            || last.get().unwrap_or(start).elapsed() > Duration::from_secs(4)
        {
            return Err(if last.get().is_none() { FAILED } else { LOST });
        }
        let result = main
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(60)));
        if result < 0 && result != -libc::EINTR {
            return Err(LOST);
        }
    }
    Ok(())
}

#[test]
#[ignore = "private desktop with PipeWire videotestsrc and policy-only WirePlumber"]
fn private_pipewire_camera() {
    let root = std::env::var("VOXL_TEST_ROOT").unwrap();
    assert_eq!(
        std::env::var("XDG_RUNTIME_DIR").unwrap(),
        format!("{root}/run")
    );
    let sources = super::sources().unwrap();
    assert_eq!(sources.cameras.len(), 1);
    assert_eq!(sources.cameras[0].0, "voxl-test-camera");
    let control = Arc::new(Mutex::new(Control {
        quality: 1.,
        ..Control::default()
    }));
    let state = control.clone();
    let (tx, rx) = async_channel::bounded(2);
    let handle = std::thread::spawn(move || {
        run(
            CameraFormat {
                width: 854,
                height: 480,
                fps: 30,
                flexible: true,
            },
            Some("voxl-test-camera".into()),
            false,
            state,
            tx,
        )
    });
    if !matches!(rx.recv_blocking(), Ok(Update::Ready)) {
        panic!("{:?}", handle.join())
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(rx.is_empty());
    {
        let mut state = control.lock();
        assert!(state.image.take().is_some());
        state.want = true;
        state.key = true;
    }
    let Update::Frame(bytes, _, _) = rx.recv_blocking().unwrap() else {
        panic!()
    };
    assert_eq!(&bytes[..6], &[0x14, 1, 0, 0, 0, 0]);
    rx.close();
    handle.join().unwrap().unwrap();
}

/// Like PipeWire's V4L2 node with a Logitech C920: it allocates the memory itself, of a kind
/// the other side asked for, and has 720p at 30 pictures a second only as JPEGs.
#[cfg(test)]
fn webcam(stop: std::sync::mpsc::Receiver<()>) {
    use spa::sys;
    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
    const SIZE: usize = 1 << 20;
    let main = pw::main_loop::MainLoopRc::new(None).unwrap();
    let context = pw::context::ContextRc::new(&main, None).unwrap();
    let core = context.connect_rc(None).unwrap();
    let stream = StreamBox::new(
        &core,
        "webcam",
        properties! {
            "media.class"=>"Video/Source",
            *pw::keys::NODE_NAME=>"voxl-test-webcam",
        },
    )
    .unwrap();
    let picture = super::codec::test_jpeg(1280, 720);
    let _listener = stream
        .add_local_listener_with_user_data(())
        .param_changed(|stream, _, id, param| {
            let Some(param) = param.filter(|_| id == spa::param::ParamType::Format.as_raw()) else {
                return;
            };
            let (_, kind) = spa::param::format_utils::parse_format(param).unwrap();
            assert_eq!(kind, MediaSubtype::Mjpg);
            let buffers = serialize(pod::Object {
                type_: sys::SPA_TYPE_OBJECT_ParamBuffers,
                id: sys::SPA_PARAM_Buffers,
                properties: [
                    (sys::SPA_PARAM_BUFFERS_buffers, 4),
                    (sys::SPA_PARAM_BUFFERS_blocks, 1),
                    (sys::SPA_PARAM_BUFFERS_size, SIZE as i32),
                    (sys::SPA_PARAM_BUFFERS_stride, 0),
                ]
                .map(|(k, v)| pod::Property::new(k, pod::Value::Int(v)))
                .into(),
            })
            .unwrap();
            stream
                .update_params(&mut [pod::Pod::from_bytes(&buffers).unwrap()])
                .unwrap();
        })
        .add_buffer(|_, _, buffer| unsafe {
            let data = &mut *(*(*buffer).buffer).datas;
            // V4L2 exports its memory only if this is a real answer.
            let kinds = data.type_;
            assert_ne!(kinds, sys::SPA_ID_INVALID, "no kinds of memory asked for");
            assert_ne!(kinds & (1 << sys::SPA_DATA_MemFd), 0);
            let fd = libc::memfd_create(c"webcam".as_ptr(), libc::MFD_CLOEXEC);
            assert!(fd >= 0 && libc::ftruncate(fd, SIZE as i64) == 0);
            data.type_ = sys::SPA_DATA_MemFd;
            data.flags = sys::SPA_DATA_FLAG_READABLE | sys::SPA_DATA_FLAG_MAPPABLE;
            data.fd = OwnedFd::from_raw_fd(fd).into_raw_fd().into();
            data.mapoffset = 0;
            data.maxsize = SIZE as u32;
            data.data = libc::mmap(
                std::ptr::null_mut(),
                SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            assert_ne!(data.data, libc::MAP_FAILED);
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let data = &mut buffer.datas_mut()[0];
            data.data().unwrap()[..picture.len()].copy_from_slice(&picture);
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 0;
            *chunk.size_mut() = picture.len() as u32;
        })
        .register()
        .unwrap();
    let offers: Vec<_> = [
        (MediaSubtype::Raw, 640, 480, 30),
        (MediaSubtype::Raw, 1280, 720, 10),
        (MediaSubtype::Mjpg, 640, 480, 30),
        (MediaSubtype::Mjpg, 1280, 720, 30),
    ]
    .into_iter()
    .map(|(kind, width, height, num)| {
        let mut object = pod::object!(
            spa::utils::SpaTypes::ObjectParamFormat,
            spa::param::ParamType::EnumFormat,
            pod::property!(F::MediaType, Id, MediaType::Video),
            pod::property!(F::MediaSubtype, Id, kind),
            pod::property!(F::VideoSize, Rectangle, Rectangle { width, height }),
            pod::property!(F::VideoFramerate, Fraction, Fraction { num, denom: 1 })
        );
        if kind == MediaSubtype::Raw {
            object
                .properties
                .push(pod::property!(F::VideoFormat, Id, V::YUY2));
        }
        serialize(object).unwrap()
    })
    .collect();
    let mut offers: Vec<_> = offers
        .iter()
        .map(|o| pod::Pod::from_bytes(o).unwrap())
        .collect();
    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            StreamFlags::DRIVER | StreamFlags::ALLOC_BUFFERS,
            &mut offers,
        )
        .unwrap();
    let mut next = Instant::now();
    while matches!(stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
        main.loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(5)));
        if stream.state() == StreamState::Streaming && Instant::now() >= next {
            next = Instant::now() + Duration::from_millis(33);
            stream.trigger_process().unwrap();
        }
    }
}

#[cfg(test)]
fn wait_for_frames(
    rx: &async_channel::Receiver<Update>,
    deadline: Instant,
) -> Result<(), &'static str> {
    let mut frames = 0;
    while frames < 30 {
        if Instant::now() >= deadline {
            return Err("timed out waiting for webcam frames");
        }
        match rx.try_recv() {
            Ok(Update::Frame(..)) => frames += 1,
            Ok(Update::Ready) => {}
            Ok(Update::Error(e)) => return Err(e),
            Err(async_channel::TryRecvError::Closed) => return Err("camera stopped early"),
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    Ok(())
}

#[test]
fn webcam_wait_ends_on_failure_or_stall() {
    let (tx, rx) = async_channel::bounded(1);
    let until = Instant::now() + Duration::from_secs(1);
    tx.try_send(Update::Error("capture failed")).unwrap();
    assert_eq!(wait_for_frames(&rx, until), Err("capture failed"));
    assert_eq!(
        wait_for_frames(&rx, Instant::now()),
        Err("timed out waiting for webcam frames")
    );
    drop(tx);
    assert_eq!(wait_for_frames(&rx, until), Err("camera stopped early"));
}

#[test]
#[ignore = "private desktop with PipeWire and policy-only WirePlumber"]
fn private_pipewire_webcam() {
    let root = std::env::var("VOXL_TEST_ROOT").unwrap();
    assert_eq!(
        std::env::var("XDG_RUNTIME_DIR").unwrap(),
        format!("{root}/run")
    );
    // Dropping the sender also stops the device if setup panics.
    let (stop, stopped) = std::sync::mpsc::channel();
    let device = std::thread::spawn(move || webcam(stopped));
    let name = "voxl-test-webcam";
    let until = Instant::now() + Duration::from_secs(3);
    while !super::sources().is_some_and(|s| s.cameras.iter().any(|(n, _)| n == name)) {
        assert!(Instant::now() < until && !device.is_finished());
        std::thread::sleep(Duration::from_millis(50));
    }
    let control = Arc::new(Mutex::new(Control {
        want: true,
        key: true,
        quality: 1.,
        ..Control::default()
    }));
    let (state, (tx, rx)) = (control.clone(), async_channel::bounded(2));
    let c = CameraFormat {
        width: 1280,
        height: 720,
        fps: 30,
        flexible: true,
    };
    let handle = std::thread::spawn(move || run(c, Some(name.into()), false, state, tx));
    let result = wait_for_frames(&rx, Instant::now() + Duration::from_secs(3));
    // Stop both loops before waiting for either one, including on capture failure.
    rx.close();
    drop(stop);
    let until = Instant::now() + Duration::from_secs(2);
    while !handle.is_finished() || !device.is_finished() {
        assert!(
            Instant::now() < until,
            "webcam teardown stalled after {result:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    device.join().unwrap();
    handle.join().unwrap().unwrap();
    result.unwrap();
    let picture = control.lock().image.take().unwrap();
    assert_eq!((picture.width, picture.height), (384, 216));
    super::codec::assert_test_picture(&picture);
}
