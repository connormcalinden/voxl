//! Video pipeline: damage-driven capture -> I420 -> x264 -> clients, with ack-based flow control.

use crate::capture::{Band, Capturer};
#[cfg(not(target_os = "macos"))]
use crate::convert::I420;
use crate::encoder::{Csp, Encoded, Encoder, EncoderConfig, Planes};
use crate::hub::wait_any;
use crate::hub::{Hub, Inflight, Out};
use bytes::Bytes;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
type FrameBuf = crate::mac::capture::Nv12Frame;
#[cfg(not(target_os = "macos"))]
type FrameBuf = Box<I420>;

fn frame_width(buf: &FrameBuf) -> usize {
    #[cfg(target_os = "macos")]
    {
        buf.width()
    }
    #[cfg(not(target_os = "macos"))]
    {
        buf.width
    }
}

fn frame_planes(buf: &FrameBuf, y: usize) -> Planes<'_> {
    #[cfg(target_os = "macos")]
    {
        buf.planes_at(y)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let suv = buf.stride_uv();
        Planes::I420 {
            y: &buf.y[y * buf.width..],
            u: &buf.u[(y / 2) * suv..],
            v: &buf.v[(y / 2) * suv..],
            stride_y: buf.width,
            stride_uv: suv,
        }
    }
}

#[derive(Clone)]
pub struct VideoConfig {
    /// Linux: the desktop backend capture comes from (backend.rs).
    #[cfg(target_os = "linux")]
    pub backend: crate::backend::Backend,
    #[cfg(not(target_os = "linux"))]
    pub display: Option<String>,
    #[cfg(target_os = "macos")]
    pub enable_resize: bool,
    pub fps: u32,
    pub preset: String,
    pub threads: u32,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub convert_threads: usize,
    pub crf: f32,
    pub max_kbps: u32,
    pub paintover_crf: f32,
    pub paintover_burst: u32,
    pub paintover_delay_ms: u64,
    pub min_kbps: u32,
    pub coalesce: Duration,
    pub stripes: u32,
    pub adaptive_threads: bool,
    /// Encode on the media engine where there is one (--encoder=videotoolbox on a Mac).
    pub hardware: bool,
}

struct Job {
    buf: FrameBuf,
    idx: usize,
    force_idr: bool,
    paintover: bool,
    /// Last pass of a paint-over burst.
    paintover_final: bool,
    /// Rows that changed in this capture.
    band: Option<Band>,
    /// Per-macroblock change map for this capture (None: analyse everything).
    mb_dirty: Option<Arc<Vec<u8>>>,
    captured_at: Instant,
    marker_ms: i64,
}

/// A slot the encoder is done with, its buffer, and whether a stripe had no output: its
/// changes haven't reached any viewer.
type Returned = (usize, Option<FrameBuf>, bool);

fn union(a: Option<Band>, b: Band) -> Band {
    match a {
        None => b,
        Some(a) => Band {
            y0: a.y0.min(b.y0),
            y1: a.y1.max(b.y1),
        },
    }
}

/// One capture/encode setup for the current screen size.
struct Pipeline {
    cap: Capturer,
    job_tx: mpsc::SyncSender<Job>,
    ret_rx: mpsc::Receiver<Returned>,
    encode: std::thread::JoinHandle<()>,
}

/// Runs the pipeline. With a `Screen` (dynamic resolution), a client's size request
/// ends the capture loop: the encoder drains, the screen is resized and the pipeline
/// is rebuilt at the new size, and clients get the new geometry and a keyframe.
pub fn spawn(
    cfg: VideoConfig,
    hub: Arc<Hub>,
    mut screen: Option<crate::screen::Screen>,
) -> Result<(), String> {
    if let Some(s) = &screen {
        *hub.resize_max.lock() = Some(s.max());
    }
    let mut p = build(&cfg, &hub)?;
    std::thread::Builder::new()
        .name("capture".into())
        .spawn(move || loop {
            let Pipeline {
                mut cap,
                job_tx,
                ret_rx,
                encode,
            } = p;
            if let Err(e) = capture_loop(&mut cap, cfg.clone(), hub.clone(), job_tx, ret_rx) {
                #[cfg(target_os = "linux")]
                let resized = cap.geometry_changed();
                #[cfg(not(target_os = "linux"))]
                let resized = false;
                if resized {
                    log::info!("capture geometry changed: {e}");
                } else {
                    log::error!("capture loop ended: {e}");
                    std::process::exit(1);
                }
            }
            drop(cap);
            let _ = encode.join();
            #[cfg(target_os = "macos")]
            let display_request = hub.display_req.lock().take();
            #[cfg(target_os = "macos")]
            if let Some(request) = display_request {
                // A resize for the old monitor must not be applied to the new one.
                hub.resize_req.lock().take();
                p = switch_display(request, &cfg, &hub, &mut screen).unwrap_or_else(|e| {
                    log::error!("display switch failed: {e}");
                    std::process::exit(1);
                });
                continue;
            }
            let req = hub.resize_req.lock().take();
            if let (Some(s), Some((w, h))) = (screen.as_mut(), req) {
                if let Err(e) = s.resize(w, h) {
                    log::warn!("resize to {w}x{h} failed: {e}");
                }
            }
            p = match build(&cfg, &hub) {
                Ok(p) => p,
                Err(e) => {
                    log::error!("video restart failed: {e}");
                    // Such as a sleeping display: no reason to distrust the encoder.
                    #[cfg(target_os = "macos")]
                    let _ = std::fs::remove_file(crate::encoder_starts());
                    std::process::exit(1);
                }
            };
        })
        .unwrap();
    Ok(())
}

#[cfg(target_os = "macos")]
fn switch_display(
    request: crate::mac::DisplayRequest,
    cfg: &VideoConfig,
    hub: &Arc<Hub>,
    screen: &mut Option<crate::screen::Screen>,
) -> Result<Pipeline, String> {
    let previous = crate::mac::display();
    let mut open = |id| {
        // Best effort: an app-only mode change is undone by macOS when voxl exits.
        if let Some(mut old) = screen.take() {
            if let Err(e) = old.restore() {
                log::warn!("could not restore the previous display mode: {e}");
            }
        }
        crate::mac::select_display(id)?;
        *screen = if cfg.enable_resize {
            crate::screen::Screen::open(None)
                .inspect_err(|e| {
                    log::warn!("dynamic resolution unavailable: {e}");
                })
                .ok()
        } else {
            None
        };
        *hub.resize_max.lock() = screen.as_ref().map(|s| s.max());
        build(cfg, hub)
    };
    let attempt = request
        .ready
        .recv_timeout(Duration::from_secs(2))
        .map_err(|e| e.to_string())
        .and_then(|_| open(request.id));
    let pipeline = attempt.or_else(|e| {
        log::warn!("display switch: {e}; restoring the previous display");
        open(previous)
    })?;
    *hub.input.lock() = Some(request.sender);
    Ok(pipeline)
}

fn build(cfg: &VideoConfig, hub: &Arc<Hub>) -> Result<Pipeline, String> {
    #[cfg(target_os = "linux")]
    let cap = Capturer::new(&cfg.backend)?;
    #[cfg(target_os = "macos")]
    let cap = Capturer::new(cfg.display.as_deref(), hub.clone())?;
    #[cfg(windows)]
    let cap = Capturer::new(cfg.display.as_deref())?;
    let (w, h) = (cap.width, cap.height);
    hub.width.store(w, Ordering::Relaxed);
    hub.height.store(h, Ordering::Relaxed);
    hub.activity.reset(w, h);
    log::info!(
        "capturing {}x{} @ {} fps, preset {} threads {}",
        w,
        h,
        cfg.fps,
        cfg.preset,
        cfg.threads
    );

    let (job_tx, job_rx) = mpsc::sync_channel::<Job>(1);
    let (ret_tx, ret_rx) = mpsc::channel::<Returned>();
    // The media engine takes the whole screen as captured, without a copy.
    let layout = stripe_layout(h, if cfg.hardware { 1 } else { cfg.stripes });
    let csp = if cfg!(target_os = "macos") {
        Csp::Nv12
    } else {
        Csp::I420
    };
    let mut stripes = Vec::new();
    for &(y, sh) in &layout {
        let fixed = if cfg.adaptive_threads {
            1
        } else {
            (cfg.threads / layout.len() as u32).max(1)
        };
        let ecfg = EncoderConfig {
            width: w,
            height: sh,
            fps: cfg.fps,
            preset: cfg.preset.clone(),
            threads: fixed,
            crf: cfg.crf,
            max_kbps: cfg.max_kbps,
            csp,
            hardware: cfg.hardware,
        };
        let max_threads = if cfg.adaptive_threads {
            (cfg.threads / layout.len() as u32).max(1)
        } else {
            1
        };
        stripes.push(Stripe {
            y: y as usize,
            h: sh as usize,
            enc: Encoder::new(&ecfg)?,
            cfg: ecfg,
            max_threads,
            applied_kbps: 0,
            applied_crf: -1.0,
        });
    }
    let hardware = stripes.iter().filter(|s| s.enc.is_hardware()).count();
    if hardware > 0 {
        log::info!("encoding {hardware} stripe(s) with VideoToolbox");
    }
    hub.hardware_stripes
        .store(hardware as u32, Ordering::Relaxed);
    *hub.stripes.lock() = layout;
    let hub2 = hub.clone();
    let (crf, po_crf) = (cfg.crf, cfg.paintover_crf);
    let encode = std::thread::Builder::new()
        .name("encode".into())
        .spawn(move || encode_loop(stripes, job_rx, ret_tx, hub2, crf, po_crf))
        .unwrap();
    #[cfg(target_os = "macos")]
    {
        let resizing = hub.resize_max.lock().is_some();
        let mut extra = hub.hello_extra.lock();
        extra.insert("displays".into(), crate::mac::display_info());
        if resizing {
            extra.insert(
                "resize".into(),
                serde_json::json!({ "scale": crate::mac::resize_scale() }),
            );
        } else {
            extra.remove("resize");
        }
    }
    // New geometry (and a keyframe) for clients already connected; no-op at startup.
    hub.restart_clients();
    Ok(Pipeline {
        cap,
        job_tx,
        ret_rx,
        encode,
    })
}

fn flow_ok(hub: &Hub, interval_ms: f64) -> bool {
    for c in hub.video_clients() {
        let (n, age) = c.backlog();
        if n == 0 {
            continue;
        }
        let rtt = match c.min_rtt_ms.load(Ordering::Relaxed) {
            0 => 40,
            r => r,
        } as f64;
        // Enough frames in flight to cover one RTT plus decode, but never more than ~rtt+120ms of queue.
        let max_n = (((rtt + 40.0) / interval_ms).ceil() as usize + 2).clamp(3, 40);
        let max_age = rtt as u128 + 120;
        if age > 4000 {
            // Stalled client (hidden tab, dead socket): stop letting it gate everyone.
            log::warn!(
                "client {} stalled ({} frames, {} ms); resyncing",
                c.id,
                n,
                age
            );
            c.inflight.lock().clear();
            c.needs_keyframe.store(true, Ordering::Relaxed);
            c.started.store(false, Ordering::Relaxed);
            continue;
        }
        if n >= max_n || age > max_age {
            return false;
        }
    }
    true
}

/// Delay-based bitrate adaptation: back off toward the measured delivery rate when
/// acks show queueing, probe upward slowly when the path is clear.
struct RateCtl {
    target: f64,
    max: f64,
    min: f64,
    last_eval: Instant,
    last_dec: Instant,
    last_inc: Instant,
    /// Ramp multiplicatively until the first sign of congestion (like TCP slow start),
    /// so a session neither starts by flooding a slow link nor crawls up on a fast one.
    slow_start: bool,
    /// Delivery rate observed at the last congestion: the path's likely capacity.
    ceiling: f64,
    ceiling_at: Instant,
}

/// Starting point for a new session's bitrate cap (kbit/s).
const START_KBPS: f64 = 8000.0;

impl RateCtl {
    fn new(max: f64, min: f64) -> Self {
        let past = Instant::now() - Duration::from_secs(10);
        RateCtl {
            target: START_KBPS.min(max),
            max,
            min,
            last_eval: past,
            last_dec: past,
            last_inc: past,
            slow_start: true,
            ceiling: f64::MAX,
            ceiling_at: past,
        }
    }

