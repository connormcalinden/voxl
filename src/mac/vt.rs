//! H.264 on the Mac's media engine with VideoToolbox (`--encoder=videotoolbox`), behind
//! the same interface as x264: NV12 in, Annex B out, a keyframe when asked for. From
//! tembo/voxl#37, #114 and #147.
//!
//! One stripe is the whole screen, so ScreenCaptureKit's own surface goes to the encoder
//! without a copy; with several, each is copied into a buffer of its session's pool. The
//! session runs in low-latency mode (real time, no reordering, no frame delay), and
//! `encode` waits for its frame.
//!
//! Quality follows x264's CRF where macOS allows it: the CRF becomes the lowest QP a
//! frame may use (on versions with `MinAllowedFrameQP`), so the stream doesn't spend
//! more than x264 would, and paint-overs (a lower CRF) sharpen it. The bitrate cap
//! becomes the average bitrate. x264's macroblock hints have no VideoToolbox equivalent;
//! the whole stripe is encoded.

use super::ffi::*;
use crate::annexb;
use crate::encoder::{Encoded, EncoderConfig, Planes};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use parking_lot::{Condvar, Mutex};
use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};

/// A CoreFoundation constant (a framework's `CFStringRef` global) as a reference.
unsafe fn cf<'a, T>(p: *const c_void) -> &'a T {
    &*(p as *const T)
}

/// `kVTCompressionPropertyKey_MinAllowedFrameQP`, if this macOS has it (newer versions
/// do); looked up at run time so voxl still starts on older ones.
fn min_qp_key() -> Option<CFStringRef> {
    let sym = unsafe {
        libc::dlsym(
            libc::RTLD_DEFAULT,
            c"kVTCompressionPropertyKey_MinAllowedFrameQP".as_ptr(),
        )
    };
    (!sym.is_null())
        .then(|| unsafe { *(sym as *const CFStringRef) })
        .filter(|k| !k.is_null())
}

/// What the output callback hands back.
#[derive(Default)]
struct Output {
    /// The latest frame the encoder finished with (emitted or dropped), by number.
    last: u64,
    /// That frame as Annex B, and whether it's a keyframe (None: dropped).
    frame: Option<(Vec<u8>, bool)>,
    error: Option<OSStatus>,
}

#[derive(Default)]
struct Shared {
    out: Mutex<Output>,
    cv: Condvar,
}

pub struct Encoder {
    session: VTCompressionSessionRef,
    /// The output callback's context; boxed so its address stays put.
    shared: Box<Shared>,
    submitted: u64,
    pts: i64,
    width: usize,
    height: usize,
    min_qp: Option<CFStringRef>,
    /// Rate last applied: CRF and kbit/s.
    applied: (f32, u32),
}

// A session may be used from any thread, one at a time.
unsafe impl Send for Encoder {}

extern "C" fn on_output(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OSStatus,
    _flags: u32,
    sample: CMSampleBufferRef,
) {
    let shared = unsafe { &*(refcon as *const Shared) };
    let frame = (status == 0 && !sample.is_null())
        .then(|| unsafe { annex_b(sample) })
        .flatten();
    let mut o = shared.out.lock();
    let n = frame_refcon as u64;
    // A callback for a dropped or timed-out submission can arrive after a later
    // frame. Do not let it overwrite the later frame or move the sequence back.
    if n <= o.last {
        return;
    }
    o.last = n;
    o.frame = frame;
    o.error = (status != 0).then_some(status);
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
        {
            return None;
        }
        if key {
            annexb::push(std::slice::from_raw_parts(set, size), &mut out);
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

impl Encoder {
    /// A hardware encoder, or an error if this Mac has none for these settings.
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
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
        let shared = Box::<Shared>::default();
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
                &*shared as *const Shared as *mut c_void,
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            return Err(format!("VTCompressionSessionCreate failed ({status})"));
        }
        let mut enc = Encoder {
            session,
            shared,
            submitted: 0,
            pts: 0,
            width: cfg.width as usize,
            height: cfg.height as usize,
            min_qp: min_qp_key(),
            applied: (-1.0, 0),
        };
        let f = CFBoolean::new(false);
        let fps = CFNumber::new_i32(cfg.fps as i32);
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

    /// Quality and bitrate cap, as for x264: `crf` becomes the lowest QP a frame may use,
    /// `max_kbps` the average bitrate.
    pub fn set_rate(&mut self, crf: f32, max_kbps: u32) {
        if (crf, max_kbps) == self.applied {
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

    /// As `set_rate`; VideoToolbox has no separate buffer size.
    pub fn set_rate_buf(&mut self, crf: f32, max_kbps: u32, _buf_kbit: u32) {
        self.set_rate(crf, max_kbps);
    }

    /// Encodes one picture and waits for it. Appends `header` zero bytes and Annex B to
    /// `out`, or nothing if the encoder dropped the frame.
    pub fn encode(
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
        let props = force_idr.then(|| unsafe {
            CFDictionary::<CFString, CFType>::from_slices(
                &[cf(kVTEncodeFrameOptionKey_ForceKeyFrame)],
                &[CFBoolean::new(true)],
            )
        });
        // Numbered, so a late callback for an earlier (dropped) frame isn't taken for it.
        self.submitted += 1;
        let n = self.submitted;
        let mut flags = 0;
        let status = unsafe {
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
        };
        if status != 0 {
            return Err(format!("VTCompressionSessionEncodeFrame failed ({status})"));
        }
        if flags & kVTEncodeInfo_FrameDropped != 0 {
            return Ok(Encoded::default());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut o = self.shared.out.lock();
        while o.last < n {
            if self.shared.cv.wait_until(&mut o, deadline).timed_out() {
                // Low-latency mode emits every frame at once; if this one is held back
                // anyway, have the encoder finish it (without the lock its callback takes).
                drop(o);
                let status = unsafe { VTCompressionSessionCompleteFrames(self.session, pts) };
                o = self.shared.out.lock();
                if o.last < n {
                    if status != 0 {
                        return Err(format!(
                            "VTCompressionSessionCompleteFrames failed ({status})"
                        ));
                    }
                    return Err("VideoToolbox didn't return the frame".into());
                }
            }
        }
        if let Some(e) = o.error.take() {
            return Err(format!("VideoToolbox encode failed ({e})"));
        }
        let mut encoded = Encoded::default();
        if let Some((data, key)) = o.frame.take() {
            out.reserve_exact(header + data.len());
            out.resize(out.len() + header, 0);
            out.extend_from_slice(&data);
            encoded.keyframe = key;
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

impl Drop for Encoder {
    fn drop(&mut self) {
        // No callbacks after this, so `shared` can go with the encoder.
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
        assert_eq!(output.error, Some(-20));
    }
}
