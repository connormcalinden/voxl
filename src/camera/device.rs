//! --camera-device: the camera as a v4l2loopback device (/dev/videoN) instead of the
//! PipeWire node, so apps that open cameras through V4L2 (Chromium and Firefox unless
//! told to use PipeWire, Zoom, Discord) list it as an ordinary webcam.
//!
//! Setup, as v4l2loopback 0.15 does it:
//! - The path must be a character device whose sysfs entry has v4l2loopback's own
//!   attributes (`max_openers`, `buffers`), checked before it is opened: voxl never opens
//!   a real camera. VIDIOC_QUERYCAP must then name the driver "v4l2 loopback" and offer
//!   output (with exclusive_caps=1 it does only while no other program writes to it).
//! - VIDIOC_S_FMT (output): YUYV at WIDTH x HEIGHT, the raw format Chromium, Firefox,
//!   Zoom and OBS all take through V4L2. A program that already holds the device in
//!   another format gets its format back, and voxl refuses it. VIDIOC_S_PARM: 1/FPS.
//! - Frames are written with write(): v4l2loopback takes each write() as one frame,
//!   copies it into its next buffer and wakes readers. Streaming through mmap would save
//!   that copy (1.8 MB per frame, less work than the conversion to YUYV) for a lot more
//!   state.
//! - A black frame goes out at once: with exclusive_caps=1 the device offers capture,
//!   and apps list it, only while a writer streams, and the first write starts the
//!   stream. voxl keeps the device open while it runs, as the PipeWire node exists while
//!   it runs.
//!
//! Readers: v4l2loopback (0.13 and later) sends an event when an app starts or stops
//! capturing (V4L2_EVENT_PRI_CLIENT_USAGE); voxl subscribes to it and polls for it
//! (POLLPRI). While no app captures, the decoder is told (`Msg::Wanted(false)`) and
//! nothing is written but a change of picture (to black, when the holder leaves), so the
//! next app doesn't start on an old one. While one does, a frame goes out at least every
//! 1/FPS: a new picture at once, and otherwise the last one again (black while nobody
//! sends).
//! Readers block until a frame comes, and Chromium restarts a camera that sends none for
//! a second and gives up after ten, so the device never goes quiet under a reader
//! (v4l2loopback's own sustain_framerate and timeout controls are left alone). Without
//! the event voxl can't tell, and acts as if an app always reads.
//!
//! If the device goes away (POLLERR or POLLHUP, or a write fails) voxl says so once and
//! the camera stops; the rest of voxl goes on.

use super::picture::{Format, Picture};
use super::{v4l2, Msg, FPS, NAME};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const PERIOD: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);

/// Starts a write when the decoder has a new picture: an eventfd the device's thread polls.
pub struct Wake(File);

impl super::Wake for Wake {
    fn wake(&self) {
        // Non-blocking: if the counter is full, the thread is being woken anyway.
        let _ = (&self.0).write(&1u64.to_ne_bytes());
    }
}

/// Opens and sets up the device (`None`: find one) and starts writing to it. Err (why)
/// if it is missing, not a v4l2loopback device, or another program writes to it.
pub fn spawn(
    path: Option<&Path>,
    picture: Arc<Picture>,
    events: mpsc::Sender<Msg>,
) -> Result<Wake, String> {
    let path = match path {
        Some(p) => p.to_path_buf(),
        None => {
            let (p, label) = find(Path::new("/sys/class/video4linux"))?;
            log::info!(
                "camera: --camera-device auto: {} (\"{label}\")",
                p.display()
            );
            p
        }
    };
    let (w, h) = picture.size();
    let dev = Device::open(&path, w, h)?;
    let signal = dev.subscribe();
    let mut out = Writer {
        buf: vec![0; dev.size],
        dev,
        picture,
        held: 0,
    };
    // Starts the stream: from here on, apps list the device.
    out.write().map_err(|e| match e.raw_os_error() {
        Some(libc::EBUSY) => in_use(&path, None),
        _ => format!("can't write to {}: {e}", path.display()),
    })?;
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(format!("eventfd: {}", io::Error::last_os_error()));
    }
    // A new descriptor, owned here.
    let wake = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let woken = wake.try_clone().map_err(|e| format!("eventfd: {e}"))?;
    let card = out.dev.card.clone();
    std::thread::Builder::new()
        .name("camera-v4l2".into())
        .spawn(move || run(out, woken, events, signal))
        .map_err(|e| e.to_string())?;
    log::info!(
        "camera: writing to {} (\"{card}\", v4l2loopback), YUYV {w}x{h} at {FPS} fps; apps on the desktop can pick it",
        path.display()
    );
    if !signal {
        log::info!(
            "camera: {} doesn't tell when apps read it (v4l2loopback before 0.13?); voxl writes and decodes as if one always did",
            path.display()
        );
    }
    Ok(Wake(wake))
}

