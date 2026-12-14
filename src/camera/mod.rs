//! Camera (cargo feature `camera`, Linux, --camera-enabled): the viewer's webcam as a
//! camera on the desktop. The browser encodes it to H.264 (WebCodecs) and sends one
//! access unit per message; voxl decodes it (h264.rs) and shows it (picture.rs) through
//! one of two outputs, which apps list next to real webcams as "Voxl Camera":
//! - a PipeWire video source (node.rs), the default;
//! - with --camera-device, a v4l2loopback device (device.rs), for apps that open cameras
//!   through V4L2 only. Not both: PipeWire's own V4L2 monitor may list the device too.
//!
//! The camera exists while voxl runs, as a plugged-in webcam does, and shows black while
//! no viewer sends. One viewer holds the camera at a time; one that turns its camera on
//! takes it over (as with the microphone). Nothing is decoded or converted while no app
//! is reading the camera: the holder is told (`want`) and stops sending.
//!
//! Messages:
//! - viewer -> voxl: `ca,1` / `ca,0` (text), and frames as binary 0x14:
//!   `[0x14][flags: bit 0 keyframe][seq: u32 BE][H.264 access unit, Annex B]`.
//! - voxl -> viewer: `{"t":"cam","on":true,"want":bool}` (it holds the camera; whether to
//!   send frames), `{"t":"cam","on":false}` (it doesn't, any more), `{"t":"camkf"}` (send
//!   a keyframe next).
//!
//! Limits: a frame is at most MAX_MESSAGE bytes and MAX_QUEUED wait to be decoded (the
//! rest are dropped), at most MAX_DECODES_PER_SEC are decoded, and pictures are at most
//! h264::MAX_WIDTH x MAX_HEIGHT. After any frame is dropped (a gap in `seq`, or here),
//! deltas are skipped until the next keyframe, which voxl asks for.

mod device;
mod h264;
mod node;
mod picture;
mod v4l2;

use crate::hub::{Hub, Out};
use bytes::Bytes;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::webcam::{parse_frame, FPS, HEIGHT, MAX_MESSAGE, WIDTH};

/// The name apps show (the v4l2loopback device's is set by its card_label).
pub const NAME: &str = "Voxl Camera";

/// Frames waiting for the decoder; more are dropped.
const MAX_QUEUED: usize = 4;
/// Decodes per second, at most (twice the rate the browser is asked for).
const MAX_DECODES_PER_SEC: u32 = 2 * FPS;
/// Keyframe requests are at least this far apart.
const KEYFRAME_EVERY: Duration = Duration::from_millis(500);

enum Msg {
    Start(u64),
    Stop(u64),
    Frame(u64, Bytes),
    /// An app started (true) or stopped (false) reading the camera (from its output).
    Wanted(bool),
}

/// Where the camera's pictures go.
#[derive(Debug, PartialEq)]
pub enum Output {
    /// The "Voxl Camera" PipeWire node (node.rs).
    PipeWire,
    /// A v4l2loopback device (device.rs): its path, or None to find one.
    Device(Option<PathBuf>),
}

impl Output {
    /// From --camera-device: unset (or empty) for the PipeWire node, `auto` (or the bare
    /// flag) to find a v4l2loopback device, otherwise the device's path.
    pub fn from_flag(v: Option<&str>) -> Output {
        match v {
            None | Some("") => Output::PipeWire,
            Some("auto" | "true") => Output::Device(None),
            Some(p) => Output::Device(Some(PathBuf::from(p))),
        }
    }
}

/// An output, as the decoder sees it: it reads `Picture` when it wants, is woken when
/// the picture changes, and reports apps reading it with `Msg::Wanted`.
trait Wake: Send {
    fn wake(&self);
}

/// The camera, as the server's socket handlers see it.
pub struct Camera {
    tx: mpsc::Sender<Msg>,
    /// The client holding the camera (0: none). Client ids start at 1.
    owner: Arc<AtomicU64>,
    /// An app is reading the camera.
    wanted: Arc<AtomicBool>,
    queued: Arc<AtomicUsize>,
}

