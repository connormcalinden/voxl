//! H.264 on an NVIDIA GPU's encoder (`--encoder=nvenc`, Linux), behind the same interface
//! as x264: I420 in, Annex B out, a keyframe when asked for, one frame in, one out.
//!
//! The driver's libraries are loaded at run time, so voxl starts without them. Pictures go
//! up through page-locked memory with CUDA, only the rows that changed.
//!
//! As with x264, a frame gets the quality asked for (the lowest QP it may use) unless it
//! would then take more than its share of the link, a VBV of one frame. NVENC's "target
//! quality" goes below that QP, for several times the bits on scrolled text.
//!
//! Calls into the driver may fail for good (a GPU reset, a driver update) or never return,
//! so a session lives on a thread that can be left behind, and video.rs replaces an
//! encoder that keeps failing.

mod api;

use crate::encoder::{Encoded, EncoderConfig, Planes};
use api::*;
use parking_lot::{Condvar, Mutex};
use std::ffi::{c_int, c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

/// How far over the CRF NVENC's QP gives a moving picture as good as x264's (superfast),
/// in no more bits.
const CRF_TO_QP: f32 = 2.0;

/// Frames of up to this many bits get a first pass, to stay within them whatever comes. It
/// takes a millisecond, which a link this slow doesn't notice.
const CAREFUL_BITS: f64 = 400_000.0;

/// The highest bitrate to declare; frames are held to their size by the VBV.
const MAX_BITRATE: f64 = 240e6;

/// How long opening a session may take, and a frame. A sleeping computer's time doesn't
/// count.
const OPEN_LIMIT: Duration = Duration::from_secs(5);
const FRAME_LIMIT: Duration = Duration::from_millis(1500);
/// How long exiting, and opening the next session, wait for one to close.
const CLOSE_LIMIT: Duration = Duration::from_secs(1);

/// A call never returned. Others may not either, so this process stays with x264.
static STUCK: AtomicBool = AtomicBool::new(false);
/// The process is exiting: no new sessions, no more frames.
static EXITING: AtomicBool = AtomicBool::new(false);
/// This process's session, from before it opens until its thread is done with it. There is
/// never a second one: driver 620.85 crashes when one of two is closed.
static SESSION: Mutex<Option<Open>> = Mutex::new(None);
static CLOSED: Condvar = Condvar::new();
/// A CUDA context for the next session. Making one and destroying one take most of the time
/// that a session does, about 130 of 160 ms, so a resize hands it on.
static SPARE: Mutex<Option<Context>> = Mutex::new(None);

struct Open {
    frames: mpsc::Sender<Message>,
    closing: bool,
}

impl Open {
    /// `keep` the context for a session that follows.
    fn close(&mut self, keep: bool) {
        self.closing = true;
        let _ = self.frames.send(Message::Close { keep });
    }

    /// Notes that the session is gone.
    fn gone() {
        *SESSION.lock() = None;
        CLOSED.notify_all();
    }
}

enum Message {
    Frame(Frame),
    Close { keep: bool },
}

/// A frame whose changed rows are in the staging buffer.
struct Frame {
    rows: (usize, usize),
    ts_ms: i64,
    force_idr: bool,
    header: usize,
    crf: f32,
    /// The most bits it should take.
    bits: f64,
}

type Reply = Result<(Encoded, Vec<u8>), String>;

/// An encoder with a session, except while nobody watches (`release`).
pub struct Encoder {
    cfg: EncoderConfig,
    worker: Option<Worker>,
    crf: f32,
    /// The most bits a keyframe should take, and any other frame.
    bits: (f64, f64),
}

/// The way to a session's thread.
struct Worker {
    frames: mpsc::Sender<Message>,
    replies: mpsc::Receiver<Reply>,
    staging: Arc<Staging>,
    /// The next frame has nothing to build on.
    fresh: bool,
    /// Another session may follow at once.
    keep: bool,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The session is this worker's: no other opens before it is gone.
        if let Some(open) = SESSION.lock().as_mut() {
            open.close(self.keep);
        }
    }
}

