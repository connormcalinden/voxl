//! Screen capture with ScreenCaptureKit. Frames arrive as NV12 (converted on the GPU,
//! BT.601 like the Linux path) together with the rectangles that changed, which drive
//! the same damage bookkeeping as XDamage: nothing is encoded while the screen is still,
//! x264 consumes the locked NV12 CVPixelBuffer planes directly without an I420 copy, and
//! x264 skips the macroblocks that didn't change.
//!
//! Idle: `set_wanted` pauses the ScreenCaptureKit stream after `PAUSE_AFTER` with no
//! viewers, screenshots or `/wait` requests, so neither WindowServer nor voxl spends
//! CPU/GPU on an unwatched desktop.

use super::ffi::*;
use super::still::Still;
use super::stream::{self, OutputType};
use super::Geometry;
use crate::encoder::Planes;
use crate::exact::{agrees, Read, Rows};
use crate::hub::Hub;
use nix::unistd::{read, write};
use objc2_core_foundation::CFString;
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCStreamConfiguration, SCStreamFrameInfoDirtyRects,
    SCStreamFrameInfoStatus,
};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub static DAMAGE_EVENTS: AtomicU64 = AtomicU64::new(0);

/// How long ScreenCaptureKit keeps running after the last viewer, screenshot or `/wait`.
const PAUSE_AFTER: Duration = Duration::from_secs(10);
/// How long a screenshot or new viewer waits for the first frame after resuming.
const RESUME_WAIT: Duration = Duration::from_secs(1);
/// Back-off bounds when reopening the ScreenCaptureKit stream fails transiently
/// (for instance while the display is asleep or locked).
const RETRY_BASE: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// How long the picture may stay out of date after a frame that couldn't be read,
/// before capture is set up again to get a whole one.
const LOST_WAIT: Duration = Duration::from_millis(500);

