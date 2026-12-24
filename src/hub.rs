//! Shared state between media producers (video/audio/cursor/clipboard) and websocket clients.

use crate::rate::{Batch, Decoder, Path, Pipe};
use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub enum Out {
    Bin(Bytes),
    Text(String),
}

pub struct Inflight {
    pub id: u32,
    pub sent: Instant,
    pub bytes: usize,
    /// When the viewer had it, though it may still be decoding it.
    pub received: Option<Instant>,
}

pub struct Client {
    pub id: u64,
    deliver: Box<dyn Fn(Out) + Send + Sync>,
    pub video: AtomicBool,
    pub audio: AtomicBool,
    pub inflight: Mutex<VecDeque<Inflight>>,
    /// Smoothed min RTT (ms), from pings.
    pub min_rtt_ms: AtomicU32,
    /// Exponentially-weighted estimate of delivered bytes/sec, from acks.
    pub delivered: Mutex<RateEst>,
    pub needs_keyframe: AtomicBool,
    /// Has received a keyframe since (re)starting video.
    pub started: AtomicBool,
    /// Nothing came from this viewer for so long that it may be gone. It counts as not
    /// watching until something does.
    stalled: AtomicBool,
    /// Most frames per second this viewer can use (`fr`), 0 until it says.
    pub frame_rate: AtomicU32,
    pub path: Mutex<Path>,
    pub decoder: Mutex<Decoder>,
    /// Shows exact patches over the video (exact.rs).
    pub exact: AtomicBool,
    /// Takes copied text with its formatting and pictures (rich.rs).
    pub rich: AtomicBool,
}

pub struct RateEst {
    pub window_start: Instant,
    pub bytes: usize,
    pub rate_bps: f64,
}

impl Client {
    pub fn send(&self, m: Out) {
        (self.deliver)(m);
    }

    /// Stops waiting for a viewer that doesn't answer, so it can't hold up the others.
    pub fn stall(&self) {
        self.stalled.store(true, Ordering::Relaxed);
    }

    /// Something came from this viewer. True if it had stalled: it needs a new keyframe.
    pub fn alive(&self) -> bool {
        if !self.stalled.load(Ordering::Relaxed) {
            return false;
        }
        self.inflight.lock().clear();
        self.started.store(false, Ordering::Relaxed);
        self.needs_keyframe.store(true, Ordering::Relaxed);
        self.stalled.store(false, Ordering::Relaxed);
        true
    }

    /// Frame `id` has arrived whole, though it isn't decoded yet: how fast the path is,
    /// whatever the viewer's decoder takes.
    pub fn on_received(&self, id: u32) {
        let now = Instant::now();
        let mut q = self.inflight.lock();
        let mut new: Option<Batch> = None;
        for f in q.iter_mut().filter(|f| f.received.is_none()) {
            if !wrapping_le(f.id, id) {
                break;
            }
            f.received = Some(now);
            let new = new.get_or_insert(Batch {
                first_sent: f.sent,
                last_sent: f.sent,
                frames: 0,
                bytes: 0,
            });
            new.last_sent = f.sent;
            new.frames += 1;
            new.bytes += f.bytes;
        }
        drop(q);
        let rtt = self.min_rtt_ms.load(Ordering::Relaxed);
        if let (Some(new), 1..) = (new, rtt) {
            self.path.lock().received(now, new, rtt as f64);
        }
    }

    pub fn on_ack(&self, id: u32) {
        self.alive();
        let mut q = self.inflight.lock();
        let (mut acked, mut frames, mut received) = (0, 0, None);
        while let Some(f) = q.front() {
            if wrapping_le(f.id, id) {
                acked += f.bytes;
                frames += 1;
                received = received.or(f.received);
                q.pop_front();
            } else {
                break;
            }
        }
        drop(q);
        if let Some(received) = received {
            self.decoder.lock().shown(Instant::now(), received, frames);
        }
        let mut d = self.delivered.lock();
        d.bytes += acked;
        let el = d.window_start.elapsed().as_secs_f64();
        if el >= 0.5 {
            let r = d.bytes as f64 * 8.0 / el;
            d.rate_bps = if d.rate_bps == 0.0 {
                r
            } else {
                d.rate_bps * 0.6 + r * 0.4
            };
            d.bytes = 0;
            d.window_start = Instant::now();
        }
    }

