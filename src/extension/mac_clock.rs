//! A LaunchAgent's ordinary sleeps can be coalesced well beyond one PCM
//! frame. Keep the timer and priority override local to the mic-out thread.
#[cfg(target_os = "macos")]
use super::sleep_tick;
use super::PERIOD;
#[cfg(target_os = "macos")]
use nix::errno::Errno;
#[cfg(target_os = "macos")]
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::time::{Duration, Instant};

// Darwin <pthread/qos.h> and <sys/qos.h>. An override preserves the thread's
// original class (including unspecified) without having to guess it on exit.
#[cfg(target_os = "macos")]
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
#[cfg(target_os = "macos")]
extern "C" {
    fn pthread_override_qos_class_start_np(
        thread: libc::pthread_t,
        class: u32,
        relative: i32,
    ) -> *mut c_void;
    fn pthread_override_qos_class_end_np(token: *mut c_void) -> i32;
}

#[cfg(target_os = "macos")]
struct Timer {
    queue: Kqueue,
    event: KEvent,
}

#[cfg(target_os = "macos")]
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

    fn wait(&mut self) -> nix::Result<Wake> {
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Wake::Timeout);
            }
            match self.queue.kevent(
                &[],
                std::slice::from_mut(&mut self.event),
                Some(libc::timespec {
                    tv_sec: 0,
                    tv_nsec: left.subsec_nanos().into(),
                }),
            ) {
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(e),
                Ok(0) => return Ok(Wake::Timeout),
                Ok(1) if !self.event.flags().contains(EvFlags::EV_ERROR) => return Ok(Wake::Tick),
                _ => return Err(Errno::EIO),
            }
        }
    }
}

// Bound every wait, including the first tick of a reopened timer, to
// one audio frame plus a small scheduling margin. EINTR shares the budget.
const WAIT_LIMIT: Duration = PERIOD.saturating_add(Duration::from_millis(2));

enum Wake {
    Tick,
    Timeout,
}

// Keep retry state separate from the scoped QoS token. A broken timer must
// never permanently downgrade a call or cause a tight reopen loop.
struct RecoveringTimer<T> {
    device: Option<T>,
    timed_out: bool,
    retry_at: Instant,
    delay: Duration,
}

impl<T> RecoveringTimer<T> {
    const FIRST: Duration = Duration::from_millis(250);

    fn new(now: Instant, timer: Result<T, impl std::fmt::Display>) -> Self {
        let mut state = Self {
            device: None,
            timed_out: false,
            retry_at: now,
            delay: Self::FIRST,
        };
        match timer {
            Ok(t) => state.device = Some(t),
            Err(e) => state.failed(now, e),
        }
        state
    }

    fn failed(&mut self, now: Instant, error: impl std::fmt::Display) {
        self.device = None; // close the kqueue and cancel its timer
        self.retry_at = now + self.delay;
        log::warn!(
            "mic clock: using sleep ({error}), retry in {:?}",
            self.delay
        );
        self.delay = (self.delay * 2).min(Duration::from_secs(4));
    }

