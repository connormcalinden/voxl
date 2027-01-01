//! Desktop sound. Session opts in with au,1. The connection strips the 0x02 byte.
//! The server sends 10 ms of stereo Opus. Also accept 20 ms packets (the test server).

mod buffer;
mod output;

use async_channel::{Receiver, Sender};
use buffer::{DOUBLE, FRAME, Jitter, RATE};
use bytes::Bytes;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const PACKETS: usize = 12;
const MAX_AGE: Duration = Duration::from_millis(120);

struct Packet {
    at: Instant,
    generation: usize,
    bytes: Bytes,
}

#[derive(Default)]
struct Input {
    // Odd while visible. A quick hide/show must also discard the old sound.
    generation: Arc<AtomicUsize>,
    sender: OnceLock<Sender<Packet>>,
}

impl Drop for Input {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Relaxed);
    }
}

/// One per machine, shared between the connection and the window.
#[derive(Clone, Default)]
pub struct Player(Arc<Input>);

impl Player {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, bytes: Bytes) {
        let generation = self.0.generation.load(Relaxed);
        if generation.is_multiple_of(2)
            || !(1..=4000).contains(&bytes.len())
            || !matches!(
                opus::packet::get_nb_samples(&bytes, RATE),
                Ok(FRAME | DOUBLE)
            )
        {
            return;
        }
        let sender = self.0.sender.get_or_init(|| {
            let (sender, receiver) = async_channel::bounded(PACKETS);
            let visible = self.0.generation.clone();
            let _ = std::thread::Builder::new()
                .name("voxl sound".into())
                .spawn(move || run(receiver, visible));
            sender
        });
        // A busy decoder loses the oldest packet, never blocks the connection.
        let _ = sender.force_send(Packet {
            at: Instant::now(),
            generation,
            bytes,
        });
    }

    pub fn set_audible(&self, on: bool) {
        let _ = self.0.generation.try_update(Relaxed, Relaxed, |n| {
            (n % 2 != usize::from(on)).then(|| n.wrapping_add(1))
        });
    }
}

fn run(packets: Receiver<Packet>, visible: Arc<AtomicUsize>) {
    let Ok(mut audio) = Jitter::new() else { return };
    let mut retry = Instant::now();
    while let Ok(first) = packets.recv_blocking() {
        if first.generation != visible.load(Relaxed)
            || first.at.elapsed() > MAX_AGE
            || Instant::now() < retry
            || !audio.start(&first.bytes)
        {
            continue;
        }
        if output::play(&packets, &visible, first.generation, audio).is_err() {
            // No server, or it restarted. Only try again if sound keeps coming.
            retry = Instant::now() + Duration::from_secs(1);
        }
        let Ok(next) = Jitter::new() else { return };
        audio = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus::{Application, Channels, Encoder};

    #[test]
    fn visible_only_and_hiding_invalidates_queued_packets() {
        // Substitute a receiver so this never opens PipeWire.
        let player = Player::new();
        let (tx, rx) = async_channel::bounded(2);
        assert!(player.0.sender.set(tx).is_ok());
        let mut encoder = Encoder::new(RATE, Channels::Stereo, Application::Audio).unwrap();
        let packet = Bytes::from(encoder.encode_vec(&[300; DOUBLE * 2], 4000).unwrap());
        player.push(packet.clone());
        assert!(rx.is_empty());
        player.set_audible(true);
        player.push(Bytes::new());
        player.push(Bytes::from_static(&[0; 4001]));
        assert!(rx.is_empty());
        player.clone().push(packet.clone());
        let old = rx.try_recv().unwrap();
        let mut audio = Jitter::new().unwrap();
        assert!(audio.start(&old.bytes));
        player.set_audible(false);
        player.set_audible(true);
        player.push(packet);
        assert_ne!(old.generation, rx.try_recv().unwrap().generation);
    }
}
