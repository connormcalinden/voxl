//! `voxl --check-encoder`: encodes a synthetic desktop with x264 and with VideoToolbox (on
//! Linux: NVENC) the way the host does, and checks the streams. It captures nothing, so it
//! needs no permission, viewer or running host.

use crate::encoder::{Csp, Encoder, EncoderConfig, Planes};
use crate::hub::HARDWARE;
use std::time::{Duration, Instant};

const W: usize = 2560;
const H: usize = 1600;
const FPS: u32 = 60;
/// The host's defaults (--max-kbps, --crf, --paintover-crf).
const KBPS: u32 = 30000;
const CRF: f32 = 24.0;
const STILL_CRF: f32 = 16.0;
/// Bytes the host reserves in front of a frame.
const HDR: usize = 16;

/// Frames that scroll, that stay still after that, and that change one letter.
const SCROLL: usize = 90;
const STILL: usize = 45;
const TYPE: usize = 45;
const FRAMES: usize = SCROLL + STILL + TYPE;
/// Frames a keyframe is asked for: the first, and one of each kind.
const KEYFRAMES: [usize; 4] = [0, 40, 110, 160];
/// A pass stops here if the encoder can't keep up.
const PASS_LIMIT: Duration = Duration::from_millis(4500);

/// The window whose page scrolls, on whole macroblocks.
const WIN: (usize, usize, usize, usize) = (480, 208, 1600, 1200);
const SCROLL_PX: usize = 24;
const PAGE_H: usize = WIN.3 + SCROLL * SCROLL_PX;
/// The letter that changes, one macroblock wide and two high.
const LETTER: (usize, usize) = (960, 800);

/// Runs the check and ends the process: 0 if both encoders work, else 1.
pub fn run() -> ! {
    let (tx, rx) = std::sync::mpsc::channel();
    // On its own thread, so a call into the encoder that never returns can't keep the
    // process alive.
    std::thread::spawn(move || tx.send(check()));
    let ok = rx
        .recv_timeout(Duration::from_secs(20))
        .unwrap_or_else(|_| {
            println!("Encoder check failed: no answer within 20 seconds.");
            false
        });
    // Not exit(): its handlers could wait for the stuck thread.
    unsafe { libc::_exit(!ok as i32) }
}

fn check() -> bool {
    println!("Encoding {W}x{H} at {FPS} fps: a page scrolling, still, then a letter changing.");
    println!(
        "{:<26}{:>7}{:>8}{:>8}{:>8}{:>8}{:>9}{:>11}",
        "encoder", "frames", "p50 ms", "p99 ms", "CPU ms", "Mbit/s", "dropped", "keyframes"
    );
    let desktop = Desktop::new();
    let mut failures = Vec::new();
    let mut pass = |name: &'static str, hardware, canvases: Result<Vec<Canvas>, String>| {
        let r = canvases.and_then(|mut c| encode(&desktop, hardware, &mut c, true, |_| {}));
        let failure = match &r {
            Ok(r) => {
                r.print(name);
                r.failure.as_ref()
            }
            Err(e) => {
                println!("{name}");
                Some(e)
            }
        };
        if let Some(e) = failure {
            println!("  FAILED: {e}");
            failures.push(name);
        }
    };
    let memory = || Ok(vec![Canvas::memory()]);
    pass("x264", false, memory());
    #[cfg(target_os = "macos")]
    {
        let surfaces = (0..3).map(|_| Canvas::surface()).collect();
        pass("VideoToolbox, no copy", true, surfaces);
        pass("VideoToolbox, copying", true, memory());
    }
    #[cfg(target_os = "linux")]
    pass("NVENC", true, memory());
    println!("CPU ms is this process's per frame, without drawing the test picture.");
    if failures.is_empty() {
        println!("Encoder check passed.");
    } else {
        println!("Encoder check failed: {}.", failures.join("; "));
    }
    failures.is_empty()
}

#[derive(Default)]
struct Report {
    ms: Vec<f64>,
    cpu_ms: f64,
    bytes: usize,
    dropped: usize,
    asked: usize,
    delivered: usize,
    stream: Stream,
    failure: Option<String>,
}

