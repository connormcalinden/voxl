//! Mirrors VoxlKit/VideoDecoder.swift. Each stripe is an independent Annex B stream.

mod codec;
mod probe;
mod vaapi;

use super::{Picture, SharedFrames, Timing};
use crate::stats::Stats;
use codec::Codec;
use gtk::glib;
use parking_lot::Mutex;
use std::cell::{OnceCell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use voxl_client_core::exact::{self, Layer};
use voxl_client_core::protocol::{Command, ServerMessage, VideoPacket};
use voxl_client_core::stream::{FrameAssembler, VideoStream};

// See src/video.rs::stripe_layout.
const MAX_STRIPES: usize = 16;
const MAX_FRAMES: usize = 12;
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// A cheap handle to the decoder's thread, which ends with the last handle.
#[derive(Clone)]
pub struct Decoder {
    inbox: Arc<Mutex<Inbox>>,
    wake: async_channel::Sender<()>,
}

// Decoders are created on the GTK thread. Keep the join handles there, including
// workers from recently closed tabs that may still be releasing VAAPI surfaces.
// A weak sender lets the last connection handle shut down its worker as usual.
struct Worker {
    wake: async_channel::WeakSender<()>,
    thread: std::thread::JoinHandle<()>,
}

thread_local! {
    static WORKERS: RefCell<Vec<Worker>> = const { RefCell::new(Vec::new()) };
}

/// Called after GTK's main loop has stopped. A decoder's thread-local EGL
/// destructors must finish before the process unloads the NVIDIA driver.
pub fn shutdown() {
    let workers = WORKERS.take();
    for worker in &workers {
        if let Some(wake) = worker.wake.upgrade() {
            wake.close();
        }
    }
    join(workers);
}

fn join(workers: Vec<Worker>) {
    for worker in workers {
        if worker.thread.join().is_err() {
            log::error!("video decoder panicked");
        }
    }
}

enum Job {
    Video(VideoPacket),
    Exact(bytes::Bytes),
}

struct Pending {
    id: u32,
    parts: usize,
    seen: u16,
    arrived: Option<i64>,
}

// Keep the frame at the head until it is acked, including while decoding. That way a
// reset can drop *and ack* everything without waiting on the codec or the display.
#[derive(Default)]
struct Inbox {
    commands: Option<Arc<dyn Fn(Command) + Send + Sync>>,
    stream: Option<VideoStream>,
    generation: u64,
    pending: VecDeque<Pending>,
    packets: VecDeque<Job>,
    stats: Arc<Stats>,
    exact: bool,
    bytes: usize,
    // WebSocket patches and direct video can overtake one another. A
    // patch must never cause a delayed reference picture to be discarded.
    last_patch: Option<u32>,
    last: Option<u32>,
    asked: Option<Instant>,
    no_dmabuf: bool,
    slow: bool,
}

impl Inbox {
    fn send(&self, command: Command) {
        if let Some(send) = &self.commands {
            send(command);
        }
    }

    fn request(&mut self) {
        if self.asked.is_none_or(|t| t.elapsed() >= KEYFRAME_INTERVAL) {
            self.asked = Some(Instant::now());
            self.send(Command::Keyframe);
        }
    }

    fn import_failed(&mut self, stream: u64) -> Option<Duration> {
        if self.id() != Some(stream) || self.no_dmabuf {
            return None;
        }
        self.no_dmabuf = true;
        // A still desktop needs a software IDR even if the failed picture
        // was itself the response to a recent recovery request.
        if let Some(last) = self.asked
            && let Some(wait) = KEYFRAME_INTERVAL.checked_sub(last.elapsed())
        {
            return Some(wait);
        }
        self.request();
        None
    }

    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.packets.clear();
        while let Some(frame) = self.pending.pop_front() {
            if frame.seen != 0 {
                self.stats.dropped(frame.seen.count_ones());
            }
            self.send(Command::Ack(frame.id));
        }
        self.bytes = 0;
        self.stats.queue(0);
    }

    fn id(&self) -> Option<u64> {
        self.stream.as_ref().map(|s| s.id)
    }

    fn fail_exact(&mut self) {
        if self.exact {
            log::debug!("Exact text unavailable, requesting fresh video");
            self.exact = false;
            self.send(Command::Exact(false));
            self.asked = None;
            self.request();
        }
    }

    // Patches take a frame id but no stripes. They are ready to acknowledge
    // immediately, once all earlier video has been decoded (worker.ts flush).
    fn ack_patches(&mut self) {
        while let Some(p) = self.pending.front().filter(|p| p.parts == 0) {
            self.send(Command::Ack(p.id));
            self.pending.pop_front();
        }
    }

    fn push_exact(&mut self, message: ServerMessage) {
        let b = match message {
            ServerMessage::Patch(b) => {
                let Some(id) = exact::frame(&b) else {
                    return self.fail_exact();
                };
                if self
                    .last_patch
                    .is_some_and(|last| id.wrapping_sub(last) as i32 <= 0)
                {
                    return;
                }
                log::debug!("Exact text patch frame={id} bytes={}", b.len());
                self.send(Command::Received(id));
                if self.pending.len() == MAX_FRAMES {
                    self.reset();
                    self.request();
                }
                self.last_patch = Some(id);
                self.pending.push_back(Pending {
                    id,
                    parts: 0,
                    seen: 0,
                    arrived: None,
                });
                self.ack_patches();
                b
            }
            ServerMessage::ClearPatches(b) => {
                log::debug!("Exact text clear bytes={}", b.len());
                b
            }
            _ => return,
        };
        if !self.exact {
            return;
        }
        if b.len() > exact::MAX_MESSAGE
            || b.len() > MAX_BYTES - self.bytes
            || self.packets.len() >= MAX_STRIPES * MAX_FRAMES
        {
            return self.fail_exact();
        }
        self.bytes += b.len();
        self.packets.push_back(Job::Exact(b));
    }

    fn report_queue(&self) {
        // Exclude text patches. They are only waiting for their acknowledgement.
        self.stats
            .queue(self.pending.iter().filter(|p| p.parts > 0).count());
    }

    fn push(&mut self, packet: VideoPacket) {
        let id = packet.frame;
        let index = if let Some(i) = self.pending.iter().position(|frame| frame.id == id) {
            i
        } else {
            // Late parts of a frame discarded under pressure. Frame ids wrap.
            if self
                .last
                .is_some_and(|last| id.wrapping_sub(last) as i32 <= 0)
            {
                self.stats.dropped(1);
                return;
            }
            if self.pending.len() == MAX_FRAMES {
                self.reset();
                self.request();
            }
            self.last = Some(id);
            self.pending.push_back(Pending {
                id,
                parts: packet.parts,
                seen: 0,
                arrived: log::log_enabled!(log::Level::Debug).then(glib::monotonic_time),
            });
            self.report_queue();
            self.pending.len() - 1
        };
        let frame = &mut self.pending[index];
        if !(1..=MAX_STRIPES).contains(&packet.parts)
            || packet.parts != frame.parts
            || packet.stripe >= MAX_STRIPES
            || packet.payload.len() > MAX_BYTES - self.bytes
        {
            self.stats.dropped(1);
            self.reset();
            self.request();
            return;
        }
        // A duplicate queued while its original is still in libavcodec must
        // neither fill another stripe's slot nor create a second ack.
        let bit = 1 << packet.stripe;
        if frame.seen & bit != 0 || frame.seen.count_ones() as usize >= frame.parts {
            self.stats.dropped(1);
            return;
        }
        frame.seen |= bit;
        self.bytes += packet.payload.len();
        self.packets.push_back(Job::Video(packet));
    }
}