    fn update(&mut self, hub: &Hub, clients: &[Arc<crate::hub::Client>]) {
        if self.last_eval.elapsed() < Duration::from_millis(100) {
            return;
        }
        self.last_eval = Instant::now();
        let mut congested = false;
        let mut clear = true;
        let mut rate = f64::MAX;
        let mut delivered = 0f64;
        for c in clients {
            if !c.started.load(Ordering::Relaxed) {
                continue;
            }
            let q = c.delay.lock().queue_ms;
            let (_, age) = c.backlog();
            let rtt = match c.min_rtt_ms.load(Ordering::Relaxed) {
                0 => 40,
                r => r,
            } as f64;
            if q > 30.0 || age as f64 > rtt + 80.0 {
                congested = true;
                let r = c.delivered.lock().rate_bps / 1000.0;
                if r > 0.0 {
                    rate = rate.min(r);
                }
            }
            if q > 15.0 {
                clear = false;
            }
            delivered = delivered.max(c.delivered.lock().rate_bps / 1000.0);
        }
        let now = Instant::now();
        if congested && self.last_dec.elapsed() >= Duration::from_millis(300) {
            let mut t = self.target * 0.85;
            // Delivery rate only says something about capacity when we were actually
            // pushing near the target; congestion from one big frame on an idle screen
            // would otherwise pin the ceiling at a few kbps.
            if rate.is_finite() && rate >= self.target * 0.5 {
                self.ceiling = rate;
                self.ceiling_at = now;
                t = t.min(rate * 0.85);
            }
            self.target = t.max(self.min);
            self.last_dec = now;
            self.slow_start = false;
            log::debug!(
                "rate: congested, target {:.0} kbps (delivered {:.0})",
                self.target,
                rate
            );
        } else if self.slow_start
            && !congested
            && clear
            && self.last_inc.elapsed() >= Duration::from_millis(250)
        {
            // Only probe upward once the content actually presses against the cap.
            if delivered >= self.target * 0.5 {
                self.target = (self.target * 1.5).min(self.max);
                self.last_inc = now;
                log::debug!(
                    "rate: slow start, target {:.0} kbps (delivered {:.0})",
                    self.target,
                    delivered
                );
            }
        } else if !congested
            && clear
            && self.last_dec.elapsed() >= Duration::from_secs(1)
            && delivered >= self.target * 0.5
        {
            // Only raise the cap while the content actually uses it: an idle screen says
            // nothing about the path, and an inflated cap overshoots the next burst.
            // Paths change; forget a capacity estimate that hasn't been confirmed lately.
            if self.ceiling_at.elapsed() >= Duration::from_secs(15) {
                self.ceiling = f64::MAX;
            }
            // Recover quickly to just under the known capacity, then probe past it gently
            // so a busy link isn't driven into the queue every couple of seconds.
            if self.target < self.ceiling * 0.9
                && self.last_inc.elapsed() >= Duration::from_millis(200)
            {
                self.target = (self.target * 1.06 + 100.0)
                    .min(self.ceiling * 0.9)
                    .min(self.max);
                self.last_inc = now;
            } else if self.target >= self.ceiling * 0.9
                && self.last_inc.elapsed() >= Duration::from_millis(1000)
            {
                self.target = (self.target * 1.02).min(self.max);
                self.last_inc = now;
            }
        }
        hub.target_kbps.store(self.target as u32, Ordering::Relaxed);
    }
}

/// Regional sharpening. Blocks encoded while they changed carry motion-level quality;
/// once a block has been still for a while it is re-encoded at paint-over quality,
/// even while other parts of the screen keep moving (a playing video would otherwise
/// keep the frame-level paint-over from ever running).
struct Refiner {
    epoch: Instant,
    changed_ms: Vec<u32>,
    pending: Vec<bool>,
    last_refine: Instant,
    cols: usize,
}

const REFINE_STILL_MS: u32 = 300;
const REFINE_EVERY: Duration = Duration::from_millis(250);

impl Refiner {
    fn new(blocks: usize, cols: usize) -> Self {
        Refiner {
            epoch: Instant::now(),
            changed_ms: vec![0; blocks],
            pending: vec![false; blocks],
            last_refine: Instant::now(),
            cols,
        }
    }
    fn now(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }
    fn mark(&mut self, dirty: &[u8]) {
        let now = self.now();
        for (i, &d) in dirty.iter().enumerate() {
            if d != 0 {
                self.pending[i] = true;
                self.changed_ms[i] = now;
            }
        }
    }
    fn mark_all(&mut self) {
        let now = self.now();
        self.pending.fill(true);
        self.changed_ms.fill(now);
    }
    fn clear_all(&mut self) {
        self.pending.fill(false);
    }
    /// Every block not yet sharpened (1 = encode) and the row band they span.
    fn pending_map(&self) -> Option<(Vec<u8>, Band)> {
        let (mut r0, mut r1) = (usize::MAX, 0);
        let map: Vec<u8> = self
            .pending
            .iter()
            .enumerate()
            .map(|(i, &p)| {
                if p {
                    r0 = r0.min(i / self.cols);
                    r1 = r1.max(i / self.cols + 1);
                }
                p as u8
            })
            .collect();
        (r1 > r0).then(|| {
            (
                map,
                Band {
                    y0: (r0 * 16) as u32,
                    y1: (r1 * 16) as u32,
                },
            )
        })
    }
    /// Blocks due for sharpening (1 = refine) and the row band they span.
    fn due(&mut self) -> Option<(Vec<u8>, Band)> {
        if self.last_refine.elapsed() < REFINE_EVERY {
            return None;
        }
        let now = self.now();
        // Avoid allocating a full macroblock map when no block is ready to sharpen.
        if !self
            .pending
            .iter()
            .zip(&self.changed_ms)
            .any(|(&p, &t)| p && now.saturating_sub(t) >= REFINE_STILL_MS)
        {
            return None;
        }
        let mut map = vec![0u8; self.pending.len()];
        let (mut r0, mut r1) = (usize::MAX, 0);
        for (i, m) in map.iter_mut().enumerate() {
            if self.pending[i] && now.saturating_sub(self.changed_ms[i]) >= REFINE_STILL_MS {
                *m = 1;
                self.pending[i] = false;
                let row = i / self.cols;
                r0 = r0.min(row);
                r1 = r1.max(row + 1);
            }
        }
        self.last_refine = Instant::now();
        Some((
            map,
            Band {
                y0: (r0 * 16) as u32,
                y1: (r1 * 16) as u32,
            },
        ))
    }
}

/// Notes the damage the capturer has taken for /wait, whether or not anyone is watching.
fn note_changes(cap: &mut Capturer, hub: &Hub) {
    if !cap.changes.is_empty() {
        hub.activity.note(&cap.changes);
        cap.changes.clear();
    }
}

