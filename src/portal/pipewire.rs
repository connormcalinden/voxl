//! The ScreenCast stream's PipeWire consumer, on a thread of its own: connects with the
//! fd from OpenPipeWireRemote, negotiates BGRx/BGRA in DMA-BUFs (converted on the GPU,
//! gpu.rs) or in shared memory, and feeds the frame queue (capture.rs) and the cursor shape
//! (desktop::publish_cursor).
//!
//! Notes from KWin (6.8), which this was written against:
//! - Offering formats without a modifier gets shared memory (MemFd) buffers, offering
//!   modifiers gets DMA-BUFs. With shared memory KWin draws the whole screen again for
//!   every frame and reads it back, on its main thread; into a DMA-BUF it draws what
//!   changed.
//! - Every buffer carries SPA_META_VideoDamage (the first one the whole frame).
//! - With cursor mode METADATA, a pointer move without other changes comes as a buffer
//!   with SPA_META_Cursor and its data chunk flagged CORRUPTED: no pixels to copy.
//! - It records on a clock of its own at the format's VideoMaxFramerate, not at the
//!   monitor's refresh: a change waits for the next tick, half a frame on average. 0/1
//!   ("variable") makes that clock 1 kHz (`Offer::formats`); video.rs keeps to --framerate.
//! - A stream has 3 buffers unless its consumer asks for 4, the most KWin gives. If none is
//!   free at a tick, KWin drops that picture and doesn't come back to it until something
//!   else changes (`Offer::given_back`).
//! - A resumed stream starts with a picture of the whole screen.
//!
//! PipeWire hands over buffers on its data thread (`Inbox`), which only passes them on. If
//! this thread took them itself, as a stream does by default, PipeWire would drop every
//! buffer that comes while it is busy, and with it what changed: parts of the screen would
//! stay as they were until they are drawn again.
//!
//! DMA-BUF is what is offered first. Whatever goes wrong with it (no usable GPU, no
//! common layout, a failed import or conversion, no picture in time) ends in shared
//! memory, on the same stream (`Offer::gpu_failed`).
//!
//! `spawn` returns the stream's control channel (`super::Control`, one channel so the
//! requests apply in order):
//! - Pause and resume (pw_stream_set_active): paused while nothing needs frames, resumed
//!   on demand; capture.rs decides. The first frame copied after a resume is marked
//!   `resumed`, since its damage doesn't cover what changed while it was paused.
//! - A size (--enable-resize's virtual output, screen.rs): the format is offered again
//!   with only that size, the stream renegotiates (at once, or on resume if paused) and
//!   frames of the new size follow (`param_changed` logs the new format).
//!
//! pipewire-rs can't read the damage array or the cursor bitmap (`find_meta` returns
//! the fixed-size part only), so buffers are read through pipewire-sys.

use super::capture::{Frame, FrameQueue, PendingBand, Rect};
use super::{gpu, Control, Read, StreamStatus};
use crate::hub::Hub;
use parking_lot::Mutex;
use pipewire as pw;
use pw::spa;
use pw::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use pw::spa::support::system::IoFlags;
use pw::spa::sys as spa_sys;
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn spawn(
    fd: OwnedFd,
    node_id: u32,
    cfg: &super::Config,
    frames: Arc<FrameQueue>,
    hub: Arc<Hub>,
    status: Arc<StreamStatus>,
) -> Result<pw::channel::Sender<Control>, String> {
    let fps = cfg.fps.max(1);
    let cursor = !cfg.embed_cursor;
    let gpu = cfg.gpu;
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let (active_tx, active_rx) = pw::channel::channel::<Control>();
    std::thread::Builder::new()
        .name("pipewire".into())
        .spawn(move || {
            let q = frames.clone();
            if let Err(e) = run(
                fd, node_id, fps, cursor, gpu, frames, hub, status, active_rx, &ready_tx,
            ) {
                let _ = ready_tx.send(Err(e.clone()));
                q.end(format!("portal: PipeWire: {e}"));
            }
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv() {
        Ok(r) => r.map(|()| active_tx),
        Err(_) => Err("portal: the PipeWire thread ended".into()),
    }
}

/// Size, hotspot and RGBA pixels of a cursor.
type CursorShape = (u32, u32, (u32, u32), Vec<u8>);

struct State {
    inbox: Arc<Inbox>,
    offer: Rc<RefCell<Offer>>,
    alarm: Alarm,
    frames: Arc<FrameQueue>,
    hub: Arc<Hub>,
    status: Arc<StreamStatus>,
    info: spa::param::video::VideoInfoRaw,
    have_format: bool,
    cursor: bool,
    cursor_serial: u32,
    /// The last cursor shape sent (size, hotspot, pixels), so a repeat isn't resent.
    last_cursor: Option<CursorShape>,
    streaming: bool,
    /// The stream was resumed and no frame has been copied since.
    resumed: Rc<Cell<bool>>,
    /// A picture was dropped since the last one pushed.
    lost: bool,
    /// The number of the last buffer (SPA_META_Header).
    seq: Option<u64>,
    /// Layout `(width, height, stride)` of the last full frame pushed (stride 0: I420);
    /// bands require a match.
    sent_layout: Option<(u32, u32, usize)>,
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

/// What we accept: BGRx or BGRA (what convert.rs reads), any size (or exactly `size`),
/// at most `fps`, or as fast as the compositor likes (0). With `modifiers`, DMA-BUFs of
/// those layouts; without, the compositor picks shared memory.
fn format_pod(fps: u32, size: Option<(u32, u32)>, modifiers: &[u64]) -> Vec<u8> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::param::video::VideoFormat;
    let fmts = vec![
        Id(VideoFormat::BGRx.as_raw()),
        Id(VideoFormat::BGRA.as_raw()),
    ];
    let most = Fraction {
        num: if fps == 0 { 1000 } else { fps },
        denom: 1,
    };
    let mut properties = vec![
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
            Value::Choice(ChoiceValue::Id(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: fmts[0],
                    alternatives: fmts,
                },
            ))),
        ),
        prop(
            FormatProperties::VideoSize.as_raw(),
            if let Some((width, height)) = size {
                Value::Rectangle(Rectangle { width, height })
            } else {
                Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle {
                            width: 1920,
                            height: 1080,
                        },
                        min: Rectangle {
                            width: 1,
                            height: 1,
                        },
                        max: Rectangle {
                            width: 16384,
                            height: 16384,
                        },
                    },
                )))
            },
        ),
        prop(
            FormatProperties::VideoFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction { num: 0, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: most,
                },
            ))),
        ),
        prop(
            FormatProperties::VideoMaxFramerate.as_raw(),
            if fps == 0 {
                Value::Fraction(Fraction { num: 0, denom: 1 })
            } else {
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: most,
                        min: Fraction { num: 1, denom: 1 },
                        max: most,
                    },
                )))
            },
        ),
    ];
    if let Some(&first) = modifiers.first() {
        let one = modifiers.len() == 1;
        properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            // The compositor picks from several, after trying them (DONT_FIXATE).
            flags: PropertyFlags::from_bits_retain(if one {
                spa_sys::SPA_POD_PROP_FLAG_MANDATORY
            } else {
                spa_sys::SPA_POD_PROP_FLAG_MANDATORY | spa_sys::SPA_POD_PROP_FLAG_DONT_FIXATE
            }),
            value: if one {
                Value::Long(first as i64)
            } else {
                Value::Choice(ChoiceValue::Long(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: first as i64,
                        alternatives: modifiers.iter().map(|&m| m as i64).collect(),
                    },
                )))
            },
        });
    }
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Format,
        id: spa_sys::SPA_PARAM_EnumFormat,
        properties,
    })
}

fn meta_pod(meta_type: u32, default: i32, min: i32, max: i32) -> Vec<u8> {
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamMeta,
        id: spa_sys::SPA_PARAM_Meta,
        properties: vec![
            prop(spa_sys::SPA_PARAM_META_type, Value::Id(Id(meta_type))),
            prop(
                spa_sys::SPA_PARAM_META_size,
                if min == max {
                    Value::Int(default)
                } else {
                    Value::Choice(ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range { default, min, max },
                    )))
                },
            ),
        ],
    })
}

