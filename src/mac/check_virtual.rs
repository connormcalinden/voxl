//! `voxl --check-virtual-display`: adds a virtual display to this Mac the way the host does,
//! captures it, resizes it and removes it, and checks that the real displays never changed.
//! It needs no viewer or running host, and leaves one that is running alone.
//!
//! The display belongs to a helper process, and macOS removes it when that ends. So it goes
//! away however the helper ends: a panic, an Objective-C exception, a call that never returns
//! (this process then kills it), or this process being killed (the helper sees its input
//! close). The lists before and after come from new processes too, as those can't hold a
//! stale idea of the displays.

use super::ffi::*;
use super::stream::{self, OutputType};
use super::virtual_display::{Spec, VirtualDisplay};
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Tells a helper process what it is for.
const ROLE: &str = "VOXL_CHECK_VIRTUAL_DISPLAY";
/// Counted from the start: when the helper with the display is killed, and when the check
/// gives up on the displays being as before.
const HELPER_LIMIT: Duration = Duration::from_secs(20);
const LIMIT: Duration = Duration::from_secs(28);
/// How long listing the displays may take.
const LIST_LIMIT: Duration = Duration::from_secs(3);
/// How long macOS may take to arrange the displays after a change, and how long the result
/// has to last.
const SETTLE: Duration = Duration::from_secs(3);
const STABLE: Duration = Duration::from_millis(300);

/// The display as created, and what it's resized to: another shape, then a plain one.
const FIRST: Spec = Spec {
    points: (1280, 800),
    hidpi: true,
    hz: 60,
};
const RESIZES: [Spec; 2] = [
    Spec {
        points: (1514, 946),
        hidpi: true,
        hz: 60,
    },
    Spec {
        points: (900, 1100),
        hidpi: false,
        hz: 60,
    },
];

/// Exit codes: the check failed but the displays are as before, or they are not.
const FAILED: i32 = 1;
const DISPLAYS_CHANGED: i32 = 2;
/// What's said at the end when the helper has already told what went wrong.
const STEP_FAILED: &str = "a step above failed";

/// The signal that asked this process to stop, if any.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" {
    fn CGGetOnlineDisplayList(max: u32, ids: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayIsActive(id: u32) -> u32;
    fn CGDisplayIsAsleep(id: u32) -> u32;
    fn CGDisplayIsBuiltin(id: u32) -> u32;
    fn CGDisplayMirrorsDisplay(id: u32) -> u32;
    fn CGDisplayRotation(id: u32) -> f64;
}

/// println!, except that a closed terminal doesn't end the check before it has cleaned up.
macro_rules! say {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// Runs the check and ends the process: 0 if all is well, else FAILED or DISPLAYS_CHANGED.
/// Has to be called on the main thread.
pub fn run() -> ! {
    let role = std::env::var(ROLE);
    if role.is_ok() {
        // A helper ends with the process that started it, even if that was killed.
        std::thread::spawn(|| {
            let _ = std::io::stdin().read(&mut [0u8; 1]);
            unsafe { libc::_exit(REPORTED) }
        });
    }
    match role.as_deref() {
        Ok("list") => {
            for d in shown() {
                say!("{}", d.line);
            }
            std::process::exit(0)
        }
        Ok("display") => helper(),
        _ => std::process::exit(check()),
    }
}

// The process the user started. It makes no display calls itself.

fn check() -> i32 {
    let start = Instant::now();
    extern "C" fn stop(signal: i32) {
        SIGNAL.store(signal, Ordering::Relaxed);
    }
    for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(s, stop as extern "C" fn(i32) as libc::sighandler_t) };
    }
    say!("This check adds a virtual display to this Mac for a few seconds, resizes it twice and removes it.");
    say!("Your screen may flicker, and the pointer can leave its edge while the display is there.");
    say!("Your own displays should stay as they are. It takes at most 30 seconds; Ctrl-C stops it safely.");
    let before = match list(LIST_LIMIT) {
        Ok(l) => l,
        Err(e) => {
            say!(
                "Virtual display check failed: can't list the displays: {e}. No display was added."
            );
            return FAILED;
        }
    };
    say!("Displays before:");
    print_list(&before);

    let result = run_helper(start);
    let ended = Instant::now();
    if let Err(e) = result.as_ref().map_err(String::as_str) {
        if e != STEP_FAILED {
            say!("  FAILED: {e}");
        }
    }
    say!("Checking that your displays are as before.");
    let mut after = Err("not listed yet".to_string());
    loop {
        let left = LIMIT.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        // A list that couldn't be read says nothing: keep what an earlier one said.
        let l = list(LIST_LIMIT.min(left));
        if l.is_ok() || after.is_err() {
            after = l;
        }
        if after.as_ref() == Ok(&before) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let restored = after.as_ref() == Ok(&before);
    if restored {
        say!(
            "  Same displays, sizes, positions and main display, {} ms after the last step.",
            ended.elapsed().as_millis()
        );
    } else {
        match &after {
            Ok(l) => {
                say!("  NOT as before. Displays now:");
                print_list(l);
            }
            Err(e) => say!("  Can't tell: {e}"),
        }
        say!("  If you didn't plug in, unplug or rearrange a display just now, compare System Settings > Displays.");
        say!("  A virtual display that is still there goes away when you log out.");
    }
    let took = start.elapsed().as_secs_f64();
    match (&result, restored) {
        (_, false) => {
            say!("Virtual display check failed after {took:.1} s: the displays are not as before.");
            DISPLAYS_CHANGED
        }
        (Err(e), true) => {
            say!("Virtual display check failed after {took:.1} s: {e}.");
            FAILED
        }
        (Ok(true), true) => {
            say!("Virtual display check passed in {took:.1} s.");
            0
        }
        (Ok(false), true) => {
            say!("Virtual display check passed in {took:.1} s, but capturing the display was NOT tested.");
            0
        }
    }
}