impl Report {
    fn print(&self, name: &str) {
        let mut ms = self.ms.clone();
        ms.sort_by(f64::total_cmp);
        let n = ms.len().max(1) as f64;
        let at = |p: f64| ms.get((p * (n - 1.0)).round() as usize).unwrap_or(&0.0);
        println!(
            "{name:<26}{:>7}{:>8.1}{:>8.1}{:>8.2}{:>8.1}{:>9}{:>11}",
            ms.len(),
            at(0.5),
            at(0.99),
            self.cpu_ms / n,
            self.bytes as f64 * 8.0 * FPS as f64 / n / 1e6,
            self.dropped,
            format!("{}/{}", self.delivered, self.asked),
        );
        if let Some(s) = &self.stream.sps {
            println!("  {s}");
        }
    }
}

/// Encodes the test desktop, calling `sink` with each frame's Annex B. Err only if there's
/// no encoder; what goes wrong after that is in the report, with the figures so far.
fn encode(
    desktop: &Desktop,
    hardware: bool,
    canvases: &mut [Canvas],
    paced: bool,
    mut sink: impl FnMut(&[u8]),
) -> Result<Report, String> {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut enc = Encoder::new(&EncoderConfig {
        width: W as u32,
        height: H as u32,
        fps: FPS,
        preset: "ultrafast".into(),
        threads: (cores / 4).clamp(1, 4) as u32,
        crf: CRF,
        max_kbps: KBPS,
        csp: Csp::Nv12,
        hardware,
    })?;
    if enc.is_hardware() != hardware {
        return Err(format!(
            "{HARDWARE} isn't available (the reason is logged above)"
        ));
    }
    let mut r = Report::default();
    let period = Duration::from_secs(1) / FPS;
    let start = Instant::now();
    let mut due = start;
    for i in 0..FRAMES {
        if paced && start.elapsed() > PASS_LIMIT {
            break;
        }
        let n = canvases.len();
        let canvas = &mut canvases[i % n];
        desktop.draw(i, &mut canvas.lock(true)?);
        let mut unchanged = unchanged_mbs(i);
        let force = KEYFRAMES.contains(&i);
        if force {
            enc.set_rate_buf(CRF, KBPS * 4, KBPS * 4 / FPS * 8);
        } else {
            let still = (SCROLL..SCROLL + STILL).contains(&i);
            enc.set_rate(if still { STILL_CRF } else { CRF }, KBPS);
        }
        if paced {
            due = (due + period).max(Instant::now());
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        let ts = if paced {
            start.elapsed().as_millis() as i64
        } else {
            i as i64 * 1000 / FPS as i64
        };
        let mut out = Vec::new();
        let picture = canvas.lock(false)?;
        // Linux captures I420, the only format NVENC gets.
        #[cfg(target_os = "linux")]
        let split = Split::new(&picture.planes(), hardware);
        #[cfg(target_os = "linux")]
        let planes = split.as_ref().map_or(picture.planes(), |s| s.planes());
        #[cfg(target_os = "macos")]
        let planes = picture.planes();
        let (t, cpu) = (Instant::now(), cpu_ms());
        let e = enc.encode(
            &planes,
            ts,
            force,
            None,
            Some(&mut unchanged),
            HDR,
            &mut out,
        );
        r.cpu_ms += cpu_ms() - cpu;
        r.ms.push(t.elapsed().as_secs_f64() * 1e3);
        r.asked += force as usize;
        if let Err(e) = r.note(e.map(|e| e.keyframe), force, &out) {
            r.failure = Some(format!("frame {i}: {e}"));
            break;
        }
        sink(out.get(HDR..).unwrap_or_default());
    }
    if r.failure.is_none() && r.dropped * 4 > r.ms.len() {
        r.failure = Some("the encoder dropped over a quarter of the frames".into());
    }
    Ok(r)
}

impl Report {
    /// Counts and checks one frame.
    fn note(&mut self, key: Result<bool, String>, force: bool, out: &[u8]) -> Result<(), String> {
        let key = key?;
        if out.is_empty() {
            self.dropped += 1;
            return if force {
                Err("the encoder dropped a requested keyframe".into())
            } else {
                Ok(())
            };
        }
        let au = out.get(HDR..).ok_or("no room for the frame header")?;
        self.bytes += au.len();
        let idr = self.stream.add(au)?;
        if idr != key {
            return Err(format!("marked keyframe={key}, but IDR={idr}"));
        }
        if force && !idr {
            return Err("asked for a keyframe, got a delta frame".into());
        }
        self.delivered += force as usize;
        Ok(())
    }
}

/// A canvas's chroma as two planes.
#[cfg(target_os = "linux")]
struct Split<'a> {
    y: &'a [u8],
    stride_y: usize,
    uv: [Vec<u8>; 2],
}