#[cfg(not(target_os = "macos"))]
fn mark_dirty_rows(rows: &mut [bool], mb_dirty: Option<&[u8]>, mb_cols: usize, band: Band) {
    if let Some(m) = mb_dirty {
        for (r, slot) in rows.iter_mut().enumerate() {
            if !*slot {
                let start = r * mb_cols;
                let end = (start + mb_cols).min(m.len());
                if m[start..end].iter().any(|&x| x != 0) {
                    *slot = true;
                }
            }
        }
    } else {
        let r0 = band.y0 as usize / 16;
        let r1 = (band.y1 as usize).div_ceil(16).min(rows.len());
        if r0 < r1 {
            rows[r0..r1].fill(true);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn take_dirty_spans(rows: &mut [bool], h: usize, mut f: impl FnMut(usize, usize)) {
    let mut r = 0;
    while r < rows.len() {
        if !rows[r] {
            r += 1;
            continue;
        }
        let start = r;
        while r < rows.len() && rows[r] {
            rows[r] = false;
            r += 1;
        }
        let y0 = (start * 16) & !1;
        let y1 = (((r * 16).min(h) + 1) & !1).min(h);
        if y1 > y0 {
            f(y0, y1);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn convert_dirty_spans(
    cap: &Capturer,
    buf: &mut I420,
    rows: &mut [bool],
    h: usize,
    threads: usize,
) {
    take_dirty_spans(rows, h, |y0, y1| cap.convert(buf, y0, y1, threads));
}

/// Spaces captures at the frame rate the viewers can use, up to the capturer's own.
struct Pacer {
    max: u32,
    rate: u32,
    last: Option<Instant>,
    /// When the next frame is due on average, below `max`.
    due: Option<Instant>,
}

impl Pacer {
    fn new(max: u32) -> Self {
        let max = max.max(1);
        Pacer {
            max,
            rate: max,
            last: None,
            due: None,
        }
    }

    fn set_rate(&mut self, rate: u32) {
        self.rate = rate.clamp(1, self.max);
        self.due = None;
    }

    fn interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.rate as f64)
    }

    fn interval_ms(&self) -> f64 {
        self.interval().as_secs_f64() * 1000.0
    }

    /// How long to hold the next capture back, if at all.
    fn wait(&self, now: Instant) -> Option<Duration> {
        // Allow slight early capture so source jitter doesn't alias into dropped frames.
        let after_last = self.last.map(|t| t + self.interval().mul_f64(0.85));
        let average = self.due.map(|t| t - self.interval().mul_f64(0.15));
        let at = after_last.max(average)?;
        at.checked_duration_since(now).filter(|d| !d.is_zero())
    }

    fn captured(&mut self, now: Instant) {
        self.last = Some(now);
        // The capturer delivers up to `max`, so at a lower rate the slack above would let
        // about 15% too many through. Hold the average to the rate, plus 2% so a source
        // that runs a touch fast isn't held back a little longer on every frame.
        self.due = (self.rate < self.max)
            .then(|| self.due.map_or(now, |due| due.max(now)) + self.interval().div_f64(1.02));
    }
}

fn capture_loop(
    cap: &mut Capturer,
    cfg: VideoConfig,
    hub: Arc<Hub>,
    job_tx: mpsc::SyncSender<Job>,
    ret_rx: mpsc::Receiver<Returned>,
) -> Result<(), String> {
    let (w, h) = (cap.width as usize, cap.height as usize);
    let mb_cols = w.div_ceil(16);
    let mb_rows = h.div_ceil(16);
    #[cfg(not(target_os = "macos"))]
    let mut pool: [Option<Box<I420>>; 2] = [
        Some(Box::new(I420::new(w, h))),
        Some(Box::new(I420::new(w, h))),
    ];
    #[cfg(not(target_os = "macos"))]
    let mut pending_rows: [Vec<bool>; 2] = [vec![true; mb_rows], vec![true; mb_rows]];
    #[cfg(target_os = "macos")]
    let mut slot_free = [true, true];
    let mut next_idx = 0usize;
    let mut pacer = Pacer::new(cfg.fps);
    let mut last_capture = Instant::now();
    let mut last_motion = Instant::now();
    let mut paintover_left = 0u32;
    let mut lost = false;
    let mut rc = RateCtl::new(cfg.max_kbps as f64, cfg.min_kbps as f64);
    hub.target_kbps.store(rc.target as u32, Ordering::Relaxed);
    let mut had_clients = false;
    let mut full_next = true;
    let mut refiner = Refiner::new(mb_cols * mb_rows, mb_cols);
    let debug_marker = std::env::var("VOXL_DEBUG_MARKER").is_ok();

    loop {
        #[cfg(target_os = "macos")]
        if hub.display_req.lock().is_some() {
            return Ok(());
        }
        if hub.resize_req.lock().is_some() || cap.needs_rebuild() {
            return Ok(());
        }
        cap.pump()?;
        if cap.needs_rebuild() {
            return Ok(());
        }
        note_changes(cap, &hub);
        hub.drain_wake();
        let snaps = std::mem::take(&mut *hub.snapshots.lock());
        // Pausable backends stop capturing while nothing has needed frames for a while.
        #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
        let wanted = !snaps.is_empty() || hub.activity.watched() || !hub.video_clients().is_empty();
        #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
        cap.set_wanted(wanted);
        if !snaps.is_empty() {
            // The whole current screen, whether or not anyone is watching. Damage
            // stays pending, so the stream still sends what changed. Only the pixels
            // are copied here (the framebuffer is live); the PNG is made off this thread.
            // The capturer takes the damage for exactly these pixels with them, so the
            // screenshot's seq covers what it shows and nothing drawn after it.
            let bgrx = cap.snapshot()?;
            note_changes(cap, &hub);
            // The stream sent nothing since it was resumed: the picture kept is
            // from before the pause, so the requests fail (503) rather than get it.
            #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
            let snaps = if cap.current() {
                snaps
            } else {
                log::warn!("screenshot: no frame from the stream since it was resumed");
                Vec::new()
            };
            let shot = Arc::new(crate::record::Snapshot {
                width: w,
                height: h,
                bgrx,
                seq: hub.activity.seq(),
            });
            for tx in snaps {
                let _ = tx.send(shot.clone());
            }
        }
        while let Ok((i, b, l)) = ret_rx.try_recv() {
            lost |= l;
            #[cfg(not(target_os = "macos"))]
            {
                pool[i] = b;
            }
            #[cfg(target_os = "macos")]
            {
                let _ = b;
                slot_free[i] = true;
            }
        }
        // With no pass left to carry what the encoder dropped, a still screen would never
        // show it.
        if std::mem::take(&mut lost) && paintover_left == 0 {
            refiner.mark_all();
            last_motion = Instant::now();
            paintover_left = 1;
        }
        let clients = hub.video_clients();
        if clients.is_empty() {
            if had_clients {
                rc = RateCtl::new(cfg.max_kbps as f64, cfg.min_kbps as f64);
                hub.target_kbps.store(rc.target as u32, Ordering::Relaxed);
            }
            had_clients = false;
            #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
            let idle_timeout = if cap.paused() && !wanted { -1 } else { 500 };
            #[cfg(not(any(target_os = "macos", all(target_os = "linux", feature = "portal"))))]
            let idle_timeout = 500;
            wait_any(&[cap.fd(), hub.waker.waitable()], idle_timeout);
            continue;
        }
        // If a viewer connected while snaps ran or right after we paused, resume now.
        #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
        if cap.paused() {
            cap.set_wanted(true);
        }
        // The stream was just resumed: a new viewer's keyframe waits (briefly)
        // for a current frame rather than show the picture from before the pause.
        #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
        if cap.catching_up() {
            wait_any(&[cap.fd(), hub.waker.waitable()], 20);
            continue;
        }
        rc.update(&hub, &clients);
        let rate = crate::hub::shared_frame_rate(&clients, cfg.fps.max(1));
        if rate != pacer.rate {
            log::info!("sending at most {rate} fps, as the viewers can use");
            pacer.set_rate(rate);
        }
        hub.frame_rate.store(rate, Ordering::Relaxed);
        let want_key = clients
            .iter()
            .any(|c| c.needs_keyframe.load(Ordering::Relaxed));
        if !had_clients {
            had_clients = true;
            // Our shm copy may be stale: re-grab everything once.
            cap.grab(cap.full())?;
            #[cfg(not(target_os = "macos"))]
            {
                pending_rows[0].fill(true);
                pending_rows[1].fill(true);
            }
            cap.damaged = true;
            // Damage from while nobody watched says nothing about this frame's latency.
            cap.damaged_at = None;
            full_next = true;
        }
        let paintover_due = paintover_left > 0
            && last_motion.elapsed() >= Duration::from_millis(cfg.paintover_delay_ms);
        if !cap.damaged && !want_key && !paintover_due {
            let timeout = if paintover_left == 0 {
                100
            } else {
                cfg.paintover_delay_ms
                    .saturating_sub(last_motion.elapsed().as_millis() as u64) as i32
                    + 1
            };
            wait_any(&[cap.fd(), hub.waker.waitable()], timeout);
            continue;
        }
        if let Some(rem) = pacer.wait(Instant::now()) {
            wait_any(
                &[hub.waker.waitable()],
                (rem.as_micros() as i32 + 999) / 1000,
            );
            continue;
        }
        // Apps present a frame as a burst of puts; give the burst a moment to land so
        // the capture holds one whole frame instead of its first tiles.
        if let Some(t) = cap.damaged_at {
            let el = t.elapsed();
            if el < cfg.coalesce {
                let rem = cfg.coalesce - el;
                std::thread::sleep(rem);
                continue;
            }
        }
        if !want_key && !flow_ok(&hub, pacer.interval_ms()) {
            hub.stats.flow_blocked.fetch_add(1, Ordering::Relaxed);
            wait_any(&[cap.fd(), hub.waker.waitable()], 4);
            continue;
        }
        // Need a free slot (the encoder may still hold the other).
        #[cfg(not(target_os = "macos"))]
        let slot_busy = pool[next_idx].is_none();
        #[cfg(target_os = "macos")]
        let slot_busy = !slot_free[next_idx];
        if slot_busy {
            match ret_rx.recv_timeout(Duration::from_millis(50)) {
                Ok((i, b, l)) => {
                    lost |= l;
                    #[cfg(not(target_os = "macos"))]
                    {
                        pool[i] = b;
                    }
                    #[cfg(target_os = "macos")]
                    {
                        let _ = b;
                        slot_free[i] = true;
                    }
                }
                Err(_) => continue,
            }
            #[cfg(not(target_os = "macos"))]
            if pool[next_idx].is_none() {
                continue;
            }
            #[cfg(target_os = "macos")]
            if !slot_free[next_idx] {
                continue;
            }
        }

        let t0 = Instant::now();
        let origin = cap.damaged_at.unwrap_or(t0);
        hub.stats
            .damage_wait_us
            .fetch_add((t0 - origin).as_micros() as u64, Ordering::Relaxed);
        let mut band = None;
        let mut mb_dirty = (!full_next).then(|| cap.take_mb_map());
        if full_next {
            cap.take_mb_map();
            full_next = false;
        }
        match &mb_dirty {
            Some(m) => refiner.mark(m),
            None => refiner.mark_all(),
        }
        if cap.damaged {
            band = cap.take_damage()?;
            if let Some(b) = band {
                cap.grab(b)?;
            }
        }
        let t1 = Instant::now();
        if debug_marker {
            log::info!(
                "cap dt {:.1} ms band {:?} grab {} us",
                last_capture.elapsed().as_secs_f64() * 1000.0,
                band,
                (t1 - t0).as_micros()
            );
        }
        let marker_ms = match cap.bgrx() {
            Some((px, stride)) if debug_marker => marker_probe(px, stride, "grab"),
            _ => -1,
        };
        let is_motion = band.is_some();
        if !is_motion && !want_key && !paintover_due {
            // Damage was empty after all.
            continue;
        }
        // Sharpen only what was sent at motion quality; nothing pending, nothing to send.
        let paint_map = if paintover_due && !is_motion && !want_key {
            match refiner.pending_map() {
                Some(m) => Some(m),
                None => {
                    paintover_left = 0;
                    continue;
                }
            }
        } else {
            None
        };
        let idx = next_idx;
        #[cfg(not(target_os = "macos"))]
        let buf = {
            let mut buf = pool[idx].take().unwrap();
            if let Some(b) = band {
                mark_dirty_rows(&mut pending_rows[idx], mb_dirty.as_deref(), mb_cols, b);
                mark_dirty_rows(&mut pending_rows[1 - idx], mb_dirty.as_deref(), mb_cols, b);
            }
            convert_dirty_spans(
                cap,
                &mut buf,
                &mut pending_rows[idx],
                h,
                cfg.convert_threads,
            );
            buf
        };
        #[cfg(target_os = "macos")]
        let buf = {
            slot_free[idx] = false;
            cap.nv12_frame()
        };
        let t2 = Instant::now();
        hub.stats
            .grab_us
            .fetch_add((t1 - t0).as_micros() as u64, Ordering::Relaxed);
        hub.stats
            .convert_us
            .fetch_add((t2 - t1).as_micros() as u64, Ordering::Relaxed);
        hub.stats.captured.fetch_add(1, Ordering::Relaxed);

        let mut refine = None;
        let paintover = if is_motion {
            last_motion = Instant::now();
            paintover_left = cfg.paintover_burst;
            // Piggyback sharpening of blocks that have gone still on this frame.
            refine = if want_key { None } else { refiner.due() };
            refine.is_some()
        } else if paintover_due {
            paintover_left -= 1;
            hub.stats.paintovers.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        };
        if want_key {
            for c in &clients {
                c.needs_keyframe.store(false, Ordering::Relaxed);
            }
            // A keyframe is squeezed into the rate cap; sharpen all of it once still.
            refiner.mark_all();
            paintover_left = cfg.paintover_burst;
            last_motion = Instant::now();
        }
        let frame_paintover = paintover && refine.is_none();
        if frame_paintover && paintover_left == 0 {
            refiner.clear_all();
        }
        // A refinement frame encodes what moved plus what is due; everything else stays skipped.
        let mb_map = if want_key {
            None
        } else if frame_paintover {
            paint_map.map(|(m, b)| {
                band = Some(match band {
                    Some(x) => union(Some(x), b),
                    None => b,
                });
                Arc::new(m)
            })
        } else if let Some((rmap, rband)) = refine.take() {
            band = Some(match band {
                Some(b) => union(Some(b), rband),
                None => rband,
            });
            let mut m = mb_dirty.take().unwrap_or_else(|| vec![1; rmap.len()]);
            for (d, r) in m.iter_mut().zip(rmap) {
                *d |= r;
            }
            hub.stats.refines.fetch_add(1, Ordering::Relaxed);
            Some(Arc::new(m))
        } else {
            mb_dirty.take().map(Arc::new)
        };
        last_capture = t0;
        pacer.captured(t0);
        next_idx = 1 - idx;
        if job_tx
            .send(Job {
                buf,
                idx,
                force_idr: want_key,
                paintover,
                paintover_final: frame_paintover && paintover_left == 0,
                mb_dirty: mb_map,
                band,
                captured_at: origin,
                marker_ms,
            })
            .is_err()
        {
            return Err("encoder gone".into());
        }
    }
}

/// Split the screen into horizontal stripes, each an independent H.264 stream.
/// x264 pays ~9 ms of CPU per 2560x1600 frame even when nothing changed, and sliced
/// threading triples that; independent single-threaded stripes are encoded in
/// parallel (low latency) and only when they changed (low CPU).
fn stripe_layout(height: u32, n: u32) -> Vec<(u32, u32)> {
    let n = n.clamp(1, 16);
    let each = (height.div_ceil(n) + 15) & !15;
    let mut v = Vec::new();
    let mut y = 0;
    while y < height {
        let h = each.min(height - y);
        v.push((y, h));
        y += h;
    }
    v
}

struct Stripe {
    y: usize,
    h: usize,
    enc: Encoder,
    cfg: EncoderConfig,
    /// Sliced threads to fan out to under sustained heavy motion (1 = never).
    max_threads: u32,
    applied_kbps: u32,
    applied_crf: f32,
}

const HDR: usize = 16;

struct SendPtr<T>(*const T);
unsafe impl<T> Send for SendPtr<T> {}
impl<T> Clone for SendPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for SendPtr<T> {}

struct StripeJob {
    /// Valid until the worker replies: the encode loop waits for every stripe.
    buf: SendPtr<FrameBuf>,
    ts: i64,
    force_idr: bool,
    /// A paint-over or refinement pass (`crf` is the paint-over CRF).
    paintover: bool,
    crf: f32,
    /// Bitrate cap (kbit/s).
    cap: u32,
    /// Frames per second sent at most now.
    rate: u32,
    mb_dirty: Option<Arc<Vec<u8>>>,
    mb_cols: usize,
}

type StripeResult = (usize, Option<(bool, Vec<u8>)>);

/// x264's sliced threading costs ~3x the CPU of one thread on desktop content (and on
/// small updates is even slower), so a stripe encodes single-threaded and only fans out
/// while sustained heavy motion would otherwise blow the frame budget.
struct ThreadGovernor {
    threads: u32,
    ewma_ms: f64,
    heavy: u32,
    light_since: Option<Instant>,
    budget_ms: f64,
    /// One-thread encode time as a function of changed macroblocks, learned from
    /// single-threaded frames, to tell when one thread would fit again.
    fit: CostFit,
    /// Predicted one-thread time while threaded.
    predicted_ms: f64,
}

/// Exponentially weighted least squares fit of encode ms = a + b * changed MBs.
#[derive(Default)]
struct CostFit {
    w: f64,
    x: f64,
    y: f64,
    xx: f64,
    xy: f64,
}

impl CostFit {
    fn add(&mut self, x: f64, y: f64) {
        let k = 0.995;
        self.w = self.w * k + 1.0;
        self.x = self.x * k + x;
        self.y = self.y * k + y;
        self.xx = self.xx * k + x * x;
        self.xy = self.xy * k + x * y;
    }
    fn predict(&self, x: f64) -> Option<f64> {
        if self.w < 30.0 {
            return None;
        }
        let var = self.xx * self.w - self.x * self.x;
        if var <= f64::EPSILON * self.w * self.w {
            return Some(self.y / self.w);
        }
        let b = (self.xy * self.w - self.x * self.y) / var;
        let a = (self.y - b * self.x) / self.w;
        Some(a + b * x)
    }
}

impl ThreadGovernor {
    fn want(&mut self, enc_ms: f64, changed_mbs: f64, max: u32) -> Option<u32> {
        self.ewma_ms = self.ewma_ms * 0.8 + enc_ms * 0.2;
        if self.threads == 1 {
            self.fit.add(changed_mbs, enc_ms);
            // Before one thread runs out of frame budget: encode times vary from frame to
            // frame, and at ~90% of the budget on average enough frames miss it to drop
            // the frame rate.
            self.heavy = if self.ewma_ms > self.budget_ms * 0.65 {
                self.heavy + 1
            } else {
                0
            };
            if self.heavy >= 20 {
                self.predicted_ms = self.ewma_ms;
                return Some(max);
            }
            return None;
        }
        // Without enough one-thread history, assume one thread is no faster than these.
        let one = self.fit.predict(changed_mbs).unwrap_or(enc_ms);
        self.predicted_ms = self.predicted_ms * 0.8 + one * 0.2;
        if self.predicted_ms < self.budget_ms * 0.5 {
            // One thread would fit with room to spare (switching reopens the encoder,
            // which costs a keyframe, so not on a brief lull).
            let since = *self.light_since.get_or_insert_with(Instant::now);
            (since.elapsed() >= Duration::from_secs(2)).then_some(1)
        } else {
            self.light_since = None;
            None
        }
    }
}

/// x264's CRF raises the QP of frames it judges complex, and its quick half-resolution
/// estimate can't follow a dragged window or a fast scroll: the moved area counts as new
/// pixels and the QP lands 7-10 steps above `--crf`, although the real search codes the
/// move as cheap motion vectors (a few KB a frame). Big moves went blocky, with nothing
/// saved that the bitrate cap needed. Motion frames that come out that cheap get a CRF
/// lowered by what the estimate adds, so they stay at the configured quality. Video and
/// new content really are complex, and x264's higher QP there saves real bits, so those
/// are left alone, as are the lower QPs x264 picks for small updates (typing) and
/// paint-overs. VBV still raises the QP when the link is short.
#[derive(Default)]
struct MotionQuality {
    /// QP steps x264's complexity estimate adds to the next frame (negative for simple
    /// ones). x264 blurs it over the frames it encodes, paint-overs included, so each
    /// frame's is a good guess at the next one's.
    complexity: f32,
    /// log2 of the bits per changed macroblock of recent motion frames, scaled to the
    /// configured CRF. Averaged in the log domain: one frame of new content (a menu
    /// opening mid-drag) shouldn't outweigh the run of cheap frames around it.
    mb_bits_log2: f32,
    /// QP steps taken off the CRF of motion frames now.
    applied: f32,
}

/// Most QP steps taken off a motion frame's CRF.
const MAX_MOTION_EXCESS: f32 = 12.0;

/// Bits per changed macroblock (at the configured CRF) under which motion counts as
/// cheap: a dragged window or a scrolled page costs 10-30, video and new content 50 and
/// more.
const CHEAP_MB_BITS: f32 = 40.0;

impl MotionQuality {
    /// The CRF to encode a motion frame with, for the configured `crf`.
    fn crf(&mut self, crf: f32) -> f32 {
        let want = if self.mb_bits_log2 < CHEAP_MB_BITS.log2() {
            self.complexity.clamp(0.0, MAX_MOTION_EXCESS)
        } else {
            0.0
        };
        // Whole steps, and only once the estimate has moved a full step: every change
        // reconfigures x264.
        if (want - self.applied).abs() >= 1.0 {
            self.applied = want.round();
        }
        (crf - self.applied).max(0.0)
    }

    /// Notes what x264 made of a frame it was given `crf` for. `size` is set for a
    /// motion frame (not a paint-over).
    fn note(&mut self, e: &Encoded, crf: f32, size: Option<MotionSize>) {
        // A keyframe's QP isn't picked from the complexity estimate.
        let (false, Some(qp)) = (e.keyframe, e.qp) else {
            return;
        };
        self.observe(crf, qp, e);
        // Small updates cost more per macroblock (headers, a cursor's edges) and never
        // get x264's QP up; only big ones tell what kind of motion this is.
        if let Some(m) = size.filter(|m| m.changed * 16 >= m.mbs) {
            // Halving the quantizer step (6 QP) about doubles the bits.
            let b = (m.bits.max(1) as f32 / m.changed.max(1) as f32).log2() + (qp - m.crf) / 6.0;
            self.mb_bits_log2 = self.mb_bits_log2 * 0.7 + b * 0.3;
        }
    }

    /// x264 starts from QP0 = `crf` + complexity. VBV may raise that before the frame
    /// (to `qp`) and row by row within it (to an average x264 doesn't report), never
    /// below QP0 or, with a VBV buffer over 1.1 frames, below the frame's starting QP,
    /// and `e.crf_avg` is `crf` + average - QP0. So the complexity lies between
    /// `qp - e.crf_avg` (no row raised) and `qp - crf` (nothing raised before the
    /// frame), give or take the rounding of `qp`: one value when VBV stayed out, a range
    /// when it didn't. Then the last estimate is kept while it fits, else moved to the
    /// nearest end, so a frame VBV squeezed doesn't throw away what earlier frames showed.
    fn observe(&mut self, crf: f32, qp: f32, e: &Encoded) {
        let lo = qp - 0.5 - e.crf_avg;
        let hi = qp + 0.5 - crf;
        self.complexity = if hi - lo < 1.25 {
            (lo + hi) / 2.0
        } else {
            self.complexity.max(lo).min(hi)
        };
    }
}

/// How big a motion frame came out, for MotionQuality.
#[derive(Clone, Copy)]
struct MotionSize {
    bits: usize,
    /// Macroblocks that changed, of the stripe's `mbs`.
    changed: usize,
    mbs: usize,
    /// The configured CRF.
    crf: f32,
}

/// Tells when a hardware encoder has to be replaced. A failure is a frame it couldn't
/// encode, or a keyframe it was asked for and didn't deliver. Good deltas don't clear them,
/// as they may get through between keyframes that never do; nor do keyframes clear errors.
/// A dropped delta frame isn't a failure (a later frame carries its changes) unless nothing
/// else comes out.
#[derive(Default)]
struct HardwareFailures {
    /// Failures, each within `WINDOW` of the one before.
    count: u32,
    /// When the first and the last of them were.
    span: Option<(Instant, Instant)>,
    /// One of them was an error.
    error: bool,
    /// Frames in a row without output, and when the first of them was.
    dropping: Option<(u32, Instant)>,
    replaced: Option<Instant>,
}

impl HardwareFailures {
    /// Failures until the encoder is replaced.
    const MAX: u32 = 3;
    const WINDOW: Duration = Duration::from_secs(5);
    /// How long keyframes alone must be missing: a busy encoder may drop a few in a row.
    const MISSING: Duration = Duration::from_millis(500);
    const MIN_DROPPED: u32 = 5;
    const DROPPING: Duration = Duration::from_secs(1);
    /// An encoder that lasts this long may be followed by another hardware one.
    const LASTED: Duration = Duration::from_secs(600);

    /// Notes a frame's outcome; true once the encoder should be replaced.
    fn note(&mut self, r: &Result<Encoded, String>, force_idr: bool, now: Instant) -> bool {
        let key = matches!(r, Ok(e) if e.keyframe);
        if key && !self.error {
            self.span = None;
        }
        if r.is_ok() && (key || !force_idr) {
            return false;
        }
        let first = match self.span {
            Some((first, last)) if now - last < Self::WINDOW => first,
            _ => {
                self.count = 0;
                self.error = false;
                now
            }
        };
        self.span = Some((first, now));
        self.count += 1;
        self.error |= r.is_err();
        self.count >= Self::MAX && (self.error || now - first >= Self::MISSING)
    }

    /// Notes whether a frame came to nothing; true as for `note`.
    fn note_output(&mut self, dropped: bool, now: Instant) -> bool {
        if !dropped {
            self.dropping = None;
            return false;
        }
        let (n, since) = self.dropping.unwrap_or((0, now));
        self.dropping = Some((n + 1, since));
        n + 1 >= Self::MIN_DROPPED && now - since >= Self::DROPPING
    }

    /// Starts over for a new encoder. True if it may be a hardware one: a session can be
    /// lost (sleep, a GPU reset), but one that fails again soon isn't worth another.
    fn replace(&mut self, now: Instant) -> bool {
        let hardware = self
            .replaced
            .is_none_or(|t| now - t >= HardwareFailures::LASTED);
        *self = HardwareFailures {
            replaced: Some(now),
            ..Default::default()
        };
        hardware
    }
}

/// The bitrate to give x264, which counts `fps` frames a second, so that `rate` frames a
/// second come to `kbps`.
fn per_frame_cap(kbps: u32, fps: u32, rate: u32) -> u32 {
    let scaled = kbps as u64 * fps.max(1) as u64 / rate.clamp(1, fps.max(1)) as u64;
    // Room for the boost keyframes get, within x264's signed kbit/s.
    scaled.min(i32::MAX as u64 / 8) as u32
}

fn stripe_worker(
    i: usize,
    mut s: Stripe,
    rx: mpsc::Receiver<StripeJob>,
    done: mpsc::Sender<StripeResult>,
    debug: bool,
    hub: Arc<Hub>,
) {
    let mut failures = HardwareFailures::default();
    let mut gov = ThreadGovernor {
        threads: 1,
        ewma_ms: 0.0,
        heavy: 0,
        light_since: None,
        budget_ms: 1000.0 / s.cfg.fps as f64,
        fit: CostFit::default(),
        predicted_ms: 0.0,
    };
    let mut motion = MotionQuality::default();
    let mut info_buf: Vec<u8> = Vec::new();
    while let Ok(job) = rx.recv() {
        let rate = match job.rate {
            0 => s.cfg.fps.max(1),
            r => r,
        };
        gov.budget_ms = 1000.0 / rate as f64;
        // x264 was told --framerate and shares the bitrate out per frame: at a lower rate
        // each frame may take more of it. A hardware encoder goes by the clock.
        let cap = if s.enc.is_hardware() {
            job.cap
        } else {
            per_frame_cap(job.cap, s.cfg.fps, rate)
        };
        let buf = unsafe { &*job.buf.0 };
        let is_motion = !job.force_idr && !job.paintover;
        let crf = if is_motion {
            motion.crf(job.crf)
        } else {
            job.crf
        };
        if job.force_idr {
            // A keyframe is what a new viewer sees first; don't starve it to the
            // steady-state frame budget (up to ~8 frames' worth at 4x the cap).
            let boost = cap.saturating_mul(4).max(16_000);
            s.enc
                .set_rate_buf(job.crf, boost, boost / s.cfg.fps.max(1) * 8);
            s.applied_kbps = 0;
        } else {
            let moved = s.applied_kbps == 0
                || (cap as f64 - s.applied_kbps as f64).abs() > s.applied_kbps as f64 * 0.04;
            if crf != s.applied_crf || moved {
                s.enc.set_rate(crf, cap);
                s.applied_crf = crf;
                s.applied_kbps = cap;
            }
        }
        let planes = frame_planes(buf, s.y);
        let mut out = Vec::new();
        // x264 wants X264_MBINFO_CONSTANT (1) on unchanged macroblocks of this stripe.
        let stripe_mbs = s.h.div_ceil(16) * job.mb_cols;
        let hints = job.mb_dirty.as_ref().filter(|_| !s.enc.is_hardware());
        let (info, changed) = if let Some(d) = hints {
            let start = (s.y / 16) * job.mb_cols;
            let slice = &d[start..start + stripe_mbs];
            info_buf.clear();
            info_buf.reserve(stripe_mbs);
            let mut changed = 0usize;
            for &x in slice {
                if x == 0 {
                    info_buf.push(1);
                } else {
                    info_buf.push(0);
                    changed += 1;
                }
            }
            (Some(info_buf.as_mut_slice()), changed)
        } else {
            (None, stripe_mbs)
        };
        let te = Instant::now();
        let r = s
            .enc
            .encode(&planes, job.ts, job.force_idr, None, info, HDR, &mut out);
        if debug {
            let cpu_now = thread_cpu_us();
            log::info!(
                "stripe y{} encode {} us wall, thread cpu total {} us, {} bytes",
                s.y,
                te.elapsed().as_micros(),
                cpu_now,
                out.len()
            );
        }
        if s.max_threads > 1 && !s.enc.is_hardware() {
            if let Some(t) = gov.want(
                te.elapsed().as_secs_f64() * 1000.0,
                changed as f64,
                s.max_threads,
            ) {
                match Encoder::new(&EncoderConfig {
                    threads: t,
                    hardware: false,
                    ..s.cfg.clone()
                }) {
                    Ok(e) => {
                        log::info!(
                            "stripe {i}: encoder now {t} thread(s) (encode {:.1} ms)",
                            gov.ewma_ms
                        );
                        // A fresh encoder opens with an IDR on its next frame, and
                        // its rate control starts over.
                        s.enc = e;
                        motion = MotionQuality::default();
                        s.applied_kbps = 0;
                        gov.threads = t;
                        gov.heavy = 0;
                        gov.light_since = None;
                    }
                    Err(e) => log::error!("encoder reopen failed: {e}"),
                }
            }
        }
        if s.enc.is_hardware() {
            if r.is_err() {
                // The next frames may build on the lost one: viewers need a keyframe first.
                for c in hub.video_clients() {
                    c.started.store(false, Ordering::Relaxed);
                }
                hub.retry_keyframe();
            }
            let now = Instant::now();
            let failing = failures.note(&r, job.force_idr, now);
            if failures.note_output(out.is_empty(), now) || failing {
                s.cfg.hardware = failures.replace(now);
                match Encoder::new(&s.cfg) {
                    Ok(e) => {
                        // Without a hardware encoder to be had, it is x264 after all.
                        s.cfg.hardware = e.is_hardware();
                        if s.cfg.hardware {
                            log::warn!("stripe {i}: VideoToolbox kept failing; reopened it");
                        } else {
                            log::warn!(
                                "stripe {i}: VideoToolbox keeps failing; encoding with x264"
                            );
                            hub.hardware_stripes.fetch_sub(1, Ordering::Relaxed);
                        }
                        s.enc = e;
                        motion = MotionQuality::default();
                        s.applied_kbps = 0;
                        // A new stream, as after a resize: decoders reset, recordings end.
                        hub.restart_clients();
                        hub.wake();
                    }
                    Err(e) => log::error!("encoder reopen failed: {e}"),
                }
            }
        }
        let res = match r {
            Ok(e) => {
                let payload = out.len().saturating_sub(HDR);
                let size = is_motion.then(|| MotionSize {
                    bits: payload * 8,
                    changed,
                    mbs: stripe_mbs,
                    crf: job.crf,
                });
                motion.note(&e, crf, size);
                (payload > 0).then_some((e.keyframe, out))
            }
            Err(e) => {
                log::error!("{e}");
                None
            }
        };
        if done.send((i, res)).is_err() {
            return;
        }
    }
}

fn stripe_has_dirty(y: usize, h: usize, mb_cols: usize, mb_dirty: &[u8]) -> bool {
    let start = (y / 16) * mb_cols;
    let end = (start + h.div_ceil(16) * mb_cols).min(mb_dirty.len());
    start < end && mb_dirty[start..end].iter().any(|&x| x != 0)
}

fn return_buf(ret: &mpsc::Sender<Returned>, idx: usize, buf: FrameBuf, lost: bool) {
    #[cfg(target_os = "macos")]
    {
        drop(buf);
        let _ = ret.send((idx, None, lost));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ret.send((idx, Some(buf), lost));
    }
}

fn encode_loop(
    stripes_in: Vec<Stripe>,
    rx: mpsc::Receiver<Job>,
    ret: mpsc::Sender<Returned>,
    hub: Arc<Hub>,
    crf: f32,
    po_crf: f32,
) {
    let epoch = Instant::now();
    let mut frame_id: u32 = 0;
    let n = stripes_in.len();
    let debug_stripes = std::env::var("VOXL_DEBUG_STRIPES").is_ok();
    // Geometry and paint-over bookkeeping stay here; encoders move to their workers.
    let mut stripes: Vec<(usize, usize, bool)> =
        stripes_in.iter().map(|s| (s.y, s.h, false)).collect();
    let (done_tx, done_rx) = mpsc::channel::<StripeResult>();
    let workers: Vec<(mpsc::Sender<StripeJob>, std::thread::JoinHandle<()>)> = stripes_in
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let (tx, rx) = mpsc::channel();
            let done = done_tx.clone();
            let hub = hub.clone();
            let h = std::thread::Builder::new()
                .name(format!("enc-{i}"))
                .spawn(move || stripe_worker(i, s, rx, done, debug_stripes, hub))
                .unwrap();
            (tx, h)
        })
        .collect();
    while let Ok(job) = rx.recv() {
        let t0 = Instant::now();
        let mb_cols = frame_width(&job.buf).div_ceil(16);
        let stripe_dirty = |y: usize, h: usize| -> bool {
            if let Some(d) = job.mb_dirty.as_deref() {
                stripe_has_dirty(y, h, mb_cols, d)
            } else {
                job.band
                    .is_some_and(|b| (b.y0 as usize) < y + h && (b.y1 as usize) > y)
            }
        };
        let selected: Vec<bool> = stripes
            .iter()
            .map(|&(y, h, touched)| {
                job.force_idr || (job.paintover && touched) || stripe_dirty(y, h)
            })
            .collect();
        if !selected.iter().any(|&x| x) {
            return_buf(&ret, job.idx, job.buf, false);
            continue;
        }
        let target = hub.target_kbps.load(Ordering::Relaxed);
        let rate = hub.frame_rate.load(Ordering::Relaxed);
        let want_crf = if job.paintover { po_crf } else { crf };
        // Each stripe may use up to twice its area share of the budget; the delay-based
        // controller reins the total in if several stripes move at once.
        let share = ((target as u64 * 2) / n as u64).max(target as u64 / n as u64 + 1) as u32;
        // A hardware encoder's rate is an average rather than a ceiling, so twice the target
        // would settle at twice the link.
        let hardware = hub.hardware_stripes.load(Ordering::Relaxed) > 0;
        let share = if hardware { share.min(target) } else { share };
        let ts = job.captured_at.duration_since(epoch).as_millis() as i64;
        // Persistent per-stripe workers keep each encoder's state warm in one core's cache.
        let buf_ptr = SendPtr(&job.buf as *const FrameBuf);
        let mut pending = 0;
        for (i, &on) in selected.iter().enumerate() {
            if on {
                let cap = if job.paintover {
                    share.saturating_mul(2)
                } else {
                    share
                };
                let _ = workers[i].0.send(StripeJob {
                    buf: buf_ptr,
                    ts,
                    force_idr: job.force_idr,
                    paintover: job.paintover,
                    crf: want_crf,
                    cap,
                    rate,
                    mb_dirty: job.mb_dirty.clone(),
                    mb_cols,
                });
                pending += 1;
            }
        }
        let mut results: Vec<Option<(bool, Vec<u8>)>> = (0..n).map(|_| None).collect();
        for _ in 0..pending {
            if let Ok((i, r)) = done_rx.recv() {
                results[i] = r;
            }
        }
        let lost = hardware
            && selected
                .iter()
                .zip(&results)
                .any(|(&on, r)| on && r.is_none());
        return_buf(&ret, job.idx, job.buf, lost);
        for (y, h, touched) in stripes.iter_mut() {
            if job.paintover_final {
                *touched = false;
            }
            if stripe_dirty(*y, *h) {
                *touched = true;
            }
        }
        let parts: Vec<(usize, bool, Vec<u8>)> = results
            .into_iter()
            .enumerate()
            .filter_map(|(i, r)| r.map(|(k, o)| (i, k, o)))
            .collect();
        let all_key = parts.len() == n && parts.iter().all(|p| p.1);
        if hardware && job.force_idr && !all_key {
            hub.retry_keyframe();
        }
        if parts.is_empty() {
            continue;
        }
        let enc_us = t0.elapsed().as_micros() as u64;
        let total: usize = parts.iter().map(|p| p.2.len()).sum();
        hub.stats.encode_us.fetch_add(enc_us, Ordering::Relaxed);
        hub.stats.encoded.fetch_add(1, Ordering::Relaxed);
        hub.stats.bytes.fetch_add(total as u64, Ordering::Relaxed);
        if all_key {
            hub.stats.keyframes.fetch_add(1, Ordering::Relaxed);
        }
        frame_id = frame_id.wrapping_add(1);
        // Server-side pipeline latency (capture -> sent) in 1/10 ms, for client stats.
        let mut pipe = (job.captured_at.elapsed().as_micros() / 100).min(u32::MAX as u128) as u32;
        if job.marker_ms >= 0 {
            // Debug: wall-clock send time instead of pipeline latency.
            pipe = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u32;
        }
        let nparts = parts.len() as u8;
        let msgs: Vec<Bytes> = parts
            .into_iter()
            .map(|(i, key, mut out)| {
                // type, flags, frame id, pipe, stripe, stripe count, parts in frame, reserved, y
                out[0] = 0x01;
                out[1] = (key as u8) | if job.paintover { 2 } else { 0 };
                out[2..6].copy_from_slice(&frame_id.to_be_bytes());
                out[6..10].copy_from_slice(&pipe.to_be_bytes());
                out[10] = i as u8;
                out[11] = n as u8;
                out[12] = nparts;
                out[13] = 0;
                out[14..16].copy_from_slice(&(stripes[i].0 as u16).to_be_bytes());
                Bytes::from(out)
            })
            .collect();
        let now = Instant::now();
        for c in hub.video_clients() {
            if !c.started.load(Ordering::Relaxed) {
                if !all_key {
                    continue;
                }
                c.started.store(true, Ordering::Relaxed);
                c.inflight.lock().clear();
            }
            {
                let mut q = c.inflight.lock();
                if q.len() > 600 {
                    log::warn!("client {} hopelessly behind; dropping", c.id);
                    drop(q);
                    c.send(Out::Text("{\"t\":\"close\"}".into()));
                    continue;
                }
                q.push_back(Inflight {
                    id: frame_id,
                    sent: now,
                    bytes: total,
                });
            }
            for m in &msgs {
                c.send(Out::Bin(m.clone()));
            }
        }
        hub.stats.send_lat_us.fetch_add(
            job.captured_at.elapsed().as_micros() as u64,
            Ordering::Relaxed,
        );
        if job.marker_ms >= 0 {
            log::info!(
                "marker sent age {} ms (encode {} us)",
                marker_age(job.marker_ms),
                enc_us
            );
        }
    }
}

/// Debug: decode the bench loadgen marker at (300,150) and log its age.
/// CPU time this thread has used, in microseconds.
#[cfg(unix)]
fn thread_cpu_us() -> i64 {
    use nix::time::{clock_gettime, ClockId};
    clock_gettime(ClockId::CLOCK_THREAD_CPUTIME_ID)
        .map(|t| t.tv_sec() * 1_000_000 + t.tv_nsec() / 1000)
        .unwrap_or(0)
}

#[cfg(windows)]
fn thread_cpu_us() -> i64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let (mut c, mut e, mut k, mut u) = Default::default();
    let ft = |f: FILETIME| ((f.dwHighDateTime as i64) << 32 | f.dwLowDateTime as i64) / 10;
    match unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) } {
        Ok(()) => ft(k) + ft(u),
        Err(_) => 0,
    }
}