    /// Shortest round trip seen lately (ms), a guess until the first ping is back.
    pub fn rtt(&self) -> f64 {
        match self.min_rtt_ms.load(Ordering::Relaxed) {
            0 => 40.0,
            r => r as f64,
        }
    }

    pub fn pipe(&self) -> Pipe {
        let q = self.inflight.lock();
        let since = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        let on_the_way = || q.iter().filter(|f| f.received.is_none());
        let decoding = || q.iter().filter_map(|f| f.received);
        let decoder = self.decoder.lock();
        Pipe {
            frames: q.len(),
            age: q.front().map_or(0.0, |f| since(f.sent)),
            bytes: on_the_way().map(|f| f.bytes).sum(),
            bytes_age: on_the_way().next().map_or(0.0, |f| since(f.sent)),
            decoding: decoding().count(),
            decoding_age: decoding().next().map_or(0.0, since),
            decode: decoder.took,
            decoder_busy: decoder.busy(Instant::now(), decoding().next(), q.len()),
        }
    }

    /// Frames in flight and age of the oldest unacknowledged one.
    pub fn backlog(&self) -> (usize, u128) {
        let q = self.inflight.lock();
        (
            q.len(),
            q.front().map(|f| f.sent.elapsed().as_millis()).unwrap_or(0),
        )
    }
}

/// A non-blocking, close-on-exec pipe for waking a thread that polls file descriptors
/// (`pipe2` with those flags, which macOS lacks).
#[cfg(unix)]
pub fn wake_pipe() -> nix::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
    let (r, w) = nix::unistd::pipe()?;
    for fd in [&r, &w] {
        fcntl(fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    Ok((r, w))
}

/// Something `wait_any` can wait for: a file descriptor on Unix, a handle on Windows.
#[cfg(unix)]
pub type Waitable<'a> = std::os::fd::BorrowedFd<'a>;
#[cfg(windows)]
pub type Waitable<'a> = std::os::windows::io::BorrowedHandle<'a>;

/// Wakes a thread blocked in `wait_any`: a pipe on Unix, an event on Windows.
pub struct Wake {
    #[cfg(unix)]
    r: std::os::fd::OwnedFd,
    #[cfg(unix)]
    w: std::os::fd::OwnedFd,
    #[cfg(windows)]
    event: std::os::windows::io::OwnedHandle,
}

impl Wake {
    #[cfg(unix)]
    pub fn new() -> std::io::Result<Self> {
        let (r, w) = wake_pipe()?;
        Ok(Wake { r, w })
    }

    #[cfg(windows)]
    pub fn new() -> std::io::Result<Self> {
        use std::os::windows::io::FromRawHandle;
        // Manual reset: signalled until drained, however many wakes came in between.
        let h = unsafe { windows::Win32::System::Threading::CreateEventW(None, true, false, None) }
            .map_err(std::io::Error::other)?;
        Ok(Wake {
            event: unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(h.0) },
        })
    }

    pub fn signal(&self) {
        #[cfg(unix)]
        let _ = nix::unistd::write(&self.w, &[1u8]);
        #[cfg(windows)]
        unsafe {
            use std::os::windows::io::AsRawHandle;
            let _ = windows::Win32::System::Threading::SetEvent(
                windows::Win32::Foundation::HANDLE(self.event.as_raw_handle()),
            );
        }
    }

    pub fn drain(&self) {
        #[cfg(unix)]
        {
            let mut buf = [0u8; 64];
            while matches!(nix::unistd::read(&self.r, &mut buf), Ok(n) if n > 0) {}
        }
        #[cfg(windows)]
        unsafe {
            use std::os::windows::io::AsRawHandle;
            let _ = windows::Win32::System::Threading::ResetEvent(
                windows::Win32::Foundation::HANDLE(self.event.as_raw_handle()),
            );
        }
    }

    pub fn waitable(&self) -> Waitable<'_> {
        #[cfg(unix)]
        return std::os::fd::AsFd::as_fd(&self.r);
        #[cfg(windows)]
        return std::os::windows::io::AsHandle::as_handle(&self.event);
    }
}

