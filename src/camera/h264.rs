//! The viewer's H.264, checked before the decoder sees it, and the decoder: the system's
//! OpenH264 (libopenh264, BSD-2-Clause), through its C interface.
//!
//! The bitstream comes from the browser, so it is untrusted. Before decoding:
//! - Only the NAL units a camera stream needs reach the decoder (slices, IDR slices, SPS,
//!   PPS); SEI, SVC/MVC extensions and the rest are left out.
//! - Every SPS is parsed here and refused unless it is 8-bit 4:2:0 progressive video of
//!   at most MAX_WIDTH x MAX_HEIGHT, so the decoder never sizes its buffers from a
//!   hostile one.
//! - The decoder runs on the camera's own thread with error concealment off: a broken
//!   picture is not shown, and the stream waits for the next keyframe.

use std::ffi::{c_int, c_long, c_void};

/// Largest coded picture accepted (1080p, in whole macroblocks).
pub const MAX_WIDTH: u32 = 1920;
pub const MAX_HEIGHT: u32 = 1088;

const NAL_SLICE: u8 = 1;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

/// The NAL units of an Annex-B access unit, without their start codes. Bytes before the
/// first start code are not a NAL unit and are skipped.
pub fn nal_units(au: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| {
            // The next start code, and the zero byte of a 4-byte one, end this unit.
            let mut e = s - 3;
            while e > 0 && au[e - 1] == 0 {
                e -= 1;
            }
            e
        })
        .chain(std::iter::once(au.len()))
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .map(move |(s, e)| &au[s..e.max(s)])
        .filter(|n| !n.is_empty())
}

/// What `filter` found in an access unit.
#[derive(Debug, PartialEq)]
pub struct Unit {
    /// It has an IDR slice: decoding can start here.
    pub idr: bool,
    /// The coded size of the last SPS in it, if any.
    pub size: Option<(u32, u32)>,
}

/// Copies the NAL units the decoder may see into `out` as Annex B. Err if the access unit
/// has a malformed unit or an SPS this server won't decode, or no picture.
pub fn filter(au: &[u8], out: &mut Vec<u8>) -> Result<Unit, String> {
    out.clear();
    let mut unit = Unit {
        idr: false,
        size: None,
    };
    let mut slices = false;
    for nal in nal_units(au) {
        if nal[0] & 0x80 != 0 {
            return Err("NAL unit with the forbidden bit set".into());
        }
        let kind = nal[0] & 0x1f;
        match kind {
            NAL_SPS => unit.size = Some(sps_size(nal)?),
            NAL_PPS => {}
            NAL_SLICE => slices = true,
            NAL_IDR => {
                slices = true;
                unit.idr = true;
            }
            // SEI, delimiters, filler, SVC/MVC extensions: not needed to decode.
            _ => continue,
        }
        if nal.len() < 2 {
            return Err(format!("empty NAL unit of type {kind}"));
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    if !slices {
        return Err("no picture in the frame".into());
    }
    Ok(unit)
}

/// Reads bits from a NAL unit's payload, dropping emulation prevention bytes.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u8,
    zeros: u8,
    cur: u8,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Bits {
            data,
            pos: 0,
            bit: 8,
            zeros: 0,
            cur: 0,
        }
    }

    fn bit(&mut self) -> Result<u32, String> {
        if self.bit == 8 {
            let mut b = *self.data.get(self.pos).ok_or("SPS too short")?;
            self.pos += 1;
            if self.zeros >= 2 && b == 3 {
                b = *self.data.get(self.pos).ok_or("SPS too short")?;
                self.pos += 1;
                self.zeros = 0;
            }
            self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
            self.cur = b;
            self.bit = 0;
        }
        let v = (self.cur >> (7 - self.bit)) & 1;
        self.bit += 1;
        Ok(v as u32)
    }

    fn bits(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0;
        for _ in 0..n {
            v = v << 1 | self.bit()?;
        }
        Ok(v)
    }

    /// Exp-Golomb ue(v), up to 32 bits.
    fn ue(&mut self) -> Result<u32, String> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err("bad Exp-Golomb code in SPS".into());
            }
        }
        Ok(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }

    fn se(&mut self) -> Result<i32, String> {
        let k = self.ue()? as i64;
        Ok(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }
}

