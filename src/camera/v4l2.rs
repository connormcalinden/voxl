//! The parts of V4L2 (linux/videodev2.h) device.rs uses, and v4l2loopback's client-usage
//! event (v4l2loopback.c, 0.13 and later). Laid out as in the C header; the sizes and
//! offsets are checked below against what the header gives on 64-bit Linux, and the
//! ioctl numbers are built from the sizes as the header's _IOR/_IOW/_IOWR do.

use std::mem::size_of;

pub const CAP_VIDEO_OUTPUT: u32 = 0x0000_0002;
pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;

pub const BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
pub const FIELD_NONE: u32 = 1;
pub const COLORSPACE_SRGB: u32 = 8;
/// 'YUYV': YUY2, 4:2:2 packed Y U Y V.
pub const PIX_FMT_YUYV: u32 = u32::from_le_bytes(*b"YUYV");

pub const EVENT_SUB_FL_SEND_INITIAL: u32 = 1;
const EVENT_PRIVATE_START: u32 = 0x0800_0000;
/// v4l2loopback's event: how many apps capture from the device (`u32` count, in
/// practice 0 or 1), sent when one starts or stops streaming.
pub const EVENT_PRI_CLIENT_USAGE: u32 = EVENT_PRIVATE_START + 0x08E0_0000 + 1;

/// The driver name v4l2loopback reports in VIDIOC_QUERYCAP.
pub const LOOPBACK_DRIVER: &str = "v4l2 loopback";

/// struct v4l2_capability
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

impl Capability {
    /// The device's own capabilities (device_caps where the driver reports them).
    pub fn caps(&self) -> u32 {
        if self.capabilities & CAP_DEVICE_CAPS != 0 {
            self.device_caps
        } else {
            self.capabilities
        }
    }
}

/// A NUL-padded C string field as text.
pub fn text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// struct v4l2_pix_format
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// struct v4l2_format: its `fmt` union is 200 bytes, pointer-aligned (struct
/// v4l2_window in it holds pointers); only `pix` is used here.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Format {
    pub type_: u32,
    pub fmt: FormatUnion,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FormatUnion {
    pub pix: PixFormat,
    _rest: [u8; 200 - size_of::<PixFormat>()],
    _align: [usize; 0],
}

impl Format {
    pub fn new(type_: u32, pix: PixFormat) -> Format {
        Format {
            type_,
            fmt: FormatUnion {
                pix,
                _rest: [0; 200 - size_of::<PixFormat>()],
                _align: [],
            },
        }
    }
}

/// struct v4l2_fract
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Fract {
    pub numerator: u32,
    pub denominator: u32,
}

/// struct v4l2_outputparm
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct OutputParm {
    pub capability: u32,
    pub outputmode: u32,
    pub timeperframe: Fract,
    pub extendedmode: u32,
    pub writebuffers: u32,
    pub reserved: [u32; 4],
}

/// struct v4l2_streamparm: its `parm` union is 200 bytes (no pointers); only `output`
/// is used here.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StreamParm {
    pub type_: u32,
    pub output: OutputParm,
    _rest: [u8; 200 - size_of::<OutputParm>()],
}

impl StreamParm {
    pub fn output(timeperframe: Fract) -> StreamParm {
        StreamParm {
            type_: BUF_TYPE_VIDEO_OUTPUT,
            output: OutputParm {
                timeperframe,
                ..Default::default()
            },
            _rest: [0; 200 - size_of::<OutputParm>()],
        }
    }
}

/// struct v4l2_event_subscription
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EventSubscription {
    pub type_: u32,
    pub id: u32,
    pub flags: u32,
    pub reserved: [u32; 5],
}

/// struct v4l2_event: `u` is a 64-byte union aligned for the __s64 in it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Event {
    pub type_: u32,
    pub u: [u64; 8],
    pub pending: u32,
    pub sequence: u32,
    pub timestamp: libc::timespec,
    pub id: u32,
    pub reserved: [u32; 8],
}

impl Event {
    pub fn zeroed() -> Event {
        // Plain integers (timespec too): all zeroes is a valid value.
        unsafe { std::mem::zeroed() }
    }

    /// The first four bytes of `u` as a u32 (v4l2_event_client_usage.count).
    pub fn data_u32(&self) -> u32 {
        let b = self.u[0].to_ne_bytes();
        u32::from_ne_bytes([b[0], b[1], b[2], b[3]])
    }
}