#[cfg(target_os = "linux")]
impl<'a> Split<'a> {
    fn new(p: &Planes<'a>, wanted: bool) -> Option<Self> {
        let Planes::Nv12 {
            y,
            uv,
            stride_y,
            stride_uv,
        } = *p
        else {
            return None;
        };
        let every = |first: usize| {
            uv.chunks(stride_uv)
                .flat_map(|row| row[..W].iter().skip(first).step_by(2).copied())
                .collect()
        };
        wanted.then(|| Split {
            y,
            stride_y,
            uv: [every(0), every(1)],
        })
    }

    fn planes(&self) -> Planes<'_> {
        Planes::I420 {
            y: self.y,
            u: &self.uv[0],
            v: &self.uv[1],
            stride_y: self.stride_y,
            stride_uv: W / 2,
        }
    }
}

/// User and system time of this process.
fn cpu_ms() -> f64 {
    unsafe {
        let mut r: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut r);
        (r.ru_utime.tv_sec + r.ru_stime.tv_sec) as f64 * 1e3
            + (r.ru_utime.tv_usec + r.ru_stime.tv_usec) as f64 / 1e3
    }
}

/// The host's x264 hints: 1 for each macroblock frame `i` leaves as it was.
fn unchanged_mbs(i: usize) -> Vec<u8> {
    let (x, y, w, h) = if i < SCROLL {
        WIN
    } else if i < SCROLL + STILL {
        (0, 0, 0, 0)
    } else {
        (LETTER.0, LETTER.1, 16, 32)
    };
    let mut mbs = vec![1; (W / 16) * (H / 16)];
    for row in y / 16..(y + h) / 16 {
        mbs[row * (W / 16)..][x / 16..(x + w) / 16].fill(0);
    }
    mbs
}

/// The test pictures: a window of colored text over a wallpaper.
struct Desktop {
    /// NV12, W wide.
    wallpaper: (Vec<u8>, Vec<u8>),
    /// NV12, as wide as the window and PAGE_H high.
    page: (Vec<u8>, Vec<u8>),
}

impl Desktop {
    fn new() -> Self {
        let y = (0..W * H).map(|i| (40 + (i % W) / 32 + (i / W) / 24) as u8);
        let uv = (0..W * H / 2).map(|i| if i % 2 == 0 { 150 } else { 110 });
        let w = WIN.2;
        let mut page = (vec![235u8; w * PAGE_H], vec![128u8; w * PAGE_H / 2]);
        let mut seed = 1u32;
        // 9x20 pixel cells: random strokes in 6x12 of it, a third of the cells empty.
        for line in 0..PAGE_H / 20 {
            for col in 2..w / 9 - 2 {
                seed = random(seed);
                if seed >> 16 & 3 == 0 {
                    continue;
                }
                let bits = random(seed);
                for px in 0..6 * 12 {
                    if bits >> (px % 6 / 2 + px / 6 / 2 * 3) & 1 == 1 {
                        page.0[(line * 20 + 4 + px / 6) * w + col * 9 + px % 6] = 50;
                    }
                }
            }
            let tint = [128, 128, 100, 170][line % 4];
            page.1[line * 10 * w..][..10 * w].fill(tint);
        }
        Desktop {
            wallpaper: (y.collect(), uv.collect()),
            page,
        }
    }

    fn draw(&self, i: usize, p: &mut Picture) {
        let (x, top, w, h) = WIN;
        let scroll = i.min(SCROLL) * SCROLL_PX;
        for (plane, div) in [(0, 1), (1, 2)] {
            let (wall, page) = if plane == 0 {
                (&self.wallpaper.0, &self.page.0)
            } else {
                (&self.wallpaper.1, &self.page.1)
            };
            for y in 0..H / div {
                let row = p.row(plane, y);
                row.copy_from_slice(&wall[y * W..][..W]);
                if let Some(y) = y.checked_sub(top / div).filter(|&y| y < h / div) {
                    row[x..x + w].copy_from_slice(&page[(y + scroll / div) * w..][..w]);
                }
            }
        }
        if i >= SCROLL + STILL {
            for y in 0..32 {
                let row = p.row(0, LETTER.1 + y);
                let ink = random((i * 32 + y / 4) as u32) as u8 / 2;
                row[LETTER.0 + 4..][..8].fill(ink);
            }
        }
    }
}