impl Encoder {
    /// An encoder with an open session, or an error if this machine can't encode with
    /// these settings.
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        let worker = Worker::open(cfg).inspect_err(|_| {
            // x264 takes over, which has no use for a context.
            if !STUCK.load(Ordering::Relaxed) && SESSION.lock().is_none() {
                *SPARE.lock() = None;
            }
        })?;
        Ok(Encoder {
            worker: Some(worker),
            cfg: cfg.clone(),
            crf: cfg.crf,
            bits: (f64::INFINITY, f64::INFINITY),
        })
    }

    /// Whether there is a session to close with `release`.
    pub fn is_open(&self) -> bool {
        self.worker.is_some()
    }

    /// Closes the session until the next frame, which will be a keyframe: an open one keeps
    /// the GPU from idling and takes some 250 MB of its memory.
    pub fn release(&mut self) {
        if let Some(mut w) = self.worker.take() {
            w.keep = false;
        }
    }

    /// The quality, as x264's CRF, from the next frame on.
    pub fn set_quality(&mut self, crf: f32) {
        self.crf = crf;
    }

    /// The most bits a frame should take, from the next one on; a keyframe if `key`.
    pub fn set_frame_bits(&mut self, bits: f64, key: bool) {
        *(if key {
            &mut self.bits.0
        } else {
            &mut self.bits.1
        }) = bits;
    }

    /// Encodes one picture and waits for it. Puts `header` zero bytes and Annex B in `out`.
    /// `mb_info` as for x264: only rows with a changed macroblock are looked at. The frame
    /// after an error is a keyframe.
    pub fn encode(
        &mut self,
        p: &Planes,
        ts_ms: i64,
        force_idr: bool,
        mb_info: Option<&[u8]>,
        header: usize,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        if EXITING.load(Ordering::Relaxed) {
            return Ok(Encoded::default());
        }
        if STUCK.load(Ordering::Relaxed) {
            return Err("NVENC stopped answering".into());
        }
        let worker = match &mut self.worker {
            Some(w) => w,
            none => none.insert(Worker::open(&self.cfg)?),
        };
        let force_idr = force_idr || worker.fresh;
        let (w, h) = (self.cfg.width as usize, self.cfg.height as usize);
        let rows = match mb_info.filter(|_| !force_idr) {
            Some(m) => changed_rows(m, w.div_ceil(16), h),
            None => (0, h),
        };
        // SAFETY: the session's thread only reads the buffer while it has a frame.
        unsafe { worker.staging.fill(p, w, h, rows)? };
        let _ = worker.frames.send(Message::Frame(Frame {
            rows,
            ts_ms,
            force_idr,
            header,
            crf: self.crf,
            bits: if force_idr { self.bits.0 } else { self.bits.1 },
        }));
        let reply = answer(&worker.replies, FRAME_LIMIT);
        worker.fresh = reply.is_err();
        if reply.is_err() && EXITING.load(Ordering::Relaxed) {
            return Ok(Encoded::default());
        }
        let (encoded, data) = reply?;
        *out = data;
        Ok(encoded)
    }
}

fn answer<T>(from: &mpsc::Receiver<Result<T, String>>, limit: Duration) -> Result<T, String> {
    match from.recv_timeout(limit) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            STUCK.store(true, Ordering::Relaxed);
            Err("NVENC stopped answering".into())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("the NVENC session is closed".into()),
    }
}

/// The rows of pixels from the first to the last row of macroblocks with a change.
fn changed_rows(mb_info: &[u8], cols: usize, height: usize) -> (usize, usize) {
    // X264_MBINFO_CONSTANT (1) marks an unchanged macroblock.
    let changed = |row: &[u8]| row.iter().any(|&b| b & 1 == 0);
    let first = mb_info.chunks(cols).position(changed);
    let last = mb_info.chunks(cols).rposition(changed);
    match (first, last) {
        (Some(a), Some(b)) => (a * 16, ((b + 1) * 16).min(height)),
        _ => (0, 0),
    }
}

impl Worker {
    fn open(cfg: &EncoderConfig) -> Result<Self, String> {
        if cfg.width % 2 != 0 || cfg.height % 2 != 0 {
            return Err("NVENC needs an even width and height".into());
        }
        let staging = Arc::new(Staging::new(cfg.width as usize, cfg.height as usize));
        let (frames, rx) = mpsc::channel();
        let (tx, replies) = mpsc::channel();
        {
            let mut session = SESSION.lock();
            let deadline = Instant::now() + CLOSE_LIMIT;
            loop {
                // Under the lock, so exiting sees every session.
                if EXITING.load(Ordering::Relaxed) {
                    return Err("voxl is exiting".into());
                }
                if STUCK.load(Ordering::Relaxed) {
                    return Err("it stopped answering earlier".into());
                }
                match &*session {
                    None => break,
                    Some(s) if !s.closing => return Err("another session is open".into()),
                    Some(_) => {}
                }
                if CLOSED.wait_until(&mut session, deadline).timed_out() {
                    return Err("the last session doesn't close".into());
                }
            }
            *session = Some(Open {
                frames: frames.clone(),
                closing: false,
            });
        }
        let (config, buffer) = (cfg.clone(), staging.clone());
        let spawned = std::thread::Builder::new()
            .name("nvenc".into())
            .spawn(move || {
                // Not the threads the driver starts from this one.
                crate::rt::promote();
                run(&config, &buffer, &rx, &tx);
                drop(tx);
                Open::gone();
            });
        if let Err(e) = spawned {
            Open::gone();
            return Err(e.to_string());
        }
        let worker = Worker {
            frames,
            replies,
            staging,
            fresh: true,
            keep: true,
        };
        answer(&worker.replies, OPEN_LIMIT)?;
        Ok(worker)
    }
}

