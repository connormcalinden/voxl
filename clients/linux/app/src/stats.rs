//! Numbers about a session: what comes in, how fast it's shown, and where the delay is.
//! Written from the connection's, decoder's and GTK's threads. Mirrors the statistics in
//! web/src/worker.ts and timing.ts.

use voxl_client_core::connection::ConnectionState;
use voxl_client_core::protocol::{Hello, Ping, VideoPacket};

#[derive(Default)]
pub struct Stats {}

impl Stats {
    pub fn state(&self, _state: &ConnectionState) {}
    pub fn hello(&self, _hello: &Hello) {}
    pub fn ping(&self, _ping: &Ping) {}
    /// A packet came in, before decoding.
    pub fn arrived(&self, _packet: &VideoPacket) {}
    /// All of a frame is decoded.
    pub fn decoded(&self, _frame: u32) {}
    /// A frame was handed to the display.
    pub fn shown(&self, _frame: u32) {}
    /// Stripe updates were thrown away.
    pub fn dropped(&self, _updates: u32) {}
}
