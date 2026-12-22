//! The settled screen in full colour, for exact text (exact.rs). The stream is NV12, so its
//! text has half the colour resolution; a second, single capture at the same size brings the
//! rest. It is only asked for once text has settled, on a thread of its own, and leaves the
//! stream as it is. What it shows may be newer than the stream's frame, or be scaled or
//! converted differently: capture.rs uses only blocks that match that frame.

use super::ffi::*;
use super::stream;
use nix::unistd::write;
use objc2::rc::{autoreleasepool, Retained};
use objc2::AnyThread;
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{SCContentFilter, SCScreenshotManager, SCStreamConfiguration};
use parking_lot::Mutex;
use std::os::fd::OwnedFd;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Stills are at least this far apart.
const EVERY: Duration = Duration::from_millis(200);
/// How long one is kept for the rest of the screen to be sent.
const KEEP: Duration = Duration::from_secs(2);
/// One that takes longer than this has failed, and so has one that never comes.
const SLOW: Duration = Duration::from_millis(500);
const NEVER: Duration = Duration::from_secs(3);

/// A locked BGRA pixel buffer.
pub struct Bgra {
    pb: CVPixelBufferRef,
    px: *const u8,
    len: usize,
    pub stride: usize,
}
// Read-only while it's locked, which it is until Drop.
unsafe impl Send for Bgra {}

impl Bgra {
    fn lock(pb: CVPixelBufferRef, w: usize, h: usize) -> Option<Bgra> {
        unsafe {
            if pb.is_null()
                || CVPixelBufferGetPixelFormatType(pb) != kCVPixelFormatType_32BGRA
                || (CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb)) != (w, h)
                || CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) != 0
            {
                return None;
            }
            CVPixelBufferRetain(pb);
            let stride = CVPixelBufferGetBytesPerRow(pb);
            let b = Bgra {
                pb,
                px: CVPixelBufferGetBaseAddress(pb),
                len: stride * h,
                stride,
            };
            // Dropping it unlocks the buffer.
            (!b.px.is_null() && stride >= w * 4).then_some(b)
        }
    }

    pub fn pixels(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.px, self.len) }
    }
}

impl Drop for Bgra {
    fn drop(&mut self) {
        unsafe {
            CVPixelBufferUnlockBaseAddress(self.pb, kCVPixelBufferLock_ReadOnly);
            CVPixelBufferRelease(self.pb);
        }
    }
}

/// What came of a request: the count of changes it was made at, and the picture.
type Answer = (u64, Result<Bgra, String>);

pub struct Still {
    ask: mpsc::Sender<u64>,
    answer: Arc<Mutex<Option<Answer>>>,
    asked: Option<Instant>,
    /// A request is out.
    out: bool,
    /// What went wrong last, until `settled_rows` has told.
    pub failed: Option<String>,
    have: Option<(u64, Bgra, Instant)>,
}

impl Still {
    /// `wake` is written to when an answer is in.
    pub fn new(display: u32, w: usize, h: usize, wake: Arc<OwnedFd>) -> Still {
        let (ask, asks) = mpsc::channel::<u64>();
        let answer = Arc::new(Mutex::new(None));
        let to = answer.clone();
        // Without the thread, asking fails.
        let _ = std::thread::Builder::new()
            .name("still".into())
            .spawn(move || {
                let mut filter = None;
                while let Ok(at) = asks.recv() {
                    let r = autoreleasepool(|_| take(display, w, h, &mut filter));
                    if r.is_err() {
                        // The display may have been reconfigured.
                        filter = None;
                    }
                    *to.lock() = Some((at, r));
                    let _ = write(&*wake, &[1u8]);
                }
            });
        Still {
            ask,
            answer,
            asked: None,
            out: false,
            failed: None,
            have: None,
        }
    }

    /// Takes in an answer, and drops a picture that has served.
    pub fn poll(&mut self) {
        let waited = self.asked.map_or(Duration::ZERO, |t| t.elapsed());
        let answer = self.answer.lock().take();
        if let Some((at, r)) = answer {
            self.out = false;
            match r {
                Ok(_) if waited > SLOW => {
                    self.failed = Some(format!("a still took {} ms", waited.as_millis()));
                }
                Ok(b) => self.have = Some((at, b, Instant::now())),
                Err(e) => self.failed = Some(format!("no still of the screen: {e}")),
            }
        } else if self.out && waited > NEVER {
            // Nothing else is asked for while one is out, so none pile up.
            self.failed = Some("no answer to a request for a still".into());
        }
        self.have.take_if(|h| h.2.elapsed() > KEEP);
    }

    /// Asks for the screen as it is now, after `changes` changes.
    pub fn ask(&mut self, changes: u64) {
        let early = self.asked.is_some_and(|t| t.elapsed() < EVERY);
        if !self.out && !early {
            self.asked = Some(Instant::now());
            self.out = self.ask.send(changes).is_ok();
            if !self.out {
                self.failed = Some("the thread for stills is gone".into());
            }
        }
    }

    /// The newest picture, and the count of changes when it was asked for.
    pub fn get(&self) -> Option<(u64, &Bgra)> {
        self.have.as_ref().map(|(at, b, _)| (*at, b))
    }
}

fn take(
    display: u32,
    w: usize,
    h: usize,
    filter: &mut Option<Retained<SCContentFilter>>,
) -> Result<Bgra, String> {
    if filter.is_none() {
        let d = stream::shareable_display(display)?;
        *filter = Some(unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &d,
                &NSArray::new(),
            )
        });
    }
    let filter = filter.as_ref().ok_or("no display to capture")?;
    let (tx, rx) = mpsc::channel();
    let done = block2::RcBlock::new(move |sb: *mut CMSampleBuffer, err: *mut NSError| {
        let r = if sb.is_null() {
            Err(unsafe { err.as_ref() }.map_or_else(
                || "no picture".into(),
                |e| e.localizedDescription().to_string(),
            ))
        } else {
            let pb = unsafe { CMSampleBufferGetImageBuffer(sb as CMSampleBufferRef) };
            Bgra::lock(pb, w, h).ok_or_else(|| "a picture of another kind".into())
        };
        let _ = tx.send(r);
    });
    unsafe {
        let cfg = SCStreamConfiguration::new();
        super::capture::picture(&cfg, w, h);
        cfg.setPixelFormat(kCVPixelFormatType_32BGRA);
        SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
            filter,
            &cfg,
            Some(&done),
        );
    }
    rx.recv_timeout(Duration::from_secs(2))
        .map_err(|_| "timed out".to_string())?
}