/// A session's thread: opens it, encodes, closes it.
fn run(
    cfg: &EncoderConfig,
    staging: &Staging,
    frames: &mpsc::Receiver<Message>,
    replies: &mpsc::Sender<Reply>,
) {
    let spare = SPARE.lock().take();
    let reused = spare.is_some();
    let opened = match Session::open(cfg, staging, spare) {
        // The GPU may have been reset since the last session.
        Err(e) if reused => {
            log::debug!("NVENC in the last session's context: {e}");
            Session::open(cfg, staging, None)
        }
        r => r,
    };
    let mut session = match opened {
        Ok(s) => s,
        Err(e) => return drop(replies.send(Err(e))),
    };
    close_at_exit();
    let _ = replies.send(Ok(Default::default()));
    let mut failed = false;
    let keep = loop {
        let f = match frames.recv() {
            Ok(Message::Frame(f)) => f,
            Ok(Message::Close { keep }) => break keep,
            Err(_) => break false,
        };
        let mut out = Vec::new();
        let r = session.encode(staging, &f, &mut out);
        failed |= r.is_err();
        if replies.send(r.map(|e| (e, out))).is_err() {
            break false;
        }
        // Again, now that the driver has set up all it needs.
        close_at_exit();
    };
    let ctx = session.close();
    // One that had a failure may never work again.
    if keep && !failed && !EXITING.load(Ordering::Relaxed) {
        *SPARE.lock() = ctx;
    }
}

/// The driver's own exit handler waits forever for the threads of an open session, so a
/// handler that runs before it (they run last first) closes it. Those registered while
/// the driver starts up come later than one registered before, hence the second time.
fn close_at_exit() {
    static REGISTERED: Mutex<u32> = Mutex::new(0);
    let mut n = REGISTERED.lock();
    if *n < 2 {
        *n += 1;
        unsafe { libc::atexit(close_all) };
    }
}

extern "C" fn close_all() {
    EXITING.store(true, Ordering::Relaxed);
    let mut session = SESSION.lock();
    if let Some(open) = session.as_mut() {
        open.close(false);
    }
    let deadline = Instant::now() + CLOSE_LIMIT;
    while session.is_some() {
        if CLOSED.wait_until(&mut session, deadline).timed_out() {
            // Going on would hang. What voxl itself does at exit still has to be done.
            #[cfg(all(feature = "portal", feature = "pulseaudio"))]
            crate::portal::mic::unload_at_exit();
            unsafe { libc::_exit(1) };
        }
    }
    *SPARE.lock() = None;
}

/// Memory the GPU copies pictures from: I420 without padding.
struct Staging {
    data: *mut u8,
    layout: std::alloc::Layout,
}

// Written by the encoder and read by the session's thread in turns.
unsafe impl Send for Staging {}
unsafe impl Sync for Staging {}

impl Staging {
    fn new(width: usize, height: usize) -> Self {
        let layout = std::alloc::Layout::from_size_align(width * height * 3 / 2, 4096).unwrap();
        let data = unsafe { std::alloc::alloc_zeroed(layout) };
        if data.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Staging { data, layout }
    }

    /// Copies rows `rows` of a picture in.
    unsafe fn fill(
        &self,
        p: &Planes,
        w: usize,
        h: usize,
        rows: (usize, usize),
    ) -> Result<(), String> {
        let Planes::I420 {
            y,
            u,
            v,
            stride_y,
            stride_uv,
        } = *p
        else {
            return Err("NVENC takes I420".into());
        };
        for (plane, src, stride) in [(0, y, stride_y), (1, u, stride_uv), (2, v, stride_uv)] {
            let (offset, width, shift) = plane_layout(plane, w, h);
            for row in rows.0 >> shift..rows.1 >> shift {
                let line = &src[row * stride..][..width];
                let to = self.data.add(offset + row * width);
                ptr::copy_nonoverlapping(line.as_ptr(), to, width);
            }
        }
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.data, self.layout) }
    }
}

