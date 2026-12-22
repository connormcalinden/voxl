//! Conversion of captured frames: BGRX -> I420 via libyuv on Linux and Windows (using a
//! persistent worker pool), and NV12 -> BGRX for macOS screenshots.

#[cfg(not(target_os = "macos"))]
extern "C" {
    fn ARGBToI420(
        src_argb: *const u8,
        src_stride_argb: i32,
        dst_y: *mut u8,
        dst_stride_y: i32,
        dst_u: *mut u8,
        dst_stride_u: i32,
        dst_v: *mut u8,
        dst_stride_v: i32,
        width: i32,
        height: i32,
    ) -> i32;
}

#[cfg(all(target_os = "linux", feature = "portal"))]
extern "C" {
    fn I420ToARGB(
        src_y: *const u8,
        src_stride_y: i32,
        src_u: *const u8,
        src_stride_u: i32,
        src_v: *const u8,
        src_stride_v: i32,
        dst_argb: *mut u8,
        dst_stride_argb: i32,
        width: i32,
        height: i32,
    ) -> i32;
}

/// `w` x `h` (even) pixels of I420, whose planes are at `at` in `src`, as packed BGRX.
#[cfg(all(target_os = "linux", feature = "portal"))]
pub fn i420_to_bgrx(src: &[u8], at: [usize; 3], out: &mut [u8], w: usize, h: usize) {
    let (y, u, v) = (&src[at[0]..], &src[at[1]..], &src[at[2]..]);
    let c = w / 2 * (h / 2);
    assert!(y.len() >= w * h && u.len() >= c && v.len() >= c && out.len() >= w * h * 4);
    let (w, h) = (w as i32, h as i32);
    unsafe {
        I420ToARGB(
            y.as_ptr(),
            w,
            u.as_ptr(),
            w / 2,
            v.as_ptr(),
            w / 2,
            out.as_mut_ptr(),
            w * 4,
            w,
            h,
        );
    }
}

#[cfg(not(target_os = "macos"))]
pub struct I420 {
    pub width: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

#[cfg(not(target_os = "macos"))]
impl I420 {
    pub fn new(width: usize, height: usize) -> Self {
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        I420 {
            width,
            y: vec![16; width * height],
            u: vec![128; cw * ch],
            v: vec![128; cw * ch],
        }
    }
    pub fn stride_uv(&self) -> usize {
        self.width.div_ceil(2)
    }
}

#[cfg(not(target_os = "macos"))]
struct SendPtr(*mut u8);
#[cfg(not(target_os = "macos"))]
unsafe impl Send for SendPtr {}
#[cfg(not(target_os = "macos"))]
unsafe impl Sync for SendPtr {}
#[cfg(not(target_os = "macos"))]
impl SendPtr {
    fn get(&self) -> *mut u8 {
        self.0
    }
}

/// Persistent worker pool for row-band conversion so capture doesn't spawn/join OS
/// threads on every frame. Workers park on a condvar while idle.
#[cfg(not(target_os = "macos"))]
struct RowPool {
    run_lock: parking_lot::Mutex<()>,
    shared: std::sync::Arc<PoolShared>,
    workers: parking_lot::Mutex<usize>,
}

#[cfg(not(target_os = "macos"))]
struct PoolShared {
    state: parking_lot::Mutex<PoolState>,
    work_cv: parking_lot::Condvar,
    done_cv: parking_lot::Condvar,
}

#[cfg(not(target_os = "macos"))]
#[derive(Default)]
struct PoolState {
    gen: u64,
    job: Option<Dispatch>,
    remaining: usize,
}

#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy)]
struct Dispatch {
    run: unsafe fn(*const (), usize, usize),
    ctx: *const (),
    y0: usize,
    y1: usize,
    chunk: usize,
    workers: usize,
}
#[cfg(not(target_os = "macos"))]
unsafe impl Send for Dispatch {}

#[cfg(not(target_os = "macos"))]
impl RowPool {
    fn global() -> &'static Self {
        static POOL: std::sync::OnceLock<RowPool> = std::sync::OnceLock::new();
        POOL.get_or_init(|| RowPool {
            run_lock: parking_lot::Mutex::new(()),
            shared: std::sync::Arc::new(PoolShared {
                state: parking_lot::Mutex::new(PoolState::default()),
                work_cv: parking_lot::Condvar::new(),
                done_cv: parking_lot::Condvar::new(),
            }),
            workers: parking_lot::Mutex::new(0),
        })
    }

    fn ensure_workers(&self, need: usize) {
        let mut count = self.workers.lock();
        while *count < need {
            let idx = *count;
            let shared = self.shared.clone();
            if std::thread::Builder::new()
                .name(format!("conv-{idx}"))
                .spawn(move || worker_loop(idx, shared))
                .is_err()
            {
                break;
            }
            *count += 1;
        }
    }

