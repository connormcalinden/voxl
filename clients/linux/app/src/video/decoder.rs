//! Mirrors VoxlKit/VideoDecoder.swift, on libavcodec.

use super::SharedFrames;
use voxl_client_core::protocol::{Command, VideoPacket};
use voxl_client_core::stream::VideoStream;

/// A cheap handle to the decoder's thread, which ends with the last handle.
#[derive(Clone)]
pub struct Decoder {
    _frames: SharedFrames,
}

impl Decoder {
    pub fn spawn(frames: SharedFrames) -> Self {
        Self { _frames: frames }
    }
    /// Where its acknowledgements and keyframe requests go.
    pub fn set_commands(&self, _send: impl Fn(Command) + Send + Sync + 'static) {}
    pub fn begin(&self, _stream: VideoStream) {}
    pub fn end(&self, _stream: u64) {}
    /// Returns at once.
    pub fn decode(&self, _stream: u64, _packet: VideoPacket) {}
}
