//! H.264 on the Mac's media engine with VideoToolbox (`--encoder=videotoolbox`), behind
//! the same interface as x264: NV12 in, Annex B out, a keyframe when asked for. From
//! tembo/voxl#37, #114 and #147.
//!
//! One stripe is the whole screen, so ScreenCaptureKit's own surface goes to the encoder
//! without a copy; with several, each is copied into a buffer of its session's pool. The
//! session runs in low-latency mode (real time, no reordering, no frame delay), and
//! `encode` waits for its frame. Every call into VideoToolbox waits for a system service
//! that may never answer, so a session lives on a thread that can be left behind.
//!
//! Voxl picks each frame's QP from the CRF and the bitrate cap (`crate::qp`) where the
//! encoder takes one, which turns its own rate control off. Elsewhere the CRF becomes the
//! lowest QP a frame may use (on versions with `MinAllowedFrameQP`) and the cap the average
//! bitrate, and the encoder may drop frames. x264's macroblock hints have no VideoToolbox
//! equivalent; the whole stripe is encoded.

use super::ffi::*;
use crate::annexb;
use crate::encoder::{Encoded, EncoderConfig, Planes};
use crate::qp::{FrameQp, Kind};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use parking_lot::{Condvar, Mutex};
use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A CoreFoundation constant (a framework's `CFStringRef` global) as a reference.
unsafe fn cf<'a, T>(p: *const c_void) -> &'a T {
    &*(p as *const T)
}

/// A VideoToolbox property key that only newer macOS versions have; looked up at run time
/// so voxl still starts on older ones.
fn optional_key(name: &CStr) -> Option<CFStringRef> {
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    (!sym.is_null())
        .then(|| unsafe { *(sym as *const CFStringRef) })
        .filter(|k| !k.is_null())
}

/// How far under the CRF x264's QP lands on a desktop: at CRF 24 it codes a keyframe of
/// text at 21, scrolling at 17-20.
const CRF_TO_QP: f32 = 3.0;

/// The frame rate to declare: `fps`, or what H.264 level 5.2 (the encoder's highest)
/// allows at this size. In low-latency mode it drops every frame if told more.
fn declared_fps(width: u32, height: u32, fps: u32) -> u32 {
    let mbs = width.div_ceil(16) * height.div_ceil(16);
    fps.min(2_073_600 / mbs.max(1)).max(1)
}

/// What the output callback hands back.
#[derive(Default)]
struct Output {
    /// The latest frame the encoder finished with (emitted or dropped), by number.
    last: u64,
    /// That frame as Annex B, and whether it's a keyframe (None: dropped).
    frame: Option<(Vec<u8>, bool)>,
    error: Option<String>,
}

#[derive(Default)]
struct Shared {
    out: Mutex<Output>,
    cv: Condvar,
}

/// A call never returned. Others may not either, so this process stays with x264.
static STUCK: AtomicBool = AtomicBool::new(false);

/// How long opening a session may take, and a frame (over `encode`'s own limit).
const OPEN_LIMIT: Duration = Duration::from_secs(5);
const FRAME_LIMIT: Duration = Duration::from_secs(3);

/// A picture its thread can keep, however long the encoder takes.
enum Picture {
    Surface(PixelBuffer),
    Copy {
        y: Vec<u8>,
        uv: Vec<u8>,
        stride_y: usize,
        stride_uv: usize,
    },
}

// CoreVideo buffers may be used and released on any thread.
unsafe impl Send for Picture {}

impl Picture {
    fn new(p: &Planes, width: usize, height: usize) -> Result<Self, String> {
        let Planes::Nv12 {
            y,
            uv,
            stride_y,
            stride_uv,
            surface,
        } = *p
        else {
            return Err("VideoToolbox takes NV12".into());
        };
        // The surface itself if it is exactly this picture.
        Ok(match surface {
            Some(pb)
                if unsafe {
                    CVPixelBufferGetWidth(pb) == width && CVPixelBufferGetHeight(pb) == height
                } =>
            {
                Picture::Surface(PixelBuffer(unsafe { CVPixelBufferRetain(pb) }))
            }
            _ => Picture::Copy {
                y: y[..y.len().min(stride_y * height)].to_vec(),
                uv: uv[..uv.len().min(stride_uv * height.div_ceil(2))].to_vec(),
                stride_y,
                stride_uv,
            },
        })
    }

    fn planes(&self) -> Planes<'_> {
        match self {
            Picture::Surface(pb) => Planes::Nv12 {
                y: &[],
                uv: &[],
                stride_y: 0,
                stride_uv: 0,
                surface: Some(pb.0),
            },
            Picture::Copy {
                y,
                uv,
                stride_y,
                stride_uv,
            } => Planes::Nv12 {
                y,
                uv,
                stride_y: *stride_y,
                stride_uv: *stride_uv,
                surface: None,
            },
        }
    }
}