/// The display to capture: `current` while it's connected, then the main one, which
/// `active` lists first. None while there is no display at all.
fn capture_display(current: u32, active: &[u32]) -> Option<u32> {
    if active.contains(&current) {
        Some(current)
    } else {
        active.first().copied()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Band {
    pub y0: u32,
    pub y1: u32,
}

/// A retained ScreenCaptureKit frame, read-locked before being shared with x264.
struct Frame {
    pb: CVPixelBufferRef,
    locked: bool,
    width: usize,
    height: usize,
    y_ptr: *const u8,
    uv_ptr: *const u8,
    stride_y: usize,
    stride_uv: usize,
}
unsafe impl Send for Frame {}
// Once read-locked, the pixel buffer is immutable until Drop (when the last Arc drops).
unsafe impl Sync for Frame {}

impl Frame {
    fn retain(pb: CVPixelBufferRef) -> Self {
        unsafe { CVPixelBufferRetain(pb) };
        Frame {
            pb,
            locked: false,
            width: 0,
            height: 0,
            y_ptr: std::ptr::null(),
            uv_ptr: std::ptr::null(),
            stride_y: 0,
            stride_uv: 0,
        }
    }

    fn lock(&mut self) {
        if !self.locked {
            unsafe {
                if CVPixelBufferLockBaseAddress(self.pb, kCVPixelBufferLock_ReadOnly) == 0 {
                    self.locked = true;
                    let w = CVPixelBufferGetWidth(self.pb);
                    let h = CVPixelBufferGetHeight(self.pb);
                    let y_ptr = CVPixelBufferGetBaseAddressOfPlane(self.pb, 0);
                    let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(self.pb, 1);
                    let stride_y = CVPixelBufferGetBytesPerRowOfPlane(self.pb, 0);
                    let stride_uv = CVPixelBufferGetBytesPerRowOfPlane(self.pb, 1);
                    if !y_ptr.is_null()
                        && !uv_ptr.is_null()
                        && stride_y >= w
                        && stride_uv >= w.div_ceil(2) * 2
                    {
                        self.width = w;
                        self.height = h;
                        self.y_ptr = y_ptr;
                        self.uv_ptr = uv_ptr;
                        self.stride_y = stride_y;
                        self.stride_uv = stride_uv;
                    }
                }
            }
        }
    }

    fn matches(&self, w: usize, h: usize) -> bool {
        self.locked
            && self.width == w
            && self.height == h
            && !self.y_ptr.is_null()
            && !self.uv_ptr.is_null()
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe {
            if self.locked {
                CVPixelBufferUnlockBaseAddress(self.pb, kCVPixelBufferLock_ReadOnly);
            }
            CVPixelBufferRelease(self.pb);
        }
    }
}

struct BlackNv12 {
    width: usize,
    y: Vec<u8>,
    uv: Vec<u8>,
}

/// Zero-copy NV12 frame handed directly from capture to the x264 stripe workers.
#[derive(Clone)]
pub struct Nv12Frame {
    inner: Nv12Inner,
}

#[derive(Clone)]
enum Nv12Inner {
    Live(Arc<Frame>),
    Black(Arc<BlackNv12>),
}

impl Nv12Frame {
    pub fn width(&self) -> usize {
        match &self.inner {
            Nv12Inner::Live(f) => f.width,
            Nv12Inner::Black(b) => b.width,
        }
    }

    /// Borrow NV12 planes starting at even row `y` for a stripe.
    pub fn planes_at(&self, y: usize) -> Planes<'_> {
        match &self.inner {
            Nv12Inner::Live(f) => unsafe {
                let y_len = f.stride_y * f.height;
                let uv_len = f.stride_uv * f.height.div_ceil(2);
                let y_plane = std::slice::from_raw_parts(f.y_ptr, y_len);
                let uv_plane = std::slice::from_raw_parts(f.uv_ptr, uv_len);
                Planes::Nv12 {
                    y: &y_plane[y * f.stride_y..],
                    uv: &uv_plane[(y / 2) * f.stride_uv..],
                    stride_y: f.stride_y,
                    stride_uv: f.stride_uv,
                    surface: (y == 0).then_some(f.pb),
                }
            },
            Nv12Inner::Black(b) => {
                let stride_uv = b.width.div_ceil(2) * 2;
                Planes::Nv12 {
                    y: &b.y[y * b.width..],
                    uv: &b.uv[(y / 2) * stride_uv..],
                    stride_y: b.width,
                    stride_uv,
                    surface: None,
                }
            }
        }
    }
}

/// Handed from the capture queue to the capture thread.
#[derive(Default)]
struct Incoming {
    /// Incremented on every pause/resume so late callbacks from a stopped stream are ignored.
    epoch: u64,
    frame: Option<Frame>,
    /// Changed areas as (x0, y0, x1, y1) in frame pixels.
    rects: Vec<(u32, u32, u32, u32)>,
}

pub struct Capturer {
    pub width: u32,
    pub height: u32,
    geometry: Geometry,
    hub: Arc<Hub>,
    incoming: Arc<Mutex<Incoming>>,
    wake_r: OwnedFd,
    wake_w: Arc<OwnedFd>,
    debug: bool,
    /// The frame x264 and snapshots read from.
    current: Option<Arc<Frame>>,
    /// Newest frame, adopted at the next grab.
    next: Option<Frame>,
    /// Lazy black NV12 fallback if no frame has arrived yet.
    black: Option<Arc<BlackNv12>>,
    pub damaged: bool,
    /// When the first damage since the last take arrived.
    pub damaged_at: Option<Instant>,
    acc: Option<(u32, u32)>,
    mb_dirty: Vec<u8>,
    pub mb_cols: usize,
    /// Areas (x0, y0, x1, y1) changed since the video thread last took them, for `/wait`.
    pub changes: Vec<(u32, u32, u32, u32)>,
    stream: Option<stream::Stream>,
    last_wanted: Instant,
    /// `None`: live; `Some(None)`: paused; `Some(Some(t))`: resumed at `t`, awaiting first frame.
    stale: Option<Option<Instant>>,
    retry_at: Option<Instant>,
    retry_delay: Duration,
    last_check: Instant,
    rebuild: bool,
    /// Since when `current` lacks changes whose frame couldn't be read.
    lost: Option<Instant>,
    /// Frames with changes so far, and the one that last changed each block.
    changed: u64,
    changed_at: Vec<u64>,
    /// The screen in full colour, once `settled_rows` has asked for it.
    still: Option<Still>,
}

/// 16x16 macroblock diff between two locked NV12 frames of size `w`x`h`, coalescing
/// horizontally adjacent dirty blocks per macroblock row.
fn diff_nv12(old: &Frame, new: &Frame, w: usize, h: usize) -> Vec<(u32, u32, u32, u32)> {
    let mut rects = Vec::new();
    let mb_cols = w.div_ceil(16);
    let mb_rows = h.div_ceil(16);
    let uv_h = h.div_ceil(2);
    let uv_w = w.div_ceil(2) * 2;
    let old_y = unsafe { std::slice::from_raw_parts(old.y_ptr, old.stride_y * h) };
    let new_y = unsafe { std::slice::from_raw_parts(new.y_ptr, new.stride_y * h) };
    let old_uv = unsafe { std::slice::from_raw_parts(old.uv_ptr, old.stride_uv * uv_h) };
    let new_uv = unsafe { std::slice::from_raw_parts(new.uv_ptr, new.stride_uv * uv_h) };
    for mr in 0..mb_rows {
        let y0 = mr * 16;
        let y1 = (y0 + 16).min(h);
        let uv_y0 = y0 / 2;
        let uv_y1 = y1.div_ceil(2).min(uv_h);
        let mut run_start: Option<usize> = None;
        for mc in 0..mb_cols {
            let x0 = mc * 16;
            let x1 = (x0 + 16).min(w);
            let mut changed = false;
            for r in y0..y1 {
                if old_y[r * old.stride_y + x0..r * old.stride_y + x1]
                    != new_y[r * new.stride_y + x0..r * new.stride_y + x1]
                {
                    changed = true;
                    break;
                }
            }
            if !changed {
                let ux0 = (x0 / 2) * 2;
                let ux1 = (x1.div_ceil(2) * 2).min(uv_w);
                for ur in uv_y0..uv_y1 {
                    if old_uv[ur * old.stride_uv + ux0..ur * old.stride_uv + ux1]
                        != new_uv[ur * new.stride_uv + ux0..ur * new.stride_uv + ux1]
                    {
                        changed = true;
                        break;
                    }
                }
            }
            if changed {
                run_start.get_or_insert(x0);
            } else if let Some(rx0) = run_start.take() {
                rects.push((rx0 as u32, y0 as u32, x0 as u32, y1 as u32));
            }
        }
        if let Some(rx0) = run_start {
            rects.push((rx0 as u32, y0 as u32, w as u32, y1 as u32));
        }
    }
    rects
}

/// Number from a CFNumber value of a frame-info dictionary.
unsafe fn dict_i64(dict: CFDictionaryRef, key: *const c_void) -> Option<i64> {
    let v = CFDictionaryGetValue(dict, key);
    let mut out = 0i64;
    (!v.is_null() && CFNumberGetValue(v, kCFNumberSInt64Type, &mut out as *mut i64 as *mut c_void))
        .then_some(out)
}

/// What the stream and a still of the screen (still.rs) have in common.
///
/// # Safety
/// As for the setters of `cfg`.
pub unsafe fn picture(cfg: &SCStreamConfiguration, w: usize, h: usize) {
    cfg.setWidth(w);
    cfg.setHeight(h);
    // Convert to sRGB on the GPU: without this, wide-gamut displays (P3) are
    // captured in their native space and shown desaturated as BT.709/sRGB.
    cfg.setColorSpaceName(&*(kCGColorSpaceSRGB as *const CFString));
    // Clients draw the cursor themselves (see desktop.rs), so pointer motion
    // costs no encode and has no stream latency.
    // If the system cursor can't be read, or --show-cursor is set (e.g. for viewers),
    // it has to be in the video.
    cfg.setShowsCursor(super::show_cursor() || !super::desktop::cursor_readable());
    cfg.setCaptureResolution(SCCaptureResolutionType::Best);
}

fn open_stream(
    display: u32,
    width: u32,
    height: u32,
    incoming: Arc<Mutex<Incoming>>,
    wake_w: Arc<OwnedFd>,
    debug: bool,
) -> Result<stream::Stream, String> {
    let fps = super::fps();
    let (w, h) = (width, height);
    let stream_epoch = {
        let mut inc = incoming.lock();
        inc.epoch = inc.epoch.wrapping_add(1);
        inc.frame = None;
        inc.rects.clear();
        inc.epoch
    };
    let on_frame = move |sb: CMSampleBufferRef, ty: OutputType| unsafe {
        if ty != OutputType::Screen || !CMSampleBufferIsValid(sb) {
            return;
        }
        let att = CMSampleBufferGetSampleAttachmentsArray(sb, false);
        if att.is_null() || CFArrayGetCount(att) == 0 {
            return;
        }
        let info = CFArrayGetValueAtIndex(att, 0);
        let status_key = SCStreamFrameInfoStatus as *const _ as *const c_void;
        // Only complete frames carry new pixels (idle ones repeat the last).
        if dict_i64(info, status_key) != Some(0) {
            return;
        }
        let pb = CMSampleBufferGetImageBuffer(sb);
        if pb.is_null() {
            return;
        }
        let mut rects = Vec::new();
        let list = CFDictionaryGetValue(info, SCStreamFrameInfoDirtyRects as *const _ as _);
        if list.is_null() {
            rects.push((0, 0, w, h));
        } else {
            for i in 0..CFArrayGetCount(list) {
                let mut r = CGRect::default();
                if CGRectMakeWithDictionaryRepresentation(CFArrayGetValueAtIndex(list, i), &mut r) {
                    let x0 = r.origin.x.floor().clamp(0.0, w as f64) as u32;
                    let y0 = r.origin.y.floor().clamp(0.0, h as f64) as u32;
                    let x1 = (r.origin.x + r.size.width).ceil().clamp(0.0, w as f64) as u32;
                    let y1 = (r.origin.y + r.size.height).ceil().clamp(0.0, h as f64) as u32;
                    if x1 > x0 && y1 > y0 {
                        rects.push((x0, y0, x1, y1));
                    }
                }
            }
        }
        if debug {
            log::info!(
                "frame {}x{} dirty {:?}",
                CVPixelBufferGetWidth(pb),
                CVPixelBufferGetHeight(pb),
                rects
            );
        }
        {
            let mut inc = incoming.lock();
            if inc.epoch != stream_epoch {
                return;
            }
            inc.frame = Some(Frame::retain(pb));
            inc.rects.extend(rects);
        }
        let _ = write(&*wake_w, &[1u8]);
    };
    stream::start(
        display,
        "capture",
        &[OutputType::Screen],
        |cfg| unsafe {
            picture(cfg, width as usize, height as usize);
            // ScreenCaptureKit skips a frame that comes sooner than this after the last, even
            // by a hair, and the next is a whole refresh later. Asked for a tenth less than
            // a frame's time (as OBS does), the screen's jitter costs nothing; the capture
            // loop's Pacer holds the rate.
            cfg.setMinimumFrameInterval(objc2_core_media::CMTime {
                value: 9,
                timescale: fps as i32 * 10,
                flags: objc2_core_media::CMTimeFlags::Valid,
                epoch: 0,
            });
            cfg.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            cfg.setColorMatrix(&*(kCGDisplayStreamYCbCrMatrix_ITU_R_601_4 as *const CFString));
            // ScreenCaptureKit misses frames while no surface of its pool is free. Up to 7
            // are held here: incoming, one being handed over, next, current, two with the
            // encoder and one VideoToolbox is late to release. 8 is the most allowed, and
            // adds no latency as only the newest frame is kept.
            cfg.setQueueDepth(if super::hardware_encoder() { 8 } else { 6 });
        },
        on_frame,
    )
}

impl Capturer {
    pub fn new(_display: Option<&str>, hub: Arc<Hub>) -> Result<Self, String> {
        let display = super::display();
        let (width, height) = super::capture_size(display);
        let geometry = Geometry {
            display,
            bounds: unsafe { CGDisplayBounds(display) },
            width,
        };
        *super::GEOMETRY.lock() = Some(geometry);
        let incoming = Arc::new(Mutex::new(Incoming::default()));
        let (wake_r, wake_w) = crate::hub::wake_pipe().map_err(|e| e.to_string())?;
        let wake_w = Arc::new(wake_w);
        let debug = std::env::var("VOXL_DEBUG_DAMAGE").is_ok();
        let stream = open_stream(
            display,
            width,
            height,
            incoming.clone(),
            wake_w.clone(),
            debug,
        )?;
        hub.activity.set_stale(true);
        let mut me = Capturer {
            width,
            height,
            geometry,
            hub,
            incoming,
            wake_r,
            wake_w,
            debug,
            current: None,
            next: None,
            black: None,
            damaged: true,
            damaged_at: None,
            acc: None,
            mb_dirty: vec![0; (width as usize).div_ceil(16) * (height as usize).div_ceil(16)],
            mb_cols: (width as usize).div_ceil(16),
            changes: Vec::new(),
            stream: Some(stream),
            last_wanted: Instant::now(),
            stale: Some(Some(Instant::now())),
            retry_at: None,
            retry_delay: RETRY_BASE,
            last_check: Instant::now(),
            rebuild: false,
            lost: None,
            changed: 0,
            changed_at: vec![0; (width as usize).div_ceil(16) * (height as usize).div_ceil(16)],
            still: None,
        };
        // The stream opens with a full frame; have it before anything is encoded.
        let t = Instant::now();
        while me.next.is_none() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(5));
            me.pump()?;
        }
        if me.next.is_none() {
            // A virtual display is no use without a picture while there is a real one.
            if super::virtual_host::is_virtual(display) && super::real_display(0).is_some() {
                return Err("macOS sends no picture of it".into());
            }
            log::warn!("no frame from ScreenCaptureKit yet");
        }
        me.grab(me.full())?;
        log::info!(
            "capturing display {display} with ScreenCaptureKit at {width}x{height} (direct NV12)"
        );
        Ok(me)
    }

    /// Whether anything needs frames now; pauses ScreenCaptureKit after `PAUSE_AFTER`
    /// idle so neither WindowServer nor voxl spends CPU/GPU on an unwatched Mac.
    pub fn set_wanted(&mut self, wanted: bool) {
        if wanted {
            self.last_wanted = Instant::now();
            if self.stream.is_none() {
                let waiting = self.retry_at.is_some_and(|at| Instant::now() < at);
                if !waiting || self.last_check.elapsed() >= Duration::from_secs(1) {
                    self.last_check = Instant::now();
                    if self.display_changed() {
                        self.rebuild = true;
                        return;
                    }
                }
                if waiting {
                    return;
                }
                match open_stream(
                    self.geometry.display,
                    self.width,
                    self.height,
                    self.incoming.clone(),
                    self.wake_w.clone(),
                    self.debug,
                ) {
                    Ok(s) => {
                        self.stream = Some(s);
                        self.retry_at = None;
                        self.retry_delay = RETRY_BASE;
                        self.stale = Some(Some(Instant::now()));
                        log::info!("screen capture resumed");
                    }
                    Err(e) => {
                        let wait = self.retry_delay;
                        // Viewers without a picture are better off on a real display.
                        if wait >= RETRY_BASE * 4
                            && super::virtual_host::is_virtual(self.geometry.display)
                        {
                            super::virtual_host::unusable(e.clone());
                        }
                        self.retry_at = Some(Instant::now() + wait);
                        self.retry_delay = (self.retry_delay * 2).min(RETRY_MAX);
                        log::warn!(
                            "screen capture resume failed ({e}); retrying in {:.1}s",
                            wait.as_secs_f32()
                        );
                    }
                }
            }
        } else if self.stream.is_some() && self.last_wanted.elapsed() >= PAUSE_AFTER {
            // Mark stale and invalidate callbacks before dropping the stream (which
            // may block up to 2s) so `/wait` and late callbacks stay consistent.
            self.stale = Some(None);
            self.hub.activity.set_stale(true);
            {
                let mut inc = self.incoming.lock();
                inc.epoch = inc.epoch.wrapping_add(1);
                inc.frame = None;
                inc.rects.clear();
            }
            // Without viewers, pump() still reports changes to /wait, but there
            // is no encode to grab those pixels. Keep the same baseline for resume.
            self.adopt_pending();
            self.stream = None;
            self.retry_at = None;
            self.retry_delay = RETRY_BASE;
            {
                let mut inc = self.incoming.lock();
                inc.frame = None;
                inc.rects.clear();
            }
            log::info!("screen capture paused (idle)");
        } else if self.stream.is_none() {
            self.retry_at = None;
            self.retry_delay = RETRY_BASE;
        }
    }

    /// Whether the frame kept is the desktop as it is (no pause since it came in).
    pub fn current(&self) -> bool {
        self.stale.is_none()
    }

    /// Just resumed and awaiting the first fresh frame.
    pub fn catching_up(&self) -> bool {
        matches!(self.stale, Some(Some(t)) if t.elapsed() < RESUME_WAIT)
    }

    /// Stream is paused waiting for demand (no need to wake periodically).
    pub fn paused(&self) -> bool {
        matches!(self.stale, Some(None))
    }

    fn display_changed(&mut self) -> bool {
        // A disconnected display keeps its last bounds, so they don't show it's gone.
        let current = self.geometry.display;
        let Some(display) = capture_display(current, &super::active_displays()) else {
            return false;
        };
        if display != current {
            if let Err(e) = super::select_display(display) {
                log::warn!("could not switch to display {display}: {e}");
                return false;
            }
            log::info!("display {current} is gone; restarting capture on display {display}");
            return true;
        }
        let b = unsafe { CGDisplayBounds(display) };
        if b.size != self.geometry.bounds.size
            || super::capture_size(display) != (self.width, self.height)
        {
            log::info!("display changed; restarting capture");
            return true;
        }
        if b.origin != self.geometry.bounds.origin {
            self.geometry.bounds = b;
            *super::GEOMETRY.lock() = Some(self.geometry);
        }
        false
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.wake_r.as_fd()
    }

    /// Take frames and changed areas that arrived since the last call.
    pub fn pump(&mut self) -> Result<(), String> {
        let mut drain = [0u8; 64];
        while matches!(read(&self.wake_r, &mut drain), Ok(n) if n > 0) {}
        let (frame, mut rects) = {
            let mut inc = self.incoming.lock();
            (inc.frame.take(), std::mem::take(&mut inc.rects))
        };
        if self.stream.is_none() {
            return Ok(());
        }
        let mut resumed_fresh = false;
        if let Some(mut f) = frame {
            if self.stale.is_none() {
                self.next = Some(f);
                if self.lost.is_some() {
                    // The damage of the unreadable frame is spent; this one covers it.
                    rects = vec![(0, 0, self.width, self.height)];
                }
            } else {
                // Startup and resume require readable pixels before /wait or a
                // screenshot can treat the display as current. A later complete
                // frame covers any damage discarded with an unusable buffer.
                let (w, h) = (self.width as usize, self.height as usize);
                f.lock();
                if f.matches(w, h) {
                    rects = match self.current.as_deref() {
                        Some(old) if old.matches(w, h) => diff_nv12(old, &f, w, h),
                        _ => vec![(0, 0, self.width, self.height)],
                    };
                    self.next = Some(f);
                    resumed_fresh = true;
                } else {
                    rects.clear();
                }
            }
        }
        if let Some(s) = &mut self.still {
            s.poll();
        }
        self.changed += !rects.is_empty() as u64;
        for (x0, y0, x1, y1) in rects {
            DAMAGE_EVENTS.fetch_add(1, Ordering::Relaxed);
            let (c0, c1) = (x0 as usize / 16, (x1 as usize).div_ceil(16));
            for row in (y0 as usize / 16)..(y1 as usize).div_ceil(16) {
                let blocks = row * self.mb_cols + c0..row * self.mb_cols + c1;
                self.mb_dirty[blocks.clone()].fill(1);
                self.changed_at[blocks].fill(self.changed);
            }
            self.acc = Some(match self.acc {
                Some((a, b)) => (a.min(y0), b.max(y1)),
                None => (y0, y1),
            });
            self.changes.push((x0, y0, x1, y1));
            self.damaged = true;
            self.damaged_at.get_or_insert_with(Instant::now);
        }
        if resumed_fresh {
            self.stale = None;
            self.hub.activity.note(&self.changes);
            self.changes.clear();
            self.hub.activity.set_stale(false);
        }
        if self.stream.is_some() && self.last_check.elapsed() >= Duration::from_secs(1) {
            self.last_check = Instant::now();
            if self.display_changed() {
                self.rebuild = true;
            }
        }
        Ok(())
    }

    /// Take accumulated damage as a row band.
    pub fn take_damage(&mut self) -> Result<Option<Band>, String> {
        self.damaged = false;
        self.damaged_at = None;
        let Some((y0, y1)) = self.acc.take() else {
            return Ok(None);
        };
        Ok(Some(Band {
            y0: y0 & !1,
            y1: ((y1 + 1) & !1).min(self.height),
        }))
    }

    /// Take the dirty-macroblock map accumulated with the current damage.
    pub fn take_mb_map(&mut self) -> Vec<u8> {
        let n = self.mb_dirty.len();
        std::mem::replace(&mut self.mb_dirty, vec![0; n])
    }

    pub fn full(&self) -> Band {
        Band {
            y0: 0,
            y1: self.height,
        }
    }

    /// Make the newest frame the current one. Every ScreenCaptureKit frame is a whole
    /// screen, so the band doesn't matter.
    pub fn grab(&mut self, _band: Band) -> Result<(), String> {
        self.adopt_pending();
        Ok(())
    }

    fn adopt_pending(&mut self) {
        if let Some(mut f) = self.next.take() {
            f.lock();
            if f.matches(self.width as usize, self.height as usize) {
                self.current = Some(Arc::new(f));
                self.lost = None;
            } else {
                log::warn!("a screen frame could not be read");
                self.lost.get_or_insert_with(Instant::now);
            }
        }
    }

    /// Zero-copy NV12 handle for the current frame, for direct x264 NV12 encoding.
    pub fn nv12_frame(&mut self) -> Nv12Frame {
        let (w, h) = (self.width as usize, self.height as usize);
        if let Some(f) = &self.current {
            if f.matches(w, h) {
                return Nv12Frame {
                    inner: Nv12Inner::Live(f.clone()),
                };
            }
        }
        let black = self
            .black
            .get_or_insert_with(|| {
                let stride_uv = w.div_ceil(2) * 2;
                Arc::new(BlackNv12 {
                    width: w,
                    y: vec![16; w * h],
                    uv: vec![128; stride_uv * h.div_ceil(2)],
                })
            })
            .clone();
        Nv12Frame {
            inner: Nv12Inner::Black(black),
        }
    }

    /// The current frame as packed BGRX (`width * 4` bytes per row), for screenshots.
    pub fn snapshot(&mut self) -> Result<Vec<u8>, String> {
        let until = Instant::now() + RESUME_WAIT;
        while self.stream.is_some() && self.stale.is_some() && !self.rebuild {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            crate::hub::wait_any(&[self.fd()], left.as_millis().max(1) as i32);
            self.pump()?;
        }
        // Each frame arrives together with its changed areas, so taking them and then
        // adopting the newest frame leaves `changes` holding the damage for exactly
        // these pixels.
        self.pump()?;
        self.grab(self.full())?;
        let (w, h) = (self.width as usize, self.height as usize);
        let mut out = vec![0u8; w * h * 4];
        let Some(f) = &self.current else {
            return Ok(out);
        };
        if !f.matches(w, h) {
            return Ok(out);
        }
        unsafe {
            let y = std::slice::from_raw_parts(f.y_ptr, f.stride_y * h);
            let uv = std::slice::from_raw_parts(f.uv_ptr, f.stride_uv * h.div_ceil(2));
            crate::convert::nv12_to_bgrx(y, f.stride_y, uv, f.stride_uv, w, h, &mut out);
        }
        Ok(out)
    }

    /// Rows [y0, y1) of the current frame in full colour (exact.rs). They come from a still,
    /// which takes a moment and is asked for here.
    pub fn settled_rows(&mut self, y0: usize, y1: usize) -> Read<'_> {
        if self.stale.is_some() || self.lost.is_some() || self.next.is_some() {
            return Ok(None);
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let Some(current) = self.current.as_deref().filter(|f| f.matches(w, h)) else {
            return Ok(None);
        };
        let still = self
            .still
            .get_or_insert_with(|| Still::new(self.geometry.display, w, h, self.wake_w.clone()));
        if let Some(e) = still.failed.take() {
            return Err(e);
        }
        let blocks = y0 / 16 * self.mb_cols..y1.div_ceil(16) * self.mb_cols;
        let ages = &self.changed_at[blocks];
        // Of what changed after it was asked for, the still may show either side.
        if still
            .get()
            .is_none_or(|(at, _)| ages.iter().any(|&t| t > at))
        {
            still.ask(self.changed);
        }
        let Some((at, picture)) = still.get() else {
            return Ok(None);
        };
        let px = picture.pixels();
        let (luma, chroma) = unsafe {
            (
                std::slice::from_raw_parts(current.y_ptr, current.stride_y * h),
                std::slice::from_raw_parts(current.uv_ptr, current.stride_uv * h.div_ceil(2)),
            )
        };
        let (mut unsure, mut later) = (Vec::new(), Vec::new());
        for (k, &t) in ages.iter().enumerate() {
            let block = (k % self.mb_cols, y0 / 16 + k / self.mb_cols);
            if t > at {
                later.push(k);
            } else if !agrees(
                (px, picture.stride),
                (luma, current.stride_y),
                (chroma, current.stride_uv),
                (w, h),
                block,
            ) {
                unsure.push(k);
            }
        }
        log::debug!(
            "exact text: of {} blocks, {} changed since the still and {} differ from the frame",
            ages.len(),
            later.len(),
            unsure.len()
        );
        Ok(Some(Rows {
            px: px[y0 * picture.stride..].into(),
            stride: picture.stride,
            unsure,
            later,
        }))
    }

    /// Frames are NV12 here, so the BGRX debug marker probe doesn't apply.
    pub fn bgrx(&self) -> Option<(&[u8], usize)> {
        None
    }

    /// The display changed or the stream ended: capture must be set up again.
    pub fn needs_rebuild(&self) -> bool {
        // A still screen sends no other frame to make up for one that was lost, unless
        // that frame is already here waiting to be adopted.
        let outdated = self.stream.is_some()
            && self.stale.is_none()
            && self.next.is_none()
            && self.lost.is_some_and(|t| t.elapsed() >= LOST_WAIT);
        self.rebuild
            || outdated
            || self
                .stream
                .as_ref()
                .is_some_and(|s| s.stopped.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::capture_display;

    #[test]
    fn keeps_the_selected_display_until_it_is_gone() {
        assert_eq!(capture_display(1, &[2, 1]), Some(1));
        assert_eq!(capture_display(1, &[2, 3]), Some(2));
        assert_eq!(capture_display(1, &[]), None);
    }
}