/// The coded size of an SPS (with its NAL header byte), if this server decodes it:
/// 8-bit 4:2:0, progressive, at most MAX_WIDTH x MAX_HEIGHT.
pub fn sps_size(nal: &[u8]) -> Result<(u32, u32), String> {
    let mut b = Bits::new(nal.get(1..).ok_or("SPS too short")?);
    let profile = b.bits(8)?;
    b.bits(16)?; // constraint flags, level
    b.ue()?; // seq_parameter_set_id
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = b.ue()?;
        if chroma != 1 {
            return Err(format!("chroma format {chroma} (only 4:2:0 is decoded)"));
        }
        let (luma, chroma_depth) = (b.ue()?, b.ue()?);
        if luma != 0 || chroma_depth != 0 {
            return Err("more than 8 bits per sample".into());
        }
        b.bit()?; // qpprime_y_zero_transform_bypass_flag
        if b.bit()? == 1 {
            // Scaling matrices: read past them.
            for i in 0..8 {
                if b.bit()? == 1 {
                    let n = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..n {
                        if next != 0 {
                            next = (last + b.se()? + 256) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            b.bit()?;
            b.se()?;
            b.se()?;
            let n = b.ue()?;
            if n > 255 {
                return Err("bad SPS (pic order count cycle)".into());
            }
            for _ in 0..n {
                b.se()?;
            }
        }
        2 => {}
        t => return Err(format!("bad SPS (pic order count type {t})")),
    }
    b.ue()?; // max_num_ref_frames
    b.bit()?; // gaps_in_frame_num_value_allowed_flag
    let mbs_w = b.ue()? as u64 + 1;
    let map_units_h = b.ue()? as u64 + 1;
    if b.bit()? == 0 {
        return Err("interlaced video".into());
    }
    let (w, h) = (mbs_w * 16, map_units_h * 16);
    if w > MAX_WIDTH as u64 || h > MAX_HEIGHT as u64 {
        return Err(format!("{w}x{h} video (at most {MAX_WIDTH}x{MAX_HEIGHT})"));
    }
    Ok((w as u32, h as u32))
}

// OpenH264's C interface (wels/codec_api.h, 2.x). Sizes and offsets were checked against
// the header: SDecodingParam 32 bytes, SBufferInfo 72, the vtable 10 pointers.
#[repr(C)]
struct VideoProperty {
    size: u32,
    bitstream_type: c_int,
}

#[repr(C)]
struct DecodingParam {
    file_name: *mut c_void,
    cpu_load: u32,
    target_dq_layer: u8,
    error_concealment: c_int,
    parse_only: bool,
    video_property: VideoProperty,
}

#[repr(C)]
struct SysMemBuffer {
    width: c_int,
    height: c_int,
    format: c_int,
    stride: [c_int; 2],
}

#[repr(C)]
struct BufferInfo {
    status: c_int,
    in_timestamp: u64,
    out_timestamp: u64,
    sys: SysMemBuffer,
    dst: [*mut u8; 3],
}

/// `ISVCDecoder` in C: a pointer to the vtable.
type Handle = *const Vtbl;
type Unused = *const c_void;

#[repr(C)]
struct Vtbl {
    initialize: unsafe extern "C" fn(*mut Handle, *const DecodingParam) -> c_long,
    uninitialize: unsafe extern "C" fn(*mut Handle) -> c_long,
    decode_frame: Unused,
    decode_frame_no_delay:
        unsafe extern "C" fn(*mut Handle, *const u8, c_int, *mut *mut u8, *mut BufferInfo) -> c_int,
    decode_frame2: Unused,
    flush_frame: Unused,
    decode_parser: Unused,
    decode_frame_ex: Unused,
    set_option: unsafe extern "C" fn(*mut Handle, c_int, *mut c_void) -> c_long,
    get_option: Unused,
}

// build.rs links libopenh264 (pkg-config openh264) with the camera feature.
extern "C" {
    fn WelsCreateDecoder(decoder: *mut *mut Handle) -> c_long;
    fn WelsDestroyDecoder(decoder: *mut Handle);
}

const DECODER_OPTION_ERROR_CON_IDC: c_int = 8;
const DECODER_OPTION_TRACE_LEVEL: c_int = 9;
const ERROR_CON_DISABLE: c_int = 0;
const WELS_LOG_QUIET: c_int = 0;
const VIDEO_BITSTREAM_AVC: c_int = 0;

/// A decoded picture, I420, borrowed from the decoder until the next call.
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub stride_y: usize,
    pub stride_uv: usize,
}

pub struct Decoder(*mut Handle);

// OpenH264's decoder isn't tied to a thread; voxl creates and uses each on the camera
// thread, one call at a time (&mut self).
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Self, String> {
        let mut d: *mut Handle = std::ptr::null_mut();
        // The decoder is created, set up and used on one thread, then destroyed by Drop.
        unsafe {
            if WelsCreateDecoder(&mut d) != 0 || d.is_null() || (*d).is_null() {
                return Err("OpenH264 has no decoder (is libopenh264 a stub?)".into());
            }
            let dec = Decoder(d);
            let vt = &**d;
            let mut quiet = WELS_LOG_QUIET;
            (vt.set_option)(
                d,
                DECODER_OPTION_TRACE_LEVEL,
                (&mut quiet as *mut c_int).cast(),
            );
            let param = DecodingParam {
                file_name: std::ptr::null_mut(),
                cpu_load: 0,
                target_dq_layer: u8::MAX,
                error_concealment: ERROR_CON_DISABLE,
                parse_only: false,
                video_property: VideoProperty {
                    size: std::mem::size_of::<VideoProperty>() as u32,
                    bitstream_type: VIDEO_BITSTREAM_AVC,
                },
            };
            if (vt.initialize)(d, &param) != 0 {
                return Err("OpenH264 decoder init failed".into());
            }
            let mut ec = ERROR_CON_DISABLE;
            (vt.set_option)(
                d,
                DECODER_OPTION_ERROR_CON_IDC,
                (&mut ec as *mut c_int).cast(),
            );
            Ok(dec)
        }
    }

    /// Decodes one access unit (filtered Annex B). Ok(None): nothing to show yet.
    pub fn decode(&mut self, au: &[u8]) -> Result<Option<Picture<'_>>, String> {
        let len = c_int::try_from(au.len()).map_err(|_| "frame too big")?;
        let mut planes = [std::ptr::null_mut::<u8>(); 3];
        let mut info: BufferInfo = unsafe { std::mem::zeroed() };
        let state = unsafe {
            ((**self.0).decode_frame_no_delay)(
                self.0,
                au.as_ptr(),
                len,
                planes.as_mut_ptr(),
                &mut info,
            )
        };
        if state != 0 {
            return Err(format!("decoder state {state:#x}"));
        }
        if info.status != 1 {
            return Ok(None);
        }
        let s = &info.sys;
        let (w, h) = (s.width, s.height);
        if w <= 0 || h <= 0 || w as u32 > MAX_WIDTH || h as u32 > MAX_HEIGHT {
            return Err(format!("decoded picture of {w}x{h}"));
        }
        let (sy, suv) = (s.stride[0], s.stride[1]);
        if sy < w || suv < (w + 1) / 2 || info.dst.iter().any(|p| p.is_null()) {
            return Err("decoded picture with a bad layout".into());
        }
        let (w, h, sy, suv) = (w as usize, h as usize, sy as usize, suv as usize);
        let ch = h.div_ceil(2);
        // The planes stay valid until the next decode call, which needs &mut self.
        unsafe {
            Ok(Some(Picture {
                width: w as u32,
                height: h as u32,
                y: std::slice::from_raw_parts(info.dst[0], sy * (h - 1) + w),
                u: std::slice::from_raw_parts(info.dst[1], suv * (ch - 1) + w.div_ceil(2)),
                v: std::slice::from_raw_parts(info.dst[2], suv * (ch - 1) + w.div_ceil(2)),
                stride_y: sy,
                stride_uv: suv,
            }))
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            ((**self.0).uninitialize)(self.0);
            WelsDestroyDecoder(self.0);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Writes an SPS bit by bit (tests only).
    #[derive(Default)]
    pub struct BitWriter {
        out: Vec<u8>,
        n: u32,
        cur: u8,
    }

    impl BitWriter {
        pub fn bits(&mut self, v: u32, n: u32) {
            for i in (0..n).rev() {
                self.cur = self.cur << 1 | ((v >> i) & 1) as u8;
                self.n += 1;
                if self.n == 8 {
                    self.out.push(self.cur);
                    self.n = 0;
                    self.cur = 0;
                }
            }
        }
        pub fn ue(&mut self, v: u32) {
            let v = v as u64 + 1;
            let len = 64 - v.leading_zeros();
            self.bits(0, len - 1);
            for i in (0..len).rev() {
                self.bits(((v >> i) & 1) as u32, 1);
            }
        }
        /// RBSP trailing bits, then emulation prevention.
        pub fn finish(mut self) -> Vec<u8> {
            self.bits(1, 1);
            while self.n != 0 {
                self.bits(0, 1);
            }
            let mut nal = vec![0x67];
            let mut zeros = 0;
            for b in self.out {
                if zeros >= 2 && b <= 3 {
                    nal.push(3);
                    zeros = 0;
                }
                zeros = if b == 0 { zeros + 1 } else { 0 };
                nal.push(b);
            }
            nal
        }
    }

    /// A Constrained Baseline (or High, with `high`) SPS for `w`x`h` macroblocks.
    pub fn sps(mbs_w: u32, mbs_h: u32, high: bool, frame_mbs_only: bool) -> Vec<u8> {
        let mut b = BitWriter::default();
        b.bits(if high { 100 } else { 66 }, 8);
        b.bits(0xc0, 8);
        b.bits(31, 8);
        b.ue(0);
        if high {
            b.ue(1); // 4:2:0
            b.ue(0);
            b.ue(0);
            b.bits(0, 1);
            b.bits(1, 1); // scaling matrices present
            for i in 0..8 {
                b.bits((i == 0) as u32, 1);
                if i == 0 {
                    for _ in 0..16 {
                        b.ue(0); // delta 0 (se 0)
                    }
                }
            }
        }
        b.ue(0);
        b.ue(2); // pic order count type 2
        b.ue(1);
        b.bits(0, 1);
        b.ue(mbs_w - 1);
        b.ue(mbs_h - 1);
        b.bits(frame_mbs_only as u32, 1);
        if !frame_mbs_only {
            b.bits(0, 1);
        }
        b.bits(1, 1); // direct_8x8_inference
        b.bits(0, 1); // no cropping
        b.bits(0, 1); // no VUI
        b.finish()
    }

    fn annexb(units: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        for (i, u) in units.iter().enumerate() {
            if i % 2 == 0 {
                v.extend_from_slice(&[0, 0, 0, 1]);
            } else {
                v.extend_from_slice(&[0, 0, 1]);
            }
            v.extend_from_slice(u);
        }
        v
    }

    #[test]
    fn splits_annex_b() {
        let au = annexb(&[&[0x67, 1, 2], &[0x68, 3], &[0x65, 4, 0, 5]]);
        let units: Vec<&[u8]> = nal_units(&au).collect();
        assert_eq!(
            units,
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 0, 5][..]]
        );
        // Leading garbage and no start code at all.
        assert_eq!(nal_units(&[9, 9, 0, 0, 1, 0x41, 7]).count(), 1);
        assert_eq!(nal_units(&[1, 2, 3, 4]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 1]).count(), 0);
        assert_eq!(nal_units(&[]).count(), 0);
    }

    #[test]
    fn reads_sps_sizes() {
        assert_eq!(sps_size(&sps(80, 45, false, true)), Ok((1280, 720)));
        assert_eq!(sps_size(&sps(120, 68, true, true)), Ok((1920, 1088)));
        assert_eq!(sps_size(&sps(1, 1, false, true)), Ok((16, 16)));
        // A real SPS (x264 -profile baseline, 1280x720, with VUI).
        let x264 = [
            0x67, 0x42, 0xc0, 0x1f, 0xd9, 0x00, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00, 0x03,
            0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x24, 0x80,
        ];
        assert_eq!(sps_size(&x264), Ok((1280, 720)));
    }

    #[test]
    fn refuses_hostile_sps() {
        assert!(sps_size(&sps(121, 45, false, true)).is_err());
        assert!(sps_size(&sps(80, 69, true, true)).is_err());
        assert!(sps_size(&sps(1024, 1024, false, true)).is_err());
        assert!(sps_size(&sps(80, 45, false, false)).is_err(), "interlaced");
        // Truncated anywhere: an error, never a panic.
        let good = sps(80, 45, true, true);
        for n in 0..good.len() - 1 {
            assert!(sps_size(&good[..n]).is_err(), "cut at {n}");
        }
        // An Exp-Golomb code longer than 32 bits.
        assert!(sps_size(&[0x67, 66, 0, 31, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        // 4:4:4.
        let mut b = BitWriter::default();
        b.bits(100, 8);
        b.bits(0, 16);
        b.ue(0);
        b.ue(3);
        b.bits(0, 32);
        assert!(sps_size(&b.finish()).is_err());
    }

    #[test]
    fn filters_access_units() {
        let s = sps(80, 45, false, true);
        let au = annexb(&[
            &[0x09, 0xf0],
            &s,
            &[0x68, 0xce],
            &[0x06, 5, 5],
            &[0x65, 0x88, 1],
        ]);
        let mut out = Vec::new();
        let u = filter(&au, &mut out).unwrap();
        assert_eq!(
            u,
            Unit {
                idr: true,
                size: Some((1280, 720))
            }
        );
        // The delimiter and SEI are gone; three units remain, each with a 4-byte start code.
        assert_eq!(nal_units(&out).count(), 3);
        assert_eq!(out.len(), 4 * 3 + s.len() + 2 + 3);

        let p = annexb(&[&[0x41, 0x9a, 2]]);
        assert_eq!(
            filter(&p, &mut out),
            Ok(Unit {
                idr: false,
                size: None
            })
        );
        // No picture, the forbidden bit, an empty slice, an oversized SPS.
        assert!(filter(&annexb(&[&[0x68, 0xce]]), &mut out).is_err());
        assert!(filter(&annexb(&[&[0xc1, 1]]), &mut out).is_err());
        assert!(filter(&annexb(&[&[0x41]]), &mut out).is_err());
        let big = sps(240, 135, false, true);
        assert!(filter(&annexb(&[&big, &[0x65, 0x88]]), &mut out).is_err());
        assert!(filter(b"not h264 at all", &mut out).is_err());
        // SVC extensions are dropped, not decoded.
        assert!(filter(&annexb(&[&[0x74, 1, 2], &[0x6f, 1]]), &mut out).is_err());
    }

    /// One 32x16 IDR frame of a flat colour (x264, baseline, Y 141 U 175 V 87).
    const TINY: [u8; 58] = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x0b, 0xb0, 0x11, 0x00, 0x00, 0x03,
        0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0f, 0x12, 0x26, 0x48, 0x00, 0x00, 0x00, 0x01,
        0x68, 0xcb, 0x83, 0xcb, 0x20, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x0a, 0xf1, 0x18, 0xa0,
        0x00, 0x20, 0xed, 0x1c, 0x00, 0x04, 0x4a, 0xa3, 0x80, 0x00, 0x88, 0x0c, 0x9e,
    ];

    #[test]
    fn decodes_and_survives_garbage() {
        let Ok(mut d) = Decoder::new() else {
            return; // a stub libopenh264 (as Fedora ships by default)
        };
        // Slices before any parameter set, and noise: errors, no picture, no crash.
        assert!(!matches!(
            d.decode(&annexb(&[&[0x65, 0x88, 0x84, 0, 1]])),
            Ok(Some(_))
        ));
        let mut out = Vec::new();
        let mut x = 1u32;
        for _ in 0..200 {
            let noise: Vec<u8> = (0..512)
                .map(|_| {
                    x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                    (x >> 24) as u8
                })
                .collect();
            // Noise behind a good SPS and PPS, and as an IDR slice.
            let mut au = TINY[..38].to_vec();
            au.extend_from_slice(&[0, 0, 1, 0x65]);
            au.extend_from_slice(&noise);
            if filter(&au, &mut out).is_ok() {
                let _ = d.decode(&out);
            }
        }
        // A fresh decoder decodes a real frame, with the layout read back right.
        let mut d = Decoder::new().unwrap();
        let unit = filter(&TINY, &mut out).unwrap();
        assert_eq!(
            unit,
            Unit {
                idr: true,
                size: Some((32, 16))
            }
        );
        let p = d.decode(&out).unwrap().expect("a picture");
        assert_eq!((p.width, p.height), (32, 16));
        assert!(p.stride_y >= 32 && p.stride_uv >= 16);
        for row in 0..16 {
            assert!(p.y[row * p.stride_y..][..32].iter().all(|&v| v == 141));
        }
        assert!(p.u[..16].iter().all(|&v| v == 175));
        assert!(p.v[7 * p.stride_uv..][..16].iter().all(|&v| v == 87));
    }
}
