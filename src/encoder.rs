//! The H.264 encoder: libx264 tuned for low-latency desktop streaming, or with
//! `--encoder=videotoolbox` on a Mac, its media engine (`mac::vt`), or with
//! `--encoder=nvenc` on Linux, an NVIDIA GPU's encoder (`nvenc`).

#![allow(
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    dead_code
)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/x264.rs"));
}

use std::ffi::CString;
use std::ptr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Csp {
    I420,
    Nv12,
}

#[derive(Clone)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub preset: String,
    pub threads: u32,
    pub crf: f32,
    /// VBV cap in kbit/s (0 = uncapped).
    pub max_kbps: u32,
    pub csp: Csp,
    /// Encode in hardware if this machine can (macOS: VideoToolbox, Linux: NVENC).
    pub hardware: bool,
}

pub enum Encoder {
    /// Boxed: x264's parameters are over a kilobyte.
    X264(Box<X264>),
    #[cfg(target_os = "macos")]
    VideoToolbox(crate::mac::vt::Encoder),
    #[cfg(target_os = "linux")]
    Nvenc(crate::nvenc::Encoder),
    #[cfg(test)]
    Fake(fake::Fake),
}

impl Encoder {
    /// A hardware encoder if `cfg.hardware` asks for one and this machine has one,
    /// otherwise x264.
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        #[cfg(all(test, not(target_os = "macos")))]
        if let Some(e) = cfg.hardware.then(fake::Fake::open).flatten() {
            return Ok(Encoder::Fake(e));
        }
        #[cfg(target_os = "macos")]
        if cfg.hardware {
            match crate::mac::vt::Encoder::new(cfg) {
                Ok(e) => return Ok(Encoder::VideoToolbox(e)),
                Err(e) => log::warn!("VideoToolbox unavailable ({e}); encoding with x264"),
            }
        }
        #[cfg(all(target_os = "linux", not(test)))]
        if cfg.hardware {
            match crate::nvenc::Encoder::new(cfg) {
                Ok(e) => return Ok(Encoder::Nvenc(e)),
                // The default, so nothing to warn of where there is no NVIDIA GPU.
                Err(e) => log::info!("NVENC unavailable ({e}); encoding with x264"),
            }
        }
        X264::new(cfg).map(|e| Encoder::X264(Box::new(e)))
    }

    /// Encodes in hardware: x264's threads and per-frame QPs don't apply, and a frame may
    /// be dropped (no output).
    pub fn is_hardware(&self) -> bool {
        !matches!(self, Encoder::X264(_))
    }

    /// Whether `encode` has a use for `mb_info`.
    pub fn takes_hints(&self) -> bool {
        match self {
            Encoder::X264(_) => true,
            #[cfg(target_os = "linux")]
            Encoder::Nvenc(_) => true,
            #[cfg(any(target_os = "macos", test))]
            _ => false,
        }
    }

    /// Whether `release` has something to free.
    pub fn can_release(&self) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Encoder::Nvenc(e) => e.is_open(),
            _ => false,
        }
    }

    /// Frees what a hardware encoder holds while nobody watches. The next frame opens it
    /// again, and is a keyframe.
    pub fn release(&mut self) {
        #[cfg(target_os = "linux")]
        if let Encoder::Nvenc(e) = self {
            e.release();
        }
    }

    /// The most bits a frame that isn't a keyframe should take, for NVENC, which gets them
    /// here instead of from `set_rate`.
    pub fn set_frame_bits(&mut self, #[allow(unused)] bits: f64) {
        #[cfg(target_os = "linux")]
        if let Encoder::Nvenc(e) = self {
            e.set_frame_bits(bits, false);
        }
    }

    /// See `X264::set_rate`.
    pub fn set_rate(&mut self, crf: f32, max_kbps: u32) {
        match self {
            Encoder::X264(e) => e.set_rate(crf, max_kbps),
            #[cfg(target_os = "macos")]
            Encoder::VideoToolbox(e) => e.set_rate(crf, max_kbps),
            #[cfg(target_os = "linux")]
            Encoder::Nvenc(e) => e.set_quality(crf),
            #[cfg(test)]
            Encoder::Fake(_) => {}
        }
    }

    /// See `X264::set_rate_buf`.
    pub fn set_rate_buf(&mut self, crf: f32, max_kbps: u32, buf_kbit: u32) {
        match self {
            Encoder::X264(e) => e.set_rate_buf(crf, max_kbps, buf_kbit),
            #[cfg(target_os = "macos")]
            Encoder::VideoToolbox(e) => e.set_rate_buf(crf, max_kbps, buf_kbit),
            #[cfg(target_os = "linux")]
            Encoder::Nvenc(e) => {
                e.set_quality(crf);
                e.set_frame_bits(buf_kbit as f64 * 1000.0, true);
            }
            #[cfg(test)]
            Encoder::Fake(_) => {}
        }
    }

    /// See `X264::encode`. A hardware encoder ignores `qp`, VideoToolbox `mb_info` too.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        p: &Planes,
        ts_ms: i64,
        force_idr: bool,
        qp: Option<i32>,
        mb_info: Option<&mut [u8]>,
        header: usize,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        match self {
            Encoder::X264(e) => e.encode(p, ts_ms, force_idr, qp, mb_info, header, out),
            #[cfg(target_os = "macos")]
            Encoder::VideoToolbox(e) => e.encode(p, ts_ms, force_idr, header, out),
            #[cfg(target_os = "linux")]
            Encoder::Nvenc(e) => e.encode(p, ts_ms, force_idr, mb_info.as_deref(), header, out),
            #[cfg(test)]
            Encoder::Fake(e) => e.encode(p, force_idr, header, out),
        }
    }
}