/// Blocks until one of `w` is ready or `timeout_ms` passes (negative: no timeout).
pub fn wait_any(w: &[Waitable], timeout_ms: i32) {
    #[cfg(unix)]
    {
        use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
        let timeout = PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::NONE);
        let mk = |fd| PollFd::new(fd, PollFlags::POLLIN);
        match w {
            [] => {
                let _ = poll(&mut [], timeout);
            }
            [a] => {
                let _ = poll(&mut [mk(*a)], timeout);
            }
            [a, b] => {
                let _ = poll(&mut [mk(*a), mk(*b)], timeout);
            }
            [a, b, c] => {
                let _ = poll(&mut [mk(*a), mk(*b), mk(*c)], timeout);
            }
            [a, b, c, d] => {
                let _ = poll(&mut [mk(*a), mk(*b), mk(*c), mk(*d)], timeout);
            }
            _ => {
                let mut p: Vec<PollFd> = w.iter().map(|&fd| mk(fd)).collect();
                let _ = poll(&mut p, timeout);
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        let hs: Vec<HANDLE> = w.iter().map(|h| HANDLE(h.as_raw_handle())).collect();
        let ms = if timeout_ms < 0 {
            windows::Win32::System::Threading::INFINITE
        } else {
            timeout_ms as u32
        };
        unsafe { windows::Win32::System::Threading::WaitForMultipleObjects(&hs, false, ms) };
    }
}

/// The frame rate that serves every one of `viewers`: the fastest any of them can use, up
/// to `max` (--framerate). One that doesn't say, such as a recording, gets `max`.
pub fn shared_frame_rate(viewers: &[Arc<Client>], max: u32) -> u32 {
    viewers
        .iter()
        .map(|c| match c.frame_rate.load(Ordering::Relaxed) {
            0 => max,
            r => r.clamp(MIN_FRAME_RATE.min(max), max),
        })
        .max()
        .unwrap_or(max)
}

const MIN_FRAME_RATE: u32 = 10;

fn wrapping_le(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) < 0x8000_0000
}

#[derive(Default)]
pub struct Stats {
    pub captured: AtomicU64,
    pub encoded: AtomicU64,
    pub bytes: AtomicU64,
    pub encode_us: AtomicU64,
    pub grab_us: AtomicU64,
    pub convert_us: AtomicU64,
    pub flow_blocked: AtomicU64,
    pub paintovers: AtomicU64,
    pub keyframes: AtomicU64,
    pub refines: AtomicU64,
    pub damage_wait_us: AtomicU64,
    pub send_lat_us: AtomicU64,
}

pub struct Hub {
    pub(crate) voice: crate::voice::Share,
    pub(crate) webcam: crate::voice::Share,
    #[cfg(target_os = "macos")]
    pub display_req: Mutex<Option<crate::mac::DisplayRequest>>,
    /// Connections older than this may no longer inject input after a display switch.
    #[cfg(target_os = "macos")]
    pub input_floor: AtomicU64,
    pub clients: Mutex<Vec<Arc<Client>>>,
    /// When a viewer last did something on the desktop (`now_ms`).
    pub last_input: AtomicU64,
    /// Signalled whenever clients connect, disconnect or toggle audio.
    pub clients_cv: Condvar,
    pub next_id: AtomicU64,
    pub stats: Stats,
    pub width: AtomicU32,
    pub height: AtomicU32,
    /// Encoded stripes as (y, height).
    pub stripes: Mutex<Vec<(u32, u32)>>,
    /// Stripes encoded in hardware (--encoder) rather than by x264.
    pub hardware_stripes: AtomicU32,
    /// Adaptive bitrate cap applied by the encoder (kbit/s).
    pub target_kbps: AtomicU32,
    /// Frames per second sent at most now: what the viewers can use, up to --framerate.
    pub frame_rate: AtomicU32,
    /// The last frame's id. Held while a frame goes out, so viewers get ids in order.
    pub frame_id: Mutex<u32>,
    /// Exact text (exact.rs) turned out not to work here.
    pub exact_off: AtomicBool,
    /// Last cursor message, replayed to new clients.
    pub cursor: Mutex<Option<Bytes>>,
    /// Wakes the capture thread (acks, joins, keyframe requests).
    pub waker: Wake,
    pub input: Mutex<Option<std::sync::mpsc::Sender<crate::input::InputEvent>>>,
    pub paste_echo: PasteEcho,
    /// Desktop size a client asked for (dynamic resolution), applied by the video thread.
    pub resize_req: Mutex<Option<(u32, u32)>>,
    /// Largest desktop size (Some when dynamic resolution is on).
    pub resize_max: Mutex<Option<(u32, u32)>>,
    /// Server settings sent in every `hello` besides the geometry (audio, files, ...).
    pub hello_extra: Mutex<serde_json::Map<String, serde_json::Value>>,
    /// Screenshot requests, answered by the capture thread with the current screen.
    pub snapshots: Mutex<Vec<tokio::sync::oneshot::Sender<Arc<crate::record::Snapshot>>>>,
    /// When each part of the screen last changed (`/wait`).
    pub activity: crate::wait::Activity,
}