/// Which buffers we take, at least `min` of them.
fn buffers_pod(dmabuf: bool, min: i32) -> Vec<u8> {
    let mask = if dmabuf {
        1i32 << spa_sys::SPA_DATA_DmaBuf
    } else {
        (1i32 << spa_sys::SPA_DATA_MemFd) | (1i32 << spa_sys::SPA_DATA_MemPtr)
    };
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa_sys::SPA_PARAM_Buffers,
        properties: vec![
            prop(
                spa_sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: 8,
                        min,
                        max: 16,
                    },
                ))),
            ),
            prop(
                spa_sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: mask,
                        flags: vec![mask],
                    },
                ))),
            ),
        ],
    })
}

/// A timer on the stream's loop, set from its callbacks.
#[derive(Clone)]
struct Alarm(Rc<OwnedFd>);

impl Alarm {
    fn new() -> Result<Self, String> {
        let flags = libc::TFD_NONBLOCK | libc::TFD_CLOEXEC;
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, flags) };
        if fd < 0 {
            return Err(format!("timer: {}", std::io::Error::last_os_error()));
        }
        // A new descriptor that nothing else owns.
        Ok(Alarm(Rc::new(unsafe { OwnedFd::from_raw_fd(fd) })))
    }

    /// Goes off at `at` (soon, if that has passed), instead of when it was set to.
    fn set(&self, at: Instant) {
        let left = at
            .saturating_duration_since(Instant::now())
            .max(Duration::from_micros(1));
        let mut t: libc::itimerspec = unsafe { std::mem::zeroed() };
        t.it_value.tv_sec = left.as_secs() as libc::time_t;
        t.it_value.tv_nsec = left.subsec_nanos() as _;
        unsafe { libc::timerfd_settime(self.as_raw_fd(), 0, &t, std::ptr::null_mut()) };
    }

    fn drain(&self) {
        let _ = nix::unistd::read(&*self.0, &mut [0u8; 8]);
    }
}

impl AsRawFd for Alarm {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// How long the stream may run on DMA-BUFs without a picture: KWin sends one at once.
const FIRST_PICTURE: Duration = Duration::from_secs(2);
/// DMA-BUF is given another chance at the next resume this long after it failed (a GPU
/// reset, a driver update), but `GPU_TRIES` times at most.
const GPU_RETRY: Duration = Duration::from_secs(60);
const GPU_TRIES: u32 = 3;
/// How often the stream is brought back after a failure before capture ends, and voxl with
/// it: a service manager starts it afresh.
const RECOVERIES: u32 = 3;
/// How long the stream has to be quiet before it is asked for the picture KWin may have
/// dropped, doubling (up to the second) while we stay behind.
const QUIET: Duration = Duration::from_millis(50);
const QUIET_MAX: Duration = Duration::from_secs(1);
/// How long a buffer given back may take to KWin (ns).
const ON_ITS_WAY: i64 = 300_000;
/// Pictures are counted over this long to see whether an app redraws far faster than
/// --framerate (`Offer::count`).
const COUNTED: Duration = Duration::from_millis(500);
/// How long it has to stay calm before the compositor's clock is let loose again.
const CALM: Duration = Duration::from_secs(5);

/// What the stream is asked for and how that goes: the state its callbacks share.
struct Offer {
    fps: u32,
    /// The only size taken (a virtual output's), if any.
    size: Option<(u32, u32)>,
    /// GPUs whose DMA-BUF layouts are offered; empty: shared memory only.
    devices: Vec<gpu::Device>,
    kwin: bool,
    /// Converts DMA-BUF frames, once there are some.
    gpu: Option<gpu::Gpu>,
    /// DMA-BUF failed: how often, and when last.
    failed: Option<(u32, Instant)>,
    /// Shared memory because of the last failure.
    fallen: bool,
    /// The negotiated layout: the stream runs on DMA-BUFs.
    modifier: Option<u64>,
    /// It is the only one left of those offered.
    picked: bool,
    /// An app redraws far too often: hold the compositor to --framerate.
    capped: bool,
    /// Pictures since when.
    counted: (u32, Instant),
    /// Last asked to run rather than to pause.
    active: bool,
    /// The stream's buffers.
    buffers: u32,
    /// No picture came since the stream (re)started, which it did then.
    waiting: Option<Instant>,
    /// KWin may have dropped a picture: when to ask for one, and how long that waits.
    repair: Option<Instant>,
    quiet: Duration,
    /// A picture recorded after this (CLOCK_MONOTONIC, ns) has what was dropped.
    missed: i64,
    /// When the last buffers, as many as there are, were recorded and were back.
    out: VecDeque<(i64, i64)>,
    /// The formats have to be offered again and the stream restarted.
    renew: bool,
    /// The stream has to come back in another format, or at all: how often that was tried,
    /// and when to try again unless it has.
    recovery: Option<(u32, Instant)>,
    /// The next try connects the stream anew.
    reconnect: bool,
    /// A picture came as a DMA-BUF.
    proven: bool,
}

impl Offer {
    fn new(fps: u32, devices: Vec<gpu::Device>, kwin: bool) -> Self {
        Offer {
            fps,
            size: None,
            devices,
            kwin,
            gpu: None,
            failed: None,
            fallen: false,
            modifier: None,
            picked: false,
            capped: false,
            counted: (0, Instant::now()),
            active: true,
            buffers: 0,
            waiting: None,
            repair: None,
            quiet: QUIET,
            missed: 0,
            out: VecDeque::new(),
            renew: false,
            recovery: None,
            reconnect: false,
            proven: false,
        }
    }

    /// Whether KWin's clock is asked to run at 1 kHz: only with DMA-BUFs, as with shared
    /// memory each extra picture costs KWin about 2 ms.
    fn uncapped(&self) -> bool {
        self.kwin && !self.capped
    }

    /// The formats offered, best first. `again`: the running stream's format changes, but
    /// not its size, so the layout stays the one the compositor picked.
    fn formats(&self, again: bool) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if !self.fallen {
            let fps = if self.uncapped() { 0 } else { self.fps };
            match self.modifier.filter(|_| again) {
                Some(m) => out.push(format_pod(fps, self.size, &[m])),
                None => {
                    for d in &self.devices {
                        out.push(format_pod(fps, self.size, &d.modifiers));
                    }
                }
            }
        }
        out.push(format_pod(self.fps, self.size, &[]));
        out
    }

    /// The converter for the negotiated layout.
    fn gpu(&mut self) -> Result<&mut gpu::Gpu, String> {
        if self.fallen {
            return Err("given up".into());
        }
        if self.gpu.is_none() {
            let m = self.modifier.filter(|_| self.picked);
            let m = m.ok_or("the compositor didn't settle on a layout")?;
            let device = self.devices.iter().find(|d| d.modifiers.contains(&m));
            let device = device.ok_or_else(|| format!("no GPU for the layout {m:#x}"))?;
            self.gpu = Some(gpu::Gpu::new(device)?);
        }
        self.gpu.as_mut().ok_or_else(|| "no GPU".into())
    }

    /// Back to shared memory: the alarm renews the stream.
    fn gpu_failed(&mut self, why: &str) {
        if self.fallen {
            return;
        }
        let n = self.failed.map_or(0, |f| f.0) + 1;
        log::warn!("portal: capturing through shared memory instead of the GPU: {why}");
        self.failed = Some((n, Instant::now()));
        self.fallen = true;
        self.gpu = None;
        self.renew = true;
        self.recovery = Some((0, Instant::now()));
    }

    /// The stream failed. True if DMA-BUFs may be why, as none ever came: then the alarm
    /// connects it again for shared memory.
    fn failed_early(&mut self, why: &str) -> bool {
        if self.fallen || self.proven || self.devices.is_empty() {
            return false;
        }
        self.gpu_failed(why);
        self.reconnect = true;
        true
    }

    /// The stream runs in a format that was asked for.
    fn settled(&mut self) {
        if !self.fallen || self.modifier.is_none() {
            self.recovery = None;
        }
    }