/// Where an I420 plane starts, its width, and by how many bits its height is less.
fn plane_layout(plane: usize, w: usize, h: usize) -> (usize, usize, u32) {
    match plane {
        0 => (0, w, 0),
        1 => (w * h, w / 2, 1),
        _ => (w * h + w / 2 * (h / 2), w / 2, 1),
    }
}

type CuResult = c_int;
type CuContext = *mut c_void;
type CuPtr = u64;

/// CUDA_MEMCPY2D_v2.
#[repr(C)]
struct Copy2d {
    src_x: usize,
    src_y: usize,
    src_type: u32,
    src_host: *const c_void,
    src_device: CuPtr,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x: usize,
    dst_y: usize,
    dst_type: u32,
    dst_host: *mut c_void,
    dst_device: CuPtr,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width: usize,
    height: usize,
}
const CU_HOST: u32 = 1;
const CU_DEVICE: u32 = 2;

macro_rules! library {
    ($name:ident { $($f:ident: $sym:literal fn($($t:ty),*);)* }) => {
        struct $name { $($f: unsafe extern "C" fn($($t),*) -> CuResult,)* }
        impl $name {
            /// Never unloaded: the driver keeps threads running.
            fn load(file: &CStr) -> Result<Self, String> {
                unsafe {
                    let lib = libc::dlopen(file.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                    if lib.is_null() {
                        return Err(format!("no {}", file.to_string_lossy()));
                    }
                    $(let $f = libc::dlsym(lib, $sym.as_ptr());
                    if $f.is_null() {
                        return Err(format!("no {} in the driver", $sym.to_string_lossy()));
                    })*
                    Ok($name { $($f: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn($($t),*) -> CuResult,
                    >($f),)* })
                }
            }
        }
    };
}

library!(Cuda {
    init: c"cuInit" fn(u32);
    device: c"cuDeviceGet" fn(*mut c_int, c_int);
    ctx_create: c"cuCtxCreate_v2" fn(*mut CuContext, u32, c_int);
    ctx_use: c"cuCtxSetCurrent" fn(CuContext);
    ctx_destroy: c"cuCtxDestroy_v2" fn(CuContext);
    alloc: c"cuMemAllocPitch_v2" fn(*mut CuPtr, *mut usize, usize, usize, u32);
    free: c"cuMemFree_v2" fn(CuPtr);
    lock_pages: c"cuMemHostRegister_v2" fn(*mut c_void, usize, u32);
    unlock_pages: c"cuMemHostUnregister" fn(*mut c_void);
    copy: c"cuMemcpy2D_v2" fn(*const Copy2d);
});

library!(NvEnc {
    create: c"NvEncodeAPICreateInstance" fn(*mut Functions);
});

struct Driver {
    cuda: Cuda,
    enc: Functions,
}
// Function tables, the same for every thread.
unsafe impl Send for Driver {}
unsafe impl Sync for Driver {}

impl Driver {
    fn get() -> Result<&'static Driver, String> {
        static DRIVER: OnceLock<Result<Driver, String>> = OnceLock::new();
        let driver = DRIVER.get_or_init(|| {
            let cuda = Cuda::load(c"libcuda.so.1")?;
            let nvenc = NvEnc::load(c"libnvidia-encode.so.1")?;
            let mut enc: Functions = unsafe { std::mem::zeroed() };
            enc.version = Functions::VERSION;
            match unsafe { (nvenc.create)(&mut enc) } {
                0 => {}
                e => return Err(format!("the driver is older than 470 ({e})")),
            }
            cu("cuInit", unsafe { (cuda.init)(0) })?;
            Ok(Driver { cuda, enc })
        });
        driver.as_ref().map_err(Clone::clone)
    }
}

fn cu(what: &str, r: CuResult) -> Result<(), String> {
    (r == 0)
        .then_some(())
        .ok_or_else(|| format!("{what} failed ({r})"))
}

/// A CUDA context, for one thread at a time.
struct Context {
    drv: &'static Driver,
    ctx: CuContext,
}
unsafe impl Send for Context {}

impl Context {
    fn new(drv: &'static Driver) -> Result<Self, String> {
        let (mut dev, mut ctx) = (0, ptr::null_mut());
        unsafe {
            cu("cuDeviceGet", (drv.cuda.device)(&mut dev, 0))?;
            // Wait for the GPU without spinning.
            const BLOCKING: u32 = 4;
            let r = (drv.cuda.ctx_create)(&mut ctx, BLOCKING, dev);
            cu("cuCtxCreate", r)?;
        }
        Ok(Context { drv, ctx })
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // Frees what was allocated in it too.
        unsafe { (self.drv.cuda.ctx_destroy)(self.ctx) };
    }
}