fn random(x: u32) -> u32 {
    let x = (x ^ x >> 15).wrapping_mul(0x2c1b_3c6d).wrapping_add(1);
    (x ^ x >> 12).wrapping_mul(0x297a_2d39)
}

/// Where a picture is drawn and encoded from.
enum Canvas {
    /// Planes with a stride longer than the picture.
    Memory(Vec<u8>),
    #[cfg(target_os = "macos")]
    Surface(super::ffi::CVPixelBufferRef),
}

/// A canvas's planes, locked while this lives.
struct Picture<'a> {
    planes: [*mut u8; 2],
    strides: [usize; 2],
    #[cfg(target_os = "macos")]
    surface: Option<(super::ffi::CVPixelBufferRef, u64)>,
    _canvas: std::marker::PhantomData<&'a mut Canvas>,
}

impl Canvas {
    const STRIDE: usize = W + 64;

    fn memory() -> Self {
        Canvas::Memory(vec![0; Self::STRIDE * H * 3 / 2])
    }

    /// An IOSurface-backed pixel buffer like ScreenCaptureKit's.
    #[cfg(target_os = "macos")]
    fn surface() -> Result<Self, String> {
        use super::ffi::*;
        use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
        use std::ffi::{c_void, CStr};
        // Looked up here, as only this check needs them.
        let find = |name: &CStr| unsafe {
            let f = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
            (!f.is_null())
                .then_some(f)
                .ok_or(format!("no {name:?} on this Mac"))
        };
        type Create = unsafe extern "C" fn(
            CFTypeRef,
            usize,
            usize,
            u32,
            CFDictionaryRef,
            *mut CVPixelBufferRef,
        ) -> i32;
        type GetIOSurface = unsafe extern "C" fn(CVPixelBufferRef) -> *mut c_void;
        unsafe {
            let create: Create = std::mem::transmute(find(c"CVPixelBufferCreate")?);
            let io: GetIOSurface = std::mem::transmute(find(c"CVPixelBufferGetIOSurface")?);
            let empty = CFDictionary::<CFString, CFType>::empty();
            let attrs = CFDictionary::<CFString, CFType>::from_slices(
                &[&*(kCVPixelBufferIOSurfacePropertiesKey as *const CFString)],
                &[&empty],
            );
            let mut pb = std::ptr::null_mut();
            let status = create(
                std::ptr::null(),
                W,
                H,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                CFRetained::as_ptr(&attrs).as_ptr().cast(),
                &mut pb,
            );
            if status != 0 || pb.is_null() {
                return Err(format!("CVPixelBufferCreate failed ({status})"));
            }
            let canvas = Canvas::Surface(pb);
            if io(pb).is_null() {
                return Err("the pixel buffer has no IOSurface".into());
            }
            Ok(canvas)
        }
    }