struct Frame {
    picture: Picture,
    ts_ms: i64,
    force_idr: bool,
    header: usize,
    rate: (f32, u32),
}

type Reply = Result<(Encoded, Vec<u8>), String>;

/// A `Session` on its own thread, which also closes it.
pub struct Encoder {
    frames: mpsc::Sender<Frame>,
    replies: mpsc::Receiver<Reply>,
    width: usize,
    height: usize,
    rate: (f32, u32),
}

impl Encoder {
    /// A hardware encoder, or an error if this Mac has none for these settings.
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        if STUCK.load(Ordering::Relaxed) {
            return Err("it stopped answering earlier".into());
        }
        let (frames, rx) = mpsc::channel::<Frame>();
        let (tx, replies) = mpsc::channel::<Reply>();
        let config = cfg.clone();
        std::thread::Builder::new()
            .name("vt".into())
            .spawn(move || {
                super::interactive_thread();
                // This thread has no autorelease pool of its own.
                let opened = objc2::rc::autoreleasepool(|_| Session::new(&config));
                let mut session = match opened {
                    Ok(s) => s,
                    Err(e) => return drop(tx.send(Err(e))),
                };
                if tx.send(Ok(Default::default())).is_err() {
                    return;
                }
                while let Ok(f) = rx.recv() {
                    let reply = objc2::rc::autoreleasepool(|_| {
                        let mut out = Vec::new();
                        session.set_rate(f.rate.0, f.rate.1);
                        let planes = f.picture.planes();
                        let r = session.encode(&planes, f.ts_ms, f.force_idr, f.header, &mut out);
                        r.map(|e| (e, out))
                    });
                    // Capture needs the surface back before it hears of this frame.
                    drop(f);
                    if tx.send(reply).is_err() {
                        return;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let enc = Encoder {
            frames,
            replies,
            width: cfg.width as usize,
            height: cfg.height as usize,
            rate: (cfg.crf, cfg.max_kbps),
        };
        enc.reply(OPEN_LIMIT)?;
        Ok(enc)
    }

    fn reply(&self, limit: Duration) -> Reply {
        self.replies.recv_timeout(limit).unwrap_or_else(|_| {
            STUCK.store(true, Ordering::Relaxed);
            Err("VideoToolbox stopped answering".into())
        })
    }

    /// Quality and bitrate cap, as for x264, from the next frame on.
    pub fn set_rate(&mut self, crf: f32, max_kbps: u32) {
        self.rate = (crf, max_kbps);
    }

    /// As `set_rate`; VideoToolbox has no separate buffer size.
    pub fn set_rate_buf(&mut self, crf: f32, max_kbps: u32, _buf_kbit: u32) {
        self.set_rate(crf, max_kbps);
    }

    /// See `Session::encode`.
    pub fn encode(
        &mut self,
        p: &Planes,
        ts_ms: i64,
        force_idr: bool,
        header: usize,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        if STUCK.load(Ordering::Relaxed) {
            return Err("VideoToolbox stopped answering".into());
        }
        let frame = Frame {
            picture: Picture::new(p, self.width, self.height)?,
            ts_ms,
            force_idr,
            header,
            rate: self.rate,
        };
        let _ = self.frames.send(frame);
        let (encoded, data) = self.reply(FRAME_LIMIT)?;
        *out = data;
        Ok(encoded)
    }
}

struct Session {
    session: VTCompressionSessionRef,
    /// The output callback's context. Never freed (about 100 bytes a session), so a
    /// callback during or after teardown has somewhere to go.
    shared: &'static Shared,
    submitted: u64,
    /// The last frame submitted didn't come back in time.
    timed_out: bool,
    pts: i64,
    width: usize,
    height: usize,
    min_qp: Option<CFStringRef>,
    /// Voxl picks every frame's QP, passed under this key; None: VideoToolbox does.
    frame_qp: Option<(CFStringRef, FrameQp)>,
    /// The CRF for motion.
    crf: f32,
    /// Rate last applied: CRF and kbit/s.
    applied: (f32, u32),
}

extern "C" fn on_output(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OSStatus,
    _flags: u32,
    sample: CMSampleBufferRef,
) {
    let shared = unsafe { &*(refcon as *const Shared) };
    let (frame, error) = if status != 0 {
        (None, Some(format!("VideoToolbox encode failed ({status})")))
    } else if sample.is_null() {
        (None, None)
    } else {
        match unsafe { annex_b(sample) } {
            Some(f) => (Some(f), None),
            None => (None, Some("unreadable frame from VideoToolbox".into())),
        }
    };
    let mut o = shared.out.lock();
    let n = frame_refcon as u64;
    // A callback for a dropped or timed-out submission can arrive after a later
    // frame. Do not let it overwrite the later frame or move the sequence back.
    if n <= o.last {
        return;
    }
    o.last = n;
    o.frame = frame;
    o.error = error;
    shared.cv.notify_all();
}

/// An encoded sample as Annex B (SPS and PPS first on a keyframe), and whether it's a
/// keyframe.
unsafe fn annex_b(sample: CMSampleBufferRef) -> Option<(Vec<u8>, bool)> {
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    let not_sync = if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
        ptr::null()
    } else {
        CFDictionaryGetValue(
            CFArrayGetValueAtIndex(attachments, 0),
            kCMSampleAttachmentKey_NotSync,
        )
    };
    let key = not_sync.is_null() || !CFBooleanGetValue(not_sync);
    let desc = CMSampleBufferGetFormatDescription(sample);
    if desc.is_null() {
        return None;
    }
    let mut out = Vec::new();
    // The parameter sets, and how long the NAL unit length prefixes are.
    let (mut i, mut count, mut len_size) = (0, 1, 4);
    while i < count {
        let (mut set, mut size) = (ptr::null(), 0);
        if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            desc,
            i,
            &mut set,
            &mut size,
            &mut count,
            &mut len_size,
        ) != 0
            || set.is_null()
        {
            return None;
        }
        if key {
            let set = std::slice::from_raw_parts(set, size);
            let fixed = annexb::without_reordering(set);
            annexb::push(fixed.as_deref().unwrap_or(set), &mut out);
        }
        i += 1;
    }
    let block = CMSampleBufferGetDataBuffer(sample);
    if block.is_null() {
        return None;
    }
    let mut data = vec![0u8; CMBlockBufferGetDataLength(block)];
    if CMBlockBufferCopyDataBytes(block, 0, data.len(), data.as_mut_ptr().cast()) != 0 {
        return None;
    }
    annexb::from_avcc(&data, len_size as usize, &mut out)?;
    Some((out, key))
}

impl Session {
    fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        Self::open(cfg, true)
    }