fn in_use(path: &Path, e: Option<io::Error>) -> String {
    let why = e.map(|e| format!(" ({e})")).unwrap_or_default();
    format!(
        "{} is in use: another program writes to it{why}",
        path.display()
    )
}

/// --camera-device auto: a v4l2loopback device, by its entry under `root`
/// (/sys/class/video4linux). One labelled NAME first, then one no other program writes
/// to, then the lowest number. Returns its path and label.
fn find(root: &Path) -> Result<(PathBuf, String), String> {
    let mut found = Vec::new();
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(n) = name
            .to_str()
            .and_then(|n| n.strip_prefix("video"))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = e.path();
        if !is_loopback(&dir) {
            continue;
        }
        let read = |f| std::fs::read_to_string(dir.join(f)).map(|s| s.trim().to_string());
        let label = read("name").unwrap_or_default();
        // "capture": a writer streams (or the format is kept), so it is taken.
        let taken = read("state").is_ok_and(|s| s == "capture");
        found.push((label != NAME, taken, n, label));
    }
    found.sort();
    let (_, _, n, label) = found
        .into_iter()
        .next()
        .ok_or("no v4l2loopback device (is the v4l2loopback module loaded?)")?;
    Ok((PathBuf::from(format!("/dev/video{n}")), label))
}

/// A video device's sysfs directory has v4l2loopback's own attributes.
fn is_loopback(sysfs: &Path) -> bool {
    sysfs.join("max_openers").is_file() && sysfs.join("buffers").is_file()
}

/// (major, minor) of a device number, as glibc's gnu_dev_major/minor.
fn major_minor(rdev: u64) -> (u32, u32) {
    let major = ((rdev >> 8) & 0xfff) as u32 | ((rdev >> 32) as u32 & !0xfff);
    let minor = (rdev & 0xff) as u32 | ((rdev >> 12) as u32 & !0xff);
    (major, minor)
}

/// Checks, without opening it, that `meta` is a v4l2loopback device: a character device
/// with v4l2loopback's attributes in `sys_dev_char`/MAJOR:MINOR. Returns its number.
fn check_node(path: &Path, meta: &Metadata, sys_dev_char: &Path) -> Result<u64, String> {
    if !meta.file_type().is_char_device() {
        return Err(format!("{} is not a video device", path.display()));
    }
    let (major, minor) = major_minor(meta.rdev());
    if !is_loopback(&sys_dev_char.join(format!("{major}:{minor}"))) {
        return Err(format!("{} is not a v4l2loopback device", path.display()));
    }
    Ok(meta.rdev())
}

/// The format voxl writes: YUYV, no padding.
fn yuyv(w: u32, h: u32) -> v4l2::PixFormat {
    let (stride, size) = Format::Yuy2.layout(w, h);
    v4l2::PixFormat {
        width: w,
        height: h,
        pixelformat: v4l2::PIX_FMT_YUYV,
        field: v4l2::FIELD_NONE,
        bytesperline: stride as u32,
        sizeimage: size as u32,
        // What webcams report for YUYV: BT.601 limited-range Y'CbCr, sRGB primaries.
        colorspace: v4l2::COLORSPACE_SRGB,
        ..Default::default()
    }
}