/// Used by the thread that opened it only, which has its CUDA context current.
struct Session {
    drv: &'static Driver,
    /// Until the session is closed.
    ctx: Option<Context>,
    session: *mut c_void,
    input: *mut c_void,
    bitstream: *mut c_void,
    init: Initialize,
    /// `init` points to it.
    config: Box<Config>,
    /// The picture on the GPU: I420, `pitch` bytes a luma row.
    device: CuPtr,
    pitch: usize,
    locked: *mut u8,
    /// The lowest QP and the most bits a frame may take now.
    applied: (u32, f64),
    crf: f32,
    pts: i64,
    frame: u32,
    width: usize,
    height: usize,
}

impl Session {
    fn open(
        cfg: &EncoderConfig,
        staging: &Staging,
        spare: Option<Context>,
    ) -> Result<Self, String> {
        #[cfg(debug_assertions)]
        fault::open()?;
        let drv = Driver::get()?;
        let (width, height) = (cfg.width as usize, cfg.height as usize);
        let ctx = match spare {
            Some(c) => c,
            None => Context::new(drv)?,
        };
        cu("cuCtxSetCurrent", unsafe { (drv.cuda.ctx_use)(ctx.ctx) })?;
        // From here on, dropping `s` frees what there is.
        let mut s = Session {
            drv,
            ctx: Some(ctx),
            session: ptr::null_mut(),
            input: ptr::null_mut(),
            bitstream: ptr::null_mut(),
            init: Initialize::new(),
            config: Box::new(Config::new()),
            device: 0,
            pitch: 0,
            locked: ptr::null_mut(),
            applied: (0, 0.0),
            crf: cfg.crf,
            pts: 0,
            frame: 0,
            width,
            height,
        };
        unsafe { s.set_up(cfg, staging)? };
        Ok(s)
    }

    unsafe fn set_up(&mut self, cfg: &EncoderConfig, staging: &Staging) -> Result<(), String> {
        let (enc, cuda) = (&self.drv.enc, &self.drv.cuda);
        let mut o = OpenSession::new();
        o.device_type = DEVICE_CUDA;
        o.device = self.ctx.as_ref().unwrap().ctx;
        o.api_version = API;
        // Consumer cards have a limited number of sessions.
        let r = enc.open.unwrap()(&mut o, &mut self.session);
        self.check("opening an NVENC session", r)?;

        let mut preset = Box::new(PresetConfig::new());
        preset.config.version = Config::new().version;
        let r = enc.preset_config.unwrap()(
            self.session,
            CODEC_H264,
            PRESET_P1,
            TUNING_ULTRA_LOW_LATENCY,
            &mut *preset,
        );
        self.check("nvEncGetEncodePresetConfigEx", r)?;
        *self.config = preset.config;
        let c = &mut *self.config;
        c.profile = PROFILE_HIGH;
        // Keyframes only when voxl asks for one, no reordering.
        c.gop_length = INFINITE_GOP;
        c.frame_interval_p = 1;
        c.rc.mode = RC_CBR;
        c.rc.flags = MIN_QP;
        let h = &mut c.h264;
        h.idr_period = INFINITE_GOP;
        h.flags |= REPEAT_SPS_PPS;
        h.entropy_coding = CABAC;
        h.max_ref_frames = 1;
        // As x264's four threads make: a viewer decoding on the CPU does it in parallel.
        h.slice_mode = SLICES_PER_FRAME;
        h.slice_mode_data = 4.min(cfg.height.div_ceil(16));
        // sRGB in BT.601 limited range, as x264 marks it, and nothing reordered.
        h.vui = Vui::new();
        h.vui.signal_type_present = 1;
        h.vui.video_format = 5;
        h.vui.colour_present = 1;
        h.vui.primaries = 1;
        h.vui.transfer = 13;
        h.vui.matrix = 6;
        h.vui.bitstream_restriction = 1;

        let i = &mut self.init;
        i.codec = CODEC_H264;
        i.preset = PRESET_P1;
        i.tuning = TUNING_ULTRA_LOW_LATENCY;
        (i.width, i.height) = (cfg.width, cfg.height);
        (i.aspect_width, i.aspect_height) = (cfg.width, cfg.height);
        // Only the H.264 level depends on it, with every frame's QP given: at most what
        // level 5.2 allows.
        let mbs = cfg.width.div_ceil(16) * cfg.height.div_ceil(16);
        i.fps_num = cfg.fps.min(2_073_600 / mbs.max(1)).max(1);
        i.fps_den = 1;
        i.picture_type_decision = 1;
        i.config = &mut *self.config;
        let r = enc.initialize.unwrap()(self.session, &mut self.init);
        self.check("nvEncInitializeEncoder", r)?;

        let mut b = CreateBitstream::new();
        let r = enc.create_bitstream.unwrap()(self.session, &mut b);
        self.check("nvEncCreateBitstreamBuffer", r)?;
        self.bitstream = b.bitstream;

        let (w, rows) = (self.width, self.height * 3 / 2);
        let r = (cuda.alloc)(&mut self.device, &mut self.pitch, w, rows, 16);
        cu("cuMemAllocPitch", r)?;
        // Copies are only slower if this fails.
        if (cuda.lock_pages)(staging.data.cast(), staging.layout.size(), 0) == 0 {
            self.locked = staging.data;
        }
        let mut r = RegisterResource::new();
        r.kind = RESOURCE_CUDA;
        (r.width, r.height, r.pitch) = (cfg.width, cfg.height, self.pitch as u32);
        r.resource = self.device as *mut c_void;
        r.format = FORMAT_IYUV;
        let status = enc.register.unwrap()(self.session, &mut r);
        self.check("nvEncRegisterResource", status)?;
        self.input = r.registered;
        Ok(())
    }