impl Camera {
    /// The camera's output and its decoder. Err (with why) if the output can't be set up
    /// (no PipeWire; no usable loopback device) or OpenH264 isn't there.
    pub fn spawn(hub: Arc<Hub>, output: Output) -> Result<Camera, String> {
        // Fails here, before the output exists, on a stub libopenh264.
        drop(h264::Decoder::new()?);
        let (tx, rx) = mpsc::channel();
        let picture = Arc::new(picture::Picture::new(WIDTH, HEIGHT));
        let wake: Box<dyn Wake> = match output {
            Output::PipeWire => Box::new(node::spawn(picture.clone(), tx.clone())?),
            Output::Device(path) => {
                Box::new(device::spawn(path.as_deref(), picture.clone(), tx.clone())?)
            }
        };
        let cam = Camera {
            tx,
            owner: Arc::default(),
            wanted: Arc::default(),
            queued: Arc::default(),
        };
        let mut d = Decoding {
            hub,
            picture,
            wake,
            owner: cam.owner.clone(),
            wanted: cam.wanted.clone(),
            queued: cam.queued.clone(),
            decoder: None,
            au: Vec::with_capacity(MAX_MESSAGE),
            need_key: true,
            next_seq: None,
            asked: None,
            window: (Instant::now(), 0),
            since: Instant::now(),
            shown: 0,
            skipped: 0,
        };
        std::thread::Builder::new()
            .name("camera".into())
            .spawn(move || {
                while let Ok(m) = rx.recv() {
                    d.handle(m);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(cam)
    }
}

impl crate::webcam::Camera for Camera {
    /// `ca,1`: this client takes the camera.
    fn start(&self, client: u64) {
        let _ = self.tx.send(Msg::Start(client));
    }

    /// `ca,0`, or the client left.
    fn stop(&self, client: u64) {
        let _ = self.tx.send(Msg::Stop(client));
    }

    /// A binary camera frame. Dropped unless this client holds the camera, an app wants
    /// frames and the decoder keeps up.
    fn frame(&self, client: u64, msg: Bytes) {
        if msg.len() > MAX_MESSAGE
            || self.owner.load(Ordering::Relaxed) != client
            || !self.wanted.load(Ordering::Relaxed)
        {
            return;
        }
        if self.queued.fetch_add(1, Ordering::AcqRel) >= MAX_QUEUED {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        if self.tx.send(Msg::Frame(client, msg)).is_err() {
            self.queued.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// The decoder thread's state.
struct Decoding {
    hub: Arc<Hub>,
    picture: Arc<picture::Picture>,
    wake: Box<dyn Wake>,
    owner: Arc<AtomicU64>,
    wanted: Arc<AtomicBool>,
    queued: Arc<AtomicUsize>,
    decoder: Option<h264::Decoder>,
    /// The filtered access unit (reused; at most MAX_MESSAGE bytes).
    au: Vec<u8>,
    /// Deltas are skipped until a keyframe decodes.
    need_key: bool,
    next_seq: Option<u32>,
    /// When a keyframe was last asked for.
    asked: Option<Instant>,
    /// Decodes in the current second: (start, count).
    window: (Instant, u32),
    since: Instant,
    shown: u64,
    skipped: u64,
}

impl Decoding {
    fn tell(&self, id: u64, msg: &str) {
        if let Some(c) = self.hub.clients.lock().iter().find(|c| c.id == id) {
            c.send(Out::Text(msg.to_string()));
        }
    }

    fn tell_owner(&self, id: u64) {
        let want = self.wanted.load(Ordering::Relaxed);
        self.tell(
            id,
            &format!("{{\"t\":\"cam\",\"on\":true,\"want\":{want}}}"),
        );
    }

    fn log_off(&self, id: u64, why: &str) {
        log::info!(
            "camera off (client {id}{why}, {:.1} s, {} pictures shown, {} frames skipped)",
            self.since.elapsed().as_secs_f64(),
            self.shown,
            self.skipped
        );
    }

    /// Skips deltas until a keyframe, and asks the holder for one (not too often).
    fn lost(&mut self, id: u64) {
        self.need_key = true;
        self.skipped += 1;
        if self.asked.is_none_or(|t| t.elapsed() >= KEYFRAME_EVERY) {
            self.asked = Some(Instant::now());
            self.tell(id, "{\"t\":\"camkf\"}");
        }
    }

    /// A new holder, or none: the stream starts over, and the camera shows black until it
    /// sends a picture.
    fn reset(&mut self, owner: u64) {
        self.owner.store(owner, Ordering::Relaxed);
        self.need_key = true;
        self.next_seq = None;
        self.asked = None;
        self.decoder = None;
        self.picture.black();
        self.wake.wake();
    }

    fn handle(&mut self, m: Msg) {
        let owner = self.owner.load(Ordering::Relaxed);
        match m {
            Msg::Start(id) => {
                if owner != 0 && owner != id {
                    self.tell(owner, "{\"t\":\"cam\",\"on\":false}");
                    self.log_off(owner, &format!(", taken over by client {id}"));
                }
                if owner != id {
                    self.reset(id);
                    self.since = Instant::now();
                    self.shown = 0;
                    self.skipped = 0;
                    log::info!("camera on (client {id})");
                }
                self.tell_owner(id);
            }
            Msg::Stop(id) if id == owner => {
                self.reset(0);
                self.log_off(id, "");
            }
            Msg::Frame(id, msg) => {
                self.queued.fetch_sub(1, Ordering::AcqRel);
                if id == owner {
                    self.frame(id, &msg);
                }
            }
            Msg::Wanted(on) => {
                self.wanted.store(on, Ordering::Relaxed);
                log::info!(
                    "camera: {}",
                    if on {
                        "an app is reading it"
                    } else {
                        "no app is reading it"
                    }
                );
                // The holder sends a keyframe when it (re)starts sending.
                self.need_key = true;
                self.next_seq = None;
                if owner != 0 {
                    self.tell_owner(owner);
                }
            }
            Msg::Stop(_) => {}
        }
    }

    fn frame(&mut self, id: u64, msg: &Bytes) {
        let Some(f) = parse_frame(msg) else {
            log::debug!("camera: malformed frame from client {id}");
            return self.lost(id);
        };
        let gap = self.next_seq.is_some_and(|n| n != f.seq);
        self.next_seq = Some(f.seq.wrapping_add(1));
        if !self.wanted.load(Ordering::Relaxed) {
            return;
        }
        if gap {
            // A frame was dropped on the way: deltas can't be decoded until a keyframe
            // (asked for below unless this is one).
            self.need_key = true;
        }
        let unit = match h264::filter(&f.data, &mut self.au) {
            Ok(u) => u,
            Err(e) => {
                log::debug!("camera: frame from client {id} refused: {e}");
                return self.lost(id);
            }
        };
        if self.need_key && !unit.idr {
            return self.lost(id);
        }
        let now = Instant::now();
        if now.duration_since(self.window.0) >= Duration::from_secs(1) {
            self.window = (now, 0);
        }
        self.window.1 += 1;
        if self.window.1 > MAX_DECODES_PER_SEC {
            return self.lost(id);
        }
        if self.decoder.is_none() {
            match h264::Decoder::new() {
                Ok(d) => self.decoder = Some(d),
                Err(e) => {
                    log::warn!("camera: {e}");
                    return;
                }
            }
        }
        let Some(dec) = self.decoder.as_mut() else {
            return;
        };
        match dec.decode(&self.au) {
            Ok(Some(p)) => {
                self.picture.show(&p);
                self.wake.wake();
                self.need_key = false;
                self.shown += 1;
            }
            Ok(None) => {}
            Err(e) => {
                log::debug!("camera: can't decode a frame from client {id}: {e}");
                // Start the next keyframe on a fresh decoder.
                self.decoder = None;
                self.lost(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webcam::{Camera as _, HEADER, MSG_FRAME};

    fn msg(flags: u8, seq: u32, body: &[u8]) -> Bytes {
        let mut v = vec![MSG_FRAME, flags];
        v.extend_from_slice(&seq.to_be_bytes());
        v.extend_from_slice(body);
        Bytes::from(v)
    }

    #[test]
    fn the_device_flag_picks_the_output() {
        assert_eq!(Output::from_flag(None), Output::PipeWire);
        assert_eq!(Output::from_flag(Some("")), Output::PipeWire);
        assert_eq!(Output::from_flag(Some("auto")), Output::Device(None));
        assert_eq!(Output::from_flag(Some("true")), Output::Device(None));
        assert_eq!(
            Output::from_flag(Some("/dev/video10")),
            Output::Device(Some(PathBuf::from("/dev/video10")))
        );
    }

    #[test]
    fn frame_messages_are_checked() {
        let f = parse_frame(&msg(1, 7, &[0, 0, 1, 0x65])).unwrap();
        assert_eq!((f.key, f.seq, &f.data[..]), (true, 7, &[0, 0, 1, 0x65][..]));
        let f = parse_frame(&msg(0, u32::MAX, &[1])).unwrap();
        assert_eq!((f.key, f.seq), (false, u32::MAX));
        // Too short (header only, or less), unknown flags, another type.
        assert!(parse_frame(&msg(0, 1, &[])).is_none());
        assert!(parse_frame(&Bytes::from_static(&[MSG_FRAME, 0, 0])).is_none());
        assert!(parse_frame(&Bytes::new()).is_none());
        assert!(parse_frame(&msg(2, 1, &[1])).is_none());
        let mut other = msg(0, 1, &[1]).to_vec();
        other[0] = 0x12;
        assert!(parse_frame(&Bytes::from(other)).is_none());
        // The size cap, counting the header.
        assert!(parse_frame(&msg(0, 1, &vec![0; MAX_MESSAGE - HEADER])).is_some());
        assert!(parse_frame(&msg(0, 1, &vec![0; MAX_MESSAGE - HEADER + 1])).is_none());
    }

    /// A camera without PipeWire: the handle and its channel only.
    fn handle() -> (Camera, mpsc::Receiver<Msg>) {
        let (tx, rx) = mpsc::channel();
        let cam = Camera {
            tx,
            owner: Arc::default(),
            wanted: Arc::default(),
            queued: Arc::default(),
        };
        (cam, rx)
    }

    #[test]
    fn only_the_holder_sends_and_the_queue_is_bounded() {
        let (cam, rx) = handle();
        let f = msg(1, 0, &[0, 0, 1, 0x65, 1]);
        // Nobody holds the camera / no app wants frames: dropped.
        cam.frame(1, f.clone());
        cam.owner.store(1, Ordering::Relaxed);
        cam.frame(1, f.clone());
        assert_eq!(rx.try_iter().count(), 0);
        cam.wanted.store(true, Ordering::Relaxed);
        // Another client's frames are dropped; the holder's queue at most MAX_QUEUED.
        cam.frame(2, f.clone());
        for _ in 0..10 {
            cam.frame(1, f.clone());
        }
        assert_eq!(rx.try_iter().count(), MAX_QUEUED);
        assert_eq!(cam.queued.load(Ordering::Relaxed), MAX_QUEUED);
        // Oversized: dropped before it is queued.
        cam.queued.store(0, Ordering::Relaxed);
        cam.frame(1, Bytes::from(vec![MSG_FRAME; MAX_MESSAGE + 1]));
        assert_eq!(rx.try_iter().count(), 0);
        assert_eq!(cam.queued.load(Ordering::Relaxed), 0);
    }
}