/// What a viewer last pasted onto the desktop's clipboard, so the desktop handing it
/// straight back (a clipboard manager taking it over, or a poll that raced the write)
/// isn't sent back to viewers. Anything copied on the desktop afterwards is sent, the
/// same text included: the viewer's own clipboard may hold something else by then.
#[derive(Default)]
pub struct PasteEcho(Mutex<Option<(u64, Instant)>>);

impl PasteEcho {
    const WINDOW: Duration = Duration::from_secs(1);

    pub fn note(&self, data: &[u8]) {
        *self.0.lock() = Some((Self::hash(data), Instant::now()));
    }

    /// Whether `data`, just copied on the desktop, is the viewer's paste coming back.
    pub fn is_echo(&self, data: &[u8]) -> bool {
        matches!(self.0.lock().take(), Some((h, at)) if h == Self::hash(data) && at.elapsed() < Self::WINDOW)
    }

    fn hash(data: &[u8]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        data.hash(&mut h);
        h.finish()
    }
}

/// For `last_input`: milliseconds since 1970.
pub fn now_ms() -> u64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .map_or(0, |t| t.as_millis() as u64)
}

/// The hardware encoder of this platform.
pub const HARDWARE: &str = if cfg!(target_os = "macos") {
    "VideoToolbox"
} else {
    "NVENC"
};

impl Hub {
    pub fn new() -> Arc<Self> {
        Arc::new(Hub {
            voice: Default::default(),
            webcam: Default::default(),
            #[cfg(target_os = "macos")]
            display_req: Mutex::new(None),
            #[cfg(target_os = "macos")]
            input_floor: AtomicU64::new(0),
            clients: Mutex::new(Vec::new()),
            last_input: AtomicU64::new(0),
            clients_cv: Condvar::new(),
            next_id: AtomicU64::new(1),
            stats: Stats::default(),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            target_kbps: AtomicU32::new(0),
            frame_rate: AtomicU32::new(0),
            hardware_stripes: AtomicU32::new(0),
            stripes: Mutex::new(Vec::new()),
            frame_id: Mutex::new(0),
            exact_off: AtomicBool::new(false),
            cursor: Mutex::new(None),
            waker: Wake::new().expect("wake"),
            input: Mutex::new(None),
            paste_echo: PasteEcho::default(),
            resize_req: Mutex::new(None),
            resize_max: Mutex::new(None),
            hello_extra: Mutex::new(serde_json::Map::new()),
            snapshots: Mutex::new(Vec::new()),
            activity: Default::default(),
        })
    }

    pub fn wake(&self) {
        self.waker.signal();
    }

    pub fn drain_wake(&self) {
        self.waker.drain();
    }

    /// Local consumers such as the recorder always see a single ordered stream.
    pub fn add_client(&self, tx: mpsc::UnboundedSender<Out>) -> Arc<Client> {
        self.subscribe(move |m| {
            let _ = tx.send(m);
        })
    }

    /// Producers must never block on a slow socket.
    pub fn subscribe(&self, deliver: impl Fn(Out) + Send + Sync + 'static) -> Arc<Client> {
        let c = Arc::new(Client {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            deliver: Box::new(deliver),
            video: AtomicBool::new(false),
            audio: AtomicBool::new(false),
            inflight: Mutex::new(VecDeque::new()),
            min_rtt_ms: AtomicU32::new(0),
            delivered: Mutex::new(RateEst {
                window_start: Instant::now(),
                bytes: 0,
                rate_bps: 0.0,
            }),
            needs_keyframe: AtomicBool::new(true),
            started: AtomicBool::new(false),
            stalled: AtomicBool::new(false),
            frame_rate: AtomicU32::new(0),
            path: Mutex::new(Path::new(Instant::now())),
            decoder: Mutex::new(Decoder::new(Instant::now())),
            exact: AtomicBool::new(false),
            rich: AtomicBool::new(false),
        });
        self.clients.lock().push(c.clone());
        self.clients_cv.notify_all();
        c
    }

    pub fn remove_client(&self, id: u64) {
        self.clients.lock().retain(|c| c.id != id);
        self.clients_cv.notify_all();
        self.wake();
    }