pub struct X264 {
    h: *mut ffi::x264_t,
    param: ffi::x264_param_t,
    pic: ffi::x264_picture_t,
    pts: i64,
    /// The macroblock hints of this frame and the last. With sliced threads x264 deblocks a
    /// frame after `encode` has returned it, going by its hints, and is done with it only
    /// once the next `encode` returns.
    mb_info: [Vec<u8>; 2],
    debug_marker: bool,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for X264 {}

pub enum Planes<'a> {
    I420 {
        y: &'a [u8],
        u: &'a [u8],
        v: &'a [u8],
        stride_y: usize,
        stride_uv: usize,
    },
    Nv12 {
        y: &'a [u8],
        uv: &'a [u8],
        stride_y: usize,
        stride_uv: usize,
        /// The pixel buffer `y` and `uv` start at the top left of, for VideoToolbox.
        #[cfg(target_os = "macos")]
        surface: Option<crate::mac::ffi::CVPixelBufferRef>,
    },
}

impl X264 {
    pub fn new(cfg: &EncoderConfig) -> Result<Self, String> {
        unsafe {
            let mut param: ffi::x264_param_t = std::mem::zeroed();
            let preset = CString::new(cfg.preset.as_str()).unwrap();
            let tune = c"zerolatency";
            if ffi::x264_param_default_preset(&mut param, preset.as_ptr(), tune.as_ptr()) < 0 {
                return Err(format!("bad x264 preset {}", cfg.preset));
            }
            let x264_csp = match cfg.csp {
                Csp::I420 => ffi::X264_CSP_I420 as i32,
                Csp::Nv12 => ffi::X264_CSP_NV12 as i32,
            };
            param.i_width = cfg.width as i32;
            param.i_height = cfg.height as i32;
            param.i_csp = x264_csp;
            param.i_fps_num = cfg.fps;
            param.i_fps_den = 1;
            param.i_timebase_num = 1;
            param.i_timebase_den = 1000;
            // VFR input costs a frame of encoder delay (duration estimation).
            param.b_vfr_input = 0;
            param.i_threads = cfg.threads as i32;
            param.b_sliced_threads = (cfg.threads > 1) as i32;
            param.i_slice_count = cfg.threads as i32;
            param.i_keyint_max = ffi::X264_KEYINT_MAX_INFINITE as i32;
            param.i_keyint_min = 1;
            param.i_scenecut_threshold = 0;
            param.b_intra_refresh = 0;
            param.i_bframe = 0;
            param.b_annexb = 1;
            param.b_repeat_headers = 1;
            param.b_aud = 0;
            param.i_log_level = if std::env::var("VOXL_X264_INFO").as_deref() == Ok("debug") {
                // Per-frame QP, macroblock types and size.
                ffi::X264_LOG_DEBUG
            } else if std::env::var("VOXL_X264_INFO").is_ok() {
                ffi::X264_LOG_INFO
            } else {
                ffi::X264_LOG_WARNING
            } as i32;
            param.rc.i_rc_method = ffi::X264_RC_CRF as i32;
            param.rc.f_rf_constant = cfg.crf;
            param.rc.i_lookahead = 0;
            // ultrafast's diamond search only follows motion of a few pixels, so a dragged
            // window or a fast scroll would be coded as new pixels every frame. UMH finds
            // those shifts (a third of the bits for a window drag) for about the same CPU.
            param.analyse.i_me_method = ffi::X264_ME_UMH as i32;
            param.analyse.i_me_range = 64;
            // ultrafast searches whole pixels only, which suits text and windows. Subpixel vectors
            // halve the bits of video. Most of their cost, the interpolated reference, is paid
            // after the frame is out.
            param.analyse.i_subpel_refine = param.analyse.i_subpel_refine.max(1);
            // Per-macroblock "unchanged" hints from X damage let x264 skip analysis.
            param.analyse.b_mb_info = (std::env::var("VOXL_NO_MBINFO").is_err()) as i32;
            param.i_sync_lookahead = 0;
            param.rc.b_mb_tree = 0;
            if cfg.max_kbps > 0 {
                param.rc.i_vbv_max_bitrate = cfg.max_kbps as i32;
                // ~1.25 frames of buffer keeps single-frame spikes bounded.
                param.rc.i_vbv_buffer_size = vbv_buffer_kbit(cfg.max_kbps, cfg.fps) as i32;
            }
            // sRGB content (BT.709 primaries, sRGB transfer) in BT.601 limited range,
            // matching libyuv ARGBToI420 and the macOS NV12 capture.
            param.vui.i_colorprim = 1;
            param.vui.i_transfer = 13; // IEC 61966-2-1: every capture path delivers sRGB
            param.vui.i_colmatrix = 6;
            param.vui.b_fullrange = 0;
            let profile = c"high";
            ffi::x264_param_apply_profile(&mut param, profile.as_ptr());

            let h = ffi::x264_encoder_open(&mut param);
            if h.is_null() {
                return Err("x264_encoder_open failed".into());
            }
            let mut pic: ffi::x264_picture_t = std::mem::zeroed();
            ffi::x264_picture_init(&mut pic);
            pic.img.i_csp = x264_csp;
            pic.img.i_plane = match cfg.csp {
                Csp::I420 => 3,
                Csp::Nv12 => 2,
            };
            Ok(X264 {
                h,
                param,
                pic,
                pts: 0,
                mb_info: Default::default(),
                debug_marker: std::env::var("VOXL_DEBUG_MARKER").is_ok(),
                width: cfg.width,
                height: cfg.height,
            })
        }
    }

