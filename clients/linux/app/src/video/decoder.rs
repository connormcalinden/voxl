//! Mirrors VoxlKit/VideoDecoder.swift. Each stripe is an independent Annex B stream.

mod codec;

use super::{Picture, SharedFrames};
use codec::Codec;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use voxl_client_core::protocol::{Command, VideoPacket};
use voxl_client_core::stream::{FrameAssembler, VideoStream};

const MAX_FRAMES: usize = 12;
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// A cheap handle to the decoder's thread, which ends with the last handle.
#[derive(Clone)]
pub struct Decoder {
    inbox: Arc<Mutex<Inbox>>,
    wake: async_channel::Sender<()>,
}

// Keep the frame at the head until it is acked, including while decoding. That way a
// reset can drop *and ack* everything without waiting on the codec or the display.
#[derive(Default)]
struct Inbox {
    commands: Option<Arc<dyn Fn(Command) + Send + Sync>>,
    stream: Option<VideoStream>,
    generation: u64,
    pending: VecDeque<u32>,
    packets: VecDeque<VideoPacket>,
    bytes: usize,
    last: Option<u32>,
    asked: Option<Instant>,
}

impl Inbox {
    fn send(&self, command: Command) {
        if let Some(send) = &self.commands {
            send(command);
        }
    }

    fn request(&mut self) {
        if self
            .asked
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            self.asked = Some(Instant::now());
            self.send(Command::Keyframe);
        }
    }

    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.packets.clear();
        while let Some(id) = self.pending.pop_front() {
            self.send(Command::Ack(id));
        }
        self.bytes = 0;
    }

    fn id(&self) -> Option<u64> {
        self.stream.as_ref().map(|s| s.id)
    }

    fn push(&mut self, packet: VideoPacket) {
        let id = packet.frame;
        if !self.pending.contains(&id) {
            // Late parts of a frame discarded under pressure. Frame ids wrap.
            if self
                .last
                .is_some_and(|last| id.wrapping_sub(last) as i32 <= 0)
            {
                return;
            }
            if self.pending.len() == MAX_FRAMES {
                self.reset();
                self.request();
            }
            self.last = Some(id);
            self.pending.push_back(id);
        }
        if self.packets.len() >= MAX_FRAMES * 16 || packet.payload.len() > MAX_BYTES - self.bytes {
            self.reset();
            self.request();
            return;
        }
        self.bytes += packet.payload.len();
        self.packets.push_back(packet);
    }
}

impl Decoder {
    pub fn spawn(frames: SharedFrames) -> Self {
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let (wake, calls) = async_channel::bounded(1);
        let worker = inbox.clone();
        std::thread::Builder::new()
            .name("voxl.decode".into())
            .spawn(move || run(worker, calls, frames))
            .expect("video decoder thread");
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
        inbox.asked = None;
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
    let mut generation = 0;
    let mut stream: Option<VideoStream> = None;
    let mut stripes: Vec<Option<Codec>> = Vec::new();
    let mut assembler = FrameAssembler::new();
    while calls.recv_blocking().is_ok() {
        loop {
            let mut q = inbox.lock();
            if generation != q.generation {
                generation = q.generation;
                let next = q.stream.clone();
                drop(q);
                assembler.reset();
                stripes.clear();
                if let Some(s) = &next {
                    stripes.resize_with(s.stripes.len().min(256), || None);
                }
                if stream != next {
                    if let Some(old) = stream.take() {
                        frames.ended(old.id);
                    }
                    if let Some(s) = &next {
                        frames.began(s.clone());
                    }
                    stream = next;
                }
                continue;
            }
            let Some(s) = &stream else { break };
            let Some(packet) = q.packets.pop_front() else {
                break;
            };
            q.bytes -= packet.payload.len();
            drop(q);

            assembler.expect(packet.frame, packet.parts);
            let picture = decode(&mut stripes, s, &packet);
            if picture.is_none() {
                let mut q = inbox.lock();
                if generation == q.generation {
                    q.request();
                }
            }
            for frame in assembler.finish(packet.frame, picture.map(|p| (packet.stripe, p))) {
                if !frame.parts.is_empty() && generation == inbox.lock().generation {
                    frames.frame(s.id, frame.parts);
                }
                let mut q = inbox.lock();
                if generation == q.generation {
                    q.pending.pop_front();
                    q.send(Command::Ack(frame.id));
                }
            }
        }
    }
    if let Some(s) = stream {
        frames.ended(s.id);
    }
}

fn decode(
    stripes: &mut [Option<Codec>],
    stream: &VideoStream,
    packet: &VideoPacket,
) -> Option<Picture> {
    let slot = stripes.get_mut(packet.stripe)?;
    let band = stream.stripes[packet.stripe];
    if band.y != packet.y || band.y.checked_add(band.height)? > stream.height {
        *slot = None;
        return None;
    }
    if slot.is_none() && packet.keyframe {
        *slot = Codec::open(stream.width, band.height);
    }
    let picture = slot.as_mut()?.decode(&packet.payload);
    if picture.is_none() {
        // Never use a damaged reference for the next delta. The next IDR carries SPS/PPS.
        *slot = None;
    }
    picture
}

#[cfg(test)]
mod tests;