    /// Another try to bring the stream back is due at `now`: whether to connect it anew, or
    /// Err if there were enough.
    fn recover(&mut self, now: Instant) -> Result<bool, ()> {
        let Some((n, _)) = self.recovery.filter(|r| r.1 <= now) else {
            return Ok(false);
        };
        if n >= RECOVERIES {
            return Err(());
        }
        self.recovery = Some((n + 1, now + FIRST_PICTURE));
        self.renew = true;
        Ok(std::mem::take(&mut self.reconnect) || n > 0)
    }

    /// The stream is about to resume: true if DMA-BUF should be tried again.
    fn retry_gpu(&mut self) -> bool {
        let again = self.fallen
            && self
                .failed
                .is_some_and(|(n, at)| n < GPU_TRIES && at.elapsed() >= GPU_RETRY);
        if again {
            log::info!("portal: trying the GPU again");
            self.fallen = false;
            self.recovery = None;
        }
        again
    }

    /// The compositor's clock tick, the shortest time between two pictures.
    fn tick(&self) -> Duration {
        if self.modifier.is_some() && self.uncapped() {
            Duration::from_millis(1)
        } else {
            Duration::from_secs_f64(1.0 / self.fps as f64)
        }
    }

    /// Buffers recorded at `stamps` were given back at `now`, the newest picture among them
    /// from `picture` (all CLOCK_MONOTONIC, ns). If all of the stream's buffers were out at a
    /// tick, KWin may have dropped a picture then. The next one recorded has it all the
    /// same; if none comes, the stream is restarted.
    fn given_back(&mut self, now: i64, stamps: &[i64], picture: Option<i64>, restarted: bool) {
        if !self.kwin {
            return;
        }
        let all = self.buffers.max(2) as usize;
        let tick = self.tick().as_nanos() as i64;
        let mut behind = false;
        for &at in stamps {
            self.out.push_back((at, now + ON_ITS_WAY));
            while self.out.len() > all {
                self.out.pop_front();
            }
            // Recorded into the last free buffer; was the first one back by the next tick?
            behind |= self.out.len() == all && self.out[0].1 >= at + tick;
        }
        if behind {
            self.quiet = match restarted {
                true => (self.quiet * 2).min(QUIET_MAX),
                false => QUIET,
            };
            self.repair = Some(Instant::now() + self.quiet);
            self.missed = now;
        } else if self.repair.is_some() && picture.is_some_and(|p| p > self.missed) {
            self.repair = None;
        }
    }

    /// A picture came. The compositor's fast clock takes every redraw of every app, so an
    /// app that draws hundreds of frames a second would make the compositor (and the GPU)
    /// record all of them: then it is held to --framerate, until that has been calm.
    fn count(&mut self) {
        self.waiting = None;
        self.proven |= self.modifier.is_some();
        self.counted.0 += 1;
        let t = self.counted.1.elapsed();
        if self.modifier.is_none() || !self.kwin || t < COUNTED {
            return;
        }
        let rate = self.counted.0 as f64 / t.as_secs_f64();
        if !self.capped && rate > self.fps as f64 * 2.0 {
            log::debug!(
                "portal: {rate:.0} pictures/s; holding the compositor to {}",
                self.fps
            );
            (self.capped, self.renew) = (true, true);
        } else if self.capped {
            if t < CALM {
                return;
            }
            if rate < self.fps as f64 * 0.7 {
                (self.capped, self.renew) = (false, true);
            }
        }
        self.counted = (0, Instant::now());
    }

