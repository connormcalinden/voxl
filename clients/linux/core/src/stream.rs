//! Mirrors VoxlProtocol/{VideoStream,FrameAssembler,AnnexB}.swift.

use crate::protocol::{Hello, Stripe};
use std::sync::atomic::{AtomicU64, Ordering};

/// One start of a machine's video: after a hello, or when a hidden tab is shown again.
/// Whatever belongs to an earlier one is out of date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoStream {
    /// Later streams have higher numbers, across all connections.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub stripes: Vec<Stripe>,
}

impl VideoStream {
    pub fn new(hello: &Hello) -> Self {
        static LAST: AtomicU64 = AtomicU64::new(0);
        Self {
            id: LAST.fetch_add(1, Ordering::Relaxed) + 1,
            width: hello.width,
            height: hello.height,
            stripes: hello.stripes.clone(),
        }
    }
}

/// Whether what's on screen is the machine as it is now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamReadiness {
    current: Option<u64>,
    latest_presented: u64,
    has_picture: bool,
}

impl StreamReadiness {
    /// Clicks and keys land where the user sees them.
    pub fn takes_input(&self) -> bool {
        self.current == Some(self.latest_presented)
    }
    /// There's a picture from this connection, maybe from before the tab was hidden.
    pub fn has_picture(&self) -> bool {
        self.has_picture
    }
    pub fn began(&mut self, id: u64) {
        self.current = Some(id);
        self.has_picture |= self.takes_input();
    }
    pub fn presented(&mut self, id: u64) {
        self.latest_presented = self.latest_presented.max(id);
        self.has_picture |= self.takes_input();
    }
    pub fn paused(&mut self) {
        self.current = None;
    }
    pub fn disconnected(&mut self) {
        self.current = None;
        self.has_picture = false;
    }
}

// TODO(protocol): StreamCanvas<P>, AfterDrawing, FrameAssembler<P>, Annex B helpers.
