//! The "Voxl Camera" PipeWire node: a video source in the user's PipeWire session, on a
//! thread of its own with its own connection (the portal backend's stream is separate).
//!
//! Apps find cameras by these node properties:
//! - `media.class` "Video/Source" and `media.role` "Camera": xdg-desktop-portal's Camera
//!   portal (IsCameraPresent) and WirePlumber's portal access rules (which nodes a
//!   sandboxed app granted the camera may open) both require the two.
//! - `node.description` (the name shown) and `node.name`: libwebrtc's PipeWire capturer
//!   (Chromium, Firefox) skips nodes without them, and needs `media.role` "Camera".
//! - OBS's camera source lists what the portal's PipeWire connection shows, by
//!   `node.description`.
//! - `priority.session` 1 ranks it after real webcams, so it doesn't become the default.
//!
//! Formats, offered in this order, each at exactly WIDTH x HEIGHT and FPS (libwebrtc
//! reads one fixed format per EnumFormat): YUY2 (what OBS's camera source and libwebrtc
//! both take; most webcams' raw format), I420 and NV12 (libwebrtc, GStreamer).
//!
//! The node drives its own graph: while an app reads it (the stream is Streaming), a
//! timer runs at FPS and each cycle copies the newest picture into a buffer; a new
//! picture from the decoder starts a cycle at once. A buffer that already holds the
//! newest picture is passed on without converting it again. While no app reads it, the
//! timer is off and the decoder is told (`Msg::Wanted(false)`), so nothing is decoded.
//! The node goes away when voxl exits (its PipeWire connection closes).

use super::picture::{Format, Picture};
use super::{Msg, FPS, NAME};
use pipewire as pw;
use pw::spa;
use pw::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use pw::spa::sys as spa_sys;
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};
use std::cell::{Cell, OnceCell};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

fn spa_format(f: Format) -> spa::param::video::VideoFormat {
    use spa::param::video::VideoFormat;
    match f {
        Format::Yuy2 => VideoFormat::YUY2,
        Format::I420 => VideoFormat::I420,
        Format::Nv12 => VideoFormat::NV12,
    }
}

fn format_of(f: spa::param::video::VideoFormat) -> Option<Format> {
    Format::ALL.into_iter().find(|&x| spa_format(x) == f)
}

/// Starts a cycle when the decoder has a new picture.
pub struct Wake(pw::channel::Sender<()>);

impl super::Wake for Wake {
    fn wake(&self) {
        let _ = self.0.send(());
    }
}

/// Creates the node. Returns once PipeWire has it, or Err (no PipeWire, or it refused).
pub fn spawn(picture: Arc<Picture>, events: mpsc::Sender<Msg>) -> Result<Wake, String> {
    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
    let (wake_tx, wake_rx) = pw::channel::channel::<()>();
    std::thread::Builder::new()
        .name("camera-pipewire".into())
        .spawn(move || {
            let ready = ready_tx.clone();
            match run(picture, events.clone(), wake_rx, ready_tx) {
                // Before the node existed: spawn reports it.
                Err(e) => drop(ready.send(Err(e))),
                // The connection went away later: nobody can read the camera any more.
                Ok(()) => drop(events.send(Msg::Wanted(false))),
            }
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(id)) => {
            log::info!(
                "camera: added \"{NAME}\" (PipeWire node {id}); apps on the desktop can pick it"
            );
            Ok(Wake(wake_tx))
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err("PipeWire did not create the camera node in time".into()),
    }
}

fn serialize(obj: Object) -> Vec<u8> {
    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .expect("pod serialize")
    .0
    .into_inner()
}

fn prop(key: u32, value: Value) -> Property {
    Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    }
}

/// One fixed format: libwebrtc ignores an EnumFormat whose format is a choice.
fn format_pod(f: Format, w: u32, h: u32) -> Vec<u8> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Format,
        id: spa_sys::SPA_PARAM_EnumFormat,
        properties: vec![
            prop(
                FormatProperties::MediaType.as_raw(),
                Value::Id(Id(MediaType::Video.as_raw())),
            ),
            prop(
                FormatProperties::MediaSubtype.as_raw(),
                Value::Id(Id(MediaSubtype::Raw.as_raw())),
            ),
            prop(
                FormatProperties::VideoFormat.as_raw(),
                Value::Id(Id(spa_format(f).as_raw())),
            ),
            prop(
                FormatProperties::VideoSize.as_raw(),
                Value::Rectangle(Rectangle {
                    width: w,
                    height: h,
                }),
            ),
            prop(
                FormatProperties::VideoFramerate.as_raw(),
                Value::Fraction(Fraction { num: FPS, denom: 1 }),
            ),
        ],
    })
}

fn buffers_pod(stride: usize, size: usize) -> Vec<u8> {
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa_sys::SPA_PARAM_Buffers,
        properties: vec![
            prop(
                spa_sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            ),
            prop(spa_sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            prop(spa_sys::SPA_PARAM_BUFFERS_size, Value::Int(size as i32)),
            prop(spa_sys::SPA_PARAM_BUFFERS_stride, Value::Int(stride as i32)),
        ],
    })
}

