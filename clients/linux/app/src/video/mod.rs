//! Pictures from the connection to the screen: `decoder` turns packets into `Picture`s on
//! its own thread, `view` draws the newest ones.

pub mod decoder;
pub mod view;

use std::os::fd::OwnedFd;
use std::sync::Arc;
use voxl_client_core::stream::VideoStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matrix {
    Bt601,
    Bt709,
}

/// How to read a picture's colours, from the H.264 stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub matrix: Matrix,
    pub full_range: bool,
}

/// One plane in ordinary memory.
#[derive(Clone)]
pub struct Plane {
    pub data: bytes::Bytes,
    pub stride: usize,
}

pub struct DmabufPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

/// Keeps what owns the picture's memory (an AVFrame, a VA surface) until it's drawn over.
pub type Keep = Arc<dyn Send + Sync>;

#[derive(Clone)]
pub enum Pixels {
    /// Two planes: Y, then interleaved UV at half size.
    Nv12([Plane; 2]),
    /// Y, U and V. `chroma_444` says the last two are full size.
    Planar {
        planes: [Plane; 3],
        chroma_444: bool,
    },
    /// On the graphics card.
    Dmabuf {
        fourcc: u32,
        modifier: u64,
        planes: Arc<Vec<DmabufPlane>>,
        keep: Keep,
    },
}

#[derive(Clone)]
pub struct Picture {
    /// The visible size; the coded one may be larger.
    pub width: u32,
    pub height: u32,
    pub colour: Colour,
    pub pixels: Pixels,
}

/// Debug only. GDK reports presentation on the GLib monotonic clock, in microseconds.
#[derive(Clone, Copy)]
pub struct Timing {
    pub frame: u32,
    pub arrived: i64,
    pub decoded: i64,
}

/// Where the decoder puts its results, from its own thread. The view wakes up on `frame`
/// and draws the latest of every stripe; pictures it never got to are dropped there.
pub trait Frames: Send + Sync + 'static {
    /// Ask the decoder to switch to memory pictures if the display cannot import a stream.
    fn on_dmabuf_failure(&self, _notify: Arc<dyn Fn(u64) + Send + Sync>) {}
    fn began(&self, stream: VideoStream);
    fn exact(&self, _stream: u64, _layer: Option<Arc<voxl_client_core::exact::Layer>>) {}
    fn on_exact_failure(&self, _notify: Arc<dyn Fn(u64) + Send + Sync>) {}
    /// The stripes of one whole frame that changed: (stripe index, picture).
    fn frame(&self, stream: u64, stripes: Vec<(usize, Picture)>);
    fn frame_with_timing(
        &self,
        stream: u64,
        stripes: Vec<(usize, Picture)>,
        _frame: u32,
        _timing: Option<Timing>,
    ) {
        self.frame(stream, stripes);
    }
    fn ended(&self, stream: u64);
}

pub type SharedFrames = Arc<dyn Frames>;
