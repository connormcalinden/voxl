//! A frame here is one 10 ms packet. Queue lengths count stereo sample pairs.
use opus::{Channels, Decoder};
use std::collections::VecDeque;

pub(super) const RATE: u32 = 48_000;
pub(super) const FRAME: usize = 480;
pub(super) const DOUBLE: usize = 2 * FRAME;
const START: usize = 4 * FRAME;
const MAX_TARGET: usize = 8 * FRAME;
const LIMIT: usize = 12 * FRAME;
pub(super) const STRIDE: usize = 2 * size_of::<f32>();

pub(super) struct Jitter {
    decoder: Decoder,
    pcm: VecDeque<[f32; 2]>,
    quiet_frames: usize,
    playing: bool,
    waited: usize,
    concealed: usize,
    target: usize,
    stable: usize,
    average: f32,
    phase: f32,
}

impl Jitter {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: Decoder::new(RATE, Channels::Stereo)?,
            pcm: VecDeque::with_capacity(LIMIT + DOUBLE),
            quiet_frames: 0,
            playing: false,
            waited: 0,
            concealed: 0,
            target: START,
            stable: 0,
            average: START as f32,
            phase: 0.0,
        })
    }

    pub fn quiet(&self) -> bool {
        self.quiet_frames > 0
    }

    pub fn start(&mut self, packet: &[u8]) -> bool {
        if !self.push(packet) || self.quiet() {
            self.pcm.clear();
            return false;
        }
        true
    }

    pub fn push(&mut self, packet: &[u8]) -> bool {
        let mut decoded = [0.0; DOUBLE * 2];
        let Ok(count @ (FRAME | DOUBLE)) = self.decoder.decode_float(packet, &mut decoded, false)
        else {
            return false;
        };
        let samples = &decoded[..count * 2];
        if samples.iter().all(|s| s.abs() < 1e-4) {
            self.quiet_frames = self.quiet_frames.saturating_add(count / FRAME);
        } else {
            self.quiet_frames = 0;
        }

        // The wire has no sequence numbers. Learn from actual starvation,
        // not variation in the server's packet spacing.
        if self.concealed > 0 {
            self.target = (self.target + FRAME).min(MAX_TARGET);
            self.stable = 0;
            self.concealed = 0;
        }
        self.pcm.extend(samples.as_chunks::<2>().0.iter().copied());
        if self.pcm.len() > LIMIT {
            // A burst after a stall or a device change. Resume near live.
            self.pcm.drain(..self.pcm.len() - self.target);
            self.average = self.target as f32;
            self.phase = 0.0;
        }
        true
    }

    fn conceal(&mut self) -> bool {
        // The host sends a second of silence before it stops on purpose.
        if self.concealed >= 3 || self.quiet_frames >= 80 {
            return false;
        }
        let mut samples = [0.0; FRAME * 2];
        if self.decoder.decode_float(&[], &mut samples, false).ok() != Some(FRAME) {
            return false;
        }
        self.pcm.extend(samples.as_chunks::<2>().0.iter().copied());
        self.concealed += 1;
        true
    }

    fn speed(&mut self, count: usize) -> f32 {
        self.stable += count;
        if self.stable >= RATE as usize * 5 {
            self.stable = 0;
            self.target = self.target.saturating_sub(FRAME).max(START);
        }
        // Filter out the 10 ms sawtooth from packet arrivals. Correct clock
        // drift by up to 5 ms/s, interpolating both channels at the same rate.
        let weight = (count as f32 / (RATE as f32 * 0.5)).min(1.0);
        self.average += (self.pcm.len() as f32 - self.average) * weight;
        let error = self.average - self.target as f32;
        1.0 + (error / (2.0 * RATE as f32)).clamp(-0.005, 0.005)
    }

    /// Interleaved F32LE. All storage, including Opus state, is preallocated.
    pub fn render(&mut self, out: &mut [u8]) {
        let count = out.len() / STRIDE;
        if !self.playing {
            // A short sound still gets its turn even if no more packets arrive.
            if self.pcm.len() < self.target && self.waited < self.target {
                if !self.pcm.is_empty() {
                    self.waited += count;
                }
                out.fill(0);
                return;
            }
            // Device setup or a long network gap can deliver a burst. Don't
            // spend seconds correcting delay we can discard before starting.
            if self.pcm.len() > MAX_TARGET {
                self.pcm.drain(..self.pcm.len() - self.target);
            }
            self.waited = 0;
            self.playing = true;
            self.average = self.target as f32;
            self.phase = 0.0;
        }
        let speed = self.speed(count);
        for (i, pair) in out.as_chunks_mut::<STRIDE>().0.iter_mut().enumerate() {
            if self.pcm.is_empty() && !self.conceal() {
                self.playing = false;
                out[i * STRIDE..].fill(0);
                return;
            }
            let a = self.pcm[0];
            let b = self.pcm.get(1).copied().unwrap_or(a);
            for (channel, dst) in pair.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let value = a[channel] + (b[channel] - a[channel]) * self.phase;
                dst.copy_from_slice(&value.to_le_bytes());
            }
            self.phase += speed;
            while self.phase >= 1.0 {
                self.pcm.pop_front();
                self.phase -= 1.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus::{Application, Encoder};

    fn sound() -> Vec<u8> {
        let mut encoder = Encoder::new(RATE, Channels::Stereo, Application::Audio).unwrap();
        let mut pcm = [0.0; FRAME * 2];
        for (i, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            pair[0] = (i as f32 * 0.1).sin() * 0.2;
            pair[1] = -pair[0];
        }
        encoder.encode_vec_float(&pcm, 4000).unwrap()
    }

    #[test]
    fn waits_for_four_packets_then_plays_stereo_across_blocks() {
        let mut audio = Jitter::new().unwrap();
        let mut block = [0; STRIDE * 256];
        let packet = sound();
        for _ in 0..3 {
            assert!(audio.push(&packet));
            audio.render(&mut block);
            assert_eq!(block, [0; STRIDE * 256]);
        }
        assert!(audio.push(&packet));
        audio.render(&mut block);
        audio.render(&mut block);
        assert!(block.as_chunks::<STRIDE>().0.iter().any(|pair| {
            let left = f32::from_le_bytes(pair[..4].try_into().unwrap());
            let right = f32::from_le_bytes(pair[4..].try_into().unwrap());
            left.abs() > 0.01 && left * right < 0.0
        }));
    }

    #[test]
    fn short_sound_plays_then_opus_bridges_only_a_short_gap() {
        let mut audio = Jitter::new().unwrap();
        let packet = sound();
        assert!(audio.start(&packet));
        let mut block = [0; STRIDE * FRAME];
        for _ in 0..4 {
            audio.render(&mut block);
            assert_eq!(block, [0; STRIDE * FRAME]);
        }
        audio.render(&mut block);
        assert_ne!(block, [0; STRIDE * FRAME]);
        audio.render(&mut block);
        assert!(audio.concealed > 0);
        assert_ne!(block, [0; STRIDE * FRAME]);
        for _ in 0..5 {
            audio.render(&mut block);
        }
        assert_eq!(block, [0; STRIDE * FRAME]);
        assert!(!audio.playing);
        assert!(audio.push(&packet));
        assert!(audio.target > START);
        audio.render(&mut block);
        assert_eq!(block, [0; STRIDE * FRAME]);
        for _ in 0..510 {
            assert!(audio.push(&packet));
            audio.render(&mut block);
        }
        assert_eq!(audio.target, START);
    }

    #[test]
    fn silence_does_not_open_a_stream_or_count_as_a_network_gap() {
        let mut audio = Jitter::new().unwrap();
        let mut encoder = Encoder::new(RATE, Channels::Stereo, Application::Audio).unwrap();
        let quiet = encoder.encode_vec(&[0; FRAME * 2], 4000).unwrap();
        for _ in 0..100 {
            assert!(!audio.start(&quiet));
        }
        assert!(audio.pcm.is_empty());
        assert!(audio.start(&sound()));
        let mut block = [0; STRIDE * FRAME];
        for _ in 0..100 {
            assert!(audio.push(&quiet));
            audio.render(&mut block);
        }
        for _ in 0..10 {
            audio.render(&mut block);
        }
        assert_eq!(audio.concealed, 0);
        assert!(!audio.playing);
    }

    #[test]
    fn burst_discards_oldest_samples_and_keeps_the_latest_sound() {
        let mut audio = Jitter::new().unwrap();
        let capacity = audio.pcm.capacity();
        audio.pcm.resize(LIMIT, [0.0; 2]);
        assert!(audio.push(&sound()));
        assert_eq!(audio.pcm.len(), START);
        assert!(audio.pcm.back().unwrap()[0].abs() > 0.001);
        assert_eq!(audio.pcm.capacity(), capacity);
    }

    #[test]
    fn drift_in_either_direction_stays_near_target_without_drops_or_gaps() {
        for count in [479, 481] {
            let mut audio = Jitter::new().unwrap();
            let mut block = vec![0; count * STRIDE];
            audio.pcm.resize(START - FRAME, [0.1; 2]);
            for _ in 0..2000 {
                audio.pcm.extend([[0.1; 2]; FRAME]);
                audio.render(&mut block);
                assert!(audio.pcm.len().abs_diff(START - FRAME) < FRAME);
                assert_eq!(audio.concealed, 0);
            }
        }
    }
}