    fn split<F: Fn(usize, usize) + Sync>(&self, y0: usize, y1: usize, n: usize, run: F) {
        unsafe fn call<F: Fn(usize, usize) + Sync>(ctx: *const (), a: usize, b: usize) {
            (*(ctx as *const F))(a, b);
        }
        let _guard = self.run_lock.lock();
        let want_workers = (n - 1).min(15);
        self.ensure_workers(want_workers);
        let active_workers = (*self.workers.lock()).min(want_workers);
        let total = active_workers + 1;
        if total <= 1 {
            run(y0, y1);
            return;
        }
        let chunk = ((y1 - y0).div_ceil(total) + 1) & !1;
        let dispatched = ((y1 - y0).div_ceil(chunk))
            .saturating_sub(1)
            .min(active_workers);
        if dispatched == 0 {
            run(y0, y1);
            return;
        }
        let own_a = y0 + dispatched * chunk;
        {
            let mut st = self.shared.state.lock();
            st.job = Some(Dispatch {
                run: call::<F>,
                ctx: &run as *const F as *const (),
                y0,
                y1,
                chunk,
                workers: dispatched,
            });
            st.remaining = dispatched;
            st.gen = st.gen.wrapping_add(1);
            self.shared.work_cv.notify_all();
        }
        if own_a < y1 {
            run(own_a, y1);
        }
        let mut st = self.shared.state.lock();
        while st.remaining > 0 {
            self.shared.done_cv.wait(&mut st);
        }
        st.job = None;
    }
}

#[cfg(not(target_os = "macos"))]
fn worker_loop(idx: usize, shared: std::sync::Arc<PoolShared>) {
    let mut seen = 0u64;
    loop {
        let task = {
            let mut st = shared.state.lock();
            while st.gen == seen {
                shared.work_cv.wait(&mut st);
            }
            seen = st.gen;
            st.job.and_then(|j| {
                if idx < j.workers {
                    let a = j.y0 + idx * j.chunk;
                    let b = (a + j.chunk).min(j.y1);
                    Some((j.run, j.ctx, a, b))
                } else {
                    None
                }
            })
        };
        if let Some((f, ctx, a, b)) = task {
            if a < b {
                unsafe { f(ctx, a, b) };
            }
            let mut st = shared.state.lock();
            st.remaining -= 1;
            if st.remaining == 0 {
                shared.done_cv.notify_one();
            }
        }
    }
}

/// Runs `run(a, b)` over row chunks of [y0, y1) on up to `threads` threads; chunk
/// edges stay even for 4:2:0.
#[cfg(not(target_os = "macos"))]
fn split_rows(y0: usize, y1: usize, threads: usize, run: impl Fn(usize, usize) + Sync) {
    let rows = y1 - y0;
    if rows == 0 {
        return;
    }
    let n = threads.clamp(1, (rows / 64).max(1));
    if n == 1 {
        run(y0, y1);
        return;
    }
    RowPool::global().split(y0, y1, n, run);
}

/// Convert rows [y0, y1) (even-aligned) of `src` into `dst`.
#[cfg(not(target_os = "macos"))]
pub fn convert_band(
    src: &[u8],
    src_stride: usize,
    dst: &mut I420,
    y0: usize,
    y1: usize,
    threads: usize,
) {
    let rows = y1 - y0;
    if rows == 0 {
        return;
    }
    let w = dst.width;
    let suv = dst.stride_uv();
    let (yp, up, vp) = (
        SendPtr(dst.y.as_mut_ptr()),
        SendPtr(dst.u.as_mut_ptr()),
        SendPtr(dst.v.as_mut_ptr()),
    );
    let src_p = SendPtr(src.as_ptr() as *mut u8);
    let run = |a: usize, b: usize| unsafe {
        ARGBToI420(
            src_p.get().add(a * src_stride),
            src_stride as i32,
            yp.get().add(a * w),
            w as i32,
            up.get().add((a / 2) * suv),
            suv as i32,
            vp.get().add((a / 2) * suv),
            suv as i32,
            w as i32,
            (b - a) as i32,
        );
    };
    split_rows(y0, y1, threads, run);
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn row_pool_covers_every_row_once_with_even_boundaries() {
        for (y0, y1, threads) in [(0, 64, 4), (0, 256, 4), (16, 512, 4), (4, 300, 3)] {
            let hits: Vec<AtomicUsize> = (0..y1).map(|_| AtomicUsize::new(0)).collect();
            split_rows(y0, y1, threads, |a, b| {
                assert_eq!(a % 2, 0, "start row must be even");
                assert_eq!(b % 2, 0, "end row must be even");
                assert!(a < b);
                for h in &hits[a..b] {
                    h.fetch_add(1, Ordering::Relaxed);
                }
            });
            for (r, h) in hits.iter().enumerate() {
                let want = usize::from(r >= y0 && r < y1);
                assert_eq!(h.load(Ordering::Relaxed), want, "row {r} in [{y0}, {y1})");
            }
        }
    }
}

/// An NV12 frame (BT.601 limited range, as ScreenCaptureKit delivers it) as packed BGRX.
#[cfg(target_os = "macos")]
pub fn nv12_to_bgrx(
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
    w: usize,
    h: usize,
    out: &mut [u8],
) {
    let clamp = |v: i32| (v >> 8).clamp(0, 255) as u8;
    for (row, line) in out.chunks_exact_mut(w * 4).take(h).enumerate() {
        let (yr, cr) = (&y[row * y_stride..][..w], &uv[(row / 2) * uv_stride..]);
        for (x, px) in line.chunks_exact_mut(4).enumerate() {
            let c = 298 * (yr[x] as i32 - 16);
            let d = cr[x / 2 * 2] as i32 - 128;
            let e = cr[x / 2 * 2 + 1] as i32 - 128;
            px[0] = clamp(c + 516 * d + 128);
            px[1] = clamp(c - 100 * d - 208 * e + 128);
            px[2] = clamp(c + 409 * e + 128);
            px[3] = 255;
        }
    }
}