    /// When the alarm has something to do, if it has.
    fn due(&self) -> Option<Instant> {
        if !self.active {
            return None;
        }
        if self.renew {
            return Some(Instant::now());
        }
        let first = self.waiting.map(|t| t + FIRST_PICTURE);
        let recovery = self.recovery.map(|r| r.1);
        [first, self.repair, recovery].into_iter().flatten().min()
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    fd: OwnedFd,
    node_id: u32,
    fps: u32,
    cursor: bool,
    use_gpu: bool,
    frames: Arc<FrameQueue>,
    hub: Arc<Hub>,
    status: Arc<StreamStatus>,
    active: pw::channel::Receiver<Control>,
    ready: &std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("main loop: {e}"))?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("context: {e}"))?;
    crate::rt::keep_guard();
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|e| format!("connect: {e}"))?;
    let _core_listener = core
        .add_listener_local()
        .error({
            let frames = frames.clone();
            move |id, _seq, res, msg| {
                // id 0 is the core itself: the connection is gone.
                log::error!("portal: PipeWire error on object {id}: {msg} ({res})");
                if id == 0 {
                    frames.end(format!("portal: PipeWire connection failed: {msg}"));
                }
            }
        })
        .register();

    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "voxl",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| format!("stream: {e}"))?;

    let compositor = super::compositor::query();
    let mut devices = Vec::new();
    if use_gpu {
        match gpu::devices(compositor.gpu) {
            Ok(d) => devices = d,
            Err(e) => log::info!("portal: capturing through shared memory: {e}"),
        }
    }
    let offer = Rc::new(RefCell::new(Offer::new(fps, devices, compositor.kwin)));
    let alarm = Alarm::new()?;
    let resumed = Rc::new(Cell::new(false));
    let inbox = Arc::new(Inbox::new()?);
    let state = State {
        inbox: inbox.clone(),
        offer: offer.clone(),
        alarm: alarm.clone(),
        resumed: resumed.clone(),
        frames: frames.clone(),
        hub,
        status: status.clone(),
        info: Default::default(),
        have_format: false,
        cursor,
        cursor_serial: 0,
        last_cursor: None,
        streaming: false,
        lost: false,
        seq: None,
        sent_layout: None,
    };
    let state = Rc::new(RefCell::new(state));
    let shared = state.clone();
    let _inbox = mainloop
        .loop_()
        .add_io(InboxFd(inbox.clone()), IoFlags::IN, {
            let (stream, state) = (stream.clone(), state.clone());
            move |_: &mut InboxFd| {
                let st = &mut *state.borrow_mut();
                // Buffers of the stream, on its loop's thread.
                unsafe { process(&stream, st) };
                let due = st.offer.borrow().due();
                due.inspect(|&at| st.alarm.set(at));
            }
        });
    // On the data thread (RT_PROCESS); nothing else may be touched there.
    let _buffers = stream
        .add_local_listener_with_user_data(inbox)
        .process(|stream, inbox| unsafe { inbox.fill(stream) })
        .register()
        .map_err(|e| format!("listener: {e}"))?;
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(|_, st, old, new| {
            let st = &mut *st.borrow_mut();
            log::debug!("portal: stream {old:?} -> {new:?}");
            match new {
                pw::stream::StreamState::Error(e) => {
                    let why = format!("the screen cast stream failed: {e}");
                    if st.offer.borrow_mut().failed_early(&why) {
                        return st.alarm.set(Instant::now());
                    }
                    log::error!("portal: {why}");
                    st.frames.end(format!("portal: {why}"));
                }
                pw::stream::StreamState::Unconnected if st.streaming => {
                    log::error!("portal: the screen cast stream was disconnected");
                    st.frames
                        .end("portal: the screen cast stream was disconnected".into());
                }
                pw::stream::StreamState::Streaming => {
                    st.streaming = true;
                    let mut o = st.offer.borrow_mut();
                    if o.modifier.is_some() {
                        o.waiting = Some(Instant::now());
                    }
                    let due = o.due();
                    drop(o);
                    due.inspect(|&at| st.alarm.set(at));
                }
                _ => {}
            }
        })
        .param_changed(|stream, st, id, param| {
            let st = &mut *st.borrow_mut();
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if st.info.parse(param).is_err() {
                log::warn!("portal: can't parse the stream format");
                return;
            }
            st.have_format = true;
            st.sent_layout = None;
            let layout = param.as_object().ok().and_then(|o| {
                let key = spa::param::format::FormatProperties::VideoModifier;
                o.find_prop(Id(key.as_raw())).map(|p| p.flags())
            });
            let picked = layout.is_some_and(|f| !f.contains(DONT_FIXATE));
            {
                let mut o = st.offer.borrow_mut();
                o.modifier = layout.map(|_| st.info.modifier());
                o.picked = picked;
                o.buffers = 0;
                o.out.clear();
                // Pictures have to follow, also if the stream never gets to run.
                o.waiting = layout.map(|_| Instant::now());
                o.settled();
                o.counted = (0, Instant::now());
                match &mut o.gpu {
                    Some(g) if layout.is_some() => g.forget(None),
                    g => *g = None,
                }
                if picked {
                    if let Err(e) = o.gpu().map(|_| ()) {
                        o.gpu_failed(&e);
                        st.alarm.set(Instant::now());
                    }
                }
                o.due().inspect(|&at| st.alarm.set(at));
            }
            let i = st.info;
            st.status.negotiated(i.size().width, i.size().height);
            // Several layouts still: the compositor comes back with one.
            let level = match picked || layout.is_none() {
                true => log::Level::Info,
                false => log::Level::Debug,
            };
            let most = match i.max_framerate() {
                f if f.num == 0 => "any rate".into(),
                f => format!("at most {:.1} fps", f.num as f64 / f.denom.max(1) as f64),
            };
            log::log!(
                level,
                "portal: stream format {:?} {}x{} in {}, {most}",
                i.format(),
                i.size().width,
                i.size().height,
                match layout {
                    Some(_) => "DMA-BUFs",
                    None => "shared memory",
                },
            );
            let header = std::mem::size_of::<spa_sys::spa_meta_header>() as i32;
            let pods = [
                // The 4 KWin has at most, or as many as another compositor does.
                buffers_pod(layout.is_some(), 4),
                buffers_pod(layout.is_some(), 2),
                meta_pod(spa_sys::SPA_META_Header, header, header, header),
                meta_pod(
                    spa_sys::SPA_META_VideoDamage,
                    DAMAGE_MAX as i32,
                    REGION as i32,
                    DAMAGE_MAX as i32,
                ),
                meta_pod(
                    spa_sys::SPA_META_Cursor,
                    (CURSOR_HEADER + 64 * 64 * 4) as i32,
                    CURSOR_HEADER as i32,
                    CURSOR_MAX as i32,
                ),
            ];
            let mut params: Vec<&Pod> = pods.iter().filter_map(|p| Pod::from_bytes(p)).collect();
            if let Err(e) = stream.update_params(&mut params) {
                log::warn!("portal: stream buffer parameters: {e}");
            }
        })
        .add_buffer(|_, st, b| {
            let st = st.borrow();
            st.inbox.add(b);
            st.offer.borrow_mut().buffers += 1;
        })
        .remove_buffer(|_, st, b| {
            let st = st.borrow();
            st.inbox.remove(b);
            let mut o = st.offer.borrow_mut();
            o.buffers = o.buffers.saturating_sub(1);
            if let Some(g) = &mut o.gpu {
                g.forget(Some(b as usize));
            }
        })
        .register()
        .map_err(|e| format!("listener: {e}"))?;

    let connect = move |stream: &pw::stream::Stream, formats: Vec<Vec<u8>>| {
        let mut params: Vec<&Pod> = formats.iter().filter_map(|f| Pod::from_bytes(f)).collect();
        stream.connect(
            spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
    };
    let formats = offer.borrow().formats(false);
    connect(&stream, formats).map_err(|e| format!("stream connect: {e}"))?;
    if !offer.borrow().devices.is_empty() {
        // The compositor may not manage to settle on a layout at all.
        let now = Instant::now();
        offer.borrow_mut().waiting = Some(now);
        alarm.set(now + FIRST_PICTURE);
    }
    // None of these run inside one another: the stream's callbacks come from the loop.
    let renegotiate = |stream: &pw::stream::Stream, formats: Vec<Vec<u8>>| {
        let mut pods: Vec<&Pod> = formats.iter().filter_map(|f| Pod::from_bytes(f)).collect();
        stream.update_params(&mut pods)
    };
    let _switch = active.attach(mainloop.loop_(), {
        let (stream, resumed) = (stream.clone(), resumed.clone());
        let (offer, alarm, frames) = (offer.clone(), alarm.clone(), frames.clone());
        move |ctl| {
            let on = match ctl {
                Control::Active(on) => on,
                Control::Size(w, h) => {
                    log::info!("portal: asking the compositor for {w}x{h} frames");
                    offer.borrow_mut().size = Some((w, h));
                    let formats = offer.borrow().formats(false);
                    // On failure the old format stays; screen.rs asks again on the next
                    // resize, as the negotiated size (`StreamStatus`) didn't change.
                    if let Err(e) = renegotiate(&stream, formats) {
                        log::warn!("portal: can't renegotiate the stream size: {e}");
                    }
                    return;
                }
                Control::Read(want) => {
                    read_rows(&mut offer.borrow_mut(), &frames, want);
                    let due = offer.borrow().due();
                    due.inspect(|&at| alarm.set(at));
                    return;
                }
            };
            if on && offer.borrow_mut().retry_gpu() {
                let formats = offer.borrow().formats(false);
                if let Err(e) = renegotiate(&stream, formats) {
                    log::warn!("portal: can't renegotiate the stream: {e}");
                }
            }
            if let Err(e) = stream.set_active(on) {
                log::warn!(
                    "portal: can't {} the stream: {e}",
                    if on { "resume" } else { "pause" }
                );
                status.active_failed(on);
                return;
            }
            let mut o = offer.borrow_mut();
            o.active = on;
            // The picture a resume starts with has whatever was missed.
            (o.repair, o.waiting) = (None, None);
            o.counted = (0, Instant::now());
            if let Some(r) = &mut o.recovery {
                // The pause doesn't count.
                r.1 = r.1.max(Instant::now() + FIRST_PICTURE);
            }
            if on {
                resumed.set(true);
                o.due().inspect(|&at| alarm.set(at));
            }
        }
    });
    let _alarm = mainloop.loop_().add_io(alarm.clone(), IoFlags::IN, {
        let stream = stream.clone();
        move |alarm: &mut Alarm| {
            alarm.drain();
            let mut o = offer.borrow_mut();
            let due = o.due();
            let now = Instant::now();
            match due {
                Some(at) if at > now => return alarm.set(at),
                None => return,
                _ => {}
            }
            if o.waiting.is_some_and(|t| t + FIRST_PICTURE <= now) {
                o.gpu_failed("no picture came");
            }
            let Ok(anew) = o.recover(now) else {
                log::error!("portal: the screen cast stream doesn't come back");
                return frames.end("portal: the screen cast stream doesn't come back".into());
            };
            let same_size = !o.fallen;
            let formats = std::mem::take(&mut o.renew).then(|| o.formats(same_size));
            (o.repair, o.waiting) = (None, None);
            // Until the stream has settled.
            o.due().inspect(|&at| alarm.set(at));
            drop(o);
            // A restarted stream begins with a picture of the whole screen; capture.rs
            // works out what in it is new.
            resumed.set(true);
            if anew {
                log::warn!("portal: connecting the screen cast stream again");
                {
                    // Its going away now is no failure.
                    let mut st = shared.borrow_mut();
                    (st.streaming, st.have_format, st.seq) = (false, false, None);
                }
                let formats = offer.borrow().formats(false);
                let again = stream.disconnect().and_then(|_| connect(&stream, formats));
                if let Err(e) = again {
                    log::warn!("portal: can't connect the stream again: {e}");
                }
                return;
            }
            if let Some(f) = formats {
                if let Err(e) = renegotiate(&stream, f) {
                    log::warn!("portal: can't renegotiate the stream: {e}");
                }
            } else {
                log::debug!("portal: a picture may be missing; asking for a whole one");
            }
            if let Err(e) = stream
                .set_active(false)
                .and_then(|_| stream.set_active(true))
            {
                log::warn!("portal: can't restart the stream: {e}");
                let mut o = offer.borrow_mut();
                let n = o.recovery.map_or(0, |r| r.0);
                let at = Instant::now() + QUIET_MAX;
                (o.recovery, o.reconnect) = (Some((n, at)), true);
                alarm.set(at);
            }
        }
    });
    // The first hop of a frame; process() runs on this thread.
    crate::rt::promote_named("data-loop");
    crate::rt::promote();
    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}