fn header_meta_pod() -> Vec<u8> {
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamMeta,
        id: spa_sys::SPA_PARAM_Meta,
        properties: vec![
            prop(
                spa_sys::SPA_PARAM_META_type,
                Value::Id(Id(spa_sys::SPA_META_Header)),
            ),
            prop(
                spa_sys::SPA_PARAM_META_size,
                Value::Int(std::mem::size_of::<spa_sys::spa_meta_header>() as i32),
            ),
        ],
    })
}

/// Starts a graph cycle (pipewire-rs has it behind a feature; libpipewire since 0.3.34).
fn trigger_process(stream: &pw::stream::Stream) {
    // The stream is alive (borrowed) and this is its loop's thread.
    unsafe { pw::sys::pw_stream_trigger_process(stream.as_raw_ptr()) };
}

/// Shared between the stream's callbacks, the timer and the wake-up.
struct Shared {
    /// An app reads the node and this stream drives the graph: the timer runs.
    driving: Cell<bool>,
    last: Cell<Instant>,
    timer: OnceCell<pw::loop_::TimerSource<'static>>,
}

const PERIOD: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);

impl Shared {
    fn arm(&self, on: bool) {
        if let Some(t) = self.timer.get() {
            let _ = if on {
                t.update_timer(Some(PERIOD), Some(PERIOD))
            } else {
                t.update_timer(None, None)
            };
        }
    }

    /// Starts a cycle now, unless one started less than half a period ago (the timer
    /// shows the newest picture then).
    fn trigger(&self, stream: &pw::stream::Stream) {
        if !self.driving.get() || self.last.get().elapsed() < PERIOD / 2 {
            return;
        }
        self.last.set(Instant::now());
        trigger_process(stream);
        self.arm(true); // the next repeat a period from now
    }
}

struct State {
    picture: Arc<Picture>,
    events: mpsc::Sender<Msg>,
    ready: Option<mpsc::Sender<Result<u32, String>>>,
    shared: Rc<Shared>,
    format: Option<Format>,
    /// An app reads the node (as last told to the decoder).
    wanted: bool,
    seq: u64,
    start: Instant,
}

impl State {
    fn wanted(&mut self, on: bool) {
        if on != self.wanted {
            self.wanted = on;
            let _ = self.events.send(Msg::Wanted(on));
        }
    }
}

