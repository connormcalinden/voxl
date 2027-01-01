//! Plays the machine's sound. Not in the Mac app; web/src/client/audio.ts is the reference.

/// A cheap handle. Decoding and playing happen on other threads.
#[derive(Clone)]
pub struct Player {}

impl Player {
    pub fn new() -> Self {
        Self {}
    }
    /// An Opus packet, from any thread. Returns at once.
    pub fn push(&self, _packet: bytes::Bytes) {}
    /// Only machines on screen are heard.
    pub fn set_audible(&self, _on: bool) {}
}