    fn lock(&mut self, #[allow(unused)] write: bool) -> Result<Picture<'_>, String> {
        match self {
            Canvas::Memory(v) => {
                let (y, uv) = v.split_at_mut(Self::STRIDE * H);
                Ok(Picture {
                    planes: [y.as_mut_ptr(), uv.as_mut_ptr()],
                    strides: [Self::STRIDE; 2],
                    #[cfg(target_os = "macos")]
                    surface: None,
                    _canvas: std::marker::PhantomData,
                })
            }
            #[cfg(target_os = "macos")]
            Canvas::Surface(pb) => unsafe {
                use super::ffi::*;
                let pb = *pb;
                let flags = if write {
                    0
                } else {
                    kCVPixelBufferLock_ReadOnly
                };
                let status = CVPixelBufferLockBaseAddress(pb, flags);
                if status != 0 {
                    return Err(format!("can't lock the pixel buffer ({status})"));
                }
                let p = Picture {
                    planes: [0, 1].map(|i| CVPixelBufferGetBaseAddressOfPlane(pb, i) as *mut u8),
                    strides: [0, 1].map(|i| CVPixelBufferGetBytesPerRowOfPlane(pb, i)),
                    surface: Some((pb, flags)),
                    _canvas: std::marker::PhantomData,
                };
                if p.planes.iter().any(|p| p.is_null()) || p.strides.iter().any(|&s| s < W) {
                    return Err("unexpected pixel buffer layout".into());
                }
                Ok(p)
            },
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Canvas {
    fn drop(&mut self) {
        if let Canvas::Surface(pb) = self {
            unsafe { super::ffi::CVPixelBufferRelease(*pb) }
        }
    }
}

impl Picture<'_> {
    /// Row `y` of a plane. Only a canvas locked for writing may be written to.
    fn row(&mut self, plane: usize, y: usize) -> &mut [u8] {
        assert!(y < H / (plane + 1));
        // SAFETY: `lock` checked that both planes hold rows of at least W bytes.
        unsafe {
            std::slice::from_raw_parts_mut(self.planes[plane].add(y * self.strides[plane]), W)
        }
    }

    fn planes(&self) -> Planes<'_> {
        let [stride_y, stride_uv] = self.strides;
        // The last row ends at the picture's edge, not its stride's.
        let slice = |plane: usize| unsafe {
            let len = self.strides[plane] * (H / (plane + 1) - 1) + W;
            std::slice::from_raw_parts(self.planes[plane], len)
        };
        Planes::Nv12 {
            y: slice(0),
            uv: slice(1),
            stride_y,
            stride_uv,
            #[cfg(target_os = "macos")]
            surface: self.surface.map(|(pb, _)| pb),
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Picture<'_> {
    fn drop(&mut self) {
        if let Some((pb, flags)) = self.surface {
            unsafe { super::ffi::CVPixelBufferUnlockBaseAddress(pb, flags) };
        }
    }
}

/// A stream so far, checked the way a viewer that joins at any keyframe would need it.
#[derive(Default)]
struct Stream {
    sps: Option<Sps>,
    /// The pic_parameter_set_ids since the last keyframe.
    pps: Vec<u32>,
    /// frame_num of the last reference frame.
    frame_num: u32,
}

struct Sps {
    id: u32,
    profile: u32,
    level: u32,
    size: (u32, u32),
    frame_num_bits: u32,
    gaps_allowed: bool,
    /// Primaries, transfer and matrix.
    color: Option<(u32, u32, u32)>,
    /// Frames a decoder may have to hold back, if the stream says.
    reorder: Option<u32>,
}

impl std::fmt::Display for Sps {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let (w, h) = self.size;
        write!(
            f,
            "H.264 profile {}, level {}, {w}x{h}, color {}, reordered frames {}",
            self.profile,
            self.level as f32 / 10.0,
            self.color
                .map_or("unmarked".into(), |(p, t, m)| format!("{p}/{t}/{m}")),
            self.reorder.map_or("unmarked".into(), |n| n.to_string()),
        )
    }
}

impl Stream {
    /// Checks an access unit and says whether it's an IDR frame.
    fn add(&mut self, au: &[u8]) -> Result<bool, String> {
        if !au.starts_with(&[0, 0, 1]) && !au.starts_with(&[0, 0, 0, 1]) {
            return Err("not Annex B (no start code)".into());
        }
        // (IDR, frame_num, is a reference), the same in each slice of a frame.
        let mut frame = None;
        for nal in nals(au) {
            let head = *nal.first().ok_or("empty NAL unit")?;
            if head & 0x80 != 0 {
                return Err("bad NAL unit header".into());
            }
            let mut b = Bits::new(&nal[1..]);
            match head & 0x1f {
                7 if frame.is_none() => {
                    let sps = Sps::read(&mut b)?;
                    if sps.size != (W as u32, H as u32) {
                        return Err(format!("the SPS says {}x{}", sps.size.0, sps.size.1));
                    }
                    self.sps = Some(sps);
                    self.pps.clear();
                }
                8 if frame.is_none() => {
                    let (pps, sps) = (b.ue()?, b.ue()?);
                    if self.sps.as_ref().is_none_or(|s| s.id != sps) {
                        return Err("PPS without its SPS".into());
                    }
                    self.pps.push(pps);
                }
                kind @ (1 | 5) => {
                    let idr = kind == 5;
                    if idr && frame.is_none() && !has_parameter_sets(au) {
                        return Err("IDR frame without an SPS and PPS before it".into());
                    }
                    let (first_mb, _type, pps) = (b.ue()?, b.ue()?, b.ue()?);
                    let sps = self.sps.as_ref().ok_or("slice before any SPS")?;
                    if !self.pps.contains(&pps) {
                        return Err("slice without its PPS".into());
                    }
                    let this = (idr, b.bits(sps.frame_num_bits)?, head & 0x60 != 0);
                    match frame {
                        None if first_mb != 0 => return Err("the first slice is missing".into()),
                        Some(other) if other != this => {
                            return Err("two frames in one access unit".into())
                        }
                        _ => frame = Some(this),
                    }
                }
                2..=4 => return Err("partitioned slice".into()),
                7 | 8 => return Err("parameter set after a slice".into()),
                _ => {}
            }
        }
        let (idr, frame_num, reference) = frame.ok_or("no picture in the frame")?;
        let sps = self.sps.as_ref().ok_or("no SPS")?;
        // frame_num counts reference frames, so a gap is a frame lost on the way here,
        // which the viewer's decoder would need.
        let next = (self.frame_num + 1) & ((1 << sps.frame_num_bits) - 1);
        let expected = if idr { 0 } else { next };
        if frame_num != expected && !(sps.gaps_allowed && !idr) {
            return Err(format!("frame_num {frame_num}, expected {expected}"));
        }
        if reference {
            self.frame_num = frame_num;
        }
        Ok(idr)
    }
}

/// Whether an SPS and then a PPS come before the first slice.
fn has_parameter_sets(au: &[u8]) -> bool {
    let kinds: Vec<u8> = nals(au)
        .iter()
        .filter_map(|n| n.first().map(|h| h & 0x1f))
        .take_while(|k| !matches!(k, 1 | 5))
        .collect();
    let sps = kinds.iter().position(|&k| k == 7);
    sps.is_some_and(|i| kinds[i..].contains(&8))
}

/// The NAL units after each start code. Trailing zeros belong to the next start code.
fn nals(au: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = au
        .windows(3)
        .enumerate()
        .filter_map(|(i, w)| (w == [0, 0, 1]).then_some(i))
        .collect();
    let ends = starts.iter().skip(1).copied().chain([au.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(&s, e)| {
            let nal = &au[s + 3..e];
            let len = nal.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            &nal[..len]
        })
        .collect()
}

/// Reads a NAL unit's bits past its emulation prevention bytes.
struct Bits<'a> {
    data: &'a [u8],
    /// Position in bits.
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Bits { data, pos: 0 }
    }

    fn bits(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0;
        for _ in 0..n {
            let i = self.pos / 8;
            if self.pos % 8 == 0 && i >= 2 && self.data.get(i - 2..=i) == Some(&[0, 0, 3]) {
                self.pos += 8;
            }
            let byte = self.data.get(self.pos / 8).ok_or("NAL unit cut short")?;
            v = v << 1 | (byte >> (7 - self.pos % 8) & 1) as u32;
            self.pos += 1;
        }
        Ok(v)
    }

    fn flag(&mut self) -> Result<bool, String> {
        Ok(self.bits(1)? == 1)
    }

    /// Exp-Golomb.
    fn ue(&mut self) -> Result<u32, String> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return Err("bad Exp-Golomb code".into());
            }
        }
        Ok(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }

    fn scaling_list(&mut self, n: usize) -> Result<(), String> {
        let (mut last, mut next) = (8i64, 8i64);
        for _ in 0..n {
            if next != 0 {
                let k = self.ue()? as i64;
                let delta = if k % 2 == 1 { k / 2 + 1 } else { -k / 2 };
                next = (last + delta).rem_euclid(256);
            }
            if next != 0 {
                last = next;
            }
        }
        Ok(())
    }
}