impl Decoder {
    pub fn spawn(frames: SharedFrames, stats: Arc<Stats>) -> Self {
        let inbox = Arc::new(Mutex::new(Inbox {
            stats,
            ..Inbox::default()
        }));
        let weak = Arc::downgrade(&inbox);
        frames.on_exact_failure(Arc::new(move |stream| {
            if let Some(q) = weak.upgrade() {
                let mut q = q.lock();
                if q.id() == Some(stream) {
                    q.fail_exact();
                }
            }
        }));
        let weak = Arc::downgrade(&inbox);
        frames.on_dmabuf_failure(Arc::new(move |stream| {
            let Some(q) = weak.upgrade() else { return };
            let Some(delay) = q.lock().import_failed(stream) else {
                return;
            };
            let weak = weak.clone();
            // GLib rounds the interval down to whole milliseconds.
            glib::timeout_add_once(delay + Duration::from_millis(1), move || {
                if let Some(q) = weak.upgrade() {
                    let mut q = q.lock();
                    if q.id() == Some(stream) {
                        q.request();
                    }
                }
            });
        }));
        let (wake, calls) = async_channel::bounded(1);
        let worker = inbox.clone();
        // is_finished can become true before native thread-local destructors
        // have run. Join even those workers, away from GTK.
        let finished = WORKERS.with_borrow_mut(|workers| {
            workers.extract_if(.., |w| w.thread.is_finished()).collect()
        });
        let thread = std::thread::Builder::new()
            .name("voxl.decode".into())
            .spawn(move || {
                join(finished);
                run(worker, calls, frames);
            })
            .expect("video decoder thread");
        WORKERS.with_borrow_mut(|workers| {
            workers.push(Worker {
                wake: wake.downgrade(),
                thread,
            });
        });
        Self { inbox, wake }
    }