/// The driver kept the format voxl asked for (it gives back another one if a program
/// already holds the device in it).
fn same_format(asked: &v4l2::PixFormat, got: &v4l2::PixFormat) -> bool {
    (
        asked.width,
        asked.height,
        asked.pixelformat,
        asked.bytesperline,
        asked.sizeimage,
    ) == (
        got.width,
        got.height,
        got.pixelformat,
        got.bytesperline,
        got.sizeimage,
    )
}

fn fourcc(f: u32) -> String {
    f.to_le_bytes()
        .iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

/// Whether an event says an app captures from the device (None: another event).
fn reading(ev: &v4l2::Event) -> Option<bool> {
    (ev.type_ == v4l2::EVENT_PRI_CLIENT_USAGE).then(|| ev.data_u32() > 0)
}

/// The device, set up for writing.
struct Device {
    file: File,
    path: PathBuf,
    card: String,
    /// Bytes of a frame.
    size: usize,
}

impl Device {
    fn open(path: &Path, w: u32, h: u32) -> Result<Device, String> {
        let shown = path.display();
        let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => {
                format!("{shown} doesn't exist (is the v4l2loopback module loaded?)")
            }
            _ => format!("{shown}: {e}"),
        })?;
        let rdev = check_node(path, &meta, Path::new("/sys/dev/char"))?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("can't open {shown}: {e}"))?;
        // The device checked above, not one swapped in since.
        if file.metadata().map(|m| m.rdev()).ok() != Some(rdev) {
            return Err(format!("{shown} changed while it was opened"));
        }
        let fd = file.as_raw_fd();
        // An all-zero struct of integers; QUERYCAP fills it.
        let mut cap: v4l2::Capability = unsafe { std::mem::zeroed() };
        unsafe { v4l2::ioctl(fd, v4l2::VIDIOC_QUERYCAP, &mut cap) }
            .map_err(|e| format!("{shown} is not a V4L2 device ({e})"))?;
        let driver = v4l2::text(&cap.driver);
        if driver != v4l2::LOOPBACK_DRIVER {
            return Err(format!(
                "{shown} is not a v4l2loopback device (driver \"{driver}\")"
            ));
        }
        if cap.caps() & v4l2::CAP_VIDEO_OUTPUT == 0 {
            return Err(in_use(path, None));
        }
        let asked = yuyv(w, h);
        let mut f = v4l2::Format::new(v4l2::BUF_TYPE_VIDEO_OUTPUT, asked);
        unsafe { v4l2::ioctl(fd, v4l2::VIDIOC_S_FMT, &mut f) }
            .map_err(|e| in_use(path, Some(e)))?;
        let got = f.fmt.pix;
        if !same_format(&asked, &got) {
            return Err(format!(
                "another program holds {shown} at {} {}x{} (voxl writes YUYV {w}x{h})",
                fourcc(got.pixelformat),
                got.width,
                got.height
            ));
        }
        let mut parm = v4l2::StreamParm::output(v4l2::Fract {
            numerator: 1,
            denominator: FPS,
        });
        if let Err(e) = unsafe { v4l2::ioctl(fd, v4l2::VIDIOC_S_PARM, &mut parm) } {
            log::debug!("camera: {shown}: can't set {FPS} fps: {e}");
        }
        Ok(Device {
            file,
            path: path.to_path_buf(),
            card: v4l2::text(&cap.card),
            size: asked.sizeimage as usize,
        })
    }

    /// Subscribes to v4l2loopback's reader event (the first one says how things stand).
    /// False if the driver doesn't have it.
    fn subscribe(&self) -> bool {
        let mut sub = v4l2::EventSubscription {
            type_: v4l2::EVENT_PRI_CLIENT_USAGE,
            flags: v4l2::EVENT_SUB_FL_SEND_INITIAL,
            ..Default::default()
        };
        let r = unsafe {
            v4l2::ioctl(
                self.file.as_raw_fd(),
                v4l2::VIDIOC_SUBSCRIBE_EVENT,
                &mut sub,
            )
        };
        if let Err(e) = &r {
            log::debug!("camera: {}: no reader events: {e}", self.path.display());
        }
        r.is_ok()
    }

    /// Takes the waiting events: whether an app captures, per the newest reader event
    /// (None if there was none).
    fn readers(&self) -> io::Result<Option<bool>> {
        let mut now = None;
        // Each subscription keeps one event (the newest), so this ends at once.
        for _ in 0..16 {
            let mut ev = v4l2::Event::zeroed();
            match unsafe { v4l2::ioctl(self.file.as_raw_fd(), v4l2::VIDIOC_DQEVENT, &mut ev) } {
                Ok(()) => now = reading(&ev).or(now),
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::EAGAIN)) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(now)
    }
}