/// Buffers PipeWire's data thread has taken, for the stream's own.
struct Inbox {
    buffers: Mutex<Buffers>,
    /// Readable while there are some.
    event: OwnedFd,
}

struct Buffers {
    waiting: VecDeque<*mut pw::sys::pw_buffer>,
    /// Those the stream has now: one that is going away must not be passed on any more.
    live: Vec<*mut pw::sys::pw_buffer>,
}

// The buffers belong to the stream: they are only used on its thread, which also hears
// first of one that goes away (`remove`).
unsafe impl Send for Buffers {}

impl Inbox {
    fn new() -> Result<Self, String> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!("eventfd: {}", std::io::Error::last_os_error()));
        }
        Ok(Inbox {
            buffers: Mutex::new(Buffers {
                // More than a stream has, so the data thread never allocates.
                waiting: VecDeque::with_capacity(64),
                live: Vec::new(),
            }),
            // A new descriptor that nothing else owns.
            event: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    /// On the data thread: takes every buffer waiting.
    unsafe fn fill(&self, stream: &pw::stream::Stream) {
        let raw = stream.as_raw_ptr();
        let mut buffers = self.buffers.lock();
        loop {
            let b = pw::sys::pw_stream_dequeue_buffer(raw);
            if b.is_null() {
                break;
            }
            if buffers.live.contains(&b) {
                buffers.waiting.push_back(b);
            }
        }
        drop(buffers);
        let _ = nix::unistd::write(&self.event, &1u64.to_ne_bytes());
    }

    fn take(&self) -> Vec<*mut pw::sys::pw_buffer> {
        let _ = nix::unistd::read(&self.event, &mut [0u8; 8]);
        self.buffers.lock().waiting.drain(..).collect()
    }

    fn add(&self, b: *mut pw::sys::pw_buffer) {
        self.buffers.lock().live.push(b);
    }

    fn remove(&self, b: *mut pw::sys::pw_buffer) {
        let mut buffers = self.buffers.lock();
        buffers.live.retain(|&x| x != b);
        buffers.waiting.retain(|&x| x != b);
    }
}

struct InboxFd(Arc<Inbox>);

impl AsRawFd for InboxFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0.event.as_raw_fd()
    }
}

/// Metadata sizes asked for in `param_changed`; a block claiming more is not read.
const REGION: usize = std::mem::size_of::<spa_sys::spa_meta_region>();
const DAMAGE_MAX: usize = REGION * 16;
const CURSOR_HEADER: usize = std::mem::size_of::<spa_sys::spa_meta_cursor>()
    + std::mem::size_of::<spa_sys::spa_meta_bitmap>();
const CURSOR_MAX: usize = CURSOR_HEADER + 256 * 256 * 4;
/// Largest cursor bitmap published to clients.
const CURSOR_SIDE_MAX: u32 = 1024;

/// Leaves the picking of one of several layouts to the compositor.
const DONT_FIXATE: spa::pod::PodPropFlags =
    spa::pod::PodPropFlags::from_bits_retain(spa_sys::SPA_POD_PROP_FLAG_DONT_FIXATE);

/// What one buffer carried.
#[derive(Default)]
struct Meta {
    /// None: the buffer has no damage metadata (everything changed).
    damage: Option<Vec<Rect>>,
    /// The chunk holds a complete picture (not a cursor-only update).
    pixels: bool,
    /// When the compositor recorded it (CLOCK_MONOTONIC, ns); 0 if it didn't say.
    pts: i64,
}

/// Rows of the last frame taken in on the GPU, with the frame capture.rs hasn't taken yet:
/// its changes are in them. Nothing if there is no such frame of that size (any more).
fn read_rows(o: &mut Offer, frames: &FrameQueue, want: Read) {
    let rows = |g: &mut gpu::Gpu| g.read_rows(want.size, want.y0, want.y1);
    let data = match o.gpu.as_mut().map(rows) {
        Some(Ok(data)) => data,
        Some(Err(e)) => {
            o.gpu_failed(&e);
            None
        }
        None => None,
    };
    want.answer(data, frames);
}

fn monotonic_ns() -> i64 {
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as i64 * 1_000_000_000 + t.tv_nsec as i64
}

/// Takes every buffer waiting, copies the newest picture, merges the damage of all of
/// them, and gives the buffers back. The helpers below read buffers dequeued here, which
/// stay valid until they are queued again.
unsafe fn process(stream: &pw::stream::Stream, st: &mut State) {
    let raw = stream.as_raw_ptr();
    let taken = st.inbox.take();
    let mut damage: Option<Vec<Rect>> = Some(Vec::new());
    let mut newest = None;
    let mut stamps = Vec::new();
    let mut picture = None;
    let restarted = st.resumed.get();
    for &b in &taken {
        let m = read_buffer(st, b);
        if m.pts > 0 {
            stamps.push(m.pts);
        }
        if m.pixels {
            picture = Some(m.pts);
            st.offer.borrow_mut().count();
            damage = match (damage, m.damage) {
                (Some(mut a), Some(d)) => {
                    a.extend(d);
                    Some(a)
                }
                _ => None,
            };
            newest = Some(b);
        }
    }
    if let Some(b) = newest {
        if !copy_frame(st, b, damage) {
            // The picture was dropped, and with it the damage of every buffer merged into
            // it: the next frame must count as changing everywhere.
            st.lost = true;
        }
    }
    for b in taken {
        pw::sys::pw_stream_queue_buffer(raw, b);
    }
    if !stamps.is_empty() {
        let now = monotonic_ns();
        let mut o = st.offer.borrow_mut();
        o.given_back(now, &stamps, picture, restarted);
    }
}

/// A metadata block's bytes; None if the buffer has none, or one bigger than was asked
/// for (`max`).
unsafe fn meta_bytes<'a>(sb: *mut spa_sys::spa_buffer, kind: u32, max: usize) -> Option<&'a [u8]> {
    let m = spa_sys::spa_buffer_find_meta(sb, kind);
    if m.is_null() || (*m).data.is_null() {
        return None;
    }
    let size = (*m).size as usize;
    if size > max {
        log::debug!("portal: metadata {kind} of {size} bytes (asked for at most {max}); ignored");
        return None;
    }
    Some(std::slice::from_raw_parts((*m).data as *const u8, size))
}

/// The buffer's first data plane and its chunk, if it has them.
unsafe fn plane<'a>(
    sb: *mut spa_sys::spa_buffer,
) -> Option<(&'a spa_sys::spa_data, &'a spa_sys::spa_chunk)> {
    if sb.is_null() || (*sb).n_datas == 0 || (*sb).datas.is_null() {
        return None;
    }
    let d = &*(*sb).datas;
    if d.chunk.is_null() {
        return None;
    }
    Some((d, &*d.chunk))
}

/// Reads a buffer's metadata, publishing a new cursor shape.
unsafe fn read_buffer(st: &mut State, pwb: *mut pw::sys::pw_buffer) -> Meta {
    let sb = (*pwb).buffer;
    let Some((_, chunk)) = plane(sb) else {
        return Meta::default();
    };
    if st.cursor {
        if let Some(c) = meta_bytes(sb, spa_sys::SPA_META_Cursor, CURSOR_MAX).and_then(parse_cursor)
        {
            publish_cursor(st, c);
        }
    }
    let h = spa_sys::spa_buffer_find_meta_data(
        sb,
        spa_sys::SPA_META_Header,
        std::mem::size_of::<spa_sys::spa_meta_header>(),
    ) as *const spa_sys::spa_meta_header;
    let mut meta = Meta::default();
    if !h.is_null() {
        if (*h).flags & spa_sys::SPA_META_HEADER_FLAG_CORRUPTED != 0 {
            return meta;
        }
        meta.pts = (*h).pts;
        let seq = (*h).seq;
        // A buffer that never got here had changes of its own: take everything as changed.
        // (Not every compositor numbers its buffers.)
        if st.seq.is_some_and(|last| last > 0 && seq > last + 1) {
            log::debug!("portal: {} buffers dropped", seq - st.seq.unwrap_or(0) - 1);
            st.lost = true;
        }
        st.seq = Some(seq);
    }
    if chunk.size == 0 || chunk.flags & spa_sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 {
        // A cursor-only update (metadata cursor mode): no new pixels.
        return meta;
    }
    meta.damage = meta_bytes(sb, spa_sys::SPA_META_VideoDamage, DAMAGE_MAX).map(parse_damage);
    meta.pixels = true;
    meta
}