    /// Wake threads parked on client/audio state changes (e.g. `au,1` / `au,0`).
    pub fn notify_clients(&self) {
        let _g = self.clients.lock();
        self.clients_cv.notify_all();
    }

    /// Park until at least one client is connected.
    #[cfg(target_os = "macos")]
    pub fn wait_clients(&self) {
        let mut clients = self.clients.lock();
        while clients.is_empty() {
            self.clients_cv.wait(&mut clients);
        }
    }

    /// Park until at least one client has desktop audio enabled.
    #[cfg(any(not(target_os = "linux"), feature = "pulseaudio"))]
    pub fn wait_audio_clients(&self) {
        let mut clients = self.clients.lock();
        while !clients.iter().any(|c| c.audio.load(Ordering::Relaxed)) {
            self.clients_cv.wait(&mut clients);
        }
    }

    /// The viewers watching now.
    pub fn video_clients(&self) -> Vec<Arc<Client>> {
        self.clients
            .lock()
            .iter()
            .filter(|c| c.video.load(Ordering::Relaxed) && !c.stalled.load(Ordering::Relaxed))
            .cloned()
            .collect()
    }

    /// The `hello` message: current geometry plus the server's settings.
    pub fn hello(&self) -> String {
        let mut m = self.hello_extra.lock().clone();
        m.insert("t".into(), "hello".into());
        m.insert("viewer".into(), env!("VOXL_VIEWER").into());
        m.insert("clipChunks".into(), true.into());
        m.insert("mediaUplinks".into(), true.into());
        m.insert("w".into(), self.width.load(Ordering::Relaxed).into());
        m.insert("h".into(), self.height.load(Ordering::Relaxed).into());
        m.insert("stripes".into(), serde_json::json!(*self.stripes.lock()));
        serde_json::Value::Object(m).to_string()
    }

    /// The encoder in use now, as viewers show it; None until the stream is set up.
    pub fn encoder(&self) -> Option<String> {
        let total = self.stripes.lock().len() as u32;
        match self.hardware_stripes.load(Ordering::Relaxed) {
            _ if total == 0 => None,
            0 => Some("x264 (software)".into()),
            n if n >= total => Some(format!("{HARDWARE} (hardware)")),
            n => Some(format!("{HARDWARE} + x264 ({n}/{total} hardware)")),
        }
    }

    /// Sends `clients` a message with a frame id of its own, which they acknowledge like a
    /// video frame.
    pub fn send_frame(&self, clients: &[Arc<Client>], message: impl FnOnce(u32) -> Bytes) {
        let mut id = self.frame_id.lock();
        *id = id.wrapping_add(1);
        let m = message(*id);
        self.stats
            .bytes
            .fetch_add(m.len() as u64, Ordering::Relaxed);
        for c in clients {
            c.inflight.lock().push_back(Inflight {
                id: *id,
                sent: Instant::now(),
                bytes: m.len(),
                received: None,
            });
            c.send(Out::Bin(m.clone()));
        }
    }

    /// After the stream restarts (new size): every client needs the new geometry and
    /// a keyframe, and acks for the old stream's frames no longer apply.
    pub fn restart_clients(&self) {
        let hello = self.hello();
        for c in self.clients.lock().iter() {
            c.inflight.lock().clear();
            c.started.store(false, Ordering::Relaxed);
            c.needs_keyframe.store(true, Ordering::Relaxed);
            c.send(Out::Text(hello.clone()));
        }
    }

    /// Tells `c` how things are once more. That resets its decoder, so it needs a keyframe.
    #[cfg(target_os = "macos")]
    pub fn repeat_hello(&self, c: &Client) {
        c.send(Out::Text(self.hello()));
        c.started.store(false, Ordering::Relaxed);
        c.needs_keyframe.store(true, Ordering::Relaxed);
        self.wake();
    }

    /// The keyframe just asked of the encoder didn't come (a hardware encoder may drop a
    /// frame or fail): viewers still waiting for one need another.
    pub fn retry_keyframe(&self) {
        let mut waiting = false;
        for c in self.video_clients() {
            if !c.started.load(Ordering::Relaxed) {
                c.needs_keyframe.store(true, Ordering::Relaxed);
                waiting = true;
            }
        }
        if waiting {
            self.wake();
        }
    }

    pub fn broadcast(&self, m: impl Fn() -> Out) {
        for c in self.clients.lock().iter() {
            c.send(m());
        }
    }

