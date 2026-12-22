//! Desktop audio on macOS: system audio from ScreenCaptureKit (no loopback driver
//! needed) -> Opus (10 ms frames) -> clients, while any client wants audio.

use super::ffi::*;
use super::stream::{self, OutputType};
use crate::hub::{Hub, Out};
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::{c_int, c_void};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

#[link(name = "opus")]
extern "C" {
    fn opus_encoder_create(
        fs: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut c_void;
    fn opus_encoder_ctl(st: *mut c_void, request: c_int, ...) -> c_int;
    fn opus_encode(
        st: *mut c_void,
        pcm: *const i16,
        frame_size: c_int,
        data: *mut u8,
        max: i32,
    ) -> i32;
}

const RATE: u32 = 48000;
const FRAME: usize = 480;
/// Silent frames still sent after sound stops (see audio.rs).
const SILENT_TAIL: u32 = 100;

struct Encoder {
    enc: *mut c_void,
    /// Interleaved stereo samples waiting for a whole frame.
    pending: VecDeque<i16>,
    /// Silent frames in a row.
    silent: u32,
    /// Reusable PCM frame buffer (avoids per-10 ms Vec allocation).
    pcm: [i16; FRAME * 2],
    /// `[0x02][Opus payload]` reusable output buffer.
    out: Vec<u8>,
}
unsafe impl Send for Encoder {}

#[inline]
fn to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0) as i16
}

impl Encoder {
    fn drain_frames(&mut self, hub: &Hub) {
        while self.pending.len() >= FRAME * 2 {
            let mut silent = true;
            for dst in &mut self.pcm {
                let s = self.pending.pop_front().unwrap();
                *dst = s;
                if s != 0 {
                    silent = false;
                }
            }
            self.silent = if silent {
                self.silent.saturating_add(1)
            } else {
                0
            };
            if self.silent > SILENT_TAIL {
                continue;
            }
            let n = unsafe {
                opus_encode(
                    self.enc,
                    self.pcm.as_ptr(),
                    FRAME as c_int,
                    self.out[1..].as_mut_ptr(),
                    (self.out.len() - 1) as i32,
                )
            };
            if n <= 0 {
                continue;
            }
            let b = Bytes::copy_from_slice(&self.out[..n as usize + 1]);
            for c in hub.clients.lock().iter() {
                if c.audio.load(Ordering::Relaxed) {
                    c.send(Out::Bin(b.clone()));
                }
            }
        }
    }

    /// Reads planar or interleaved float samples directly from CoreMedia into `pending`
    /// without intermediate Vec<f32> allocations, then encodes any full 10 ms frames.
    unsafe fn push_sample_buffer(&mut self, hub: &Hub, sb: CMSampleBufferRef) {
        let Some(asbd) = CMAudioFormatDescriptionGetStreamBasicDescription(
            CMSampleBufferGetFormatDescription(sb),
        )
        .as_ref() else {
            return;
        };
        if asbd.mFormatFlags & kAudioFormatFlagIsFloat == 0 || asbd.mBitsPerChannel != 32 {
            return;
        }
        let mut need = 0usize;
        CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sb,
            &mut need,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            std::ptr::null(),
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            std::ptr::null_mut(),
        );
        if need == 0 || need > std::mem::size_of::<AudioBufferList8>() {
            return;
        }
        let mut list: AudioBufferList8 = std::mem::zeroed();
        let mut block: CFTypeRef = std::ptr::null();
        let st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sb,
            std::ptr::null_mut(),
            &mut list,
            need,
            std::ptr::null(),
            std::ptr::null(),
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut block,
        );
        if st != 0 {
            return;
        }
        let buf = |i: usize| {
            let b = list.mBuffers[i];
            std::slice::from_raw_parts(b.mData as *const f32, b.mDataByteSize as usize / 4)
        };
        if list.mNumberBuffers >= 2 {
            let (l, r) = (buf(0), buf(1));
            self.pending.reserve(l.len().min(r.len()) * 2);
            for (&a, &b) in l.iter().zip(r) {
                self.pending.push_back(to_i16(a));
                self.pending.push_back(to_i16(b));
            }
        } else if list.mNumberBuffers == 1 {
            let ch = asbd.mChannelsPerFrame.max(1) as usize;
            let s = buf(0);
            self.pending.reserve((s.len() / ch) * 2);
            for frame in s.chunks_exact(ch) {
                let l = to_i16(frame[0]);
                let r = if ch > 1 { to_i16(frame[1]) } else { l };
                self.pending.push_back(l);
                self.pending.push_back(r);
            }
        }
        if !block.is_null() {
            CFRelease(block);
        }
        self.drain_frames(hub);
    }
}

pub fn spawn(_device: String, bitrate: i32, hub: Arc<Hub>) {
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            let mut err = 0;
            let enc = unsafe { opus_encoder_create(RATE as i32, 2, 2051, &mut err) };
            if enc.is_null() {
                log::error!("opus init failed: {err}");
                return;
            }
            unsafe { opus_encoder_ctl(enc, 4002, bitrate as c_int) };
            let mut out = vec![0u8; 4001];
            out[0] = 0x02;
            let encoder = Arc::new(Mutex::new(Encoder {
                enc,
                pending: VecDeque::with_capacity(FRAME * 4),
                silent: SILENT_TAIL,
                pcm: [0i16; FRAME * 2],
                out,
            }));
            let want = || {
                hub.clients
                    .lock()
                    .iter()
                    .any(|c| c.audio.load(Ordering::Relaxed))
            };
            loop {
                if !want() {
                    hub.wait_audio_clients();
                    continue;
                }
                let (e, h) = (encoder.clone(), hub.clone());
                let on_sample = move |sb: CMSampleBufferRef, ty: OutputType| {
                    if ty != OutputType::Audio {
                        return;
                    }
                    unsafe { e.lock().push_sample_buffer(&h, sb) };
                };
                // Audio rides on a display stream; keep its video as small and rare as possible.
                let s = stream::start(
                    super::display(),
                    "audio",
                    &[OutputType::Audio],
                    |cfg| unsafe {
                        cfg.setCapturesAudio(true);
                        cfg.setSampleRate(RATE as isize);
                        cfg.setChannelCount(2);
                        // voxl plays no audio itself, but a viewer on this Mac would loop.
                        cfg.setExcludesCurrentProcessAudio(true);
                        cfg.setWidth(2);
                        cfg.setHeight(2);
                        cfg.setMinimumFrameInterval(objc2_core_media::CMTime {
                            value: 1,
                            timescale: 1,
                            flags: objc2_core_media::CMTimeFlags::Valid,
                            epoch: 0,
                        });
                    },
                    on_sample,
                );
                let s = match s {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("audio capture failed ({e}); retrying");
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                };
                log::info!("audio capture started");
                while want() && !s.stopped.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                }
                drop(s);
                encoder.lock().pending.clear();
                log::info!("audio capture stopped");
            }
        })
        .unwrap();
}