/// A `T` read from `block` at `off`, if it lies wholly inside it.
fn read_at<T: Copy>(block: &[u8], off: usize) -> Option<T> {
    let end = off.checked_add(std::mem::size_of::<T>())?;
    let bytes = block.get(off..end)?;
    // In bounds (just checked); the block has no alignment guarantee.
    Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<T>()) })
}

/// SPA_META_VideoDamage: an array of regions, ending at the first empty one or the end
/// of the block.
fn parse_damage(block: &[u8]) -> Vec<Rect> {
    (0..block.len() / REGION)
        .map_while(|k| read_at::<spa_sys::spa_meta_region>(block, k * REGION))
        .take_while(|r| r.region.size.width != 0 && r.region.size.height != 0)
        .map(|r| Rect {
            x: r.region.position.x,
            y: r.region.position.y,
            w: r.region.size.width,
            h: r.region.size.height,
        })
        .collect()
}

/// Where a frame's pixels are in a buffer's memory: `(offset, stride, bytes to copy)`,
/// the bytes being at least every row of `h` rows of `w` BGRx pixels. Err if the chunk
/// doesn't hold a whole frame (its valid bytes, `size` from `offset`, are what count,
/// not the size of the memory).
fn frame_layout(
    w: u32,
    h: u32,
    maxsize: u32,
    offset: u32,
    size: u32,
    stride: i32,
) -> Result<(usize, usize, usize), String> {
    if w == 0 || h == 0 || maxsize == 0 {
        return Err(format!("empty frame or buffer ({w}x{h}, {maxsize} bytes)"));
    }
    let row = (w as usize).checked_mul(4).ok_or("frame too wide")?;
    let stride = match stride {
        0 => row,
        s if s > 0 && s as usize >= row => s as usize,
        s => return Err(format!("stride {s} for rows of {row} bytes")),
    };
    let need = stride
        .checked_mul(h as usize - 1)
        .and_then(|n| n.checked_add(row))
        .ok_or("frame too big")?;
    let len = stride.checked_mul(h as usize).ok_or("frame too big")?;
    // As spa_chunk says: the offset is taken modulo the memory's size, and the valid
    // size clamped to what is left of it.
    let offset = (offset % maxsize) as usize;
    let valid = (size as usize).min(maxsize as usize - offset);
    if valid < need {
        return Err(format!(
            "short buffer ({valid} bytes for {w}x{h}, stride {stride})"
        ));
    }
    Ok((offset, stride, valid.min(len)))
}

/// The rows to take when damage is localized: only those are copied or converted, avoiding
/// a full-screen 16-33 MB memcpy for small desktop updates (typing, cursor blink, small
/// animations). None: the whole frame.
fn band_range(
    st: &State,
    layout: (u32, u32, usize),
    resumed: bool,
    damage: Option<&[Rect]>,
) -> Option<(u32, u32)> {
    let (w, h, _) = layout;
    let rects = damage.filter(|_| st.sent_layout == Some(layout) && !resumed)?;
    let mut range: Option<(u32, u32)> = None;
    for r in rects {
        let top = r.y.clamp(0, h as i32) as u32;
        let bot = (r.y as i64 + r.h as i64).clamp(0, h as i64) as u32;
        if bot > top {
            range = Some(match range {
                Some((a, b)) => (a.min(top), b.max(bot)),
                None => (top, bot),
            });
        }
    }
    let (mut y0, mut y1) = range.unwrap_or((0, 0));
    match st.frames.pending_band(w, h) {
        PendingBand::None => {}
        PendingBand::Band(oy0, oy1) => {
            if y1 <= y0 {
                (y0, y1) = (oy0, oy1);
            } else if oy1 > oy0 {
                y0 = y0.min(oy0);
                y1 = y1.max(oy1);
            }
        }
        PendingBand::Full => return None,
    }
    ((y1 - y0) * 2 < h).then_some((y0, y1))
}

/// Converts a DMA-BUF picture and queues it as I420; false if it was dropped.
fn convert_frame(
    st: &mut State,
    buffer: &gpu::Buffer,
    w: u32,
    h: u32,
    damage: Option<Vec<Rect>>,
) -> bool {
    let lost = std::mem::take(&mut st.lost);
    let resumed = st.resumed.get();
    let damage = damage.filter(|_| !lost);
    let even = h & !1;
    let band = band_range(st, (w, h, 0), resumed, damage.as_deref())
        .map(|(a, b)| (a & !1, b.next_multiple_of(2).min(even)))
        .filter(|(a, b)| a <= b);
    let mut data = match band {
        Some(_) => st.frames.band_buffer(0),
        None => st.frames.buffer(0),
    };
    let (y0, y1) = band.unwrap_or((0, even));
    let mut offer = st.offer.borrow_mut();
    let done = offer
        .gpu()
        .and_then(|g| g.convert(buffer, w, h, y0 as usize, y1 as usize, &mut data));
    if let Err(e) = done {
        offer.gpu_failed(&e);
        return false;
    }
    drop(offer);
    st.resumed.set(false);
    if band.is_none() {
        st.sent_layout = Some((w, h, 0));
    }
    st.frames.push(Frame {
        width: w,
        height: h,
        stride: 0,
        data,
        band,
        damage,
        resumed,
    });
    true
}

/// Copies the picture out; false if it was dropped.
unsafe fn copy_frame(
    st: &mut State,
    pwb: *mut pw::sys::pw_buffer,
    damage: Option<Vec<Rect>>,
) -> bool {
    if !st.have_format {
        return false;
    }
    let Some((d, chunk)) = plane((*pwb).buffer) else {
        return false;
    };
    let (w, h) = (st.info.size().width, st.info.size().height);
    let modifier = st.offer.borrow().modifier;
    if let Some(modifier) = modifier {
        let sb = (*pwb).buffer;
        let datas = std::slice::from_raw_parts((*sb).datas, (*sb).n_datas as usize);
        let planes = datas
            .iter()
            .take_while(|d| d.type_ == spa_sys::SPA_DATA_DmaBuf && !d.chunk.is_null())
            .take(gpu::PLANES)
            .map(|d| (d.fd as i32, (*d.chunk).offset, (*d.chunk).stride));
        let buffer = gpu::Buffer {
            id: pwb as usize,
            planes: planes.collect(),
            modifier,
            alpha: st.info.format() == spa::param::video::VideoFormat::BGRA,
        };
        return convert_frame(st, &buffer, w, h, damage);
    }
    if d.data.is_null() {
        // Not mappable: nothing we can read.
        return false;
    }
    let (offset, stride, n) =
        match frame_layout(w, h, d.maxsize, chunk.offset, chunk.size, chunk.stride) {
            Ok(l) => l,
            Err(e) => {
                log::warn!("portal: {e}; frame dropped");
                return false;
            }
        };
    let src = std::slice::from_raw_parts((d.data as *const u8).add(offset), n);
    let lost = std::mem::take(&mut st.lost);
    let resumed = st.resumed.replace(false);
    let damage = damage.filter(|_| !lost);
    let band_range = band_range(st, (w, h, stride), resumed, damage.as_deref());
    let (data, band) = if let Some((y0, y1)) = band_range {
        let rows = (y1 - y0) as usize;
        let mut data = st.frames.band_buffer(rows * stride);
        if rows > 0 {
            let start = y0 as usize * stride;
            let end = (y1 as usize * stride).min(n);
            if end > start {
                data[..end - start].copy_from_slice(&src[start..end]);
            }
        }
        (data, Some((y0, y1)))
    } else {
        let mut data = st.frames.buffer(stride * h as usize);
        data[..n].copy_from_slice(src);
        st.sent_layout = Some((w, h, stride));
        (data, None)
    };
    st.frames.push(Frame {
        width: w,
        height: h,
        stride,
        data,
        band,
        damage,
        resumed,
    });
    true
}