fn marker_probe(buf: &[u8], stride: usize, what: &str) -> i64 {
    let mut v: u64 = 0;
    let (mx, my) = std::env::var("VOXL_DEBUG_MARKER")
        .ok()
        .and_then(|s| {
            s.split_once(',')
                .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
        })
        .unwrap_or((300, 150));
    for b in 0..40 {
        let x = mx + (b % 20) * 24 + 12;
        let y = my + (b / 20) * 24 + 12;
        let i = y * stride + x * 4;
        if buf[i + 2] > 128 {
            v |= 1 << b;
        }
    }
    let ms = (v & 0xffffff) as i64;
    let now = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64)
        & 0xffffff;
    log::info!("marker {} frame {} age {} ms", what, v >> 24, now - ms);
    ms
}

fn marker_age(ms: i64) -> i64 {
    let now = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64)
        & 0xffffff;
    now - ms
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captures of a screen changing `source` times a second for ten seconds: how many, and
    /// the longest a change was held back (ms) before it or a newer one was sent.
    fn paced(pacer: &mut Pacer, source: f64) -> (usize, f64) {
        let start = Instant::now();
        let at = |s: f64| start + Duration::from_secs_f64(s);
        let (mut sent, mut held, mut free) = (0, 0f64, 0f64);
        let mut change = 0;
        while (change as f64) / source < 10.0 {
            let changed = change as f64 / source;
            let mut t = changed.max(free);
            while let Some(rem) = pacer.wait(at(t)) {
                t += rem.as_secs_f64();
            }
            held = held.max((t - changed) * 1000.0);
            pacer.captured(at(t));
            (sent, free) = (sent + 1, t);
            // Only the newest change since then is left to send.
            change = ((t * source + 1e-6).floor() as usize + 1).max(change + 1);
        }
        (sent, held)
    }

    #[test]
    fn captures_keep_to_the_rate_viewers_can_use() {
        for (max, rate, source, want) in [
            (120, 120, 120.0, 1190..=1201),
            // Slack for jitter, but no more than about 2% too many.
            (120, 60, 120.0, 595..=615),
            (144, 60, 144.0, 595..=615),
            (144, 120, 144.0, 1190..=1226),
            (120, 30, 120.0, 298..=308),
            // A slower source is followed as it is.
            (120, 60, 24.0, 239..=241),
            (120, 60, 60.0, 595..=601),
        ] {
            let mut pacer = Pacer::new(max);
            pacer.set_rate(rate);
            let (sent, _) = paced(&mut pacer, source);
            assert!(want.contains(&sent), "{max}/{rate} of {source}: {sent}");
        }
    }

    #[test]
    fn a_source_near_the_rate_is_never_held_back() {
        // A 60 Hz screen's clock and a "60 fps" app's differ a little. Holding frames to an
        // exact average would add delay on every frame until a whole one is skipped.
        for source in [59.94, 60.0, 60.05, 60.5] {
            let mut pacer = Pacer::new(120);
            pacer.set_rate(60);
            let (sent, held) = paced(&mut pacer, source);
            assert!(held < 0.01, "{source}: held {held:.2} ms");
            assert!(sent as f64 >= source * 10.0 - 2.0, "{source}: {sent}");
        }
    }

    #[test]
    fn a_changed_rate_applies_at_once() {
        let mut pacer = Pacer::new(120);
        let now = Instant::now();
        assert_eq!(pacer.wait(now), None, "the first frame");
        pacer.captured(now);
        let ms = |p: &Pacer| p.wait(now).unwrap().as_secs_f64() * 1000.0;
        assert!((ms(&pacer) - 7.08).abs() < 0.1);
        pacer.set_rate(30);
        assert!((ms(&pacer) - 28.3).abs() < 0.1);
        pacer.captured(now);
        pacer.set_rate(120);
        assert!((ms(&pacer) - 7.08).abs() < 0.1);
        pacer.set_rate(500);
        assert_eq!(pacer.rate, 120);
    }

    #[test]
    fn fewer_frames_share_the_same_bitrate() {
        assert_eq!(per_frame_cap(8000, 120, 120), 8000);
        assert_eq!(per_frame_cap(8000, 120, 60), 16000);
        assert_eq!(per_frame_cap(8000, 60, 144), 8000);
        assert_eq!(per_frame_cap(8000, 0, 0), 8000);
        assert!(per_frame_cap(u32::MAX, 240, 1) as u64 * 8 <= i32::MAX as u64);
    }

    const W: usize = 1280;
    const H: usize = 768;

    /// What the screen shows in a test sequence.
    #[derive(Clone, Copy)]
    enum Scene {
        /// A window of text-like detail dragged 48 px a frame across a gradient desktop.
        Drag,
        /// Noise over the whole screen, new every frame: content that really is complex.
        Noise,
    }

    fn draw(y: &mut [u8], scene: Scene, frame: usize) {
        match scene {
            Scene::Drag => {
                let (ww, wh) = (W / 2, H / 2);
                let x0 = 48 * frame % (W - ww);
                let y0 = H / 4;
                for row in 0..H {
                    let line = &mut y[row * W..(row + 1) * W];
                    line.fill((40 + row * 120 / H) as u8);
                    if (y0..y0 + wh).contains(&row) {
                        let r = row - y0;
                        for (x, p) in line[x0..x0 + ww].iter_mut().enumerate() {
                            // Lines of "glyphs": dark strokes on white, a gap between lines.
                            let glyph =
                                ((x / 9) as u64 * 2654435761 + (r / 18) as u64 * 40503) >> 7;
                            let ink = r % 18 < 12 && (glyph >> (x % 9 + r % 18 % 6)) & 1 == 1;
                            *p = if ink { 30 } else { 235 };
                        }
                    }
                }
            }
            Scene::Noise => {
                let mut state = (frame as u64 + 1).wrapping_mul(0x9E3779B97F4A7C15);
                for p in y.iter_mut() {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *p = 64 + (state % 128) as u8;
                }
            }
        }
    }

    /// One frame as a stripe worker saw it: the CRF it handed x264 and what came back.
    struct Frame {
        crf: f32,
        e: Encoded,
        complexity: f32,
    }

    /// Encodes frames the way a stripe worker does, under a bitrate cap of `max_kbps`
    /// (0: none), with or without MotionQuality.
    struct Run {
        enc: Encoder,
        motion: MotionQuality,
        correct: bool,
        crf: f32,
        max_kbps: u32,
        applied: f32,
        y: Vec<u8>,
        n: usize,
    }

    impl Run {
        fn new(correct: bool, crf: f32, max_kbps: u32) -> Run {
            Run {
                enc: Encoder::new(&EncoderConfig {
                    width: W as u32,
                    height: H as u32,
                    fps: 60,
                    preset: "ultrafast".into(),
                    threads: 1,
                    crf,
                    max_kbps,
                    csp: Csp::I420,
                    hardware: false,
                })
                .unwrap(),
                motion: MotionQuality::default(),
                correct,
                crf,
                max_kbps,
                applied: crf,
                y: vec![0; W * H],
                n: 0,
            }
        }

        /// Encodes the next frame of `scene` as a motion frame, or the current picture
        /// again as a paint-over at `paintover_crf`.
        fn frame(&mut self, scene: Scene, paintover_crf: Option<f32>) -> Frame {
            let motion = paintover_crf.is_none();
            if motion {
                draw(&mut self.y, scene, self.n);
            }
            let c = match paintover_crf {
                Some(c) => c,
                None if self.correct => self.motion.crf(self.crf),
                None => self.crf,
            };
            if c != self.applied {
                self.enc.set_rate(c, self.max_kbps);
                self.applied = c;
            }
            let (u, v) = (vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
            let planes = Planes::I420 {
                y: &self.y,
                u: &u,
                v: &v,
                stride_y: W,
                stride_uv: W / 2,
            };
            let mut out = Vec::new();
            let e = self
                .enc
                .encode(
                    &planes,
                    self.n as i64 * 16,
                    self.n == 0,
                    None,
                    None,
                    0,
                    &mut out,
                )
                .unwrap();
            let mbs = W / 16 * H / 16;
            let size = motion.then_some(MotionSize {
                bits: out.len() * 8,
                changed: mbs,
                mbs,
                crf: self.crf,
            });
            self.motion.note(&e, c, size);
            self.n += 1;
            Frame {
                crf: c,
                complexity: self.motion.complexity,
                e,
            }
        }

        /// 40 motion frames of `scene`; returns the last 30, once rate control settled.
        fn motion(mut self, scene: Scene) -> Vec<Frame> {
            (0..40).map(|_| self.frame(scene, None)).skip(10).collect()
        }
    }

    fn mean(v: impl Iterator<Item = f32>) -> f32 {
        let (sum, n) = v.fold((0.0, 0), |(s, n), x| (s + x, n + 1));
        sum / n as f32
    }

    fn qp(f: &Frame) -> f32 {
        f.e.qp.unwrap()
    }

    #[test]
    fn dragged_window_stays_at_crf() {
        let crf = 24.0;
        let plain = mean(Run::new(false, crf, 0).motion(Scene::Drag).iter().map(qp));
        let corrected = mean(Run::new(true, crf, 0).motion(Scene::Drag).iter().map(qp));
        // The scene has to show the problem for the check below to mean anything.
        assert!(
            plain > crf + 3.0,
            "x264 coded the drag at QP {plain:.1} without the correction (CRF {crf})"
        );
        assert!(
            corrected < crf + 1.0,
            "drag frames at QP {corrected:.1} for CRF {crf}"
        );
    }

    /// Under a bitrate cap VBV raises rows within a frame, which the frame's starting QP
    /// doesn't show; the estimate must not take that for a simple frame and drop the
    /// correction.
    #[test]
    fn capped_drag_keeps_its_estimate() {
        let crf = 24.0;
        // Without a cap the complexity is exactly what x264 added to the QP.
        let plain = Run::new(false, crf, 0).motion(Scene::Drag);
        let complexity = mean(plain.iter().map(|f| qp(f) - f.crf));
        let capped = Run::new(true, crf, 20_000).motion(Scene::Drag);
        let start_qp_says = capped
            .iter()
            .map(|f| qp(f) - f.e.crf_avg)
            .fold(f32::MAX, f32::min);
        assert!(
            start_qp_says < complexity - 4.0,
            "VBV never raised rows enough to matter (lowest {start_qp_says:.1}, complexity {complexity:.1})"
        );
        let lowest = capped.iter().map(|f| f.complexity).fold(f32::MAX, f32::min);
        assert!(
            lowest > complexity - 3.0,
            "estimate fell to {lowest:.1} under the cap, complexity {complexity:.1}"
        );
    }

    /// Content that really is complex keeps x264's QP: lowering it would only spend bits.
    #[test]
    fn complex_content_is_left_alone() {
        let crf = 24.0;
        let plain = mean(Run::new(false, crf, 0).motion(Scene::Noise).iter().map(qp));
        let corrected = Run::new(true, crf, 0).motion(Scene::Noise);
        assert!(
            plain > crf + 3.0,
            "x264 didn't raise the QP for noise ({plain:.1}, CRF {crf})"
        );
        let lowered = corrected.iter().filter(|f| f.crf != crf).count();
        assert_eq!(lowered, 0, "{lowered} noise frames got a lowered CRF");
    }

    /// Once the screen goes still the paint-overs show x264 forgetting the drag, so the
    /// next motion frame isn't handed the drag's correction.
    #[test]
    fn paintovers_wind_the_correction_down() {
        let crf = 24.0;
        let mut run = Run::new(true, crf, 0);
        for _ in 0..40 {
            run.frame(Scene::Drag, None);
        }
        let during = crf - run.motion.crf(crf);
        for _ in 0..3 {
            run.frame(Scene::Drag, Some(16.0));
        }
        let after = crf - run.motion.crf(crf);
        assert!(
            after <= during / 2.0,
            "correction {after} after the paint-overs, {during} during the drag"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn dirty_row_spans_preserve_updates_across_alternating_slots() {
        let mb_cols = 4usize;
        let mb_rows = 8usize;
        let h = 120usize; // not a multiple of 16: tests tail clamping
        let mut pending = [vec![false; mb_rows], vec![false; mb_rows]];

        // Frame 1 (slot 0): rows 1 and 7 dirty -> both slots marked, slot 0 drains both.
        let mut mb1 = vec![0u8; mb_cols * mb_rows];
        mb1[mb_cols + 2] = 1;
        mb1[7 * mb_cols] = 1;
        let b1 = Band { y0: 16, y1: 120 };
        mark_dirty_rows(&mut pending[0], Some(&mb1), mb_cols, b1);
        mark_dirty_rows(&mut pending[1], Some(&mb1), mb_cols, b1);
        let mut s0 = Vec::new();
        take_dirty_spans(&mut pending[0], h, |y0, y1| s0.push((y0, y1)));
        assert_eq!(s0, vec![(16, 32), (112, 120)]);

        // Frame 2 (slot 1): row 2 dirty -> slot 1 must convert contiguous [1..=2] + [7],
        // and slot 0 must remember row 2 for frame 3.
        let mut mb2 = vec![0u8; mb_cols * mb_rows];
        mb2[2 * mb_cols + 1] = 1;
        let b2 = Band { y0: 32, y1: 48 };
        mark_dirty_rows(&mut pending[1], Some(&mb2), mb_cols, b2);
        mark_dirty_rows(&mut pending[0], Some(&mb2), mb_cols, b2);
        let mut s1 = Vec::new();
        take_dirty_spans(&mut pending[1], h, |y0, y1| s1.push((y0, y1)));
        assert_eq!(s1, vec![(16, 48), (112, 120)]);

        // Frame 3 (slot 0): band-only damage on row 4 -> slot 0 converts both row 2 and row 4.
        let b3 = Band { y0: 64, y1: 80 };
        mark_dirty_rows(&mut pending[0], None, mb_cols, b3);
        mark_dirty_rows(&mut pending[1], None, mb_cols, b3);
        let mut s0_next = Vec::new();
        take_dirty_spans(&mut pending[0], h, |y0, y1| s0_next.push((y0, y1)));
        assert_eq!(s0_next, vec![(32, 48), (64, 80)]);
    }
}

/// Viewers recover from a hardware encoder that drops frames, fails or gives up: the real
/// encode loop, stripe workers and hub, a fake hardware encoder, and viewers that follow
/// what they could decode.
#[cfg(all(test, not(target_os = "macos")))]
mod recovery {
    use super::*;
    use crate::encoder::fake::{self, Act, Act::*};
    use tokio::sync::mpsc::UnboundedReceiver;

    const W: usize = 64;
    /// Height of a stripe.
    const SH: usize = 32;

    /// What a viewer shows of one stripe.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Shown {
        Nothing,
        Hardware(fake::Frame),
        X264,
    }

    /// A viewer that panics when it is sent something it can't decode.
    struct Viewer {
        client: Arc<crate::hub::Client>,
        rx: UnboundedReceiver<Out>,
        shown: Vec<Shown>,
        last_id: u32,
        /// Streams started over (`hello`), which end a recording.
        restarts: usize,
        /// Slices in the last part that x264 encoded: its thread count.
        slices: usize,
    }

    impl Viewer {
        /// Asks for a keyframe, as after a decoder error.
        fn ask(&mut self) {
            self.watch();
            self.shown.fill(Shown::Nothing);
            self.client.started.store(false, Ordering::Relaxed);
            self.client.needs_keyframe.store(true, Ordering::Relaxed);
        }

        /// Takes in what was sent since the last call.
        fn watch(&mut self) {
            while let Ok(m) = self.rx.try_recv() {
                match m {
                    Out::Text(_) => {
                        self.restarts += 1;
                        self.shown.fill(Shown::Nothing);
                    }
                    Out::Bin(b) => self.decode(&b),
                }
            }
        }

        fn decode(&mut self, b: &[u8]) {
            let id = u32::from_be_bytes(b[2..6].try_into().unwrap());
            if id > self.last_id + 1 {
                // It missed a frame, so it can't go on from what it has.
                self.shown.fill(Shown::Nothing);
            }
            self.last_id = id;
            let (key, data) = (b[1] & 1 == 1, &b[HDR..]);
            let shown = &mut self.shown[b[10] as usize];
            *shown = if let Some(f) = fake::Frame::parse(data) {
                assert_eq!(key, f.reference.is_none());
                if let Some(r) = f.reference {
                    assert!(
                        matches!(*shown, Shown::Hardware(have) if have.n == r),
                        "sent {f:?} with {shown:?} on screen"
                    );
                }
                Shown::Hardware(f)
            } else {
                let nals: Vec<u8> = data
                    .windows(4)
                    .filter(|w| w[..3] == [0, 0, 1])
                    .map(|w| w[3] & 0x1f)
                    .collect();
                assert_eq!(key, nals.contains(&7) && nals.contains(&5));
                assert!(
                    key || *shown == Shown::X264,
                    "sent an x264 delta with {shown:?} on screen"
                );
                self.slices = nals.iter().filter(|n| matches!(n, 1 | 5)).count();
                Shown::X264
            };
        }

        /// The luma each stripe shows, of what the hardware encoded.
        fn luma(&self) -> Vec<Option<u8>> {
            let luma = |s: &Shown| match s {
                Shown::Hardware(f) => Some(f.luma),
                _ => None,
            };
            self.shown.iter().map(luma).collect()
        }
    }

    /// A stripe at row `y` whose hardware encoder follows `script`.
    fn stripe(y: usize, w: usize, h: usize, fps: u32, script: &[Act]) -> Stripe {
        let cfg = EncoderConfig {
            width: w as u32,
            height: h as u32,
            fps,
            preset: "ultrafast".into(),
            threads: 1,
            crf: 24.0,
            max_kbps: 8000,
            csp: Csp::I420,
            hardware: true,
        };
        fake::script(script);
        Stripe {
            y,
            h,
            enc: Encoder::new(&cfg).unwrap(),
            cfg,
            max_threads: 1,
            applied_kbps: 0,
            applied_crf: -1.0,
        }
    }

    /// The encode loop with a screen of stripes, driven a frame at a time.
    struct Rig {
        hub: Arc<Hub>,
        jobs: mpsc::SyncSender<Job>,
        ret: mpsc::Receiver<Returned>,
        encode: std::thread::JoinHandle<()>,
        buf: Option<FrameBuf>,
        stripes: usize,
        stripe_h: usize,
        /// Luma of the last change.
        luma: u8,
        /// Keyframes asked of the encoder.
        idrs: usize,
    }

    impl Rig {
        /// One stripe per script, encoded in hardware.
        fn new(scripts: &[&[Act]]) -> Rig {
            Rig::with(scripts, W, SH, 60, 1)
        }

        fn with(scripts: &[&[Act]], w: usize, h: usize, fps: u32, max_threads: u32) -> Rig {
            let stripe = |(i, script): (usize, &&[Act])| Stripe {
                max_threads,
                ..stripe(i * h, w, h, fps, script)
            };
            Rig::start(scripts.iter().enumerate().map(stripe).collect(), w, h)
        }

        fn start(stripes: Vec<Stripe>, w: usize, h: usize) -> Rig {
            let hub = Hub::new();
            hub.target_kbps.store(8000, Ordering::Relaxed);
            let hardware = stripes.iter().filter(|s| s.enc.is_hardware()).count();
            hub.hardware_stripes
                .store(hardware as u32, Ordering::Relaxed);
            let (jobs, rx) = mpsc::sync_channel(1);
            let (tx, ret) = mpsc::channel();
            let (hub2, n) = (hub.clone(), stripes.len());
            let encode = std::thread::spawn(move || encode_loop(stripes, rx, tx, hub2, 24.0, 16.0));
            Rig {
                hub,
                jobs,
                ret,
                encode,
                buf: Some(Box::new(I420::new(w, h * n))),
                stripes: n,
                stripe_h: h,
                luma: 0,
                idrs: 0,
            }
        }

        fn viewer(&self) -> Viewer {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let client = self.hub.add_client(tx);
            client.video.store(true, Ordering::Relaxed);
            Viewer {
                client,
                rx,
                shown: vec![Shown::Nothing; self.stripes],
                last_id: 0,
                restarts: 0,
                slices: 0,
            }
        }

        /// Hands the encode loop a job and waits until it is through with it. Returns
        /// whether a stripe had no output.
        fn job(&mut self, dirty: Option<Vec<u8>>, force_idr: bool, paintover: bool) -> bool {
            let mut run = |mb_dirty, force_idr, paintover| {
                let job = Job {
                    buf: self.buf.take().unwrap(),
                    idx: 0,
                    force_idr,
                    paintover,
                    paintover_final: paintover,
                    band: None,
                    mb_dirty,
                    captured_at: Instant::now(),
                    marker_ms: -1,
                };
                self.jobs.send(job).unwrap();
                let (_, buf, lost) = self.ret.recv().unwrap();
                self.buf = buf;
                lost
            };
            let lost = run(dirty.map(Arc::new), force_idr, paintover);
            // The buffer comes back before the frame goes out. A job that changes nothing
            // comes back once the one before it is done.
            run(None, false, false);
            lost
        }

        /// Changes `stripes` on screen; returns the changed macroblocks.
        fn draw(&mut self, stripes: &[usize]) -> Vec<u8> {
            self.luma += 1;
            let buf = self.buf.as_mut().unwrap();
            let len = buf.width * self.stripe_h;
            let mbs = len / 256;
            let mut dirty = vec![0; buf.y.len() / 256];
            for &i in stripes {
                buf.y[i * len..][..len].fill(self.luma);
                dirty[i * mbs..][..mbs].fill(1);
            }
            dirty
        }

        /// Captures the screen as the capture loop does: a keyframe if a viewer needs one.
        fn capture(&mut self, dirty: Vec<u8>, paintover: bool) -> bool {
            let clients = self.hub.video_clients();
            let key = clients
                .iter()
                .any(|c| c.needs_keyframe.swap(false, Ordering::Relaxed));
            for c in &clients {
                c.needs_keyframe.store(false, Ordering::Relaxed);
            }
            self.idrs += key as usize;
            self.job((!key).then_some(dirty), key, paintover && !key)
        }

        /// A frame in which `stripes` changed.
        fn motion(&mut self, stripes: &[usize]) -> bool {
            let dirty = self.draw(stripes);
            self.capture(dirty, false)
        }

        /// The last paint-over of a screen that went still.
        fn paintover(&mut self) -> bool {
            let blocks = self.buf.as_ref().unwrap().y.len() / 256;
            self.capture(vec![1; blocks], true)
        }

        /// A delta frame captured before the encoder's last outcome was known.
        fn queued(&mut self, stripes: &[usize]) {
            let dirty = self.draw(stripes);
            self.job(Some(dirty), false, false);
        }

        fn wants_keyframe(&self) -> bool {
            let needs = |c: &Arc<crate::hub::Client>| c.needs_keyframe.load(Ordering::Relaxed);
            self.hub.video_clients().iter().any(needs)
        }

        fn hardware(&self) -> u32 {
            self.hub.hardware_stripes.load(Ordering::Relaxed)
        }

        fn stop(self) {
            drop(self.jobs);
            self.encode.join().unwrap();
        }
    }

    #[test]
    fn new_viewer_gets_a_keyframe_the_encoder_dropped_at_first() {
        for lost in [Drop, Delta] {
            let mut rig = Rig::new(&[&[Good, lost, lost]]);
            let mut first = rig.viewer();
            rig.motion(&[0]);
            let mut late = rig.viewer();
            for _ in 0..2 {
                rig.motion(&[0]);
                first.watch();
                late.watch();
                assert_eq!(late.luma(), [None]);
                assert!(rig.wants_keyframe());
            }
            rig.motion(&[0]);
            first.watch();
            late.watch();
            assert_eq!(late.luma(), [Some(rig.luma)]);
            assert_eq!(first.luma(), [Some(rig.luma)]);
            assert!(!rig.wants_keyframe());
            assert_eq!((rig.idrs, rig.hardware()), (4, 1));
            rig.stop();
        }
    }

    #[test]
    fn viewer_that_asks_again_gets_a_keyframe_while_others_watch() {
        // The other stripe's keyframe comes through, which isn't enough to start on.
        let mut rig = Rig::new(&[&[Good, Good, Drop], &[]]);
        let (mut a, mut b) = (rig.viewer(), rig.viewer());
        rig.motion(&[0, 1]);
        rig.motion(&[0]);
        b.ask();
        rig.motion(&[0, 1]);
        a.watch();
        b.watch();
        assert_eq!(a.luma(), [Some(2), Some(3)]);
        assert_eq!(b.luma(), [None, None]);
        rig.motion(&[1]);
        a.watch();
        b.watch();
        assert_eq!(a.luma(), [Some(3), Some(4)]);
        assert_eq!(b.luma(), a.luma());
        assert_eq!((rig.idrs, rig.hardware()), (3, 2));
        rig.stop();
    }

    #[test]
    fn dropped_change_arrives_once_the_screen_is_still() {
        let mut rig = Rig::new(&[&[Good, Drop, Drop], &[]]);
        let mut v = rig.viewer();
        rig.motion(&[0, 1]);
        assert!(rig.motion(&[0]));
        v.watch();
        assert_eq!(v.luma(), [Some(1), Some(1)]);
        // The last paint-over is dropped too: the capture loop is told, and sends another.
        assert!(rig.paintover());
        assert!(!rig.paintover());
        v.watch();
        assert_eq!(v.luma(), [Some(2), Some(1)]);
        assert_eq!((rig.idrs, rig.hardware()), (1, 2));
        rig.stop();
    }

    #[test]
    fn one_failure_costs_a_keyframe_but_not_the_encoder() {
        let mut rig = Rig::new(&[&[Good, Fail]]);
        let (mut a, mut b) = (rig.viewer(), rig.viewer());
        rig.motion(&[0]);
        rig.motion(&[0]);
        // Already captured when the encoder failed, and built on the frame it lost.
        rig.queued(&[0]);
        a.watch();
        assert_eq!(a.luma(), [Some(1)]);
        for _ in 0..3 {
            rig.motion(&[0]);
        }
        for v in [&mut a, &mut b] {
            v.watch();
            assert_eq!(v.luma(), [Some(rig.luma)]);
        }
        assert_eq!((rig.idrs, rig.hardware()), (2, 1));
        rig.stop();
    }

    /// The encoder was just replaced: checks that every viewer goes on with the new one.
    fn check_viewers(rig: &mut Rig, viewers: &mut [Viewer], restarts: usize) {
        // This one was captured before that.
        rig.queued(&[0]);
        rig.motion(&[0]);
        rig.motion(&[0]);
        for v in viewers {
            v.watch();
            match rig.hardware() {
                0 => assert_eq!(v.shown, [Shown::X264]),
                _ => assert_eq!(v.luma(), [Some(rig.luma)]),
            }
            assert_eq!(v.restarts, restarts);
        }
        assert!(!rig.wants_keyframe());
    }

    #[test]
    fn lost_session_is_reopened_and_the_second_time_x264_takes_over() {
        for lost in [[Fail, Fail, Fail], [Fail, Drop, Delta]] {
            // After a loss, `check_viewers` sees three good frames.
            let script = [&[Good][..], &lost, &[Good; 3], &lost].concat();
            let mut rig = Rig::new(&[&script]);
            let mut viewers = [rig.viewer(), rig.viewer()];
            rig.motion(&[0]);
            for (restarts, hardware) in [(1, 1), (2, 0)] {
                let idrs = rig.idrs;
                for _ in lost {
                    assert_eq!(rig.hardware(), 1);
                    rig.motion(&[0]);
                }
                // One keyframe asked for after each failure, no more.
                assert_eq!(rig.idrs - idrs, 2);
                assert_eq!(rig.hardware(), hardware);
                check_viewers(&mut rig, &mut viewers, restarts);
            }
            rig.stop();
        }
    }

    #[test]
    fn x264_takes_over_when_no_session_opens() {
        let mut rig = Rig::new(&[&[Good, Fail, Fail, Fail, Gone]]);
        let mut viewers = [rig.viewer(), rig.viewer()];
        for _ in 0..4 {
            assert_eq!(rig.hardware(), 1);
            rig.motion(&[0]);
        }
        assert_eq!(rig.hardware(), 0);
        check_viewers(&mut rig, &mut viewers, 1);
        rig.stop();
    }

    #[test]
    fn encoder_is_replaced_when_only_deltas_get_through() {
        let mut rig = Rig::new(&[&[Good, Drop, Good, Drop, Good, Drop]]);
        let mut viewers = [rig.viewer(), rig.viewer()];
        rig.motion(&[0]);
        viewers[1].ask();
        rig.motion(&[0]);
        for _ in 0..2 {
            std::thread::sleep(HardwareFailures::MISSING / 2);
            rig.queued(&[0]);
            viewers[0].watch();
            assert_eq!(viewers[0].luma(), [Some(rig.luma)]);
            assert_eq!(viewers[0].restarts, 0);
            rig.motion(&[0]);
        }
        assert_eq!(rig.hardware(), 1);
        check_viewers(&mut rig, &mut viewers, 1);
        rig.stop();
    }

    #[test]
    fn encoder_is_replaced_when_only_keyframes_get_through() {
        let mut rig = Rig::new(&[&[Good, Fail, Good, Fail, Good, Fail]]);
        let mut viewers = [rig.viewer(), rig.viewer()];
        for _ in 0..6 {
            rig.motion(&[0]);
        }
        check_viewers(&mut rig, &mut viewers, 1);
        rig.stop();
    }

    #[test]
    fn x264_takes_over_the_failing_stripe_only() {
        let mut rig = Rig::new(&[&[], &[&[Good][..], &[Fail; 6]].concat(), &[]]);
        let (mut a, mut b) = (rig.viewer(), rig.viewer());
        for _ in 0..7 {
            assert_eq!(rig.hardware(), 3);
            rig.motion(&[1]);
        }
        assert_eq!(rig.hardware(), 2);
        // A frame without the failed stripe, then one that is x264's first.
        rig.queued(&[0]);
        rig.queued(&[1, 2]);
        rig.motion(&[0, 1, 2]);
        rig.motion(&[1, 2]);
        for v in [&mut a, &mut b] {
            v.watch();
            assert_eq!(v.luma(), [Some(rig.luma - 1), None, Some(rig.luma)]);
            assert_eq!(v.shown[1], Shown::X264);
        }
        assert_eq!(rig.idrs, 7);
        rig.stop();
    }

    #[test]
    fn viewer_who_joins_after_the_fallback_starts_on_x264() {
        let mut rig = Rig::new(&[&[&[Good][..], &[Fail; 6]].concat()]);
        let gone = rig.viewer();
        rig.motion(&[0]);
        rig.hub.remove_client(gone.client.id);
        for _ in 0..6 {
            rig.motion(&[0]);
        }
        assert_eq!((rig.idrs, rig.hardware()), (1, 0));
        let mut v = rig.viewer();
        rig.motion(&[0]);
        rig.motion(&[0]);
        v.watch();
        assert_eq!(v.shown, [Shown::X264]);
        assert_eq!(rig.idrs, 2);
        rig.stop();
    }

    #[test]
    fn encoder_that_drops_everything_is_replaced() {
        let drops = HardwareFailures::MIN_DROPPED;
        let mut script = vec![Good];
        script.resize(1 + drops as usize, Drop);
        let mut rig = Rig::new(&[&script]);
        let mut viewers = [rig.viewer()];
        rig.motion(&[0]);
        for _ in 0..drops {
            rig.motion(&[0]);
            std::thread::sleep(HardwareFailures::DROPPING / (drops - 1));
        }
        assert_eq!(rig.idrs, 1);
        check_viewers(&mut rig, &mut viewers, 1);
        rig.stop();
    }

    #[test]
    fn drops_count_once_they_last() {
        let mut f = HardwareFailures::default();
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        // A busy moment at 60 fps, then output again.
        assert!((0..60).all(|i| !f.note_output(true, at(i * 16))));
        assert!(!f.note_output(false, at(960)));
        // Few frames, as on a still screen, but nothing comes out.
        assert!((0..4).all(|i| !f.note_output(true, at(1000 + i * 250))));
        assert!(f.note_output(true, at(2000)));
    }

    fn error() -> Result<Encoded, String> {
        Err(String::new())
    }

    fn output(keyframe: bool) -> Result<Encoded, String> {
        Ok(Encoded {
            keyframe,
            ..Default::default()
        })
    }

    #[test]
    fn missed_keyframes_count_once_they_last() {
        let mut f = HardwareFailures::default();
        let mut now = Instant::now();
        let frame = Duration::from_millis(20);
        for _ in 0..10 {
            // 480 ms without a keyframe, then one: all is forgiven.
            for _ in 0..25 {
                assert!(!f.note(&output(false), true, now));
                assert!(!f.note(&output(false), false, now));
                now += frame;
            }
            assert!(!f.note(&output(true), true, now));
        }
        for _ in 0..25 {
            assert!(!f.note(&output(false), true, now));
            now += frame;
        }
        assert!(!f.note(&output(false), false, now));
        assert!(f.note(&output(false), true, now));
    }

    #[test]
    fn errors_count_at_once_unless_far_apart() {
        let mut f = HardwareFailures::default();
        let mut now = Instant::now();
        for _ in 0..10 {
            assert!(!f.note(&error(), false, now));
            assert!(!f.note(&error(), true, now));
            assert!(!f.note(&output(true), true, now));
            now += HardwareFailures::WINDOW;
        }
        assert!(!f.note(&error(), false, now));
        assert!(!f.note(&output(false), true, now));
        assert!(f.note(&error(), true, now));
    }

    #[test]
    fn hardware_is_reopened_once_in_ten_minutes() {
        let mut f = HardwareFailures::default();
        let mut now = Instant::now();
        for _ in 0..3 {
            for _ in 0..2 {
                assert!(!f.note(&error(), true, now));
            }
            assert!(f.note(&error(), true, now));
            assert!(f.replace(now));
            // The new encoder starts with a clean slate.
            assert!(!f.note(&error(), true, now));
            now += HardwareFailures::LASTED;
        }
        assert!(f.replace(now));
        now += HardwareFailures::LASTED - Duration::from_secs(1);
        assert!(!f.replace(now));
    }

    /// Shows noise, which takes x264 well over a budget of 1 ms, until it fans out from one
    /// thread to four.
    fn check_fan_out(mut rig: Rig, v: &mut Viewer) {
        for i in 0..60 {
            let mut noise = i + 1u32;
            for p in &mut rig.buf.as_mut().unwrap().y {
                noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                *p = (noise >> 24) as u8;
            }
            rig.capture(vec![1; 1280 * 768 / 256], false);
            v.watch();
            assert_eq!(v.shown, [Shown::X264]);
            // It takes 20 frames over budget.
            assert!(i >= 20 || v.slices == 1);
        }
        assert_eq!(v.slices, 4);
        rig.stop();
    }

    /// Slow hardware frames don't move x264's thread governor.
    #[test]
    fn x264_fans_out_after_the_fallback() {
        let slow = [Slow(Duration::from_millis(3)); 25];
        let mut rig = Rig::with(&[&[&slow[..], &[Fail; 6]].concat()], 1280, 768, 1000, 4);
        let mut v = rig.viewer();
        for _ in 0..31 {
            assert_eq!(rig.hardware(), 1);
            rig.motion(&[0]);
        }
        assert_eq!(rig.hardware(), 0);
        check_fan_out(rig, &mut v);
    }

    #[test]
    fn x264_fans_out_where_there_is_no_hardware_encoder() {
        let mut s = stripe(0, 1280, 768, 1000, &[]);
        s.max_threads = 4;
        // What `Encoder::new` comes back with on a machine without one.
        s.enc = Encoder::new(&EncoderConfig {
            hardware: false,
            ..s.cfg.clone()
        })
        .unwrap();
        let rig = Rig::start(vec![s], 1280, 768);
        let mut v = rig.viewer();
        check_fan_out(rig, &mut v);
    }

    /// The capture loop's part: a change the encoder drops, paint-overs and all, on a
    /// screen that then stays still. Paints the root window of `DISPLAY`, so on a spare one:
    /// xvfb-run cargo test still_screen_catches_up -- --ignored
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn still_screen_catches_up() {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::*;
        let (x, screen) = x11rb::connect(None).unwrap();
        let root = x.setup().roots[screen].root;
        let gc = x.generate_id().unwrap();
        x.create_gc(gc, root, &CreateGCAux::new()).unwrap();
        let paint = |gray: u32| {
            let gray = ChangeGCAux::new().foreground(gray * 0x10101);
            x.change_gc(gc, &gray).unwrap();
            let all = Rectangle {
                x: 0,
                y: 0,
                width: 8192,
                height: 8192,
            };
            x.poly_fill_rectangle(root, gc, &[all]).unwrap();
            x.flush().unwrap();
        };
        paint(60);

        // The first keyframe and its three paint-overs, then a change and all of its own.
        fake::script(&[&[Good; 4][..], &[Drop; 8]].concat());
        let hub = Hub::new();
        let cfg = VideoConfig {
            backend: crate::backend::Backend::X11 {
                display: std::env::var("DISPLAY").ok(),
            },
            fps: 60,
            preset: "ultrafast".into(),
            threads: 1,
            convert_threads: 1,
            crf: 24.0,
            max_kbps: 8000,
            paintover_crf: 16.0,
            paintover_burst: 3,
            paintover_delay_ms: 150,
            min_kbps: 1000,
            coalesce: Duration::ZERO,
            stripes: 1,
            adaptive_threads: false,
            hardware: true,
        };
        spawn(cfg, hub.clone(), None).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let client = hub.add_client(tx);
        client.video.store(true, Ordering::Relaxed);
        hub.wake();
        let mut v = Viewer {
            client,
            rx,
            shown: vec![Shown::Nothing],
            last_id: 0,
            restarts: 0,
            slices: 0,
        };
        let mut wait = |ms| {
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
                v.watch();
                v.client.on_ack(v.last_id);
            }
            v.luma()[0].unwrap()
        };
        let captured = || hub.stats.captured.load(Ordering::Relaxed);
        let first = wait(1000);
        let before = captured();
        assert_eq!(before, 4);
        paint(200);
        assert_eq!(wait(300), first);
        assert!(wait(1500) > first);
        // Eight frames dropped, one shown, and nothing more to send.
        assert_eq!(captured() - before, 9);
        assert_eq!(hub.hardware_stripes.load(Ordering::Relaxed), 1);
    }
}