    /// Reconfigure rate control on the fly (buffer of ~1.25 frames at `max_kbps`).
    pub fn set_rate(&mut self, crf: f32, max_kbps: u32) {
        self.set_rate_buf(
            crf,
            max_kbps,
            vbv_buffer_kbit(max_kbps, self.param.i_fps_num),
        );
    }

    /// Reconfigure rate control with an explicit VBV buffer (kbit).
    pub fn set_rate_buf(&mut self, crf: f32, max_kbps: u32, buf_kbit: u32) {
        unsafe {
            self.param.rc.f_rf_constant = crf;
            if max_kbps > 0 {
                self.param.rc.i_vbv_max_bitrate = max_kbps as i32;
                self.param.rc.i_vbv_buffer_size = buf_kbit.max(1) as i32;
            }
            ffi::x264_encoder_reconfig(self.h, &mut self.param);
        }
    }

    /// Encode one picture. `force_idr` requests a keyframe, `qp` (if set) forces the frame QP.
    /// Appends Annex-B output to `out` (reserving `header` leading zero bytes first when `out` is
    /// empty and output is produced, so callers avoid over-allocating before x264 reports `size`).
    /// `mb_info` (one byte per macroblock, X264_MBINFO_CONSTANT for unchanged ones) lets
    /// x264 skip analysis of static areas; x264 gets a copy.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        p: &Planes,
        ts_ms: i64,
        force_idr: bool,
        qp: Option<i32>,
        mb_info: Option<&mut [u8]>,
        header: usize,
        out: &mut Vec<u8>,
    ) -> Result<Encoded, String> {
        unsafe {
            match p {
                Planes::I420 {
                    y,
                    u,
                    v,
                    stride_y,
                    stride_uv,
                } => {
                    self.pic.img.plane[0] = y.as_ptr() as *mut u8;
                    self.pic.img.plane[1] = u.as_ptr() as *mut u8;
                    self.pic.img.plane[2] = v.as_ptr() as *mut u8;
                    self.pic.img.i_stride[0] = *stride_y as i32;
                    self.pic.img.i_stride[1] = *stride_uv as i32;
                    self.pic.img.i_stride[2] = *stride_uv as i32;
                }
                Planes::Nv12 {
                    y,
                    uv,
                    stride_y,
                    stride_uv,
                    ..
                } => {
                    self.pic.img.plane[0] = y.as_ptr() as *mut u8;
                    self.pic.img.plane[1] = uv.as_ptr() as *mut u8;
                    self.pic.img.plane[2] = ptr::null_mut();
                    self.pic.img.i_stride[0] = *stride_y as i32;
                    self.pic.img.i_stride[1] = *stride_uv as i32;
                    self.pic.img.i_stride[2] = 0;
                }
            }
            self.pic.i_type = if force_idr {
                ffi::X264_TYPE_IDR as i32
            } else {
                ffi::X264_TYPE_AUTO as i32
            };
            self.pic.i_qpplus1 = qp.map(|q| q + 1).unwrap_or(0);
            self.pic.prop.mb_info = match mb_info {
                Some(m) => {
                    self.mb_info.swap(0, 1);
                    let info = &mut self.mb_info[0];
                    info.clear();
                    info.extend_from_slice(m);
                    info.as_mut_ptr()
                }
                None => ptr::null_mut(),
            };
            self.pic.prop.mb_info_free = None;
            // Strictly increasing pts even if the wall clock stalls.
            self.pts = ts_ms.max(self.pts + 1);
            self.pic.i_pts = self.pts;
            let mut nals: *mut ffi::x264_nal_t = ptr::null_mut();
            let mut n: i32 = 0;
            let mut pic_out: ffi::x264_picture_t = std::mem::zeroed();
            let size =
                ffi::x264_encoder_encode(self.h, &mut nals, &mut n, &mut self.pic, &mut pic_out);
            if size < 0 {
                return Err("x264_encoder_encode failed".into());
            }
            if size > 0 && !nals.is_null() {
                // NAL payloads are contiguous in memory. Size the output buffer once we
                // know the exact payload length rather than over-allocating 64 KiB for
                // small delta frames.
                let payload = std::slice::from_raw_parts((*nals).p_payload, size as usize);
                if out.is_empty() && header > 0 {
                    out.reserve_exact(header + payload.len());
                    out.resize(header, 0);
                } else {
                    out.reserve(payload.len());
                }
                out.extend_from_slice(payload);
            }
            if self.debug_marker {
                log::info!(
                    "x264 out {} bytes, delayed {}, pts in {} out {}",
                    size,
                    ffi::x264_encoder_delayed_frames(self.h),
                    self.pts,
                    pic_out.i_pts
                );
            }
            Ok(Encoded {
                keyframe: pic_out.b_keyframe != 0,
                // Undocumented as an output, but x264 has filled it in for years and
                // FFmpeg's libx264 wrapper reads it the same way.
                qp: (pic_out.i_qpplus1 > 0).then(|| (pic_out.i_qpplus1 - 1) as f32),
                crf_avg: pic_out.prop.f_crf_avg as f32,
                above: 0.0,
            })
        }
    }
}

