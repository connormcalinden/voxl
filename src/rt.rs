//! Priority for the threads a frame passes through. On Linux it is realtime, so a busy machine
//! doesn't make each of them wait its turn: SCHED_RR at 1, the lowest, below audio and
//! where KWin's own is. Only where the user's limits already allow it (RLIMIT_RTPRIO, as
//! some distributions set for desktop users); otherwise, and on machines with few CPUs,
//! nothing happens.
//!
//! A realtime thread that never sleeps would keep everything else off its CPU, so one that
//! runs for `RUNAWAY` without waiting for anything goes back to normal priority: the kernel
//! sends SIGXCPU to it (RLIMIT_RTTIME) and the handler demotes it.

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    /// Far longer than any frame takes.
    const RUNAWAY: Duration = Duration::from_millis(500);
    /// CPUs from which on realtime threads leave enough for everything else.
    const MIN_CPUS: usize = 4;

    static ON: AtomicBool = AtomicBool::new(false);

    fn limit(what: libc::__rlimit_resource_t) -> Option<libc::rlimit> {
        let mut l: libc::rlimit = unsafe { std::mem::zeroed() };
        (unsafe { libc::getrlimit(what, &mut l) } == 0).then_some(l)
    }

    fn cpus() -> usize {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    }

    /// Sets a thread's (0: this one's) policy; its priority is the lowest there is.
    fn policy(tid: libc::pid_t, policy: i32) -> bool {
        let mut p: libc::sched_param = unsafe { std::mem::zeroed() };
        p.sched_priority = i32::from(policy & !libc::SCHED_RESET_ON_FORK != libc::SCHED_OTHER);
        // The raw call: musl's wrapper refuses, and this one is safe in a signal handler.
        unsafe { libc::syscall(libc::SYS_sched_setscheduler, tid, policy, &p) == 0 }
    }

    extern "C" fn demote(_: i32) {
        // The kernel signals the thread that ran too long. Only async-signal-safe calls.
        let errno = unsafe { *libc::__errno_location() };
        // Without privileges a thread can't clear SCHED_RESET_ON_FORK once it has it.
        if policy(0, libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK) {
            let msg = b"voxl: a realtime thread ran too long; back to normal priority\n";
            unsafe { libc::write(2, msg.as_ptr().cast(), msg.len()) };
        }
        // Each time, the kernel gives the next one a second more.
        cap(RUNAWAY);
        unsafe { *libc::__errno_location() = errno };
    }

    /// Allows `promote`, if the limits do. Called once, before any thread asks.
    pub fn init() {
        let allowed = limit(libc::RLIMIT_RTPRIO).is_some_and(|l| l.rlim_cur >= 1);
        if allowed && cpus() >= MIN_CPUS && guard(RUNAWAY) {
            ON.store(true, Ordering::Relaxed);
        }
    }

    /// Has the kernel stop realtime threads that run for `max` without a pause.
    fn guard(max: Duration) -> bool {
        let ok = unsafe {
            let mut a: libc::sigaction = std::mem::zeroed();
            a.sa_sigaction = demote as extern "C" fn(i32) as libc::sighandler_t;
            a.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGXCPU, &a, std::ptr::null_mut()) == 0
        };
        ok && cap(max)
    }

    /// Sets the soft limit on that; the hard one, which kills, stays as it is.
    fn cap(max: Duration) -> bool {
        let Some(mut l) = limit(libc::RLIMIT_RTTIME) else {
            return false;
        };
        l.rlim_cur = l.rlim_cur.min(max.as_micros() as libc::rlim_t);
        unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &l) == 0 }
    }

    /// PipeWire clients lift the limit when they start (libpipewire-module-rt): call this
    /// after making a context.
    #[cfg(any(feature = "portal", feature = "camera"))]
    pub fn keep_guard() {
        if ON.load(Ordering::Relaxed) {
            cap(RUNAWAY);
        }
    }

    /// Gives this thread realtime priority; threads and processes it starts don't get it.
    pub fn promote() {
        if ON.load(Ordering::Relaxed) {
            policy(0, libc::SCHED_RR | libc::SCHED_RESET_ON_FORK);
        }
    }

    /// Gives it to this thread and to those it starts.
    pub fn promote_family() {
        if ON.load(Ordering::Relaxed) {
            policy(0, libc::SCHED_RR);
        }
    }

    /// Takes this thread back to normal priority, if it inherited another.
    pub fn normal() {
        if ON.load(Ordering::Relaxed) {
            policy(0, libc::SCHED_OTHER);
        }
    }

    /// `promote` for this process's threads whose name has `part` in it.
    #[cfg(feature = "portal")]
    pub fn promote_named(part: &str) {
        if !ON.load(Ordering::Relaxed) {
            return;
        }
        for t in std::fs::read_dir("/proc/self/task")
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
            let tid = t.file_name().to_string_lossy().parse();
            if let (true, Ok(tid)) = (name.contains(part), tid) {
                policy(tid, libc::SCHED_RR | libc::SCHED_RESET_ON_FORK);
            }
        }
    }

    /// Whether `threads` encoder threads can run in realtime and leave half the CPUs alone.
    fn encoder_fits(threads: u32) -> bool {
        ON.load(Ordering::Relaxed) && threads as usize * 2 <= cpus()
    }

    /// For an encoder's own thread, with `threads` below it: they inherit the priority.
    pub fn promote_encoder(threads: u32) {
        if encoder_fits(threads) {
            policy(0, libc::SCHED_RR);
        }
    }

    /// While this lives, threads this one starts (x264's, made when it is opened) get
    /// realtime priority, or don't if there are too many of them.
    pub struct Opening(Option<i32>);

    pub fn opening_encoder(threads: u32) -> Opening {
        if !ON.load(Ordering::Relaxed) {
            return Opening(None);
        }
        let before = unsafe { libc::sched_getscheduler(0) };
        let want = if encoder_fits(threads) {
            libc::SCHED_RR
        } else {
            libc::SCHED_OTHER
        };
        Opening((before >= 0 && before != want && policy(0, want)).then_some(before))
    }

    impl Drop for Opening {
        fn drop(&mut self) {
            if let Some(before) = self.0 {
                policy(0, before);
            }
        }
    }

    /// Threads the server's runtime starts: the first `WORKERS` send the frames, later
    /// ones do blocking work (files, PNGs).
    pub fn server_thread() {
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        if STARTED.fetch_add(1, Ordering::Relaxed) < super::WORKERS {
            promote();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn realtime() -> bool {
            let p = unsafe { libc::sched_getscheduler(0) };
            p & !libc::SCHED_RESET_ON_FORK == libc::SCHED_RR
        }

        /// Skipped where the limits don't allow realtime threads.
        #[test]
        fn a_runaway_thread_loses_its_priority() {
            init();
            if !ON.load(Ordering::Relaxed) {
                return eprintln!("skipped: realtime priority isn't allowed here");
            }
            // A well-behaved one keeps it throughout.
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let good = {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    promote();
                    assert!(realtime());
                    assert!(!std::thread::spawn(realtime).join().unwrap());
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    realtime()
                })
            };
            for start in [promote, promote_family, promote] {
                let run = move || {
                    start();
                    assert!(realtime());
                    let t = std::time::Instant::now();
                    while realtime() {
                        assert!(t.elapsed() < RUNAWAY * 3, "still realtime");
                    }
                    assert!(t.elapsed() > RUNAWAY / 2);
                };
                std::thread::spawn(run).join().unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            assert!(good.join().unwrap());
            // One that `promote_family`'s thread starts can opt out.
            std::thread::spawn(|| {
                promote_family();
                let child = std::thread::spawn(|| {
                    assert!(realtime());
                    normal();
                    realtime()
                });
                assert!(!child.join().unwrap());
            })
            .join()
            .unwrap();
            // Encoder threads inherit it from the thread that opens the encoder.
            std::thread::spawn(|| {
                if encoder_fits(1) {
                    let o = opening_encoder(1);
                    assert!(std::thread::spawn(realtime).join().unwrap());
                    drop(o);
                }
                assert!(!realtime());
            })
            .join()
            .unwrap();
        }
    }
}

/// macOS: the class of the threads that draw an app's interface. Threads don't inherit it.
#[cfg(target_os = "macos")]
mod imp {
    use crate::mac::interactive_thread;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub fn init() {}
    pub fn promote() {
        interactive_thread();
    }
    pub fn promote_family() {
        interactive_thread();
    }
    pub fn normal() {}
    pub fn promote_encoder(_threads: u32) {
        interactive_thread();
    }
    pub struct Opening;
    pub fn opening_encoder(_threads: u32) -> Opening {
        Opening
    }
    /// The first `WORKERS` threads of the server's runtime send the frames, later ones do
    /// blocking work (files, PNGs).
    pub fn server_thread() {
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        if STARTED.fetch_add(1, Ordering::Relaxed) < super::WORKERS {
            interactive_thread();
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    pub fn init() {}
    pub fn promote() {}
    pub fn promote_family() {}
    pub fn normal() {}
    pub fn promote_encoder(_threads: u32) {}
    pub struct Opening;
    pub fn opening_encoder(_threads: u32) -> Opening {
        Opening
    }
    pub fn server_thread() {}
}

pub use imp::*;

/// The server runtime's worker threads.
pub const WORKERS: usize = 2;