    // False asks the caller to pace this frame with sleep. A timeout has
    // already spent its frame budget, so it never needs more sleep.
    fn wait<E: std::fmt::Display>(
        &mut self,
        now: impl Fn() -> Instant,
        open: impl FnOnce() -> Result<T, E>,
        wait: impl FnOnce(&mut T) -> Result<Wake, E>,
    ) -> bool {
        if self.device.is_none() {
            if now() < self.retry_at {
                return false;
            }
            match open() {
                Ok(t) => self.device = Some(t),
                Err(e) => {
                    self.failed(now(), e);
                    return false;
                }
            }
        }
        match wait(self.device.as_mut().unwrap()) {
            Ok(Wake::Tick) => {
                if self.delay != Self::FIRST || self.timed_out {
                    log::info!("mic clock: precise timer recovered");
                }
                self.delay = Self::FIRST;
                self.timed_out = false;
                true
            }
            Ok(Wake::Timeout) => {
                if self.timed_out {
                    self.failed(now(), "repeated timeouts");
                } else {
                    log::warn!("mic clock: timer timed out, keeping it armed");
                    self.timed_out = true;
                }
                true
            }
            Err(e) => {
                self.failed(now(), e);
                false
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) struct Clock {
    timer: RecoveringTimer<Timer>,
    priority: *mut c_void,
    start: Instant,
    last: Instant,
    longest: Duration,
    ticks: u64,
    interval: Duration,
}

#[cfg(target_os = "macos")]
impl Clock {
    pub(super) fn new() -> Self {
        // SAFETY: mic-out owns this override until Drop, on the same live thread.
        let priority = unsafe {
            pthread_override_qos_class_start_np(libc::pthread_self(), QOS_CLASS_USER_INTERACTIVE, 0)
        };
        if priority.is_null() {
            log::warn!("mic clock: macOS declined interactive scheduling");
        }
        let timer = RecoveringTimer::new(Instant::now(), Timer::new());
        let start = Instant::now();
        log::info!(
            "mic clock: interactive={}, precise timer={}",
            !priority.is_null(),
            timer.device.is_some()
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
    pub(super) fn tick(&mut self, due: &mut Instant) {
        if self.timer.wait(Instant::now, Timer::new, Timer::wait) {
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

#[cfg(target_os = "macos")]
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
#[cfg(target_os = "macos")]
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
            clock.timer.device.is_some()
        );
        clock.timer.device.is_some() && !clock.priority.is_null() && f64::from(ticks) >= 47.5 * seconds
    }).join().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_timeout_keeps_the_timer_armed_without_extra_sleep() {
        let now = Instant::now();
        let mut timer = RecoveringTimer::new(now, Ok::<_, &str>(7));
        for wake in [Wake::Timeout, Wake::Tick, Wake::Timeout, Wake::Tick] {
            assert!(timer.wait(
                || now,
                || panic!("unexpected reopen"),
                |t| {
                    assert_eq!(*t, 7);
                    Ok::<_, &str>(wake)
                }
            ));
        }
    }

    #[test]
    fn persistent_timeouts_release_the_device_and_schedule_recovery() {
        let now = Instant::now();
        let mut timer = RecoveringTimer::new(now, Ok::<_, &str>(1));
        for _ in 0..2 {
            assert!(timer.wait(|| now, || panic!(), |_| Ok::<_, &str>(Wake::Timeout)));
        }
        assert!(timer.device.is_none());
        assert!(!timer.wait::<&str>(|| now, || panic!(), |_| panic!()));
        let later = now + Duration::from_millis(250);
        assert!(timer.wait(|| later, || Ok::<_, &str>(2), |_| Ok(Wake::Tick)));
        assert_eq!(timer.device, Some(2));
    }

    #[test]
    fn persistent_failure_costs_one_frame_per_probe() {
        assert!(WAIT_LIMIT >= PERIOD && WAIT_LIMIT < PERIOD * 2);
        let mut now = Instant::now();
        let mut timer = RecoveringTimer::new(now, Ok::<_, &str>(()));
        for delay in [250, 500, 1000, 2000, 4000, 4000] {
            for _ in 0..2 {
                now += WAIT_LIMIT;
                assert!(timer.wait(|| now, || Ok::<_, &str>(()), |_| Ok(Wake::Timeout)));
                if timer.device.is_none() {
                    break;
                }
            }
            assert!(timer.device.is_none());
            assert_eq!(timer.retry_at, now + Duration::from_millis(delay));
            now = timer.retry_at;
        }
        assert!(timer.wait(|| now, || Ok::<_, &str>(()), |_| Ok(Wake::Tick)));
        assert!(!timer.timed_out);
    }

    #[test]
    fn retries_are_bounded_until_a_real_tick_succeeds() {
        let mut now = Instant::now();
        let mut timer = RecoveringTimer::new(now, Err::<(), _>("open failed"));
        for delay in [250, 500, 1000, 2000, 4000, 4000] {
            let deadline = now + Duration::from_millis(delay);
            assert!(!timer.wait::<&str>(
                || deadline - Duration::from_millis(1),
                || panic!(),
                |_| panic!()
            ));
            now = deadline;
            // A successful open followed by a failed wait is still a failure.
            let open = || {
                if delay < 1000 {
                    Err("open failed")
                } else {
                    Ok(())
                }
            };
            assert!(!timer.wait(|| now, open, |_| Err("wait failed")));
        }
        now += Duration::from_secs(4);
        assert!(timer.wait(|| now, || Ok::<_, &str>(()), |_| Ok(Wake::Tick)));
        assert!(!timer.wait(|| now, || panic!(), |_| Err("wait failed")));
        assert_eq!(timer.retry_at, now + Duration::from_millis(250));
    }
}