/// A cursor shape from SPA_META_Cursor: size, hotspot and straight-alpha RGBA.
fn parse_cursor(block: &[u8]) -> Option<CursorShape> {
    let c: spa_sys::spa_meta_cursor = read_at(block, 0)?;
    let at = c.bitmap_offset as usize;
    if c.id == 0 || at < std::mem::size_of::<spa_sys::spa_meta_cursor>() {
        return None;
    }
    let bm: spa_sys::spa_meta_bitmap = read_at(block, at)?;
    let (bw, bh) = (bm.size.width, bm.size.height);
    if bm.format == 0
        || bw == 0
        || bh == 0
        || bw > CURSOR_SIDE_MAX
        || bh > CURSOR_SIDE_MAX
        // An offset of 0 means no image (an invisible cursor); otherwise the pixels
        // follow the bitmap header.
        || (bm.offset as usize) < std::mem::size_of::<spa_sys::spa_meta_bitmap>()
    {
        return None;
    }
    let Some(order) = rgba_order(bm.format) else {
        log::debug!("portal: cursor bitmap format {} not handled", bm.format);
        return None;
    };
    let row = bw as usize * 4;
    let stride = match bm.stride {
        0 => row,
        s if s > 0 && s as usize >= row => s as usize,
        _ => return None,
    };
    let start = at.checked_add(bm.offset as usize)?;
    let need = stride.checked_mul(bh as usize - 1)?.checked_add(row)?;
    let px = block.get(start..start.checked_add(need)?)?;
    let mut rgba = Vec::with_capacity(row * bh as usize);
    for y in 0..bh as usize {
        for p in px[y * stride..][..row].chunks_exact(4) {
            rgba.extend_from_slice(&[p[order[0]], p[order[1]], p[order[2]], p[order[3]]]);
        }
    }
    unpremultiply(&mut rgba);
    let hot = (
        c.hotspot.x.clamp(0, bw as i32 - 1) as u32,
        c.hotspot.y.clamp(0, bh as i32 - 1) as u32,
    );
    Some((bw, bh, hot, rgba))
}

/// Sends a cursor shape to clients, unless it is the one they have.
fn publish_cursor(st: &mut State, c: CursorShape) {
    if st.last_cursor.as_ref() == Some(&c) {
        return;
    }
    let (bw, bh, hot, rgba) = c;
    st.cursor_serial = st.cursor_serial.wrapping_add(1);
    st.last_cursor = Some((bw, bh, hot, rgba.clone()));
    crate::desktop::publish_cursor(
        &st.hub,
        &crate::desktop::Cursor {
            width: bw as u16,
            height: bh as u16,
            xhot: hot.0 as u16,
            yhot: hot.1 as u16,
            serial: st.cursor_serial,
            rgba,
        },
    );
}

/// Byte positions of R, G, B and A in a pixel of this SPA video format.
fn rgba_order(format: u32) -> Option<[usize; 4]> {
    Some(match format {
        spa_sys::SPA_VIDEO_FORMAT_RGBA => [0, 1, 2, 3],
        spa_sys::SPA_VIDEO_FORMAT_BGRA => [2, 1, 0, 3],
        spa_sys::SPA_VIDEO_FORMAT_ARGB => [1, 2, 3, 0],
        spa_sys::SPA_VIDEO_FORMAT_ABGR => [3, 2, 1, 0],
        _ => return None,
    })
}

