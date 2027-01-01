//! Compare the same short run of deltas on one stripe. Neither the comparison nor
//! a slower CPU can delay delivery of the hardware pictures.

use super::{Codec, Inbox};
use bytes::Bytes;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};
use voxl_client_core::protocol::VideoPacket;
use voxl_client_core::stream::VideoStream;

#[derive(Default)]
pub(super) struct Probe {
    stripe: Option<usize>,
    packets: Vec<(Bytes, Duration)>,
    done: bool,
}

impl Probe {
    pub(super) fn observe(
        &mut self,
        inbox: &Arc<Mutex<Inbox>>,
        stream: &VideoStream,
        packet: &VideoPacket,
        elapsed: Duration,
    ) {
        if self.done || *self.stripe.get_or_insert(packet.stripe) != packet.stripe {
            return;
        }
        if self.packets.iter().map(|(b, _)| b.len()).sum::<usize>() + packet.payload.len()
            > 8 * 1024 * 1024
        {
            self.packets.clear();
            self.done = true;
            return;
        }
        self.packets.push((packet.payload.clone(), elapsed));
        if self.packets.len() != 10 {
            return;
        }
        self.done = true;
        let packets = std::mem::take(&mut self.packets);
        let weak = Arc::downgrade(inbox);
        let (id, w, h) = (
            stream.id,
            stream.width,
            stream.stripes[packet.stripe].height,
        );
        let _ = std::thread::Builder::new()
            .name("voxl.video-probe".into())
            .spawn(move || {
                let Some(mut cpu) = Codec::open(w, h, None) else {
                    return;
                };
                let mut ratios = Vec::new();
                for (i, (data, gpu)) in packets.into_iter().enumerate() {
                    let start = Instant::now();
                    let Some(_picture) = cpu.decode(&data) else {
                        return;
                    };
                    // Omit the IDR and first delta (pool allocation and warmup).
                    if i >= 2 {
                        ratios.push(gpu.as_secs_f64() / start.elapsed().as_secs_f64());
                    }
                }
                ratios.sort_by(f64::total_cmp);
                let ratio = ratios[ratios.len() / 2];
                log::debug!("VAAPI/software decode time ratio {ratio:.2} at {w}x{h}");
                // This times only decoding. On NVDEC a ratio of 1.2–1.4 still
                // gave comparable presentation times and much lower process CPU
                // at 1440p, since the GPU pictures need no upload.
                if ratio > 1.5
                    && let Some(inbox) = weak.upgrade()
                {
                    let mut q = inbox.lock();
                    if q.id() == Some(id) {
                        q.slow = true;
                        q.request();
                    }
                }
            });
    }
}