/// A VBV buffer of 1.25 frames at `max_kbps`, rounded up: x264 treats a buffer under
/// 1.1 frames as a single-frame VBV, which may lower rows of a frame below its starting
/// QP (video.rs's MotionQuality relies on it not doing that).
fn vbv_buffer_kbit(max_kbps: u32, fps: u32) -> u32 {
    (max_kbps * 5).div_ceil(4 * fps.max(1))
}

/// What the encoder made of one picture.
#[derive(Default)]
pub struct Encoded {
    pub keyframe: bool,
    /// The QP x264 started the frame at, rounded (None if x264 didn't say). VBV may
    /// have raised rows of the frame above it; x264 doesn't report the average.
    pub qp: Option<f32>,
    /// x264's "average effective CRF": the CRF the frame was encoded with plus what VBV
    /// added to its average QP, before the frame and within it.
    pub crf_avg: f32,
    /// Hardware: QP steps its bitrate cap put this frame above the quality asked for.
    pub above: f32,
}

impl Drop for X264 {
    fn drop(&mut self) {
        unsafe { ffi::x264_encoder_close(self.h) }
    }
}

/// A hardware encoder for tests that misbehaves on cue.
#[cfg(test)]
pub mod fake {
    use super::{Encoded, Planes};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::Duration;