    fn check(&self, what: &str, r: Status) -> Result<(), String> {
        if r == 0 {
            return Ok(());
        }
        let mut detail = String::new();
        if let (Some(f), false) = (self.drv.enc.last_error, self.session.is_null()) {
            let s = unsafe { f(self.session) };
            if !s.is_null() {
                detail = unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned();
            }
        }
        Err(format!("{what} failed ({r}) {detail}").trim_end().into())
    }

    unsafe fn upload(&self, staging: &Staging, rows: (usize, usize)) -> Result<(), String> {
        let (w, h) = (self.width, self.height);
        let mut device = self.device;
        for plane in 0..3 {
            let (offset, width, shift) = plane_layout(plane, w, h);
            let pitch = self.pitch >> shift;
            let mut c: Copy2d = std::mem::zeroed();
            c.src_type = CU_HOST;
            c.src_host = staging.data.add(offset).cast();
            (c.src_pitch, c.src_y) = (width, rows.0 >> shift);
            c.dst_type = CU_DEVICE;
            c.dst_device = device;
            (c.dst_pitch, c.dst_y) = (pitch, rows.0 >> shift);
            (c.width, c.height) = (width, (rows.1 - rows.0) >> shift);
            cu("cuMemcpy2D", (self.drv.cuda.copy)(&c))?;
            device += (pitch * (h >> shift)) as u64;
        }
        Ok(())
    }

    fn encode(
        &mut self,
        staging: &Staging,
        f: &Frame,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        #[cfg(debug_assertions)]
        fault::frame()?;
        unsafe {
            if f.rows.1 > f.rows.0 {
                self.upload(staging, f.rows)?;
            }
            self.pts = f.ts_ms.max(self.pts + 1);
            let motion = !f.force_idr && f.crf >= self.crf;
            let quality = f.crf + if motion { CRF_TO_QP } else { 0.0 };
            let quality = quality.clamp(1.0, 51.0).round();
            self.apply(quality as u32, f.bits)?;
            let (keyframe, qp) = self.picture(f, out)?;
            Ok(Encoded {
                keyframe,
                above: qp as f32 - quality,
                ..Default::default()
            })
        }
    }

    /// Sets the lowest QP and the most bits the next frame may take.
    unsafe fn apply(&mut self, min_qp: u32, bits: f64) -> Result<(), String> {
        let bits = bits.clamp(8000.0, i32::MAX as f64);
        let (last_qp, last) = self.applied;
        if min_qp == last_qp && (bits - last).abs() <= last * 0.04 {
            return Ok(());
        }
        let rc = &mut self.config.rc;
        rc.min_qp = Qp {
            inter_p: min_qp,
            inter_b: min_qp,
            intra: min_qp,
        };
        rc.average = (bits * self.init.fps_num as f64).min(MAX_BITRATE) as u32;
        rc.max = rc.average;
        rc.vbv_size = bits as u32;
        rc.vbv_initial = rc.vbv_size;
        rc.multi_pass = if bits <= CAREFUL_BITS {
            PASS_QUARTER
        } else {
            0
        };
        let mut r = Reconfigure::new();
        self.init.config = &mut *self.config;
        r.init = self.init;
        let status = self.drv.enc.reconfigure.unwrap()(self.session, &mut r);
        self.check("nvEncReconfigureEncoder", status)?;
        self.applied = (min_qp, bits);
        Ok(())
    }