/// Compositors hand over premultiplied cursors; clients want straight alpha. A bitmap
/// with a colour brighter than its alpha can't be premultiplied and is left alone.
fn unpremultiply(rgba: &mut [u8]) {
    let premultiplied = rgba
        .chunks_exact(4)
        .all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
    if !premultiplied {
        return;
    }
    for p in rgba.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(kwin: bool, dmabuf: bool) -> Offer {
        let mut o = Offer::new(144, Vec::new(), kwin);
        o.modifier = dmabuf.then_some(7);
        o.picked = dmabuf;
        o.buffers = 4;
        o
    }

    #[test]
    fn a_failed_stream_is_brought_back_a_few_times() {
        let mut o = offer(true, true);
        o.gpu_failed("test");
        // It is asked for shared memory at once, then connected anew, then given up.
        let mut now = Instant::now();
        let mut tries = Vec::new();
        while let Ok(anew) = o.recover(now) {
            tries.push(anew);
            assert_eq!(o.recover(now), Ok(false), "not before it had time");
            o.settled();
            assert!(o.recovery.is_some(), "still DMA-BUFs");
            now += FIRST_PICTURE;
        }
        assert_eq!(tries, [false, true, true]);
        // Shared memory settles it.
        let mut o = offer(true, true);
        o.gpu_failed("test");
        assert_eq!(o.recover(Instant::now()), Ok(false));
        o.modifier = None;
        o.settled();
        assert_eq!(o.recover(now), Ok(false));
        assert!(o.recovery.is_none());
    }

    #[test]
    fn a_stream_that_fails_early_is_connected_again_once() {
        // Shared memory was all that was offered, or a picture came: a real failure.
        assert!(!offer(true, false).failed_early("test"));
        let mut o = offer(true, true);
        o.count();
        assert!(o.proven && !o.failed_early("test"));
    }

    #[test]
    fn only_kwin_with_dmabufs_gets_the_fast_clock() {
        assert_eq!(offer(true, true).tick(), Duration::from_millis(1));
        for (kwin, dmabuf) in [(true, false), (false, true), (false, false)] {
            let ms = offer(kwin, dmabuf).tick().as_secs_f64() * 1000.0;
            assert!((ms - 6.94).abs() < 0.01, "{ms}");
        }
        // DMA-BUFs in the running layout, then shared memory; only that once they failed.
        let mut o = offer(true, true);
        assert_eq!(o.formats(true).len(), 2);
        o.gpu_failed("test");
        assert_eq!((o.formats(true).len(), o.formats(false).len()), (1, 1));
        assert!(o.renew && o.gpu().is_err() && o.due().is_some());
    }

    #[test]
    fn a_dropped_picture_is_asked_for_once_it_is_quiet() {
        const MS: i64 = 1_000_000;
        let mut o = offer(true, true);
        // Slow, but one at a time: KWin always had a free buffer.
        for t in 0..10 {
            o.given_back((t * 10 + 9) * MS, &[t * 10 * MS], Some(t * 10 * MS), false);
        }
        assert!(o.repair.is_none() && o.due().is_none());
        // The first of four (cursor-only updates count too) was back in time...
        o.given_back(200 * MS, &[200 * MS], None, false);
        o.given_back(203 * MS, &[201 * MS, 202 * MS, 203 * MS], None, false);
        assert!(o.repair.is_none());
        // ...and here it wasn't, so the tick at 304 may have found none free.
        o.given_back(305 * MS, &[300 * MS], Some(300 * MS), false);
        o.given_back(306 * MS, &[301 * MS, 302 * MS, 303 * MS], None, false);
        assert!(o.repair.is_some());
        // A cursor update doesn't have the picture, nor one recorded before; a later has.
        o.given_back(307 * MS, &[307 * MS], None, false);
        assert!(o.repair.is_some());
        o.given_back(308 * MS, &[308 * MS], Some(308 * MS), false);
        assert!(o.repair.is_none());
        // While even the restarted stream is behind, it is asked less often.
        for t in 4..14 {
            let t = t * 100;
            let stamps = [t * MS, (t + 1) * MS, (t + 2) * MS, (t + 3) * MS];
            o.given_back((t + 9) * MS, &stamps, Some(t * MS), true);
        }
        assert_eq!(o.quiet, QUIET_MAX);
        // Paused: nothing to do.
        o.active = false;
        assert!(o.due().is_none());
    }

    #[test]
    fn an_app_drawing_flat_out_is_held_to_the_frame_rate() {
        let mut o = offer(true, true);
        let count = |o: &mut Offer, n: u32, over: Duration| {
            o.counted = (n - 1, Instant::now() - over);
            o.count();
        };
        count(&mut o, 140, COUNTED); // 280/s
        assert!(!o.capped && !o.renew);
        count(&mut o, 200, COUNTED); // 400/s
        assert!(o.capped && std::mem::take(&mut o.renew));
        assert!(o.tick() > Duration::from_millis(6));
        // Held, it still draws at full speed; then it stops.
        count(&mut o, 720, CALM);
        assert!(o.capped && !o.renew);
        count(&mut o, 100, CALM);
        assert!(!o.capped && o.renew);
    }

    #[test]
    fn the_gpu_gets_another_chance_later_but_not_forever() {
        let mut o = offer(true, true);
        for n in 1..=GPU_TRIES {
            o.gpu_failed("test");
            assert!(!o.retry_gpu(), "too soon");
            o.failed = o.failed.map(|(n, at)| (n, at - GPU_RETRY));
            assert_eq!(o.retry_gpu(), n < GPU_TRIES);
        }
        assert!(o.fallen);
    }

    #[test]
    fn cursor_alpha_is_made_straight() {
        let mut px = vec![64, 0, 32, 128, 255, 255, 255, 255, 0, 0, 0, 0];
        unpremultiply(&mut px);
        assert_eq!(px, vec![128, 0, 64, 128, 255, 255, 255, 255, 0, 0, 0, 0]);
        // Already straight: left alone.
        let mut px = vec![200, 10, 10, 100];
        unpremultiply(&mut px);
        assert_eq!(px, vec![200, 10, 10, 100]);
    }

    fn put<T: Copy>(block: &mut Vec<u8>, off: usize, v: T) {
        let n = std::mem::size_of::<T>();
        if block.len() < off + n {
            block.resize(off + n, 0);
        }
        // `T` is one of the plain repr(C) spa structs.
        let bytes = unsafe { std::slice::from_raw_parts((&v as *const T).cast::<u8>(), n) };
        block[off..off + n].copy_from_slice(bytes);
    }

    const CUR: usize = std::mem::size_of::<spa_sys::spa_meta_cursor>();
    const BM: usize = std::mem::size_of::<spa_sys::spa_meta_bitmap>();

    /// A cursor block: header, bitmap header at `at`, `w`x`h` BGRA pixels after it.
    fn cursor_block(at: u32, w: u32, h: u32, stride: i32, pixels: usize) -> Vec<u8> {
        let mut b = Vec::new();
        put(
            &mut b,
            0,
            spa_sys::spa_meta_cursor {
                id: 1,
                flags: 0,
                position: spa_sys::spa_point { x: 0, y: 0 },
                hotspot: spa_sys::spa_point { x: 1, y: 99 },
                bitmap_offset: at,
            },
        );
        put(
            &mut b,
            at as usize,
            spa_sys::spa_meta_bitmap {
                format: spa_sys::SPA_VIDEO_FORMAT_BGRA,
                size: spa_sys::spa_rectangle {
                    width: w,
                    height: h,
                },
                stride,
                offset: BM as u32,
            },
        );
        b.resize(at as usize + BM + pixels, 0xff);
        b
    }

    #[test]
    fn cursor_metadata_is_bounds_checked() {
        // A good 2x2 cursor.
        let b = cursor_block(CUR as u32, 2, 2, 8, 16);
        let (w, h, hot, rgba) = parse_cursor(&b).unwrap();
        assert_eq!((w, h, hot, rgba.len()), (2, 2, (1, 1), 16));
        // One pixel byte short.
        assert!(parse_cursor(&b[..b.len() - 1]).is_none());
        // The bitmap header past the end of the block, or straddling it.
        let mut far = cursor_block(CUR as u32, 2, 2, 8, 16);
        put(
            &mut far,
            0,
            spa_sys::spa_meta_cursor {
                id: 1,
                flags: 0,
                position: spa_sys::spa_point { x: 0, y: 0 },
                hotspot: spa_sys::spa_point { x: 0, y: 0 },
                bitmap_offset: u32::MAX,
            },
        );
        assert!(parse_cursor(&far).is_none());
        assert!(parse_cursor(&b[..CUR + BM - 1]).is_none());
        // A header shorter than spa_meta_cursor.
        assert!(parse_cursor(&b[..CUR - 1]).is_none());
        // Sizes and strides that would overflow or read past the block.
        assert!(parse_cursor(&cursor_block(CUR as u32, 1024, 1024, i32::MAX, 16)).is_none());
        assert!(parse_cursor(&cursor_block(CUR as u32, 2, 2, -8, 16)).is_none());
        assert!(parse_cursor(&cursor_block(CUR as u32, 2, 2, 4, 16)).is_none());
        assert!(parse_cursor(&cursor_block(CUR as u32, 5000, 2, 0, 16)).is_none());
        // No image (offset 0) is not read as pixels.
        let mut none = cursor_block(CUR as u32, 2, 2, 8, 16);
        put(&mut none, CUR + 16, 0u32);
        assert!(parse_cursor(&none).is_none());
        // An unaligned bitmap header is fine.
        assert!(parse_cursor(&cursor_block(CUR as u32 + 3, 2, 2, 0, 16)).is_some());
    }

    #[test]
    fn damage_metadata_is_bounds_checked() {
        let r = |x: i32, w: u32| spa_sys::spa_meta_region {
            region: spa_sys::spa_region {
                position: spa_sys::spa_point { x, y: 0 },
                size: spa_sys::spa_rectangle {
                    width: w,
                    height: 1,
                },
            },
        };
        let mut b = Vec::new();
        put(&mut b, 0, r(1, 2));
        put(&mut b, REGION, r(5, 6));
        assert_eq!(parse_damage(&b).len(), 2);
        // A block ending inside a region: only whole regions are read.
        assert_eq!(parse_damage(&b[..REGION * 2 - 1]).len(), 1);
        assert!(parse_damage(&b[..3]).is_empty());
        // The list ends at the first empty region.
        put(&mut b, REGION, r(5, 0));
        put(&mut b, REGION * 2, r(9, 9));
        assert_eq!(
            parse_damage(&b),
            vec![Rect {
                x: 1,
                y: 0,
                w: 2,
                h: 1
            }]
        );
    }

    #[test]
    fn frame_layout_checks_the_valid_bytes() {
        // 4x2 BGRx, stride 20: 20 + 16 bytes needed, 40 copied when there.
        assert_eq!(frame_layout(4, 2, 64, 0, 40, 20), Ok((0, 20, 40)));
        assert_eq!(frame_layout(4, 2, 64, 0, 36, 20), Ok((0, 20, 36)));
        // A short chunk in a bigger buffer is dropped, not padded with stale pixels.
        assert!(frame_layout(4, 2, 4096, 0, 35, 20).is_err());
        // The offset is taken modulo the memory, the size clamped to what is left.
        assert_eq!(frame_layout(4, 2, 64, 64 + 8, 40, 20), Ok((8, 20, 40)));
        assert!(frame_layout(4, 2, 64, 30, 40, 20).is_err());
        // Strides: 0 is packed; negative or too small is dropped.
        assert_eq!(frame_layout(4, 2, 64, 0, 32, 0), Ok((0, 16, 32)));
        assert!(frame_layout(4, 2, 64, 0, 64, -16).is_err());
        assert!(frame_layout(4, 2, 64, 0, 64, 12).is_err());
        // Sizes whose arithmetic overflows, and empty ones.
        assert!(frame_layout(16384, 16384, u32::MAX, 0, u32::MAX, i32::MAX).is_err());
        assert!(frame_layout(0, 2, 64, 0, 64, 0).is_err());
        assert!(frame_layout(4, 2, 0, 0, 64, 0).is_err());
    }
}
