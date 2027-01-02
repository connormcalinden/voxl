//! PipeWire capture and encoding run on the same worker, outside GTK and
//! PipeWire's real-time thread. Drop stale frames instead of building latency.
use super::codec::{Encoder, Preview, Scaler, Source};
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
const FAILED: &str = "Couldn’t start the camera. Check camera access in System Settings.";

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
    preview: Scaler,
    encoder: Option<Encoder>,
    fps: u32,
    last: Option<Instant>,
    control: Arc<Mutex<Control>>,
    tx: Sender<Update>,
}

impl Worker {
    fn picture(&mut self, stride: i32, bytes: &[u8], at: Instant) -> Result<(), &'static str> {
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
            return Ok(());
        }
        self.src.read(&self.format, stride, bytes)?;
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
        Ok(())
    }
}

fn format(c: CameraFormat) -> Option<Vec<u8>> {
    let object = pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        pod::property!(F::MediaType, Id, MediaType::Video),
        pod::property!(F::MediaSubtype, Id, MediaSubtype::Raw),
        pod::property!(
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
        ),
        pod::property!(
            F::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: c.width,
                height: c.height
            },
            Rectangle {
                width: 16,
                height: 16
            },
            Rectangle {
                width: 4096,
                height: 4096
            }
        ),
        pod::property!(
            F::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction {
                num: c.fps,
                denom: 1
            },
            Fraction { num: 1, denom: 1 },
            Fraction { num: 240, denom: 1 }
        )
    );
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
        .param_changed(|_, w, id, param| {
            if id == spa::param::ParamType::Format.as_raw() {
                w.format = VideoInfoRaw::default();
                if let Some(param) = param {
                    let _ = w.format.parse(param);
                }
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
            if let Err(e) = w.picture(stride, bytes, at) {
                error.set(Some(e));
                return;
            }
            if received.replace(Some(at)).is_none() {
                let _ = w.tx.try_send(Update::Ready);
            }
        })
        .register()
        .map_err(|_| FAILED)?;
    let format = format(c).ok_or(FAILED)?;
    let pod = pod::Pod::from_bytes(&format).ok_or(FAILED)?;
    if tx.is_closed() {
        return Ok(());
    }
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::DONT_RECONNECT,
            &mut [pod],
        )
        .map_err(|_| FAILED)?;
    let start = Instant::now();
    while !tx.is_closed() {
        if let Some(e) = problem.take() {
            return Err(e);
        }
        if matches!(
            stream.state(),
            StreamState::Unconnected | StreamState::Error(_)
        ) || last.get().unwrap_or(start).elapsed() > Duration::from_secs(4)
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