    /// Encodes what is on the GPU; whether it came out as a keyframe, and its average QP.
    unsafe fn picture(&mut self, f: &Frame, out: &mut Vec<u8>) -> Result<(bool, u32), String> {
        let enc = &self.drv.enc;
        let mut m = MapResource::new();
        m.registered = self.input;
        let r = enc.map.unwrap()(self.session, &mut m);
        self.check("nvEncMapInputResource", r)?;
        let mut pic = Picture::new();
        (pic.width, pic.height) = (self.width as u32, self.height as u32);
        pic.pitch = self.pitch as u32;
        pic.input = m.mapped;
        pic.format = m.format;
        pic.output = self.bitstream;
        pic.structure = STRUCT_FRAME;
        pic.timestamp = self.pts as u64;
        pic.index = self.frame;
        if f.force_idr {
            pic.flags = PIC_FORCE_IDR | PIC_SPS_PPS;
        }
        self.frame = self.frame.wrapping_add(1);
        let r = enc.encode.unwrap()(self.session, &mut pic);
        let sent = self.check("nvEncEncodePicture", r);
        let done = sent.and_then(|()| {
            let mut lock = LockBitstream::new();
            lock.bitstream = self.bitstream;
            // Waits for the frame without spinning.
            let r = enc.lock_bitstream.unwrap()(self.session, &mut lock);
            self.check("nvEncLockBitstream", r)?;
            let data = std::slice::from_raw_parts(lock.data, lock.size as usize);
            out.reserve_exact(f.header + data.len());
            out.resize(f.header, 0);
            out.extend_from_slice(data);
            enc.unlock_bitstream.unwrap()(self.session, self.bitstream);
            Ok((lock.picture_type == TYPE_IDR, lock.average_qp))
        });
        enc.unmap.unwrap()(self.session, m.mapped);
        done
    }
}

impl Session {
    /// Closes the session. The context is as good as new.
    fn close(mut self) -> Option<Context> {
        self.end();
        self.ctx.take()
    }

