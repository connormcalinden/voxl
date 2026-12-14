//! A LaunchAgent's ordinary sleeps can be coalesced well beyond one PCM
//! frame. Keep the timer and priority override local to the mic-out thread.
use super::{sleep_tick, PERIOD};
use nix::errno::Errno;
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use std::ffi::c_void;
use std::time::{Duration, Instant};

// Darwin <pthread/qos.h> and <sys/qos.h>. An override preserves the thread's
// original class (including unspecified) without having to guess it on exit.
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
extern "C" {
    fn pthread_override_qos_class_start_np(
        thread: libc::pthread_t,
        class: u32,
        relative: i32,
    ) -> *mut c_void;
    fn pthread_override_qos_class_end_np(token: *mut c_void) -> i32;
}

struct Timer {
    queue: Kqueue,
    event: KEvent,
}

impl Timer {
    fn new() -> nix::Result<Self> {
        let queue = Kqueue::new()?;
        // Repeating EVFILT_TIMER uses milliseconds by default. NOTE_CRITICAL
        // requests minimal coalescing even for background processes.
        let event = KEvent::new(
            1,
            EventFilter::EVFILT_TIMER,
            EvFlags::EV_ADD | EvFlags::EV_ENABLE,
            FilterFlag::from_bits_retain(libc::NOTE_CRITICAL),
            PERIOD.as_millis() as isize,
            0,
        );
        queue.kevent(&[event], &mut [], None)?;
        Ok(Self { queue, event })
    }

    fn wait(&mut self) -> nix::Result<()> {
        loop {
            match self.queue.kevent(
                &[],
                std::slice::from_mut(&mut self.event),
                Some(libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 250_000_000,
                }),
            ) {
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(e),
                Ok(1) if !self.event.flags().contains(EvFlags::EV_ERROR) => return Ok(()),
                _ => return Err(Errno::EIO),
            }
        }
    }
}

pub(super) struct Clock {
    timer: Option<Timer>,
    priority: *mut c_void,
    start: Instant,
    last: Instant,
    longest: Duration,
    ticks: u64,
    interval: Duration,
}

impl Clock {
    pub(super) fn new() -> Self {
        // SAFETY: mic-out owns this override until Drop, on the same live thread.
        let priority = unsafe {
            pthread_override_qos_class_start_np(libc::pthread_self(), QOS_CLASS_USER_INTERACTIVE, 0)
        };
        if priority.is_null() {
            log::warn!("mic clock: macOS declined interactive scheduling");
        }
        let timer = Timer::new()
            .map_err(|e| log::warn!("mic clock: using sleep ({e})"))
            .ok();
        let start = Instant::now();
        log::info!(
            "mic clock: interactive={}, precise timer={}",
            !priority.is_null(),
            timer.is_some()
        );
        Self {
            timer,
            priority,
            start,
            last: start,
            longest: Duration::ZERO,
            ticks: 0,
            interval: Duration::from_secs(4),
        }
    }

    // One output per wakeup even after suspension. The bounded jitter queue
    // already discards old audio, so never burst stale frames into Meet.
    fn wait(&mut self) -> bool {
        if let Some(timer) = &mut self.timer {
            match timer.wait() {
                Ok(()) => return true,
                Err(e) => {
                    log::warn!("mic clock: reverting to sleep ({e})");
                    self.timer = None;
                }
            }
        }
        false
    }

    pub(super) fn tick(&mut self, due: &mut Instant) {
        if self.wait() {
            *due = Instant::now();
        } else {
            sleep_tick(due);
        }
        let now = Instant::now();
        self.ticks += 1;
        self.longest = self.longest.max(now - self.last);
        self.last = now;
        let elapsed = now - self.start;
        if elapsed >= self.interval {
            log::info!(
                "mic clock: {} wakeups in {:.3}s, longest gap {:.1} ms",
                self.ticks,
                elapsed.as_secs_f64(),
                self.longest.as_secs_f64() * 1000.0
            );
            self.start = now;
            self.ticks = 0;
            self.longest = Duration::ZERO;
            self.interval = Duration::from_secs(60);
        }
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        if !self.priority.is_null() {
            // SAFETY: each non-null token is ended exactly once.
            let err = unsafe { pthread_override_qos_class_end_np(self.priority) };
            if err != 0 {
                log::warn!("mic clock: could not end priority override ({err})");
                return;
            }
        }
        log::info!("mic clock: returned to normal scheduling");
    }
}

/// Diagnostic for the Mac installer. No capture, pairing or running host needed.
pub(crate) fn check_mic_clock() -> bool {
    std::thread::spawn(|| {
        let mut clock = Clock::new();
        let mut due = clock.start;
        let start = due;
        let mut ticks = 0;
        while start.elapsed() < Duration::from_secs(4) {
            clock.tick(&mut due);
            ticks += 1;
        }
        let seconds = start.elapsed().as_secs_f64();
        println!(
            "Mac microphone clock: {ticks} wakeups in {seconds:.3}s (target 50/s), interactive={}, precise timer={}",
            !clock.priority.is_null(),
            clock.timer.is_some()
        );
        clock.timer.is_some() && !clock.priority.is_null() && f64::from(ticks) >= 47.5 * seconds
    }).join().unwrap_or(false)
}
