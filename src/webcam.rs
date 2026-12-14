//! Shared viewer protocol for the browser relay and Linux camera outputs.
use bytes::Bytes;

pub trait Camera: Send + Sync {
    fn start(&self, client: u64);
    fn stop(&self, client: u64);
    fn frame(&self, client: u64, msg: Bytes);
}

/// The camera's picture: a fixed size and rate, which apps see as the camera's only mode.
pub const WIDTH: u32 = 1280;
pub const HEIGHT: u32 = 720;
pub const FPS: u32 = 30;

/// Binary message type of a camera frame.
pub const MSG_FRAME: u8 = 0x14;
pub const HEADER: usize = 6;
const FLAG_KEY: u8 = 1;
/// Largest frame message (a 720p keyframe is ~50-200 KB).
pub const MAX_MESSAGE: usize = 1 << 20;

/// A camera frame message, once its header checks out.
#[derive(Debug, PartialEq)]
pub struct Frame {
    pub key: bool,
    pub seq: u32,
    pub data: Bytes,
}

/// Parses a binary camera message (type byte included). None if it is malformed or too big.
pub fn parse_frame(msg: &Bytes) -> Option<Frame> {
    if msg.len() <= HEADER || msg.len() > MAX_MESSAGE || msg[0] != MSG_FRAME {
        return None;
    }
    let flags = msg[1];
    if flags & !FLAG_KEY != 0 {
        return None;
    }
    Some(Frame {
        key: flags & FLAG_KEY != 0,
        seq: u32::from_be_bytes([msg[2], msg[3], msg[4], msg[5]]),
        data: msg.slice(HEADER..),
    })
}