    /// Frees all but the context.
    fn end(&mut self) {
        let (enc, cuda) = (&self.drv.enc, &self.drv.cuda);
        unsafe {
            if !self.session.is_null() {
                // The driver's own thread may crash if it isn't told of the end first.
                let mut end = Picture::new();
                end.flags = PIC_END;
                enc.encode.unwrap()(self.session, &mut end);
                if !self.input.is_null() {
                    enc.unregister.unwrap()(self.session, self.input);
                }
                if !self.bitstream.is_null() {
                    enc.destroy_bitstream.unwrap()(self.session, self.bitstream);
                }
                enc.destroy.unwrap()(self.session);
                self.session = ptr::null_mut();
            }
            if !self.locked.is_null() {
                (cuda.unlock_pages)(self.locked.cast());
                self.locked = ptr::null_mut();
            }
            if self.device != 0 {
                (cuda.free)(self.device);
                self.device = 0;
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.end();
    }
}

/// Failures on cue, in debug builds only: VOXL_NVENC_FAULT=error@60,lost@120,hang@180
/// makes those frames of the process fail, lose the GPU or never come back, and refuse@2
/// refuses the second session.
#[cfg(debug_assertions)]
mod fault {
    use std::sync::atomic::{AtomicU32, Ordering};

    fn due(what: &str, n: u32) -> bool {
        let faults = std::env::var("VOXL_NVENC_FAULT").unwrap_or_default();
        let due = format!("{what}@{n}");
        faults.split(',').any(|f| f == due)
    }

    pub fn open() -> Result<(), String> {
        static N: AtomicU32 = AtomicU32::new(1);
        let n = N.fetch_add(1, Ordering::Relaxed);
        match due("refuse", n) {
            true => Err("refused on cue".into()),
            false => Ok(()),
        }
    }

    /// Every request to the kernel driver fails from here on, as if it had been unloaded.
    fn lose_driver() {
        use std::os::fd::AsRawFd;
        let null = std::fs::File::open("/dev/null").unwrap();
        for e in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
            let fd = e.file_name().to_string_lossy().parse().unwrap();
            let to = std::fs::read_link(e.path()).unwrap_or_default();
            if to.to_string_lossy().starts_with("/dev/nvidia") {
                unsafe { libc::dup2(null.as_raw_fd(), fd) };
            }
        }
    }

    pub fn frame() -> Result<(), String> {
        static N: AtomicU32 = AtomicU32::new(1);
        let n = N.fetch_add(1, Ordering::Relaxed);
        if due("lost", n) {
            log::warn!("losing the GPU on cue");
            lose_driver();
        }
        if due("hang", n) {
            log::warn!("hanging on cue");
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
        match due("error", n) {
            true => Err("failed on cue".into()),
            false => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_changed_rows() {
        // Four macroblocks wide, 40 pixels high: the last row is cut off.
        let mut info = [1u8; 12];
        assert_eq!(changed_rows(&info, 4, 40), (0, 0));
        info[6] = 0;
        assert_eq!(changed_rows(&info, 4, 40), (16, 32));
        info[11] = 0;
        assert_eq!(changed_rows(&info, 4, 40), (16, 40));
    }

    /// Needs an NVIDIA GPU: cargo test nvenc -- --ignored
    #[test]
    #[ignore]
    fn sessions_close_and_reopen_with_a_keyframe() {
        let _gpu = GPU.lock();
        let mut enc = Encoder::new(&config(1282, 722)).unwrap();
        let mut keys = Vec::new();
        for f in 0..30 {
            if f == 20 {
                enc.release();
                assert!(!enc.is_open());
            }
            if encode(&mut enc, f, Some(32)) {
                keys.push(f);
            }
        }
        assert_eq!(keys, [0, 10, 20]);
    }

    /// Needs an NVIDIA GPU, for the last size one that ends at 4096 pixels.
    #[test]
    #[ignore]
    fn sizes_it_cannot_encode_are_refused() {
        let _gpu = GPU.lock();
        for (w, h, works) in [
            (3840, 2160, true),
            (2160, 3840, true),
            (4096, 4096, true),
            (320, 200, true),
            (1281, 720, false),
            (16, 16, false),
            (5120, 2880, false),
        ] {
            match Encoder::new(&config(w, h)) {
                Ok(mut e) => {
                    assert!(works, "{w}x{h}");
                    assert!(encode(&mut e, 0, None));
                }
                Err(e) => assert!(!works, "{w}x{h}: {e}"),
            }
        }
    }

    /// Needs an NVIDIA GPU: ROUNDS=500 cargo test --release nvenc -- --ignored
    #[test]
    #[ignore]
    fn sessions_follow_each_other() {
        let rounds = std::env::var("ROUNDS").map_or(20, |r| r.parse().unwrap());
        let _gpu = GPU.lock();
        let cfg = config(1920, 1080);
        let mut enc = Encoder::new(&cfg).unwrap();
        for _ in 0..rounds {
            // Refused: the driver crashes when one of two is closed.
            let two = Encoder::new(&cfg).map(drop);
            assert!(two.unwrap_err().contains("another session"));
            for f in 0..12 {
                encode(&mut enc, f, None);
            }
            // Opening the next one waits for this one to be gone.
            drop(enc);
            enc = Encoder::new(&cfg).unwrap();
        }
    }

    /// Held by a test with a session, as there can only be one.
    static GPU: Mutex<()> = Mutex::new(());

    fn config(width: u32, height: u32) -> EncoderConfig {
        EncoderConfig {
            width,
            height,
            fps: 144,
            preset: String::new(),
            threads: 1,
            crf: 20.0,
            max_kbps: 20_000,
            csp: crate::encoder::Csp::I420,
            hardware: true,
        }
    }

    /// Encodes a picture that changes in the 16 rows from `row`; whether it is a keyframe.
    fn encode(enc: &mut Encoder, f: usize, row: Option<usize>) -> bool {
        let (w, h) = (enc.cfg.width as usize, enc.cfg.height as usize);
        let (mut y, uv) = (vec![16u8; w * h], vec![128u8; w * h / 4]);
        let mut info = vec![1u8; w.div_ceil(16) * h.div_ceil(16)];
        if let Some(row) = row {
            y[(row + f % 16) * w..][..200].fill(200);
            info[row / 16 * w.div_ceil(16)..][..13].fill(0);
        }
        let p = Planes::I420 {
            y: &y,
            u: &uv,
            v: &uv,
            stride_y: w,
            stride_uv: w / 2,
        };
        let mut out = Vec::new();
        let e = enc
            .encode(&p, f as i64 * 7, f == 10, Some(&info), 16, &mut out)
            .unwrap();
        assert!(out[..16].iter().all(|&b| b == 0) && out[16..20] == [0, 0, 0, 1]);
        e.keyframe
    }
}