fn run(
    picture: Arc<Picture>,
    events: mpsc::Sender<Msg>,
    wake: pw::channel::Receiver<()>,
    ready: mpsc::Sender<Result<u32, String>>,
) -> Result<(), String> {
    pw::init();
    // The timer is armed from the stream's callbacks, which must be 'static: the loop
    // lives as long as the process (this thread ends only if PipeWire goes away).
    let mainloop: &'static pw::main_loop::MainLoopRc = Box::leak(Box::new(
        pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("PipeWire main loop: {e}"))?,
    ));
    let context = pw::context::ContextRc::new(mainloop, None)
        .map_err(|e| format!("PipeWire context: {e}"))?;
    crate::rt::keep_guard();
    let core = context
        .connect_rc(None)
        .map_err(|e| format!("no PipeWire to connect to ({e})"))?;
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, res, msg| {
            // id 0 is the core itself: the connection is gone.
            if id == 0 {
                log::warn!("camera: lost the PipeWire connection ({msg}, {res}); the camera is gone until voxl restarts");
                mainloop.quit();
            } else {
                log::debug!("camera: PipeWire error on object {id}: {msg} ({res})");
            }
        })
        .register();

    let stream = pw::stream::StreamRc::new(
        core.clone(),
        NAME,
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::MEDIA_ROLE => "Camera",
            *pw::keys::MEDIA_NAME => NAME,
            *pw::keys::NODE_NAME => "voxl_camera",
            *pw::keys::NODE_DESCRIPTION => NAME,
            *pw::keys::NODE_NICK => NAME,
            *pw::keys::PRIORITY_SESSION => "1",
            *pw::keys::DEVICE_ICON_NAME => "camera-web",
        },
    )
    .map_err(|e| format!("camera stream: {e}"))?;

    let shared = Rc::new(Shared {
        driving: Cell::new(false),
        last: Cell::new(Instant::now()),
        timer: OnceCell::new(),
    });
    let timer = mainloop.loop_().add_timer({
        let stream = stream.clone();
        let shared = shared.clone();
        move |_| {
            shared.last.set(Instant::now());
            trigger_process(&stream);
        }
    });
    let _ = shared.timer.set(timer);

    let state = State {
        picture,
        events,
        ready: Some(ready),
        shared: shared.clone(),
        format: None,
        wanted: false,
        seq: 0,
        start: Instant::now(),
    };
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(|stream, st, old, new| {
            log::debug!("camera: stream {old:?} -> {new:?}");
            match new {
                pw::stream::StreamState::Paused => {
                    if let Some(r) = st.ready.take() {
                        let _ = r.send(Ok(stream.node_id()));
                    }
                }
                pw::stream::StreamState::Error(ref e) => {
                    if let Some(r) = st.ready.take() {
                        let _ = r.send(Err(format!("camera node: {e}")));
                    } else {
                        log::warn!("camera: the node failed: {e}");
                    }
                }
                _ => {}
            }
            let streaming = matches!(new, pw::stream::StreamState::Streaming);
            // Driving: the timer paces it. Otherwise the graph's driver calls process.
            let driving =
                streaming && unsafe { pw::sys::pw_stream_is_driving(stream.as_raw_ptr()) };
            st.shared.driving.set(driving);
            st.shared.arm(driving);
            st.wanted(streaming);
        })
        .param_changed(|stream, st, id, param| {
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            st.format = None;
            let Some(param) = param else { return };
            let mut info = spa::param::video::VideoInfoRaw::default();
            if info.parse(param).is_err() {
                log::warn!("camera: can't parse the format an app asked for");
                return;
            }
            let (w, h) = (info.size().width, info.size().height);
            let Some(f) = format_of(info.format()).filter(|_| (w, h) == st.picture.size()) else {
                log::warn!(
                    "camera: an app asked for {:?} {w}x{h}, which isn't offered",
                    info.format()
                );
                return;
            };
            st.format = Some(f);
            log::info!("camera: an app takes {f:?} {w}x{h}");
            let (stride, size) = f.layout(w, h);
            let pods = [buffers_pod(stride, size), header_meta_pod()];
            let mut params: Vec<&Pod> = pods.iter().filter_map(|p| Pod::from_bytes(p)).collect();
            if let Err(e) = stream.update_params(&mut params) {
                log::warn!("camera: buffer parameters: {e}");
            }
        })
        .process(|stream, st| unsafe { process(stream, st) })
        .register()
        .map_err(|e| format!("camera listener: {e}"))?;

    let (w, h) = (super::WIDTH, super::HEIGHT);
    let pods: Vec<Vec<u8>> = Format::ALL.iter().map(|&f| format_pod(f, w, h)).collect();
    let mut params: Vec<&Pod> = pods.iter().filter_map(|p| Pod::from_bytes(p)).collect();
    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::DRIVER | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| format!("camera node: {e}"))?;
    let _wake = wake.attach(mainloop.loop_(), {
        let stream = stream.clone();
        move |()| shared.trigger(&stream)
    });
    mainloop.run();
    Ok(())
}

/// Fills one buffer with the newest picture (unless it holds it already) and queues it.
unsafe fn process(stream: &pw::stream::Stream, st: &mut State) {
    let raw = stream.as_raw_ptr();
    let b = pw::sys::pw_stream_dequeue_buffer(raw);
    if b.is_null() {
        return; // every buffer is with the app: skip this cycle
    }
    if !fill(st, b) {
        let sb = (*b).buffer;
        if !sb.is_null() && (*sb).n_datas > 0 && !(*sb).datas.is_null() {
            let d = &*(*sb).datas;
            if !d.chunk.is_null() {
                (*d.chunk).size = 0;
            }
        }
    }
    pw::sys::pw_stream_queue_buffer(raw, b);
}

/// Writes the newest picture into a dequeued buffer; false if it can't hold one.
unsafe fn fill(st: &mut State, b: *mut pw::sys::pw_buffer) -> bool {
    let sb = (*b).buffer;
    let Some(f) = st.format else {
        return false;
    };
    if sb.is_null() || (*sb).n_datas < 1 || (*sb).datas.is_null() {
        return false;
    }
    let d = &mut *(*sb).datas;
    let (w, h) = st.picture.size();
    let (stride, size) = f.layout(w, h);
    if d.data.is_null() || d.chunk.is_null() || (d.maxsize as usize) < size {
        return false;
    }
    // The buffer remembers which picture it holds (user_data starts out 0; serials at 1).
    let dst = std::slice::from_raw_parts_mut(d.data as *mut u8, size);
    let held = st
        .picture
        .write_if_new(f, (*b).user_data as usize as u64, dst);
    (*b).user_data = held as usize as *mut std::ffi::c_void;
    let c = &mut *d.chunk;
    c.offset = 0;
    c.size = size as u32;
    c.stride = stride as i32;
    c.flags = 0;
    let hdr = spa_sys::spa_buffer_find_meta_data(
        sb,
        spa_sys::SPA_META_Header,
        std::mem::size_of::<spa_sys::spa_meta_header>(),
    ) as *mut spa_sys::spa_meta_header;
    if !hdr.is_null() {
        st.seq += 1;
        (*hdr).flags = 0;
        (*hdr).offset = 0;
        (*hdr).pts = st.start.elapsed().as_nanos() as i64;
        (*hdr).dts_offset = 0;
        (*hdr).seq = st.seq;
    }
    true
}