impl Sps {
    /// An SPS after its header byte: 8-bit 4:2:0, progressive.
    fn read(b: &mut Bits) -> Result<Self, String> {
        let (profile, _constraints, level) = (b.bits(8)?, b.bits(8)?, b.bits(8)?);
        let id = b.ue()?;
        if matches!(profile, 100 | 110 | 122 | 244) {
            let (chroma, luma_depth, chroma_depth) = (b.ue()?, b.ue()?, b.ue()?);
            if (chroma, luma_depth, chroma_depth) != (1, 0, 0) {
                return Err("not 8-bit 4:2:0".into());
            }
            b.bits(1)?; // lossless
            if b.flag()? {
                for n in [16, 16, 16, 16, 16, 16, 64, 64] {
                    if b.flag()? {
                        b.scaling_list(n)?;
                    }
                }
            }
        }
        let frame_num_bits = b.ue()?.saturating_add(4);
        if frame_num_bits > 16 {
            return Err("bad SPS (frame_num)".into());
        }
        match b.ue()? {
            0 => drop(b.ue()?),
            2 => {}
            n => return Err(format!("pic_order_cnt_type {n} isn't expected")),
        }
        b.ue()?; // reference frames
        let gaps_allowed = b.flag()?;
        let (mbs_w, mbs_h) = (b.ue()?, b.ue()?);
        if mbs_w > 1023 || mbs_h > 1023 {
            return Err("bad SPS (size)".into());
        }
        if !b.flag()? {
            return Err("interlaced".into());
        }
        b.bits(1)?; // direct_8x8_inference
        let mut crop = [0; 4];
        if b.flag()? {
            for c in &mut crop {
                *c = b.ue()?.min(1 << 15) * 2;
            }
        }
        let mut sps = Sps {
            id,
            profile,
            level,
            size: (
                ((mbs_w + 1) * 16).saturating_sub(crop[0] + crop[1]),
                ((mbs_h + 1) * 16).saturating_sub(crop[2] + crop[3]),
            ),
            frame_num_bits,
            gaps_allowed,
            color: None,
            reorder: None,
        };
        if b.flag()? {
            sps.read_vui(b)?;
        }
        Ok(sps)
    }