    /// Share the admission lock with input senders, so the barrier cannot overtake input.
    #[cfg(target_os = "macos")]
    pub fn pause_display_input(&self, id: u32, client: u64) -> Option<crate::mac::DisplayRequest> {
        let mut input = self.input.lock();
        if client < self.input_floor.load(Ordering::Relaxed) {
            return None;
        }
        let sender = input.take()?;
        let (done, ready) = std::sync::mpsc::channel();
        if sender
            .send(crate::input::InputEvent::DisplayBarrier(done))
            .is_err()
        {
            *input = Some(sender);
            return None;
        }
        self.input_floor
            .store(self.next_id.load(Ordering::Relaxed), Ordering::Relaxed);
        // Retire their subscriptions too: an old client ignoring close must not
        // stall flow control for the replacement connections.
        for client in self.clients.lock().drain(..) {
            client.send(Out::Text("{\"t\":\"close\"}".into()));
        }
        self.clients_cv.notify_all();
        Some(crate::mac::DisplayRequest { id, sender, ready })
    }
}

#[cfg(test)]
mod tests {
    use super::{shared_frame_rate, Hub, Ordering, PasteEcho, HARDWARE};

    #[test]
    fn the_fastest_viewer_sets_the_frame_rate() {
        let hub = Hub::new();
        let rate = |max| shared_frame_rate(&hub.video_clients(), max);
        assert_eq!(rate(120), 120, "nobody watching");
        let viewers: Vec<_> = (0..3).map(|_| hub.subscribe(|_| {})).collect();
        let [a, b, old] = &viewers[..] else {
            unreachable!()
        };
        let watch = |c: &super::Client, on| c.video.store(on, Ordering::Relaxed);
        let want = |c: &super::Client, r| c.frame_rate.store(r, Ordering::Relaxed);
        watch(a, true);
        want(a, 60);
        assert_eq!(rate(120), 60);
        want(b, 90);
        assert_eq!(rate(120), 60, "a hidden viewer doesn't count");
        watch(b, true);
        assert_eq!(rate(120), 90);
        want(b, 165);
        assert_eq!(rate(120), 120, "never above --framerate");
        want(b, 1);
        want(a, 1);
        assert_eq!(rate(120), 10);
        assert_eq!(rate(5), 5, "nor when that is very low");
        watch(old, true);
        assert_eq!(rate(120), 120, "one that doesn't say gets the full rate");
    }

    #[test]
    fn a_viewer_that_stalls_is_not_waited_for_until_it_answers() {
        let hub = Hub::new();
        let [gone, other] = [(); 2].map(|_| hub.subscribe(|_| {}));
        for c in [&gone, &other] {
            c.video.store(true, Ordering::Relaxed);
            c.started.store(true, Ordering::Relaxed);
            c.needs_keyframe.store(false, Ordering::Relaxed);
        }
        assert!(!gone.alive(), "it never stalled");
        gone.stall();
        let watching: Vec<_> = hub.video_clients().iter().map(|c| c.id).collect();
        assert_eq!(watching, [other.id]);
        assert!(gone.alive());
        assert_eq!(hub.video_clients().len(), 2);
        assert!(gone.needs_keyframe.load(Ordering::Relaxed));
        assert!(!gone.started.load(Ordering::Relaxed));
        assert!(!other.needs_keyframe.load(Ordering::Relaxed));
    }

    #[test]
    fn encoder_follows_the_stripes_in_hardware() {
        let hub = Hub::new();
        assert_eq!(hub.encoder(), None);
        *hub.stripes.lock() = vec![(0, 400), (400, 400)];
        for (hardware, name) in [
            (2, format!("{HARDWARE} (hardware)")),
            (1, format!("{HARDWARE} + x264 (1/2 hardware)")),
            (0, "x264 (software)".to_string()),
        ] {
            hub.hardware_stripes.store(hardware, Ordering::Relaxed);
            assert_eq!(hub.encoder(), Some(name));
        }
    }

    #[test]
    fn paste_echo_skips_only_the_paste_coming_back() {
        let echo = PasteEcho::default();
        echo.note(b"pasted");
        // The desktop handing a viewer's paste straight back is skipped...
        assert!(echo.is_echo(b"pasted"));
        // ...but copying the same text on the desktop again is a real copy.
        assert!(!echo.is_echo(b"pasted"));

        echo.note(b"pasted");
        assert!(!echo.is_echo(b"copied on the desktop"));
    }
}