/// Runs the helper that has the display, until it ends or has to be ended. Ok says whether
/// it could capture.
fn run_helper(start: Instant) -> Result<bool, String> {
    let mut child = spawn("display", Stdio::inherit())?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Err(e) => break Err(format!("can't wait for the helper process: {e}")),
            Ok(None) => {}
        }
        let signal = SIGNAL.load(Ordering::Relaxed);
        if signal != 0 {
            break Err("stopped by you".into());
        }
        if start.elapsed() > HELPER_LIMIT {
            break Err(format!(
                "the step above didn't finish within {} seconds of the start",
                HELPER_LIMIT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Does nothing if it has ended.
    let _ = child.kill();
    let _ = child.wait();
    let status = status?;
    // Ctrl-C reaches the helper as well, and it may be the first to go.
    if SIGNAL.load(Ordering::Relaxed) != 0 {
        return Err("stopped by you".into());
    }
    match (status.code(), status.signal()) {
        (Some(PASSED), _) => Ok(true),
        (Some(NO_CAPTURE), _) => Ok(false),
        (Some(REPORTED), _) => Err(STEP_FAILED.into()),
        (_, Some(s)) => Err(format!("the helper process crashed (signal {s})")),
        _ => Err(format!("the helper process ended early ({status})")),
    }
}

/// Starts this program again in a role. Its input closes when this process ends.
fn spawn(role: &str, stdout: Stdio) -> Result<Child, String> {
    let exe = std::env::current_exe().map_err(|e| format!("can't find voxl itself: {e}"))?;
    Command::new(exe)
        .arg("--check-virtual-display")
        .env(ROLE, role)
        .stdin(Stdio::piped())
        .stdout(stdout)
        .spawn()
        .map_err(|e| format!("can't start a helper process: {e}"))
}

/// The displays as a new process sees them.
fn list(limit: Duration) -> Result<Vec<String>, String> {
    let start = Instant::now();
    let mut child = spawn("list", Stdio::piped())?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Err(e) => break Err(e.to_string()),
            Ok(None) if start.elapsed() > limit => {
                break Err(format!("no answer within {} ms", limit.as_millis()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    let status = status?;
    if !status.success() {
        return Err(format!("listing the displays ended with {status}"));
    }
    // A few lines, which fit in the pipe.
    let mut text = String::new();
    child
        .stdout
        .take()
        .ok_or("no output")?
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    Ok(text.lines().map(str::to_string).collect())
}

fn print_list(lines: &[String]) {
    if lines.is_empty() {
        say!("  none");
    }
    for l in lines {
        say!("  {l}");
    }
}

// The helper process that has the display.

const PASSED: i32 = 0;
const REPORTED: i32 = 10;
const NO_CAPTURE: i32 = 11;

fn helper() -> ! {
    std::thread::spawn(|| {
        // Also where panics unwind: never leave the process up with the display.
        let r = std::panic::catch_unwind(|| objc2::rc::autoreleasepool(|_| steps()));
        let code = match r {
            Ok(Ok(true)) => PASSED,
            Ok(Ok(false)) => NO_CAPTURE,
            Ok(Err(e)) => {
                say!("  FAILED: {e}");
                REPORTED
            }
            Err(_) => REPORTED,
        };
        // Not exit(): its handlers could wait for a stuck thread.
        unsafe { libc::_exit(code) }
    });
    // The host's main thread does the same, so macOS's news arrives here as it does there.
    dispatch2::dispatch_main()
}

/// Everything done with the display. Returning removes it. Ok says whether it was captured.
fn steps() -> Result<bool, String> {
    say!("1. Looking for macOS's virtual display classes.");
    VirtualDisplay::available()?;
    say!("  Found.");

    let real = shown();
    let main = real.iter().find(|d| d.main).map(|d| d.id);
    // Without Screen Recording, trying would make macOS ask for it.
    let capture_allowed = unsafe { CGPreflightScreenCaptureAccess() };

    say!("2. Adding a display of {}.", describe(FIRST));
    let t = Instant::now();
    let mut display = VirtualDisplay::create(FIRST)?;
    let id = display.id();
    say!("  Display {id}, after {} ms.", t.elapsed().as_millis());
    if id == 0 || real.iter().any(|d| d.id == id) {
        return Err(format!("{id} can't be the ID of a new display"));
    }
    settle(id, FIRST, &real, main)?;

    say!("3. Capturing it.");
    if capture_allowed {
        capture(id, FIRST)?;
    } else {
        say!("  SKIPPED: this terminal app may not record the screen (System Settings >");
        say!("  Privacy & Security > Screen Recording). The steps after this don't need it.");
    }

    for (n, spec) in RESIZES.into_iter().enumerate() {
        say!("{}. Resizing it to {}.", n + 4, describe(spec));
        let t = Instant::now();
        display.resize(spec)?;
        say!("  Done after {} ms.", t.elapsed().as_millis());
        let was = id;
        let id = display.id();
        if id != was {
            say!("  Its ID changed from {was} to {id}: macOS sees a new display.");
        }
        settle(id, spec, &real, main)?;
        if capture_allowed {
            capture(id, spec)?;
        }
    }

    let id = display.id();
    say!("{}. Removing it.", RESIZES.len() + 4);
    let t = Instant::now();
    drop(display);
    say!("  The call took {} ms.", t.elapsed().as_millis());
    until_true(t, || {
        let now = shown();
        if now.iter().any(|d| d.id == id) {
            return Err(format!("display {id} is still there"));
        }
        unchanged(&now, &real, main)
    })?;
    Ok(capture_allowed)
}

fn describe(s: Spec) -> String {
    format!(
        "{}x{} points, {}, {} Hz",
        s.points.0,
        s.points.1,
        if s.hidpi {
            "HiDPI (2 pixels per point)"
        } else {
            "1 pixel per point"
        },
        s.hz
    )
}

fn pixels(s: Spec) -> (usize, usize) {
    let k = if s.hidpi { 2 } else { 1 };
    (s.points.0 as usize * k, s.points.1 as usize * k)
}

/// Waits until the virtual display is as asked, and the real ones as they were.
fn settle(id: u32, spec: Spec, real: &[Shown], main: Option<u32>) -> Result<(), String> {
    let r = until_true(Instant::now(), || {
        let now = shown();
        let d = now
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| format!("display {id} isn't in macOS's list"))?;
        if !d.active {
            return Err(format!("display {id} isn't active"));
        }
        if d.mirrors != 0 || now.iter().any(|o| o.mirrors == id) {
            return Err(format!("display {id} mirrors another or is mirrored"));
        }
        let points = (spec.points.0 as usize, spec.points.1 as usize);
        // Often unreadable in the process that made the display; `list` below tells then.
        let sharp = d.pixels.is_none_or(|p| p == pixels(spec));
        if d.points != points || !sharp {
            let (w, h) = pixels(spec);
            return Err(format!(
                "wanted {}x{} points and {w}x{h} pixels, got {}",
                points.0, points.1, d.line
            ));
        }
        unchanged(&now, real, main)
    })
    .and_then(|()| elsewhere(id, spec));
    match r {
        Ok(line) => {
            say!("  {line}");
            Ok(())
        }
        Err(e) => {
            // Tells a display that is wrong from a process that wasn't told.
            say!("  This process sees:");
            print_list(&shown().into_iter().map(|d| d.line).collect::<Vec<_>>());
            match list(LIST_LIMIT) {
                Ok(l) => {
                    say!("  A new process sees:");
                    print_list(&l);
                }
                Err(e) => say!("  A new process can't list them: {e}"),
            }
            Err(e)
        }
    }
}

/// Asks a new process for the display's size and sharpness, and returns what it said.
fn elsewhere(id: u32, spec: Spec) -> Result<String, String> {
    let (w, h) = pixels(spec);
    let points = format!("display {id}: {}x{} points ", spec.points.0, spec.points.1);
    let start = Instant::now();
    loop {
        let lines = list(LIST_LIMIT)?;
        let line = lines
            .into_iter()
            .find(|l| l.starts_with(&format!("display {id}:")))
            .unwrap_or_else(|| format!("no display {id}"));
        if line.starts_with(&points) && line.contains(&format!(", {w}x{h} pixels,")) {
            return Ok(line);
        }
        if start.elapsed() > SETTLE {
            return Err(format!(
                "wanted {points}and {w}x{h} pixels, but a new process sees {line}"
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The real displays and the main one, compared with how they were.
fn unchanged(now: &[Shown], real: &[Shown], main: Option<u32>) -> Result<(), String> {
    let is_main = now.iter().find(|d| d.main).map(|d| d.id);
    // Without a display before, the virtual one has to be the main one.
    if main.is_some() && is_main != main {
        return Err(format!(
            "the main display changed from {main:?} to {is_main:?}"
        ));
    }
    for r in real {
        match now.iter().find(|d| d.id == r.id) {
            Some(d) if d.line == r.line => {}
            Some(d) => return Err(format!("your {} became {}", r.line, d.line)),
            None => return Err(format!("your {} is gone", r.line)),
        }
    }
    Ok(())
}

/// Repeats a test until it has held for STABLE, for at most SETTLE. Says how long that took
/// since `since`, and what was wrong at first.
fn until_true<T>(since: Instant, mut test: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let start = Instant::now();
    let mut good: Option<Instant> = None;
    let mut wrong: Option<String> = None;
    loop {
        match test() {
            Ok(v) => {
                let g = *good.get_or_insert_with(Instant::now);
                if g.elapsed() >= STABLE {
                    let ms = (g - since).as_millis();
                    match wrong {
                        Some(e) => say!("  As it should be after {ms} ms. Before that: {e}."),
                        None => {
                            say!("  As it should be after {ms} ms, your own displays unchanged.")
                        }
                    }
                    return Ok(v);
                }
            }
            Err(e) => {
                good = None;
                if start.elapsed() > SETTLE {
                    return Err(e);
                }
                wrong = Some(e);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A display as macOS lists it now.
struct Shown {
    id: u32,
    main: bool,
    active: bool,
    mirrors: u32,
    points: (usize, usize),
    /// Unknown when macOS won't tell this process the display's mode.
    pixels: Option<(usize, usize)>,
    /// All that has to stay the same, for people and for comparing.
    line: String,
}

/// All displays, sleeping and mirroring ones included, in the order of their IDs.
fn shown() -> Vec<Shown> {
    let mut ids = [0u32; 16];
    let mut n = 0u32;
    if unsafe { CGGetOnlineDisplayList(16, ids.as_mut_ptr(), &mut n) } != 0 {
        n = 0;
    }
    let mut ids = ids[..(n as usize).min(16)].to_vec();
    ids.sort_unstable();
    ids.into_iter().map(show).collect()
}

fn show(id: u32) -> Shown {
    unsafe {
        let bounds = CGDisplayBounds(id);
        let main = CGMainDisplayID() == id;
        let active = CGDisplayIsActive(id) != 0;
        let mirrors = CGDisplayMirrorsDisplay(id);
        let points = (bounds.size.width as usize, bounds.size.height as usize);
        let mut pixels = None;
        let mut detail = "mode unknown".to_string();
        let mode = CGDisplayCopyDisplayMode(id);
        if !mode.is_null() {
            let (w, h) = (
                CGDisplayModeGetPixelWidth(mode),
                CGDisplayModeGetPixelHeight(mode),
            );
            let hz = CGDisplayModeGetRefreshRate(mode);
            pixels = Some((w, h));
            detail = format!("{w}x{h} pixels, {hz:.0} Hz");
            CGDisplayModeRelease(mode);
        }
        let mut line = format!(
            "display {id}: {}x{} points at {},{}, {detail}",
            points.0, points.1, bounds.origin.x, bounds.origin.y
        );
        let turned = CGDisplayRotation(id);
        if turned != 0.0 {
            line += &format!(", turned {turned:.0} degrees");
        }
        if CGDisplayIsBuiltin(id) != 0 {
            line += ", built in";
        }
        if main {
            line += ", main";
        }
        if mirrors != 0 {
            line += &format!(", mirrors {mirrors}");
        } else if !active && CGDisplayIsAsleep(id) == 0 {
            // One that fell asleep hasn't been changed.
            line += ", off";
        }
        Shown {
            id,
            main,
            active,
            mirrors,
            points,
            pixels,
            line,
        }
    }
}

// Capturing.

/// What a frame showed.
struct Frame {
    size: (usize, usize),
    /// Darkest, mean and brightest luma.
    luma: (u8, f64, u8),
    /// Pixels per point of the display, by ScreenCaptureKit.
    scale: Option<f64>,
}

/// Captures one frame at the display's full size, as the host's stream does.
fn capture(id: u32, spec: Spec) -> Result<(), String> {
    let (w, h) = pixels(spec);
    let start = Instant::now();
    let (tx, rx) = mpsc::channel();
    let mut refused = 0;
    let stream = loop {
        let tx = tx.clone();
        let r = stream::start(
            id,
            "check",
            &[OutputType::Screen],
            |cfg| unsafe {
                cfg.setWidth(w);
                cfg.setHeight(h);
                cfg.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
                cfg.setCaptureResolution(objc2_screen_capture_kit::SCCaptureResolutionType::Best);
            },
            move |sb, ty| {
                if let Some(f) = (ty == OutputType::Screen).then(|| frame(sb)).flatten() {
                    let _ = tx.send(f);
                }
            },
        );
        match r {
            Ok(s) => break s,
            // It can take a moment until ScreenCaptureKit knows a new display.
            Err(e) if start.elapsed() > SETTLE => return Err(format!("no capture: {e}")),
            Err(_) => refused += 1,
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let started = start.elapsed().as_millis();
    let f = rx
        .recv_timeout(SETTLE)
        .map_err(|_| "capture started, but no frame came".to_string())?;
    say!(
        "  Captured {}x{} pixels: capture started after {started} ms ({refused} tries refused), first frame after {} ms.",
        f.size.0,
        f.size.1,
        start.elapsed().as_millis()
    );
    drop(stream);
    if f.size != (w, h) {
        return Err(format!("expected a frame of {w}x{h}"));
    }
    let (low, mean, high) = f.luma;
    say!("  Brightness {low} to {high}, mean {mean:.0} (16 is black, 235 white).");
    if low == high {
        say!(
            "  NOTE: the picture is one even shade. That is right only if the desktop picture is."
        );
    }
    // The frame has the size asked for whatever the display's is, so this is what shows
    // that it was captured at full sharpness.
    let want = if spec.hidpi { 2.0 } else { 1.0 };
    match f.scale {
        Some(k) if k == want => say!("  ScreenCaptureKit says {k} pixels per point, as asked."),
        Some(k) => say!("  NOTE: ScreenCaptureKit says {k} pixels per point, expected {want}."),
        None => say!("  NOTE: ScreenCaptureKit didn't say how many pixels a point has."),
    }
    Ok(())
}

/// Reads a sample buffer, if it has a new picture.
fn frame(sb: CMSampleBufferRef) -> Option<Frame> {
    use objc2_screen_capture_kit::{SCStreamFrameInfoScaleFactor, SCStreamFrameInfoStatus};
    use std::ffi::c_void;
    const COMPLETE: f64 = 0.0;
    // SAFETY: `sb` is valid for this call; what's read from it isn't kept.
    unsafe {
        if !CMSampleBufferIsValid(sb) {
            return None;
        }
        let list = CMSampleBufferGetSampleAttachmentsArray(sb, false);
        if list.is_null() || CFArrayGetCount(list) == 0 {
            return None;
        }
        let info = CFArrayGetValueAtIndex(list, 0);
        let number = |key: *const c_void| {
            const FLOAT64: isize = 6; // kCFNumberFloat64Type
            let v = CFDictionaryGetValue(info, key);
            let mut out = 0f64;
            (!v.is_null() && CFNumberGetValue(v, FLOAT64, (&raw mut out).cast())).then_some(out)
        };
        if number(SCStreamFrameInfoStatus as *const _ as _) != Some(COMPLETE) {
            return None;
        }
        let scale = number(SCStreamFrameInfoScaleFactor as *const _ as _);
        let pb = CMSampleBufferGetImageBuffer(sb);
        if pb.is_null() || CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) != 0 {
            return None;
        }
        let (w, h) = (CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb));
        let y = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
        let stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
        let (mut low, mut high, mut sum, mut n) = (u8::MAX, 0, 0u64, 0u64);
        if !y.is_null() && stride >= w {
            for row in (0..h).step_by(8) {
                for &p in std::slice::from_raw_parts(y.add(row * stride), w) {
                    low = low.min(p);
                    high = high.max(p);
                    sum += p as u64;
                    n += 1;
                }
            }
        }
        CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
        (n > 0).then(|| Frame {
            size: (w, h),
            luma: (low, sum as f64 / n as f64, high),
            scale,
        })
    }
}