    /// Where its acknowledgements and keyframe requests go.
    pub fn set_commands(&self, send: impl Fn(Command) + Send + Sync + 'static) {
        self.inbox.lock().commands = Some(Arc::new(send));
    }

    pub fn begin(&self, stream: VideoStream) {
        let mut inbox = self.inbox.lock();
        inbox.reset();
        inbox.stream = Some(stream);
        inbox.last = None;
        inbox.last_patch = None;
        inbox.slow = false;
        let _ = self.wake.try_send(());
    }

    pub fn end(&self, stream: u64) {
        let mut inbox = self.inbox.lock();
        if inbox.id() == Some(stream) {
            inbox.reset();
            inbox.stream = None;
            let _ = self.wake.try_send(());
        }
    }

    /// A new socket gets a fresh attempt after any previous failure.
    pub fn wants_exact(&self) -> bool {
        let enabled = !matches!(
            std::env::var("VOXL_EXACT_TEXT").as_deref(),
            Ok("0" | "off" | "false")
        );
        self.inbox.lock().exact = enabled;
        enabled
    }

    pub fn exact(&self, stream: u64, message: ServerMessage) {
        let mut q = self.inbox.lock();
        if q.id() == Some(stream) {
            q.push_exact(message);
            let _ = self.wake.try_send(());
        }
    }

    /// Returns at once.
    pub fn decode(&self, stream: u64, packet: VideoPacket) {
        let mut inbox = self.inbox.lock();
        if inbox.id() == Some(stream) {
            inbox.push(packet);
            let _ = self.wake.try_send(());
        }
    }
}

fn run(inbox: Arc<Mutex<Inbox>>, calls: async_channel::Receiver<()>, frames: SharedFrames) {
    // Allow reproducible comparisons on the same machine, retaining failure fallback.
    let decoder = std::env::var("VOXL_VIDEO_DECODER").unwrap_or_default();
    let mut use_hardware = false;
    let mut generation = 0;
    let mut stream: Option<VideoStream> = None;
    let device = OnceCell::new();
    let mut stripes = Vec::<Stripe>::new();
    let mut probe = probe::Probe::default();
    let mut assembler = FrameAssembler::new();
    let mut layer: Option<Arc<Layer>> = None;
    while calls.recv_blocking().is_ok() {
        while !calls.is_closed() {
            let mut q = inbox.lock();
            if generation != q.generation {
                generation = q.generation;
                let next = q.stream.clone();
                drop(q);
                assembler.reset();
                if layer.take().is_some()
                    && let Some(s) = &stream
                {
                    frames.exact(s.id, None);
                }
                probe = probe::Probe::default();
                if stream == next {
                    // A cold hardware decoder can take longer to open than the
                    // queue holds. Reopening it after every overflow can prevent
                    // the first frame forever. Keep the pools, skip to the next IDR.
                    for stripe in &mut stripes {
                        stripe.waiting = true;
                    }
                } else {
                    stripes.clear();
                    if let Some(old) = stream.take() {
                        frames.ended(old.id);
                    }
                    if let Some(s) = &next {
                        use_hardware = prefer_hardware(s, &decoder);
                        stripes.resize_with(s.stripes.len().min(MAX_STRIPES), Stripe::default);
                        frames.began(s.clone());
                    }
                    stream = next;
                }
                continue;
            }
            let Some(s) = &stream else { break };
            if !q.exact && layer.take().is_some() {
                frames.exact(s.id, None);
            }
            let packet = match q.packets.pop_front() {
                None => break,
                Some(Job::Video(packet)) => packet,
                Some(Job::Exact(b)) => {
                    q.bytes -= b.len();
                    if !q.exact {
                        continue;
                    }
                    drop(q);
                    if layer.is_none() {
                        layer = Layer::new(s.width, s.height).map(Arc::new);
                    }
                    let ok = layer
                        .as_mut()
                        .and_then(|l| Arc::make_mut(l).apply(&b))
                        .is_some();
                    let mut q = inbox.lock();
                    if generation == q.generation {
                        if !ok {
                            q.fail_exact();
                        } else if q.exact && !matches!(q.packets.front(), Some(Job::Exact(_))) {
                            // Coalesce consecutive patches and clears, but publish
                            // a clear before decoding the video that replaces it.
                            frames.exact(s.id, layer.clone().filter(|l| !l.is_empty()));
                        }
                    }
                    continue;
                }
            };
            q.bytes -= packet.payload.len();
            let hardware = use_hardware && !q.no_dmabuf && !q.slow;
            drop(q);

            assembler.expect(packet.frame, packet.parts);
            let start = Instant::now();
            let picture = stripes
                .get_mut(packet.stripe)
                .and_then(|stripe| stripe.decode(s, &packet, hardware.then_some(&device)));
            if let Some(Picture {
                pixels: super::Pixels::Dmabuf { .. },
                ..
            }) = &picture
                && decoder != "vaapi"
            {
                probe.observe(&inbox, s, &packet, start.elapsed());
            }
            if picture.is_none() {
                let mut q = inbox.lock();
                if generation == q.generation {
                    q.request();
                }
            }
            for frame in assembler.finish(packet.frame, picture.map(|p| (packet.stripe, p))) {
                let q = inbox.lock();
                if generation != q.generation {
                    break;
                }
                if let Some(p) = q.pending.front() {
                    if p.parts == frame.parts.len() {
                        q.stats.decoded(frame.id);
                    } else {
                        q.stats
                            .dropped(p.parts.saturating_sub(frame.parts.len()) as u32);
                    }
                }
                let timing = q
                    .pending
                    .front()
                    .and_then(|p| p.arrived)
                    .map(|arrived| Timing {
                        frame: frame.id,
                        arrived,
                        decoded: glib::monotonic_time(),
                    });
                drop(q);
                if !frame.parts.is_empty() {
                    frames.frame_with_timing(s.id, frame.parts, frame.id, timing);
                }
                let mut q = inbox.lock();
                if generation == q.generation {
                    q.pending.pop_front();
                    q.send(Command::Ack(frame.id));
                    q.ack_patches();
                    q.report_queue();
                }
            }
        }
    }
    if let Some(s) = stream {
        frames.ended(s.id);
    }
}

