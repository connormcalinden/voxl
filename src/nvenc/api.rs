//! The part of NVIDIA's encoder API (nvEncodeAPI.h 11.1) that voxl uses, rewritten in
//! Rust: fields voxl leaves alone are `_` padding. NVIDIA publishes that header under this
//! licence:
//!
//! Copyright (c) 2010-2021 NVIDIA Corporation
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy of this
//! software and associated documentation files (the "Software"), to deal in the Software
//! without restriction, including without limitation the rights to use, copy, modify,
//! merge, publish, distribute, sublicense, and/or sell copies of the software, and to
//! permit persons to whom the software is furnished to do so, subject to the following
//! conditions:
//!
//! The above copyright notice and this permission notice shall be included in all copies
//! or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
//! INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
//! PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT
//! HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF
//! CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR
//! THE USE OR OTHER DEALINGS IN THE SOFTWARE.

use std::ffi::{c_char, c_void};

/// 11.1, which drivers from 470 on speak.
pub const API: u32 = 11 | (1 << 24);

const fn ver(v: u32) -> u32 {
    API | (v << 16) | (7 << 28)
}
const fn ver_ex(v: u32) -> u32 {
    ver(v) | (1 << 31)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Guid(u32, u16, u16, [u8; 8]);

pub const CODEC_H264: Guid = Guid(
    0x6bc82762,
    0x4e63,
    0x4ca4,
    [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
);
pub const PROFILE_HIGH: Guid = Guid(
    0xe7cbc309,
    0x4f7a,
    0x4b89,
    [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
);
pub const PRESET_P1: Guid = Guid(
    0xfc0a8d3e,
    0x45f8,
    0x4cf8,
    [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
);

pub const TUNING_ULTRA_LOW_LATENCY: u32 = 3;
pub const DEVICE_CUDA: u32 = 1;
pub const RESOURCE_CUDA: u32 = 1;
/// I420.
pub const FORMAT_IYUV: u32 = 0x100;
pub const RC_CBR: u32 = 2;
/// `RateControl::multi_pass`: look at the picture at a quarter of its size first.
pub const PASS_QUARTER: u32 = 1;
/// `RateControl::flags`.
pub const MIN_QP: u32 = 1;
pub const INFINITE_GOP: u32 = u32::MAX;
pub const CABAC: u32 = 1;
/// `H264::slice_mode`: `slice_mode_data` slices a frame.
pub const SLICES_PER_FRAME: u32 = 3;
/// `H264::flags`: SPS and PPS with every keyframe.
pub const REPEAT_SPS_PPS: u32 = 1 << 12;
pub const PIC_FORCE_IDR: u32 = 2;
pub const PIC_SPS_PPS: u32 = 4;
pub const PIC_END: u32 = 8;
pub const STRUCT_FRAME: u32 = 1;
pub const TYPE_IDR: u32 = 3;

/// A struct voxl fills in; all of them may start out as zeros.
macro_rules! api {
    ($(#[$m:meta])* $name:ident $size:literal $(= $version:expr)? ; $($(#[$n:meta])* $f:ident: $t:ty),* $(,)?) => {
        $(#[$m])*
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct $name { $($(#[$n])* pub $f: $t),* }
        const _: () = assert!(size_of::<$name>() == $size);
        #[allow(dead_code)]
        impl $name {
            pub fn new() -> Self {
                // SAFETY: integers, pointers and arrays of them.
                #[allow(unused_mut)]
                let mut s: Self = unsafe { std::mem::zeroed() };
                $(s.version = $version;)?
                s
            }
        }
    };
}

api!(OpenSession 1552 = ver(1);
    version: u32,
    device_type: u32,
    device: *mut c_void,
    _reserved: *mut c_void,
    api_version: u32,
    _r1: [u32; 253],
    _r2: [*mut c_void; 64],
);

api!(Qp 12; inter_p: u32, inter_b: u32, intra: u32);

api!(RateControl 128;
    version: u32,
    mode: u32,
    _const_qp: Qp,
    average: u32,
    max: u32,
    vbv_size: u32,
    vbv_initial: u32,
    flags: u32,
    min_qp: Qp,
    _a: [u32; 12],
    multi_pass: u32,
    _b: [u32; 6],
);

api!(
    /// The colour description and what may be reordered.
    Vui 112;
    _overscan: [u32; 2],
    signal_type_present: u32,
    video_format: u32,
    full_range: u32,
    colour_present: u32,
    primaries: u32,
    transfer: u32,
    matrix: u32,
    _chroma: [u32; 3],
    bitstream_restriction: u32,
    _r: [u32; 15],
);

api!(H264 1792;
    flags: u32,
    level: u32,
    idr_period: u32,
    _a: [u32; 8],
    entropy_coding: u32,
    _b: [u32; 3],
    max_ref_frames: u32,
    slice_mode: u32,
    slice_mode_data: u32,
    vui: Vui,
    _c: [u32; 7],
    _r1: [u32; 267],
    _r2: [*mut c_void; 64],
);

api!(Config 3584 = ver_ex(7);
    version: u32,
    profile: Guid,
    gop_length: u32,
    /// Distance between P frames: 1 without B frames.
    frame_interval_p: i32,
    _a: [u32; 3],
    rc: RateControl,
    h264: H264,
    _r1: [u32; 278],
    _r2: [*mut c_void; 64],
);

api!(PresetConfig 5128 = ver_ex(4);
    version: u32,
    config: Config,
    _r1: [u32; 255],
    _r2: [*mut c_void; 64],
);

api!(Initialize 1808 = ver_ex(5);
    version: u32,
    codec: Guid,
    preset: Guid,
    width: u32,
    height: u32,
    aspect_width: u32,
    aspect_height: u32,
    fps_num: u32,
    fps_den: u32,
    asynchronous: u32,
    /// The encoder picks each picture's type.
    picture_type_decision: u32,
    _flags: u32,
    _private: u32,
    _private_data: *mut c_void,
    config: *mut Config,
    _a: [u32; 10],
    tuning: u32,
    _r1: [u32; 288],
    _r2: [*mut c_void; 64],
);

api!(Reconfigure 1824 = ver_ex(1);
    version: u32,
    init: Initialize,
    /// 1: reset, 2: force an IDR frame.
    flags: u32,
);

api!(CreateBitstream 776 = ver(1);
    version: u32,
    _a: [u32; 3],
    bitstream: *mut c_void,
    _b: *mut c_void,
    _r1: [u32; 58],
    _r2: [*mut c_void; 64],
);

api!(RegisterResource 1536 = ver(3);
    version: u32,
    kind: u32,
    width: u32,
    height: u32,
    pitch: u32,
    _sub: u32,
    resource: *mut c_void,
    registered: *mut c_void,
    format: u32,
    usage: u32,
    _fences: [*mut c_void; 2],
    _r1: [u32; 247],
    _r2: [*mut c_void; 60],
);

api!(MapResource 1544 = ver(4);
    version: u32,
    _sub: u32,
    _input: *mut c_void,
    registered: *mut c_void,
    mapped: *mut c_void,
    format: u32,
    _r1: [u32; 251],
    _r2: [*mut c_void; 63],
);

api!(Picture 3344 = ver_ex(4);
    version: u32,
    width: u32,
    height: u32,
    pitch: u32,
    flags: u32,
    index: u32,
    timestamp: u64,
    _duration: u64,
    input: *mut c_void,
    output: *mut c_void,
    _event: *mut c_void,
    format: u32,
    structure: u32,
    _type: u32,
    _r: [u64; 408],
);

api!(LockBitstream 1544 = ver(1);
    version: u32,
    flags: u32,
    bitstream: *mut c_void,
    _slice_offsets: *mut u32,
    _index: u32,
    _status: u32,
    _slices: u32,
    size: u32,
    _times: [u64; 2],
    data: *const u8,
    picture_type: u32,
    _structure: u32,
    average_qp: u32,
    _r1: [u32; 239],
    _r2: [*mut c_void; 64],
);

/// Where the header puts the fields after padding.
const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(RateControl, average) == 20 && offset_of!(RateControl, min_qp) == 40);
    assert!(offset_of!(RateControl, multi_pass) == 100);
    assert!(offset_of!(Vui, bitstream_restriction) == 48);
    assert!(offset_of!(H264, entropy_coding) == 44);
    assert!(offset_of!(H264, max_ref_frames) == 60);
    assert!(offset_of!(H264, vui) == 72);
    assert!(offset_of!(Config, rc) == 40 && offset_of!(Config, h264) == 168);
    assert!(offset_of!(PresetConfig, config) == 8);
    assert!(offset_of!(Initialize, picture_type_decision) == 64);
    assert!(offset_of!(Initialize, config) == 88);
    assert!(offset_of!(Initialize, tuning) == 136);
    assert!(offset_of!(CreateBitstream, bitstream) == 16);
    assert!(offset_of!(RegisterResource, registered) == 32);
    assert!(offset_of!(MapResource, format) == 32);
    assert!(offset_of!(Picture, input) == 40 && offset_of!(Picture, structure) == 68);
    assert!(offset_of!(LockBitstream, size) == 36);
    assert!(offset_of!(LockBitstream, data) == 56);
    assert!(offset_of!(LockBitstream, picture_type) == 64);
    assert!(offset_of!(LockBitstream, average_qp) == 72);
    assert!(size_of::<Functions>() == 2552);
    assert!(offset_of!(Functions, destroy) == 224);
    assert!(offset_of!(Functions, preset_config) == 320);
};

pub type Status = i32;
type Session = *mut c_void;

/// The driver's functions, in its order; `Option<fn>` where voxl calls one.
#[repr(C)]
pub struct Functions {
    pub version: u32,
    _reserved: u32,
    _a: [*mut c_void; 11],
    pub initialize: Option<unsafe extern "C" fn(Session, *mut Initialize) -> Status>,
    _b: [*mut c_void; 2],
    pub create_bitstream: Option<unsafe extern "C" fn(Session, *mut CreateBitstream) -> Status>,
    pub destroy_bitstream: Option<unsafe extern "C" fn(Session, *mut c_void) -> Status>,
    pub encode: Option<unsafe extern "C" fn(Session, *mut Picture) -> Status>,
    pub lock_bitstream: Option<unsafe extern "C" fn(Session, *mut LockBitstream) -> Status>,
    pub unlock_bitstream: Option<unsafe extern "C" fn(Session, *mut c_void) -> Status>,
    _c: [*mut c_void; 6],
    pub map: Option<unsafe extern "C" fn(Session, *mut MapResource) -> Status>,
    pub unmap: Option<unsafe extern "C" fn(Session, *mut c_void) -> Status>,
    pub destroy: Option<unsafe extern "C" fn(Session) -> Status>,
    _d: *mut c_void,
    pub open: Option<unsafe extern "C" fn(*mut OpenSession, *mut Session) -> Status>,
    pub register: Option<unsafe extern "C" fn(Session, *mut RegisterResource) -> Status>,
    pub unregister: Option<unsafe extern "C" fn(Session, *mut c_void) -> Status>,
    pub reconfigure: Option<unsafe extern "C" fn(Session, *mut Reconfigure) -> Status>,
    _e: [*mut c_void; 4],
    pub last_error: Option<unsafe extern "C" fn(Session) -> *const c_char>,
    _f: *mut c_void,
    pub preset_config:
        Option<unsafe extern "C" fn(Session, Guid, Guid, u32, *mut PresetConfig) -> Status>,
    _g: [*mut c_void; 278],
}

impl Functions {
    pub const VERSION: u32 = ver(2);
}