    fn read_vui(&mut self, b: &mut Bits) -> Result<(), String> {
        if b.flag()? && b.bits(8)? == 255 {
            b.bits(32)?; // aspect ratio
        }
        if b.flag()? {
            b.bits(1)?; // overscan
        }
        if b.flag()? {
            b.bits(4)?; // video format, full range
            if b.flag()? {
                self.color = Some((b.bits(8)?, b.bits(8)?, b.bits(8)?));
            }
        }
        if b.flag()? {
            b.ue()?; // chroma location, top and bottom field
            b.ue()?;
        }
        if b.flag()? {
            b.bits(65)?; // timing
        }
        let mut hrd = false;
        for _ in 0..2 {
            if b.flag()? {
                hrd = true;
                let n = b.ue()?;
                b.bits(8)?;
                for _ in 0..=n.min(31) {
                    b.ue()?;
                    b.ue()?;
                    b.bits(1)?;
                }
                b.bits(20)?;
            }
        }
        if hrd {
            b.bits(1)?; // low delay
        }
        b.bits(1)?; // picture structure
        if b.flag()? {
            b.bits(1)?;
            for _ in 0..4 {
                b.ue()?;
            }
            self.reorder = Some(b.ue()?);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x264_passes_and_a_damaged_stream_does_not() {
        let mut frames = Vec::new();
        let r = encode(
            &Desktop::new(),
            false,
            &mut [Canvas::memory()],
            false,
            |au| frames.push(au.to_vec()),
        )
        .unwrap();
        assert_eq!(r.failure, None);
        assert_eq!((r.ms.len(), r.dropped), (FRAMES, 0));
        assert_eq!((r.asked, r.delivered), (4, 4));
        let sps = r.stream.sps.as_ref().unwrap();
        assert_eq!(sps.size, (2560, 1600));
        assert_eq!((sps.color, sps.reorder), (Some((1, 13, 6)), Some(0)));

        let check = |frames: &[&[u8]]| {
            let mut s = Stream::default();
            frames.iter().try_for_each(|f| s.add(f).map(drop))
        };
        let (key, delta) = (&frames[0][..], &frames[1][..]);
        assert_eq!(check(&[key, delta, &frames[2]]), Ok(()));
        // A joining viewer gets nothing from a delta frame, and a lost frame shows.
        assert!(check(&[delta]).is_err());
        assert!(check(&[key, &frames[2]]).is_err());
        assert!(check(&[key, &[key, delta].concat()]).is_err());
        // Length prefixes instead of start codes.
        assert!(check(&[&[0, 0, 0, 2, 0x65, 0x88]]).is_err());
        // An IDR frame whose SPS or PPS only came with an earlier one.
        for missing in [7, 8] {
            let mut cut = Vec::new();
            for n in nals(key).iter().filter(|n| n[0] & 0x1f != missing) {
                crate::annexb::push(n, &mut cut);
            }
            assert!(check(&[key, &cut]).is_err());
        }
    }

    #[test]
    fn a_dropped_keyframe_fails_and_a_dropped_delta_frame_does_not() {
        let mut r = Report::default();
        assert!(r.note(Ok(false), false, &[]).is_ok());
        assert!(r.note(Ok(false), true, &[]).is_err());
        assert_eq!(r.dropped, 2);
    }
}