    /// What becomes of one frame.
    #[derive(Clone, Copy, Debug)]
    pub enum Act {
        Good,
        /// Dropped before it was encoded: no output, and nothing refers to it.
        Drop,
        /// Encoded as a delta frame although a keyframe was asked for.
        Delta,
        /// An error, with the frame kept as the next one's reference (the worst case).
        Fail,
        Slow(Duration),
        /// Not a frame: no hardware encoder opens.
        Gone,
    }

    thread_local! {
        static SCRIPT: RefCell<VecDeque<Act>> = const { RefCell::new(VecDeque::new()) };
    }

    /// The next hardware encoder this thread opens follows `script`, as do those opened
    /// after it where it encodes. Once the script is through, frames are good.
    pub fn script(script: &[Act]) {
        SCRIPT.set(script.iter().copied().collect());
    }

    pub struct Fake {
        /// Taken along to the thread that encodes.
        script: VecDeque<Act>,
        n: u32,
        reference: Option<u32>,
    }

    /// One frame of `Fake`'s output.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Frame {
        pub n: u32,
        /// The frame this one builds on (None: a keyframe).
        pub reference: Option<u32>,
        /// The picture's first luma sample.
        pub luma: u8,
    }

    const MAGIC: &[u8] = b"fake";

    impl Frame {
        pub fn parse(data: &[u8]) -> Option<Frame> {
            let d = data.strip_prefix(MAGIC)?;
            let int = |i: usize| u32::from_be_bytes(d[i..i + 4].try_into().unwrap());
            Some(Frame {
                n: int(0),
                reference: (int(4) > 0).then(|| int(4)),
                luma: d[8],
            })
        }
    }

    impl Fake {
        pub(super) fn open() -> Option<Fake> {
            let mut script = SCRIPT.take();
            if let Some(Act::Gone) = script.front() {
                script.pop_front();
                return None;
            }
            Some(Fake {
                script,
                n: 0,
                reference: None,
            })
        }

        pub(super) fn encode(
            &mut self,
            p: &Planes,
            force_idr: bool,
            header: usize,
            out: &mut Vec<u8>,
        ) -> Result<Encoded, String> {
            if !self.script.is_empty() {
                SCRIPT.set(std::mem::take(&mut self.script));
            }
            let act = SCRIPT.with_borrow_mut(|s| s.pop_front().unwrap_or(Act::Good));
            match act {
                Act::Drop => return Ok(Encoded::default()),
                Act::Slow(t) => std::thread::sleep(t),
                _ => {}
            }
            self.n += 1;
            let reference = self
                .reference
                .replace(self.n)
                .filter(|_| !force_idr || matches!(act, Act::Delta));
            if let Act::Fail = act {
                return Err("scripted failure".into());
            }
            let (Planes::I420 { y, .. } | Planes::Nv12 { y, .. }) = p;
            out.resize(header, 0);
            out.extend_from_slice(MAGIC);
            out.extend_from_slice(&self.n.to_be_bytes());
            out.extend_from_slice(&reference.unwrap_or(0).to_be_bytes());
            out.push(y[0]);
            Ok(Encoded {
                keyframe: reference.is_none(),
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    #[test]
    fn nv12_encodes_with_padded_strides_and_exact_header_buffer() {
        let (w, h) = (64usize, 48usize);
        let (sy, suv) = (96usize, 96usize);
        let mut y = vec![16u8; sy * h];
        let mut uv = vec![128u8; suv * (h / 2)];
        for r in 0..h {
            for x in 0..w {
                y[r * sy + x] = ((x * 3 + r * 5) & 0xff) as u8;
            }
        }
        for r in 0..h / 2 {
            for x in 0..w / 2 {
                uv[r * suv + x * 2] = 100;
                uv[r * suv + x * 2 + 1] = 160;
            }
        }
        let mut enc = Encoder::new(&EncoderConfig {
            width: w as u32,
            height: h as u32,
            fps: 30,
            preset: "ultrafast".into(),
            threads: 1,
            crf: 24.0,
            max_kbps: 2000,
            csp: Csp::Nv12,
            hardware: false,
        })
        .unwrap();
        let planes = Planes::Nv12 {
            y: &y,
            uv: &uv,
            stride_y: sy,
            stride_uv: suv,
            #[cfg(target_os = "macos")]
            surface: None,
        };
        let mut out = Vec::new();
        let e = enc
            .encode(&planes, 0, true, None, None, 16, &mut out)
            .unwrap();
        assert!(e.keyframe);
        assert!(out.len() > 16);
        assert!(out[..16].iter().all(|&b| b == 0));
        // Exact-sized buffer avoids pinning 64 KiB for small frames.
        assert!(out.capacity() < 64 << 10);
        // Delta frame with stripe offset at even row 16.
        let stripe_planes = Planes::Nv12 {
            y: &y[16 * sy..],
            uv: &uv[8 * suv..],
            stride_y: sy,
            stride_uv: suv,
            #[cfg(target_os = "macos")]
            surface: None,
        };
        let mut enc_stripe = Encoder::new(&EncoderConfig {
            width: w as u32,
            height: 32,
            fps: 30,
            preset: "ultrafast".into(),
            threads: 1,
            crf: 24.0,
            max_kbps: 2000,
            csp: Csp::Nv12,
            hardware: false,
        })
        .unwrap();
        let mut out2 = Vec::new();
        let e2 = enc_stripe
            .encode(&stripe_planes, 33, true, None, None, 16, &mut out2)
            .unwrap();
        assert!(e2.keyframe && out2.len() > 16);
    }

    /// x264 deblocks a frame of sliced threads after `encode` returns, going by its hints: they
    /// must still be there while the next frame's come in.
    #[test]
    fn hints_outlive_the_frame_they_came_with() {
        let (w, h) = (640usize, 256usize);
        let mut enc = X264::new(&EncoderConfig {
            width: w as u32,
            height: h as u32,
            fps: 60,
            preset: "superfast".into(),
            threads: 4,
            crf: 24.0,
            max_kbps: 0,
            csp: Csp::I420,
            hardware: false,
        })
        .unwrap();
        let (y, uv) = (vec![60u8; w * h], vec![128u8; w * h / 4]);
        let planes = Planes::I420 {
            y: &y,
            u: &uv,
            v: &uv,
            stride_y: w,
            stride_uv: w / 2,
        };
        let mut before = Vec::new();
        for f in 0..4 {
            let mut hints = vec![1u8; w / 16 * h / 16];
            hints[f] = 0;
            let mut out = Vec::new();
            enc.encode(
                &planes,
                f as i64,
                f == 0,
                None,
                Some(&mut hints),
                0,
                &mut out,
            )
            .unwrap();
            assert_eq!(enc.mb_info[1], before);
            before = enc.mb_info[0].clone();
        }
    }

    /// cargo test --release encode_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn encode_cost() {
        let (w, h) = (2560usize, 1600usize);
        let mbs = (w / 16) * (h / 16);
        let threads: u32 = std::env::var("T")
            .ok()
            .and_then(|t| t.parse().ok())
            .unwrap_or(1);
        #[cfg(unix)]
        let cpu = || unsafe {
            let mut r: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut r);
            (r.ru_utime.tv_sec + r.ru_stime.tv_sec) as f64 * 1e3
                + (r.ru_utime.tv_usec + r.ru_stime.tv_usec) as f64 / 1e3
        };
        // Process CPU time isn't wired up on Windows; wall times still print.
        #[cfg(windows)]
        let cpu = || 0.0;
        for (label, hint) in [("no hints", false), ("hints", true)] {
            let mut enc = Encoder::new(&EncoderConfig {
                width: w as u32,
                height: h as u32,
                fps: 60,
                preset: "ultrafast".into(),
                threads,
                crf: 24.0,
                max_kbps: 30000,
                csp: Csp::I420,
                hardware: false,
            })
            .unwrap();
            let mut y = vec![0u8; w * h];
            let (u, v) = (vec![128u8; w * h / 4], vec![128u8; w * h / 4]);
            for (i, p) in y.iter_mut().enumerate() {
                *p = ((i % w) ^ (i / w)) as u8;
            }
            let mut out = Vec::new();
            let mut total = std::time::Duration::ZERO;
            let mut cpu_ms = 0.0;
            for f in 0..120 {
                // A 640x360 region changes every frame; the rest stays still.
                for row in 0..360 {
                    for x in 0..640 {
                        y[row * w + x] = (x + row + f * 7) as u8;
                    }
                }
                let mut info: Vec<u8> = (0..mbs)
                    .map(|i| ((i % (w / 16)) >= 40 || (i / (w / 16)) >= 23) as u8)
                    .collect();
                let planes = Planes::I420 {
                    y: &y,
                    u: &u,
                    v: &v,
                    stride_y: w,
                    stride_uv: w / 2,
                };
                out.clear();
                let t = std::time::Instant::now();
                let c0 = cpu();
                enc.encode(
                    &planes,
                    f as i64 * 16,
                    f == 0,
                    None,
                    if hint { Some(&mut info) } else { None },
                    0,
                    &mut out,
                )
                .unwrap();
                if f >= 20 {
                    total += t.elapsed();
                    cpu_ms += cpu() - c0;
                }
            }
            println!(
                "{threads}t {label}: {:.2} ms/frame wall, {:.2} ms CPU, {} bytes last",
                total.as_secs_f64() * 1000.0 / 100.0,
                cpu_ms / 100.0,
                out.len()
            );
        }
    }
}