    fn open(cfg: &EncoderConfig, hardware: bool) -> Result<Self, String> {
        let t = CFBoolean::new(true);
        let mut spec_keys: Vec<&CFString> = Vec::new();
        unsafe {
            spec_keys.push(cf(kVTVideoEncoderSpecification_EnableLowLatencyRateControl));
            if hardware {
                spec_keys.push(cf(
                    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
                ));
            }
        }
        let spec_values: Vec<&CFType> = spec_keys.iter().map(|_| t as &CFType).collect();
        let spec = CFDictionary::<CFString, CFType>::from_slices(&spec_keys, &spec_values);
        let nv12 = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
        let (w, h) = (
            CFNumber::new_i32(cfg.width as i32),
            CFNumber::new_i32(cfg.height as i32),
        );
        let iosurface = CFDictionary::<CFString, CFType>::empty();
        let attrs = unsafe {
            CFDictionary::<CFString, CFType>::from_slices(
                &[
                    cf(kCVPixelBufferPixelFormatTypeKey),
                    cf(kCVPixelBufferWidthKey),
                    cf(kCVPixelBufferHeightKey),
                    cf(kCVPixelBufferIOSurfacePropertiesKey),
                ],
                &[&nv12, &w, &h, &iosurface],
            )
        };
        let shared: &'static Shared = Box::leak(Box::default());
        let mut session = ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                cfg.width as i32,
                cfg.height as i32,
                kCMVideoCodecType_H264,
                CFRetained::as_ptr(&spec).as_ptr().cast(),
                CFRetained::as_ptr(&attrs).as_ptr().cast(),
                ptr::null(),
                on_output,
                shared as *const Shared as *mut c_void,
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            return Err(format!("VTCompressionSessionCreate failed ({status})"));
        }
        let mut enc = Session {
            session,
            shared,
            submitted: 0,
            timed_out: false,
            pts: 0,
            width: cfg.width as usize,
            height: cfg.height as usize,
            min_qp: optional_key(c"kVTCompressionPropertyKey_MinAllowedFrameQP"),
            frame_qp: None,
            crf: cfg.crf,
            applied: (-1.0, 0),
        };
        enc.frame_qp = enc
            .frame_qp_key()
            .map(|k| (k, FrameQp::new(enc.width, enc.height)));
        let f = CFBoolean::new(false);
        let fps = CFNumber::new_i32(declared_fps(cfg.width, cfg.height, cfg.fps) as i32);
        // Keyframes only when voxl asks for one (a new viewer, a lost frame).
        let keyint = CFNumber::new_i32(i32::MAX);
        unsafe {
            enc.set(kVTCompressionPropertyKey_RealTime, t);
            enc.set(kVTCompressionPropertyKey_AllowFrameReordering, f);
            enc.set(
                kVTCompressionPropertyKey_ProfileLevel,
                cf::<CFType>(kVTProfileLevel_H264_High_AutoLevel),
            );
            enc.set(
                kVTCompressionPropertyKey_H264EntropyMode,
                cf::<CFType>(kVTH264EntropyMode_CABAC),
            );
            enc.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &keyint);
            enc.set(kVTCompressionPropertyKey_ExpectedFrameRate, &fps);
            // BT.601 limited range, BT.709 primaries and sRGB transfer, as x264 marks it.
            enc.set(
                kVTCompressionPropertyKey_ColorPrimaries,
                cf::<CFType>(kCVImageBufferColorPrimaries_ITU_R_709_2),
            );
            enc.set(
                kVTCompressionPropertyKey_TransferFunction,
                cf::<CFType>(kCVImageBufferTransferFunction_sRGB),
            );
            enc.set(
                kVTCompressionPropertyKey_YCbCrMatrix,
                cf::<CFType>(kCVImageBufferYCbCrMatrix_ITU_R_601_4),
            );
        }
        // Low-latency H.264 uses long-term references by default, which some hardware
        // decoders get wrong (a frozen or garbled picture).
        if let Some(key) = optional_key(c"kVTCompressionPropertyKey_EnableLTR") {
            enc.set(key, f);
        }
        enc.set_rate(cfg.crf, cfg.max_kbps);
        let status = unsafe { VTCompressionSessionPrepareToEncodeFrames(enc.session) };
        if status != 0 {
            return Err(format!(
                "VideoToolbox couldn't prepare to encode ({status})"
            ));
        }
        Ok(enc)
    }

    /// Sets a session property; one this encoder doesn't support is skipped.
    fn set(&self, key: CFStringRef, value: &CFType) {
        let status =
            unsafe { VTSessionSetProperty(self.session, key, (value as *const CFType).cast()) };
        if status != 0 {
            log::debug!("VideoToolbox: {} not set ({status})", unsafe {
                cf_string(key)
            });
        }
    }

    /// The key for a frame's QP, if this session takes one. Then VideoToolbox's rate control
    /// is off and drops nothing; without it, frames over its budget never come out, and
    /// changes to its QP limits may be ignored once it runs.
    fn frame_qp_key(&self) -> Option<CFStringRef> {
        let supports = optional_key(c"kVTCompressionPropertyKey_SupportsBaseFrameQP")?;
        let key = optional_key(c"kVTEncodeFrameOptionKey_BaseFrameQP")?;
        let mut v = ptr::null();
        let status = unsafe { VTSessionCopyProperty(self.session, supports, ptr::null(), &mut v) };
        if v.is_null() {
            return None;
        }
        let yes = status == 0 && v == (CFBoolean::new(true) as *const CFBoolean).cast();
        unsafe { CFRelease(v) };
        yes.then_some(key)
    }

    /// A timed-out frame is still in the encoder, so any call into the session may block.
    fn stuck(&self) -> bool {
        self.timed_out && self.shared.out.lock().last < self.submitted
    }

    /// Quality and bitrate cap, as for x264: `crf` becomes the lowest QP a frame may use,
    /// `max_kbps` the average bitrate.
    fn set_rate(&mut self, crf: f32, max_kbps: u32) {
        if (crf, max_kbps) == self.applied || self.stuck() {
            return;
        }
        if self.frame_qp.is_some() {
            self.applied = (crf, max_kbps);
            return;
        }
        if max_kbps > 0 && max_kbps != self.applied.1 {
            let bps = CFNumber::new_i32((max_kbps as u64 * 1000).min(i32::MAX as u64) as i32);
            self.set(unsafe { kVTCompressionPropertyKey_AverageBitRate }, &bps);
        }
        if let Some(key) = self.min_qp.filter(|_| crf != self.applied.0) {
            self.set(key, &CFNumber::new_i32(crf.round().clamp(1.0, 51.0) as i32));
        }
        self.applied = (crf, max_kbps);
    }

    /// Encodes one picture and waits for it. Appends `header` zero bytes and Annex B to
    /// `out`, or nothing if the encoder dropped the frame. After an error, later frames may
    /// refer to the lost one, so ask for a keyframe.
    fn encode(
        &mut self,
        p: &Planes,
        ts_ms: i64,
        force_idr: bool,
        header: usize,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        let Planes::Nv12 { surface, .. } = p else {
            return Err("VideoToolbox takes NV12".into());
        };
        if self.stuck() {
            return Err("VideoToolbox still hasn't returned an earlier frame".into());
        }
        self.timed_out = false;
        // The surface itself if it is exactly this picture, else a copy of the planes.
        // Capture holds it locked for reading, which the encoder's own reads allow.
        let own;
        let pb = match *surface {
            Some(pb)
                if unsafe {
                    CVPixelBufferGetWidth(pb) == self.width
                        && CVPixelBufferGetHeight(pb) == self.height
                } =>
            {
                pb
            }
            _ => {
                own = self.copy(p)?;
                own.0
            }
        };
        // Strictly increasing pts even if the wall clock stalls.
        self.pts = ts_ms.max(self.pts + 1);
        let pts = CMTime {
            value: self.pts,
            timescale: 1000,
            flags: kCMTimeFlags_Valid,
            epoch: 0,
        };
        let (crf, max_kbps) = self.applied;
        let kind = match force_idr {
            true => Kind::Key,
            false if crf < self.crf => Kind::Sharpen,
            false => Kind::Motion,
        };
        let qp = self
            .frame_qp
            .as_mut()
            .map(|(k, q)| (*k, q.pick(crf - CRF_TO_QP, max_kbps, self.pts, kind)));
        let number = qp.map(|(_, q)| CFNumber::new_i32(q));
        let mut options: Vec<(&CFString, &CFType)> = Vec::new();
        if force_idr {
            options.push((
                unsafe { cf(kVTEncodeFrameOptionKey_ForceKeyFrame) },
                CFBoolean::new(true),
            ));
        }
        if let (Some((k, _)), Some(n)) = (qp, &number) {
            options.push((unsafe { cf(k) }, n));
        }
        let (keys, values): (Vec<_>, Vec<_>) = options.into_iter().unzip();
        let props = (!keys.is_empty())
            .then(|| CFDictionary::<CFString, CFType>::from_slices(&keys, &values));
        // Numbered, so a late callback for an earlier (dropped) frame isn't taken for it.
        self.submitted += 1;
        let n = self.submitted;
        let mut flags = 0;
        // This thread has no autorelease pool of its own.
        let status = objc2::rc::autoreleasepool(|_| unsafe {
            VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                pts,
                CMTime::default(),
                props
                    .as_ref()
                    .map_or(ptr::null(), |d| CFRetained::as_ptr(d).as_ptr().cast()),
                n as *mut c_void,
                &mut flags,
            )
        });
        if status != 0 {
            return Err(format!("VTCompressionSessionEncodeFrame failed ({status})"));
        }
        if flags & kVTEncodeInfo_FrameDropped != 0 {
            return Ok(Encoded::default());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut o = self.shared.out.lock();
        while o.last < n {
            // No VTCompressionSessionCompleteFrames here: it waits without a limit.
            if self.shared.cv.wait_until(&mut o, deadline).timed_out() && o.last < n {
                self.timed_out = true;
                return Err("VideoToolbox didn't return the frame".into());
            }
        }
        if let Some(e) = o.error.take() {
            return Err(e);
        }
        let mut encoded = Encoded::default();
        if let Some((data, key)) = o.frame.take() {
            out.reserve_exact(header + data.len());
            out.resize(out.len() + header, 0);
            out.extend_from_slice(&data);
            encoded.keyframe = key;
            if let (Some((_, q)), Some((_, qp))) = (&mut self.frame_qp, qp) {
                q.note(qp, data.len(), kind);
                encoded.above = qp as f32 - (crf - CRF_TO_QP).max(1.0);
            }
        }
        Ok(encoded)
    }

    /// The picture in a pixel buffer from the session's pool.
    fn copy(&self, p: &Planes) -> Result<PixelBuffer, String> {
        let Planes::Nv12 {
            y,
            uv,
            stride_y,
            stride_uv,
            ..
        } = *p
        else {
            return Err("VideoToolbox takes NV12".into());
        };
        let pool = unsafe { VTCompressionSessionGetPixelBufferPool(self.session) };
        if pool.is_null() {
            return Err("VideoToolbox has no pixel buffer pool".into());
        }
        let mut pb = ptr::null_mut();
        let status = unsafe { CVPixelBufferPoolCreatePixelBuffer(ptr::null(), pool, &mut pb) };
        if status != 0 || pb.is_null() {
            return Err(format!("no pixel buffer for VideoToolbox ({status})"));
        }
        let buffer = PixelBuffer(pb);
        let (w, h) = (self.width, self.height);
        unsafe {
            let status = CVPixelBufferLockBaseAddress(pb, 0);
            if status != 0 {
                return Err(format!("pixel buffer not writable ({status})"));
            }
            for (plane, src, stride, width, rows) in [
                (0, y, stride_y, w, h),
                (1, uv, stride_uv, w.div_ceil(2) * 2, h.div_ceil(2)),
            ] {
                let dst = CVPixelBufferGetBaseAddressOfPlane(pb, plane) as *mut u8;
                let dst_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, plane);
                if dst.is_null() || dst_stride < width {
                    CVPixelBufferUnlockBaseAddress(pb, 0);
                    return Err("unexpected pixel buffer layout".into());
                }
                for row in 0..rows {
                    std::slice::from_raw_parts_mut(dst.add(row * dst_stride), width)
                        .copy_from_slice(&src[row * stride..][..width]);
                }
            }
            CVPixelBufferUnlockBaseAddress(pb, 0);
        }
        Ok(buffer)
    }
}

/// A pixel buffer this holds a reference to.
struct PixelBuffer(CVPixelBufferRef);

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        unsafe { CVPixelBufferRelease(self.0) }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session as CFTypeRef);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_late_callback_from_an_older_submission() {
        let shared = Shared::default();
        let context: *mut c_void = (&shared as *const Shared).cast_mut().cast();
        for (n, status) in [(2, -20), (1, -10)] {
            on_output(
                context,
                ptr::without_provenance_mut(n),
                status,
                0,
                ptr::null(),
            );
        }
        let output = shared.out.lock();
        assert_eq!(output.last, 2);
        assert!(output.error.as_ref().unwrap().contains("-20"));
    }

    #[test]
    fn declares_a_frame_rate_within_level_5_2() {
        assert_eq!(declared_fps(2560, 1440, 60), 60);
        assert_eq!(declared_fps(3840, 2160, 120), 64);
        assert_eq!(declared_fps(5120, 2880, 60), 36);
    }
}