// At 1440p the cost of opening four NVDEC surface pools outweighs the
// benefit for short stripes. Keep hardware available for larger desktops.
fn prefer_hardware(stream: &VideoStream, decoder: &str) -> bool {
    match decoder {
        "software" => false,
        "vaapi" => true,
        _ => {
            let bands = stream.stripes.len() as u64;
            bands < 4 || u64::from(stream.width) * u64::from(stream.height) >= bands * 1024 * 1024
        }
    }
}

#[derive(Default)]
struct Stripe {
    codec: Option<Codec>,
    failed: bool,
    waiting: bool,
}

impl Stripe {
    fn decode(
        &mut self,
        stream: &VideoStream,
        packet: &VideoPacket,
        device: Option<&OnceCell<Option<vaapi::Device>>>,
    ) -> Option<Picture> {
        if self.waiting && !packet.keyframe {
            return None;
        }
        self.waiting = false;
        let band = stream.stripes[packet.stripe];
        if band.y != packet.y
            || band
                .y
                .checked_add(band.height)
                .is_none_or(|y| y > stream.height)
        {
            self.codec = None;
            return None;
        }

        // Keep decoding deltas until the requested IDR: switching sooner would break
        // the reference chain. Never try the same broken session twice in a stream.
        if packet.keyframe && device.is_none() && self.codec.as_ref().is_some_and(Codec::hardware) {
            self.codec = None;
        }
        if self.codec.is_none() && packet.keyframe {
            // Small bands cost more to submit and export than to decode. This also
            // keeps a heavily striped screen from allocating dozens of surface pools.
            let use_gpu = !self.failed
                && band.height >= 128
                && stream.width >= 128
                && u64::from(stream.width) * u64::from(band.height) >= 512 * 1024;
            if use_gpu
                && let Some(gpu) = device.and_then(|d| d.get_or_init(vaapi::Device::find).as_ref())
            {
                self.codec = Codec::open(stream.width, band.height, Some(gpu));
                self.failed = self.codec.is_none();
            }
            if self.codec.is_none() {
                self.codec = Codec::open(stream.width, band.height, None);
            }
        }
        let codec = self.codec.as_mut()?;
        if let Some(picture) = codec.decode(&packet.payload) {
            return Some(picture);
        }
        // Never use a damaged reference for the next delta. When the driver fails
        // opening or exporting the IDR, replay that same packet in software.
        let hardware = codec.hardware();
        self.codec = None;
        if hardware {
            log::debug!(
                "VAAPI failed for stripe {}, switching to software",
                packet.stripe
            );
            self.failed = true;
            if packet.keyframe {
                let mut software = Codec::open(stream.width, band.height, None)?;
                let picture = software.decode(&packet.payload)?;
                self.codec = Some(software);
                return Some(picture);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
