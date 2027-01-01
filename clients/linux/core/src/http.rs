//! Mirrors VoxlKit/HTTPExchange.swift and VoxlProtocol/HTTPReply.swift.

use parking_lot::Mutex;
use std::sync::Arc;

/// Clones share progress, including across simultaneous uploads.
#[derive(Clone, Debug, Default)]
pub struct TransferMeter(Arc<Mutex<(u64, Option<u64>)>>);

impl TransferMeter {
    pub fn new(total: Option<u64>) -> Self {
        Self(Arc::new(Mutex::new((0, total))))
    }
    pub fn done(&self) -> u64 {
        self.0.lock().0
    }
    pub fn total(&self) -> Option<u64> {
        self.0.lock().1
    }
    pub fn fraction(&self) -> Option<f64> {
        let (done, total) = *self.0.lock();
        total.map(|n| {
            if n == 0 {
                1.0
            } else {
                (done as f64 / n as f64).min(1.0)
            }
        })
    }
}