/// Writes the newest picture to the device.
struct Writer {
    dev: Device,
    picture: Arc<Picture>,
    /// The frame in YUYV, converted again only when the picture changes.
    buf: Vec<u8>,
    held: u64,
}

impl Writer {
    fn write(&mut self) -> io::Result<()> {
        self.held = self
            .picture
            .write_if_new(Format::Yuy2, self.held, &mut self.buf);
        loop {
            // One write() is one frame: never split it (write_all would).
            match (&self.dev.file).write(&self.buf) {
                Ok(n) if n == self.buf.len() => return Ok(()),
                Ok(n) => {
                    return Err(io::Error::other(format!(
                        "wrote {n} of {} bytes",
                        self.buf.len()
                    )))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// When frames go out while an app reads: a new picture at once, unless a frame went out
/// less than half a period ago (the next one, a period after it, shows it then); the
/// last picture again a period after the last frame.
struct Pace {
    reading: bool,
    last: Instant,
}

impl Pace {
    /// How long to wait for something to happen: until the next frame is due, or for as
    /// long as it takes while no app reads.
    fn timeout(&self, now: Instant) -> Option<Duration> {
        self.reading
            .then(|| (self.last + PERIOD).saturating_duration_since(now))
    }

    /// Whether a frame goes out now: `new`, the picture changed.
    fn due(&self, now: Instant, new: bool) -> bool {
        let since = now.saturating_duration_since(self.last);
        self.reading && (since >= PERIOD || (new && since >= PERIOD / 2))
    }
}

/// The device's thread: waits for reader events, new pictures and the next frame's time.
fn run(mut out: Writer, mut woken: File, events: mpsc::Sender<Msg>, signal: bool) {
    // The black frame just went out. Without reader events, always as if an app read.
    let mut pace = Pace {
        reading: !signal,
        last: Instant::now(),
    };
    if !signal {
        let _ = events.send(Msg::Wanted(true));
    }
    let dev = out.dev.file.as_raw_fd();
    let why = loop {
        let mut fds = [
            libc::pollfd {
                fd: dev,
                events: libc::POLLPRI,
                revents: 0,
            },
            libc::pollfd {
                fd: woken.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ts = pace.timeout(Instant::now()).map(|d| libc::timespec {
            tv_sec: d.as_secs() as _,
            tv_nsec: d.subsec_nanos() as _,
        });
        let tp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const _);
        // Two valid descriptors; no signal mask.
        if unsafe { libc::ppoll(fds.as_mut_ptr(), 2, tp, std::ptr::null()) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break format!("poll: {e}");
        }
        let now = Instant::now();
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break "it went away".to_string();
        }
        let (mut new, mut started) = (false, false);
        if fds[0].revents & libc::POLLPRI != 0 {
            match out.dev.readers() {
                Ok(Some(r)) if r != pace.reading => {
                    pace.reading = r;
                    let _ = events.send(Msg::Wanted(r));
                    // A new reader gets the newest picture at once.
                    started = r;
                }
                Ok(_) => {}
                Err(e) => break format!("reader events: {e}"),
            }
        }
        if fds[1].revents & libc::POLLIN != 0 {
            let _ = woken.read(&mut [0; 8]);
            new = true;
        }
        // While nobody reads, only a new picture goes out (the next reader starts on it).
        if started || pace.due(now, new) || (new && !pace.reading) {
            if let Err(e) = out.write() {
                break format!("write: {e}");
            }
            pace.last = now;
        }
    };
    log::warn!(
        "camera: lost {} ({why}); the camera is gone until voxl restarts",
        out.dev.path.display()
    );
    let _ = events.send(Msg::Wanted(false));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voxl-camera-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A /sys/class/video4linux entry: a loopback device (with its attributes) or not.
    fn entry(root: &Path, n: u32, label: &str, loopback: Option<&str>) {
        let d = root.join(format!("video{n}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("name"), format!("{label}\n")).unwrap();
        if let Some(state) = loopback {
            std::fs::write(d.join("max_openers"), "10\n").unwrap();
            std::fs::write(d.join("buffers"), "2\n").unwrap();
            std::fs::write(d.join("state"), format!("{state}\n")).unwrap();
        }
    }

    #[test]
    fn auto_finds_the_loopback_device() {
        let root = tmp("auto");
        assert!(find(&root).unwrap_err().contains("no v4l2loopback device"));
        // Real cameras are skipped (not even opened: only sysfs is read).
        entry(&root, 0, "HD Pro Webcam C920", None);
        entry(&root, 1, "HD Pro Webcam C920", None);
        assert!(find(&root).is_err());
        std::fs::create_dir_all(root.join("vbi0")).unwrap();
        entry(&root, 12, "Dummy video device (0x0000)", Some("capture"));
        let p = |n: u32| PathBuf::from(format!("/dev/video{n}"));
        assert_eq!(find(&root).unwrap().0, p(12));
        // A free one before a taken one, the lower number first.
        entry(&root, 11, "OBS Virtual Camera", Some("output"));
        entry(&root, 13, "Other", Some("output"));
        assert_eq!(find(&root).unwrap().0, p(11));
        // One labelled "Voxl Camera" before all others, even taken.
        entry(&root, 20, NAME, Some("capture"));
        assert_eq!(find(&root).unwrap(), (p(20), NAME.to_string()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn device_numbers_split_as_glibc_does() {
        // makedev(81, 10), makedev(81, 300), makedev(4096, 65536).
        assert_eq!(major_minor(0x510a), (81, 10));
        assert_eq!(major_minor(0x0010_512c), (81, 300));
        assert_eq!(major_minor(0x1000_1000_0000), (4096, 0x10000));
    }

    #[test]
    fn only_loopback_devices_are_opened() {
        let sys = Path::new("/sys/dev/char");
        let err = |p: &str| Device::open(Path::new(p), 1280, 720).err().unwrap();
        assert_eq!(
            err("/nonexistent/video10"),
            "/nonexistent/video10 doesn't exist (is the v4l2loopback module loaded?)"
        );
        // A character device that isn't one (refused before it is opened).
        assert_eq!(err("/dev/null"), "/dev/null is not a v4l2loopback device");
        let meta = std::fs::metadata("/dev/null").unwrap();
        assert!(check_node(Path::new("/dev/null"), &meta, sys).is_err());
        let dir = tmp("nodes");
        let file = dir.join("frame.yuv");
        std::fs::write(&file, b"").unwrap();
        let d = dir.display().to_string();
        let f = file.display().to_string();
        assert_eq!(err(&f), format!("{f} is not a video device"));
        assert_eq!(err(&d), format!("{d} is not a video device"));
        // A fake sysfs entry with the attributes passes the check.
        let fake = dir.join("sys");
        let (major, minor) = major_minor(meta.rdev());
        let e = fake.join(format!("{major}:{minor}"));
        std::fs::create_dir_all(&e).unwrap();
        std::fs::write(e.join("max_openers"), "10").unwrap();
        std::fs::write(e.join("buffers"), "2").unwrap();
        assert_eq!(
            check_node(Path::new("/dev/null"), &meta, &fake),
            Ok(meta.rdev())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_format_is_yuyv_without_padding() {
        let f = yuyv(1280, 720);
        assert_eq!(
            (
                f.width,
                f.height,
                fourcc(f.pixelformat),
                f.bytesperline,
                f.sizeimage
            ),
            (1280, 720, "YUYV".to_string(), 2560, 2560 * 720)
        );
        assert_eq!(
            (f.field, f.colorspace),
            (v4l2::FIELD_NONE, v4l2::COLORSPACE_SRGB)
        );
        let req = v4l2::Format::new(v4l2::BUF_TYPE_VIDEO_OUTPUT, f);
        assert_eq!((req.type_, req.fmt.pix), (2, f));
        // What v4l2loopback gives back when it keeps it (colorspace and the rest may be
        // filled in) / when another program holds the device at its own format.
        let kept = v4l2::PixFormat { ycbcr_enc: 1, ..f };
        assert!(same_format(&f, &kept));
        let other = v4l2::PixFormat {
            pixelformat: u32::from_le_bytes(*b"MJPG"),
            ..f
        };
        assert!(!same_format(&f, &other));
        assert!(!same_format(&f, &yuyv(640, 480)));
        assert_eq!(fourcc(other.pixelformat), "MJPG");
        assert_eq!(fourcc(0x0032_3159), "Y12?");
        let p = v4l2::StreamParm::output(v4l2::Fract {
            numerator: 1,
            denominator: FPS,
        });
        assert_eq!((p.type_, p.output.timeperframe.denominator), (2, 30));
    }

    #[test]
    fn reader_events_are_decoded() {
        let mut ev = v4l2::Event::zeroed();
        ev.type_ = v4l2::EVENT_PRI_CLIENT_USAGE;
        assert_eq!(reading(&ev), Some(false));
        ev.u[0] = u64::from_ne_bytes([1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(reading(&ev), Some(true));
        // V4L2_EVENT_CTRL and others are not about readers.
        ev.type_ = 3;
        assert_eq!(reading(&ev), None);
    }

    #[test]
    fn frames_keep_pace_while_an_app_reads() {
        let t0 = Instant::now();
        let mut p = Pace {
            reading: false,
            last: t0,
        };
        // Nobody reads: no timeout, nothing due, new picture or not.
        assert_eq!(p.timeout(t0), None);
        assert!(!p.due(t0 + PERIOD * 10, true));
        p.reading = true;
        assert_eq!(p.timeout(t0), Some(PERIOD));
        assert_eq!(p.timeout(t0 + PERIOD * 2), Some(Duration::ZERO));
        // The last picture again a period after the last frame ...
        assert!(!p.due(t0 + PERIOD / 3, false));
        assert!(p.due(t0 + PERIOD, false));
        // ... a new one at once, unless a frame went out less than half a period ago.
        assert!(!p.due(t0 + PERIOD / 3, true));
        assert!(p.due(t0 + PERIOD / 2, true));
    }

    /// Against a real v4l2loopback device loaded with exclusive_caps=1, which it writes
    /// to (and reads back from, also with ffmpeg if VOXL_TEST_FFMPEG names it):
    /// `VOXL_TEST_V4L2_DEVICE=/dev/video10 cargo test --features camera -- --ignored loopback`
    #[test]
    #[ignore]
    fn loopback_device() {
        use super::super::{Wake as _, HEIGHT, WIDTH};
        let Some(path) = std::env::var_os("VOXL_TEST_V4L2_DEVICE").map(PathBuf::from) else {
            return;
        };
        let pic = Arc::new(Picture::new(WIDTH, HEIGHT));
        let (tx, rx) = mpsc::channel();
        let wake = spawn(Some(&path), pic.clone(), tx).unwrap();
        let wanted = |secs| match rx.recv_timeout(Duration::from_secs(secs)) {
            Ok(Msg::Wanted(w)) => Some(w),
            _ => None,
        };
        // Apps list it now: it offers capture, not output.
        let probe = File::open(&path).unwrap();
        let mut cap: v4l2::Capability = unsafe { std::mem::zeroed() };
        unsafe { v4l2::ioctl(probe.as_raw_fd(), v4l2::VIDIOC_QUERYCAP, &mut cap) }.unwrap();
        assert_eq!(cap.caps() & 3, 1, "capabilities {:#x}", cap.caps());
        drop(probe);
        // A second writer is refused.
        let e = Device::open(&path, WIDTH, HEIGHT).err().unwrap();
        assert!(e.contains("is in use"), "{e}");
        assert!(spawn(Some(&path), pic.clone(), mpsc::channel().0).is_err());
        // A reader: wanted, and black first.
        let (_, size) = Format::Yuy2.layout(WIDTH, HEIGHT);
        let mut r = File::open(&path).unwrap();
        let mut frame = vec![0u8; size];
        assert_eq!(r.read(&mut frame).unwrap(), size);
        assert_eq!(wanted(2), Some(true));
        assert!(frame == [16, 128].repeat(size / 2), "black first");
        // A picture shows soon ...
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let y: Vec<u8> = (0..w * h).map(|i| (i % w * 219 / w + 16) as u8).collect();
        let u: Vec<u8> = (0..w * h / 4)
            .map(|i| (i / (w / 2) * 224 / (h / 2) + 16) as u8)
            .collect();
        let v = vec![90u8; w * h / 4];
        pic.show(&super::super::h264::Picture {
            width: WIDTH,
            height: HEIGHT,
            y: &y,
            u: &u,
            v: &v,
            stride_y: w,
            stride_uv: w / 2,
        });
        wake.wake();
        let mut expect = vec![0u8; size];
        pic.write_if_new(Format::Yuy2, 0, &mut expect);
        let shown = (0..10).any(|_| {
            assert_eq!(r.read(&mut frame).unwrap(), size);
            frame == expect
        });
        assert!(shown, "the picture reached the reader");
        // ... and keeps coming at FPS with nothing new.
        let t = Instant::now();
        for _ in 0..FPS {
            assert_eq!(r.read(&mut frame).unwrap(), size);
            assert!(frame == expect);
        }
        let secs = t.elapsed().as_secs_f64();
        assert!((0.8..1.3).contains(&secs), "{FPS} frames took {secs} s");
        drop(r);
        assert_eq!(wanted(2), Some(false));
        // A change while nobody reads (the holder left) is what the next reader gets first.
        pic.black();
        wake.wake();
        std::thread::sleep(Duration::from_millis(100));
        let mut r = File::open(&path).unwrap();
        assert_eq!(r.read(&mut frame).unwrap(), size);
        assert!(
            frame == [16, 128].repeat(size / 2),
            "black, not the old picture"
        );
        drop(r);
        assert_eq!(wanted(2), Some(true));
        assert_eq!(wanted(2), Some(false));
        pic.show(&super::super::h264::Picture {
            width: WIDTH,
            height: HEIGHT,
            y: &y,
            u: &u,
            v: &v,
            stride_y: w,
            stride_uv: w / 2,
        });
        wake.wake();
        let mut expect = vec![0u8; size];
        pic.write_if_new(Format::Yuy2, 0, &mut expect);
        // An mmap reader (ffmpeg, as browsers read): wanted while it reads, same pixels.
        if let Some(ff) = std::env::var_os("VOXL_TEST_FFMPEG") {
            let out = std::env::temp_dir().join("voxl-loopback-ffmpeg.yuv");
            let st = std::process::Command::new(ff)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "v4l2",
                    "-i",
                ])
                .arg(&path)
                .args(["-frames:v", "10", "-f", "rawvideo", "-pix_fmt", "yuyv422"])
                .arg(&out)
                .status()
                .unwrap();
            assert!(st.success());
            assert_eq!(wanted(2), Some(true));
            assert_eq!(wanted(2), Some(false));
            let got = std::fs::read(&out).unwrap();
            assert_eq!(got.len(), 10 * size);
            assert!(
                got.chunks(size).all(|f| f == expect),
                "ffmpeg read the picture"
            );
        }
        // Nobody reads: the device still offers capture.
        std::thread::sleep(Duration::from_millis(300));
        let probe = File::open(&path).unwrap();
        unsafe { v4l2::ioctl(probe.as_raw_fd(), v4l2::VIDIOC_QUERYCAP, &mut cap) }.unwrap();
        assert_eq!(cap.caps() & 3, 1, "still listed while nobody reads");
    }
}
