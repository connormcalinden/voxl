//! One machine's connection. Mirrors VoxlKit/MachineConnection.swift, without the decoder:
//! video packets go to the sink, and the app's decoder acknowledges frames through the handle.

use crate::library::Machine;
use crate::protocol::{Command, CursorImage, Hello, VideoPacket};
use crate::stream::VideoStream;
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    /// It was connected and dropped, or the server restarted; trying again.
    Reconnecting,
    /// Nothing answers: asleep, off, or on another network.
    Unreachable,
    /// The machine answers, voxl doesn't.
    NotRunning,
    WrongPassword,
    /// A self-signed certificate (its SHA-256) that isn't the accepted one.
    UnknownCertificate(String),
    /// The secret store didn't give the password, and says why. Nothing was sent.
    PasswordUnavailable(String),
    /// voxl turned the request away and says why.
    Refused(String),
}

impl ConnectionState {
    /// Trying again won't help until the user changes something.
    pub fn needs_user(&self) -> bool {
        matches!(
            self,
            Self::WrongPassword
                | Self::UnknownCertificate(_)
                | Self::PasswordUnavailable(_)
                | Self::Refused(_)
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    State(ConnectionState),
    Hello(Hello),
    Cursor(CursorImage),
    ClipboardText(String),
    ClipboardImage(Bytes),
    /// This client has the machine's microphone, or lost it.
    Microphone(bool),
}

/// Called on the connection's task, in the order things happened. Must not block.
pub trait Sink: Send + Sync + 'static {
    fn event(&self, event: Event);
    /// Video starts over from a keyframe. Comes before any packet of that stream.
    fn stream_began(&self, stream: VideoStream);
    /// Its video stopped or the connection is gone.
    fn stream_ended(&self, stream: u64);
    fn video(&self, stream: u64, packet: VideoPacket);
    /// An Opus packet. Sent for connected machines, also hidden ones.
    fn audio(&self, packet: Bytes);
}

/// A cheap handle; the connection ends with `stop` or when the last handle is dropped.
/// Every method may be called from any thread and returns at once.
#[derive(Clone)]
pub struct Connection {
    // TODO(connection)
    _sink: Arc<dyn Sink>,
}

impl Connection {
    /// Nothing happens before `start`. `timeout` is for the hello and a stream's first picture
    /// (10 seconds in the app).
    pub fn new(
        _rt: &tokio::runtime::Handle,
        _machine: Machine,
        _password: String,
        _timeout: Duration,
        sink: Arc<dyn Sink>,
    ) -> Self {
        Self { _sink: sink }
    }
    pub fn start(&self) {}
    pub fn stop(&self) {}
    /// Tries again now. A connection that works is left alone.
    pub fn retry_now(&self) {}
    /// Only a machine on screen gets video.
    pub fn set_video(&self, _on: bool) {}
    /// In the overview: a picture now and then, unless it's on screen anyway.
    pub fn set_preview(&self, _on: bool) {}
    /// A picture of this stream is on screen.
    pub fn presented(&self, _stream: u64) {}
    /// In the order called; dropped while there's no connection.
    pub fn send(&self, _command: Command) {}
    pub fn send_clipboard_image(&self, _png: Bytes) {}
    /// 20 ms of sound: one mono Opus packet.
    pub fn send_microphone(&self, _packet: Bytes) {}
}