// The ioctl numbers: _IOC(dir, 'V', nr, size), in the generic layout or the one PowerPC,
// MIPS and SPARC use (include/uapi/asm-generic/ioctl.h, arch/*/include/uapi/asm/ioctl.h).
#[cfg(not(any(
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
mod ioc {
    pub const WRITE: u32 = 1;
    pub const READ: u32 = 2;
    pub const SIZEBITS: u32 = 14;
}
#[cfg(any(
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "sparc",
    target_arch = "sparc64"
))]
mod ioc {
    pub const WRITE: u32 = 4;
    pub const READ: u32 = 2;
    pub const SIZEBITS: u32 = 13;
}

const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
    assert!(size < 1 << ioc::SIZEBITS);
    (dir << (16 + ioc::SIZEBITS)) | ((size as u32) << 16) | ((b'V' as u32) << 8) | nr
}

pub const VIDIOC_QUERYCAP: u32 = ioc(ioc::READ, 0, size_of::<Capability>());
pub const VIDIOC_S_FMT: u32 = ioc(ioc::READ | ioc::WRITE, 5, size_of::<Format>());
pub const VIDIOC_S_PARM: u32 = ioc(ioc::READ | ioc::WRITE, 22, size_of::<StreamParm>());
pub const VIDIOC_DQEVENT: u32 = ioc(ioc::READ, 89, size_of::<Event>());
pub const VIDIOC_SUBSCRIBE_EVENT: u32 = ioc(ioc::WRITE, 90, size_of::<EventSubscription>());

/// ioctl(fd, request, arg), retried on EINTR.
///
/// # Safety
/// `T` must be the type `request` takes (the numbers above are built from their sizes).
pub unsafe fn ioctl<T>(fd: std::os::fd::RawFd, request: u32, arg: &mut T) -> std::io::Result<()> {
    loop {
        // The request's type differs between libcs (c_ulong in glibc, c_int in musl).
        if libc::ioctl(fd, request as _, arg as *mut T) >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

// Sizes and offsets as linux/videodev2.h has them on 64-bit Linux (x86_64, aarch64):
// sizeof and offsetof printed by a C program against the installed header.
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<Capability>() == 104);
    assert!(offset_of!(Capability, capabilities) == 84);
    assert!(offset_of!(Capability, device_caps) == 88);
    assert!(size_of::<PixFormat>() == 48);
    assert!(offset_of!(PixFormat, colorspace) == 24);
    assert!(offset_of!(PixFormat, xfer_func) == 44);
    assert!(size_of::<Format>() == 208);
    assert!(offset_of!(Format, fmt) == 8);
    assert!(size_of::<OutputParm>() == 40);
    assert!(offset_of!(OutputParm, timeperframe) == 8);
    assert!(size_of::<StreamParm>() == 204);
    assert!(offset_of!(StreamParm, output) == 4);
    assert!(size_of::<EventSubscription>() == 32);
    assert!(offset_of!(EventSubscription, flags) == 8);
    assert!(size_of::<Event>() == 136);
    assert!(offset_of!(Event, u) == 8);
    assert!(offset_of!(Event, pending) == 72);
    assert!(offset_of!(Event, timestamp) == 80);
    assert!(offset_of!(Event, id) == 96);
    assert!(offset_of!(Event, reserved) == 100);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(all(
        target_pointer_width = "64",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn ioctl_numbers_match_the_header() {
        // As linux/videodev2.h gives them on x86_64.
        assert_eq!(VIDIOC_QUERYCAP, 0x8068_5600);
        assert_eq!(VIDIOC_S_FMT, 0xc0d0_5605);
        assert_eq!(VIDIOC_S_PARM, 0xc0cc_5616);
        assert_eq!(VIDIOC_DQEVENT, 0x8088_5659);
        assert_eq!(VIDIOC_SUBSCRIBE_EVENT, 0x4020_565a);
    }

    #[test]
    fn constants_match_the_header() {
        assert_eq!(PIX_FMT_YUYV, 0x5659_5559);
        assert_eq!(EVENT_PRI_CLIENT_USAGE, 0x10E0_0001);
    }

    #[test]
    fn event_data_and_text_fields() {
        let mut e = Event::zeroed();
        e.u[0] = u64::from_ne_bytes([1, 0, 0, 0, 9, 9, 9, 9]);
        assert_eq!(e.data_u32(), u32::from_ne_bytes([1, 0, 0, 0]));
        assert_eq!(text(b"v4l2 loopback\0\0\0"), "v4l2 loopback");
        assert_eq!(text(b"no nul"), "no nul");
        let mut c: Capability = unsafe { std::mem::zeroed() };
        c.capabilities = 1 | CAP_VIDEO_OUTPUT; // capture and output
        c.device_caps = CAP_VIDEO_OUTPUT;
        assert_eq!(c.caps(), 1 | CAP_VIDEO_OUTPUT);
        c.capabilities |= CAP_DEVICE_CAPS;
        assert_eq!(c.caps(), CAP_VIDEO_OUTPUT);
    }
}
