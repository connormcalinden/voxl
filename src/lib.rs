//! voxl: low-latency desktop streaming (H.264 over WebSocket) for the browser, from an
//! X11 display on Linux or the screen of a Mac or a Windows machine.
//!
//! The `voxl` binary calls [`run`] with its command line; other programs (the Tembo CLI's
//! `tembo voxl`) embed the server the same way.

mod access;
#[cfg(any(target_os = "macos", test))]
mod annexb;
#[cfg(all(target_os = "linux", feature = "pulseaudio"))]
mod audio;
#[cfg(target_os = "linux")]
mod backend;
#[cfg(all(target_os = "linux", feature = "camera"))]
mod camera;
#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod capture_x11;
#[cfg(target_os = "linux")]
#[path = "mac/check_encoder.rs"]
mod check_encoder;
mod convert;
#[cfg(target_os = "linux")]
mod corners;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod desktop_x11;
mod diagnostics;
mod encoder;
mod exact;
mod extension;
#[cfg(target_os = "linux")]
mod file_drop;
mod files;
mod help;
mod hub;
#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod input_x11;
mod login;
mod logring;
#[cfg(target_os = "macos")]
mod mac;
mod mdns;
mod mic;
mod mp4;
#[cfg(target_os = "linux")]
mod nvenc;
#[cfg(all(target_os = "linux", feature = "portal"))]
mod portal;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod qp;
mod quic;
mod rate;
mod record;
mod redact;
#[cfg(any(target_os = "macos", test))]
mod rich;
mod rt;
#[cfg(target_os = "linux")]
mod screen;
#[cfg(target_os = "linux")]
mod screen_x11;
mod server;
mod tls;
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
mod tray;
mod video;
/// Only its decisions, for the tests: on a Mac it's mac::virtual_host.
#[cfg(all(test, not(target_os = "macos")))]
#[path = "mac/virtual_host.rs"]
mod virtual_host;
mod voice;
mod wait;
mod wake;
mod webcam;
#[cfg(windows)]
mod win;
#[cfg(target_os = "linux")]
mod xdnd;

// The macOS and Windows backends provide the same modules with the same interfaces. On
// Linux, capture, desktop, input and screen dispatch to the backend picked at startup
// (backend.rs): X11 (the *_x11 modules), or the experimental portal backend (portal/).
#[cfg(target_os = "macos")]
use mac::{audio, capture, desktop, input, screen};
#[cfg(windows)]
use win::{audio, capture, desktop, input, screen};

use std::collections::HashMap;
use std::time::Instant;

/// Parses `--key=value` / `--key value` / `--flag`; unknown options are accepted so the
/// binary can take the same argument list as the Python selkies service it replaces.
fn parse_args(args: impl IntoIterator<Item = String>) -> HashMap<String, String> {
    let mut m = HashMap::new();
    let args: Vec<String> = args.into_iter().collect();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(k) = a.strip_prefix("--") {
            if let Some((k, v)) = k.split_once('=') {
                m.insert(k.replace('_', "-"), v.to_string());
            } else if i + 1 < args.len() && !args[i + 1].starts_with("--") {
                m.insert(k.replace('_', "-"), args[i + 1].clone());
                i += 1;
            } else {
                m.insert(k.replace('_', "-"), "true".into());
            }
        }
        i += 1;
    }
    m
}

/// Selkies ranges look like "60-60"; take the upper bound.
fn range_max(v: Option<&String>, default: f64) -> f64 {
    v.and_then(|s| s.rsplit('-').next()?.trim().parse().ok())
        .unwrap_or(default)
}

/// --encoder: on Linux `nvenc`, an NVIDIA GPU's encoder, wherever it works (the default, also
/// called `auto`), else and with `x264` that; on a Mac `x264` or `videotoolbox`, its media
/// engine, which is slower to answer.
fn hardware_encoder(v: Option<&String>) -> bool {
    match v.map(|s| s.as_str()) {
        None | Some("auto") => cfg!(target_os = "linux"),
        Some("x264") => false,
        Some("videotoolbox") if cfg!(target_os = "macos") => true,
        Some("nvenc") if cfg!(target_os = "linux") => true,
        Some("nvenc") => {
            log::warn!("--encoder=nvenc is Linux only; encoding with x264");
            false
        }
        Some("videotoolbox") => {
            log::warn!("--encoder=videotoolbox is macOS only; encoding with x264");
            false
        }
        Some(other) => {
            log::warn!("unknown --encoder={other}; encoding with x264");
            false
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn encoder_starts() -> std::path::PathBuf {
    // Linux: every user's temporary directory is the same.
    #[cfg(target_os = "linux")]
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return std::path::Path::new(&dir).join("voxl-encoder-starts");
    }
    std::env::temp_dir().join("voxl-encoder-starts")
}

#[cfg(target_os = "linux")]
extern "C" fn forget_starts() {
    let _ = std::fs::remove_file(encoder_starts());
}

/// Notes a start with a hardware encoder in `file`, one time per line. True if there
/// were too many lately: voxl keeps crashing or being killed, so it should try x264.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn restarting(file: &std::path::Path, now: u64) -> bool {
    let mut starts: Vec<u64> = std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.parse().ok())
        .filter(|t| now.abs_diff(*t) < 300)
        .collect();
    starts.push(now);
    let lines: String = starts.iter().map(|t| format!("{t}\n")).collect();
    let _ = std::fs::write(file, lines);
    starts.len() > 4
}

pub(crate) fn truthy(v: Option<&String>, default: bool) -> bool {
    v.map(|s| matches!(s.as_str(), "true" | "1" | "yes" | "on"))
        .unwrap_or(default)
}

/// Runs the server with these command-line flags (without the program name) until it's
/// told to stop. Takes over the calling thread, which on macOS has to be the main thread.
pub fn run(args: impl IntoIterator<Item = String>) {
    let args: Vec<String> = args.into_iter().collect();
    // `voxl wake ...` is a command of its own: no server, and its own --help. Only as the
    // first word, so a flag's value (--title wake) stays one.
    if args.first().is_some_and(|a| a == "wake") {
        let code = wake::cli::run(&args[1..]);
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
    // The process that shows the tray icon (tray/mod.rs), started by voxl itself.
    #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
    if args.first().is_some_and(|a| a == tray::HELPER) {
        tray::helper();
    }
    if args.iter().any(|a| a == "--update-id") {
        println!("{}", env!("VOXL_VIEWER"));
        return;
    }
    // --help and --version print and return instead of starting the server.
    if help::print_if_asked(&args) {
        return;
    }
    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == "--check-mic-clock") {
        if !extension::check_mic_clock() {
            std::process::exit(1);
        }
        return;
    }
    #[cfg(target_os = "macos")]
    if args.iter().any(|a| a == "--check-virtual-display") {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .format_timestamp(None)
            .try_init();
        mac::check_virtual::run();
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if args.iter().any(|a| a == "--check-encoder") {
        // Why the hardware encoder isn't available is a warning.
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
            .format_timestamp(None)
            .try_init();
        #[cfg(target_os = "macos")]
        mac::check_encoder::run();
        #[cfg(target_os = "linux")]
        check_encoder::run();
    }
    let a = parse_args(args);
    if let Some(browser) = a.get("install-camera-extension") {
        if let Err(e) = extension::install(browser) {
            eprintln!("Could not install the Voxl Camera extension: {e}");
            std::process::exit(1);
        }
        return;
    }
    logring::init("info");
    #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
    let a = tray::apply(a);
    // A panic on any thread ends the process, as in voxl's own release build (panic = "abort"),
    // rather than leaving the server up without that thread when the embedder unwinds.
    #[cfg(panic = "unwind")]
    {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            hook(info);
            std::process::abort();
        }));
    }
    rt::init();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(rt::WORKERS)
        .on_thread_start(rt::server_thread)
        .enable_all()
        .build()
        .expect("tokio runtime");
    // AppKit and the keyboard layout APIs want the main thread, so on macOS it runs the
    // main dispatch queue and the server runs beside it.
    #[cfg(target_os = "macos")]
    {
        std::thread::spawn(move || rt.block_on(serve(a)));
        dispatch2::dispatch_main();
    }
    #[cfg(not(target_os = "macos"))]
    rt.block_on(serve(a));
}

async fn serve(a: HashMap<String, String>) {
    // macOS: --display picks a screen (index or display ID); DISPLAY there belongs to XQuartz.
    #[cfg(target_os = "linux")]
    let display = std::env::var("DISPLAY")
        .ok()
        .or_else(|| a.get("display").cloned());
    #[cfg(not(target_os = "linux"))]
    let display = a.get("display").cloned();
    #[cfg(target_os = "macos")]
    mac::init(&a);
    #[cfg(windows)]
    win::init(&a);
    let hub = hub::Hub::new();
    // The X11 display, unless a build with the experimental portal backend picks that
    // (backend.rs).
    #[cfg(target_os = "linux")]
    let backend = backend::Backend::open(&a, display.clone(), hub.clone()).unwrap_or_else(|e| {
        log::error!("{e}");
        std::process::exit(1);
    });
    // A Mac's or a PC's own screen is only served locally unless --addr says otherwise;
    // a VM's X11 display sits behind the platform's proxy.
    let default_addr = if cfg!(not(target_os = "linux")) {
        "127.0.0.1"
    } else {
        "0.0.0.0"
    };
    // So is a live Linux desktop through the portal.
    #[cfg(all(target_os = "linux", feature = "portal"))]
    let default_addr = if backend.is_x11() {
        default_addr
    } else {
        "127.0.0.1"
    };
    let addr = a
        .get("addr")
        .cloned()
        .unwrap_or_else(|| default_addr.into());
    let port: u16 = a.get("port").and_then(|p| p.parse().ok()).unwrap_or(6901);
    let advertise = truthy(a.get("advertise"), false);
    if advertise {
        if let Err(e) = mdns::check_addr_arg(&addr) {
            log::error!("{e}");
            std::process::exit(1);
        }
    }
    let ncpu = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4) as u32;
    let hardware = hardware_encoder(a.get("encoder"));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let hardware = hardware && {
        let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_secs());
        let again = restarting(&encoder_starts(), now);
        if again {
            log::warn!("voxl restarted 4 times within 5 minutes; encoding with x264");
        }
        // An orderly exit, for whatever reason, is no crash.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::atexit(forget_starts);
        }
        !again
    };
    let max_frame_rate = (range_max(a.get("framerate"), 60.0) as u32).max(1);
    let vcfg = video::VideoConfig {
        #[cfg(target_os = "linux")]
        backend: backend.clone(),
        #[cfg(not(target_os = "linux"))]
        display: display.clone(),
        #[cfg(target_os = "macos")]
        enable_resize: truthy(a.get("enable-resize"), false) && !truthy(a.get("read-only"), false),
        fps: max_frame_rate,
        preset: a
            .get("preset")
            .cloned()
            .unwrap_or_else(|| "ultrafast".into()),
        // Four sliced threads: lower latency than one, and x264's slicing overhead grows
        // with thread count, so more threads only add CPU (measured on 2560x1600).
        threads: a
            .get("encoder-threads")
            .and_then(|v| v.parse().ok())
            .unwrap_or((ncpu / 4).clamp(1, 4)),
        convert_threads: a
            .get("convert-threads")
            .and_then(|v| v.parse().ok())
            .unwrap_or(4),
        crf: range_max(a.get("crf"), 24.0) as f32,
        // Selkies' --video-bitrate becomes the ceiling for adaptive bitrate.
        max_kbps: range_max(a.get("max-kbps").or(a.get("video-bitrate")), 30000.0) as u32,
        paintover_crf: range_max(a.get("paintover-crf"), 16.0) as f32,
        exact_text: truthy(a.get("exact-text"), true),
        paintover_burst: range_max(a.get("paintover-burst"), 3.0) as u32,
        paintover_delay_ms: range_max(a.get("paintover-delay-ms"), 150.0) as u64,
        min_kbps: range_max(a.get("min-kbps"), 2000.0) as u32,
        stripes: range_max(a.get("stripes"), 1.0) as u32,
        // Opt-in: one thread unless a frame would miss the frame budget. x264's sliced
        // threads cost ~3x the CPU on desktop content, so this saves 20-55% CPU, but
        // small updates encode a few ms slower on one thread.
        adaptive_threads: truthy(a.get("adaptive-threads"), false),
        hardware,
        coalesce: std::time::Duration::from_micros(range_max(a.get("coalesce-us"), 0.0) as u64),
    };
    let clip = a
        .get("enable-clipboard")
        .map(|s| s.as_str())
        .unwrap_or("true");
    let clip_mode = desktop::ClipboardMode {
        to_server: matches!(clip, "true" | "in"),
        to_client: matches!(clip, "true" | "out"),
    };
    let audio_on = truthy(a.get("audio-enabled"), true);
    #[cfg(all(target_os = "linux", not(feature = "pulseaudio")))]
    let audio_on = audio_on && {
        log::info!("desktop audio off: this voxl was built without PulseAudio");
        false
    };

    // --read-only: the viewer watches the desktop, it does not drive it. Only the
    // commands watching needs are accepted (see server::READ_ONLY_COMMANDS), uploads
    // are refused, and the page hides the controls that would send anything else.
    let read_only = truthy(a.get("read-only"), false);
    // --enable-resize (as in selkies): clients resize the desktop to their window. Not
    // for read-only viewers: a new size changes the desktop for everyone.
    let enable_resize = truthy(a.get("enable-resize"), false);
    if enable_resize && read_only {
        log::warn!("--enable-resize is ignored with --read-only: viewers can't resize the desktop");
    }
    #[cfg(target_os = "linux")]
    let open_screen = || screen::Screen::open(&backend);
    #[cfg(not(target_os = "linux"))]
    let open_screen = || screen::Screen::open(display.as_deref());
    #[cfg(target_os = "macos")]
    let fixed = mac::virtual_host::is_virtual(mac::display());
    #[cfg(not(target_os = "macos"))]
    let fixed = false;
    let screen = (enable_resize && !read_only && !fixed)
        .then(|| match open_screen() {
            Ok(s) => {
                log::info!("dynamic resolution on, up to {}x{}", s.max().0, s.max().1);
                Some(s)
            }
            Err(e) => {
                log::warn!("dynamic resolution unavailable: {e}");
                None
            }
        })
        .flatten();
    let resize_on = screen.is_some();
    // Desktop pixels per CSS pixel of the viewer's window. The default matches a
    // 144 DPI desktop (apps drawn at 1.5x), so windows look as big as in the viewer;
    // on a Mac, the capture's pixels per point.
    #[cfg(target_os = "linux")]
    let default_scale = 1.5;
    #[cfg(target_os = "macos")]
    let default_scale = mac::capture_scale();
    // On Windows, the display's scaling (150% -> 1.5).
    #[cfg(windows)]
    let default_scale = win::dpi_scale();
    let resize_scale = range_max(a.get("resize-scale"), default_scale);
    if let Err(e) = video::spawn(vcfg, hub.clone(), screen) {
        log::error!("video init failed: {e}");
        std::process::exit(1);
    }
    #[cfg(target_os = "macos")]
    mac::virtual_host::start(&hub);
    let radius = range_max(a.get("round-corners"), 0.0) as u16;
    // --round-windows=title:radius,...: round specific windows (docks included) by title.
    let named: Vec<(String, u16)> = a
        .get("round-windows")
        .map(|v| {
            v.split(',')
                .filter_map(|e| {
                    e.rsplit_once(':')
                        .and_then(|(n, r)| Some((n.to_string(), r.parse().ok()?)))
                })
                .collect()
        })
        .unwrap_or_default();
    if radius > 0 || !named.is_empty() {
        #[cfg(target_os = "linux")]
        if !backend.is_x11() {
            log::info!("--round-corners/--round-windows only apply to X11 desktops");
        } else if let Err(e) = corners::spawn(display.clone(), radius, named) {
            log::warn!("rounded corners unavailable: {e}");
        }
        #[cfg(not(target_os = "linux"))]
        log::info!("--round-corners/--round-windows only apply to X11 desktops");
    }
    #[cfg(target_os = "linux")]
    let clipboard = desktop::spawn(&backend, hub.clone(), clip_mode);
    #[cfg(not(target_os = "linux"))]
    let clipboard = desktop::spawn(display.clone(), hub.clone(), clip_mode);
    let clipboard = match clipboard {
        Ok(h) => Some(h),
        Err(e) => {
            log::error!("cursor/clipboard init failed: {e}");
            None
        }
    };
    let px_per_notch = range_max(a.get("scroll-px-per-notch"), 180.0);
    #[cfg(target_os = "linux")]
    let input = input::spawn(&backend, clipboard, px_per_notch);
    #[cfg(not(target_os = "linux"))]
    let input = input::spawn(display.clone(), clipboard, px_per_notch);
    match input {
        Ok(tx) => *hub.input.lock() = Some(tx),
        Err(e) => log::error!("input init failed: {e}"),
    }
    #[cfg(any(not(target_os = "linux"), feature = "pulseaudio"))]
    if audio_on {
        let dev = a
            .get("audio-device-name")
            .cloned()
            .unwrap_or_else(|| "output.monitor".into());
        let br = range_max(a.get("audio-bitrate"), 128000.0) as i32;
        // A desktop through the portal may have no sandbox sink (portal/audio.rs).
        #[cfg(all(target_os = "linux", feature = "portal"))]
        if !backend.is_x11() {
            audio::spawn_desktop(a.get("audio-device-name").cloned(), br, hub.clone());
        } else {
            audio::spawn(dev, br, hub.clone());
        }
        #[cfg(not(all(target_os = "linux", feature = "portal")))]
        audio::spawn(dev, br, hub.clone());
    }

    // --file-transfers=upload,download (as in selkies); "none" turns both off.
    let transfers = a
        .get("file-transfers")
        .cloned()
        .unwrap_or_else(|| "upload,download".into());
    let root = a
        .get("files-root")
        .cloned()
        .or_else(|| std::env::var("HOME").ok())
        .or_else(|| std::env::var("USERPROFILE").ok())
        .unwrap_or_else(|| "/".into());
    let root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.into());
    let files = std::sync::Arc::new(files::Files {
        #[cfg(target_os = "linux")]
        drops: Default::default(),
        root,
        // Uploading writes to the desktop, so a read-only viewer does not get it.
        upload: !read_only && transfers.split(',').any(|t| t.trim() == "upload"),
        download: transfers.split(',').any(|t| t.trim() == "download"),
        default_dir: a
            .get("upload-dir")
            .cloned()
            .unwrap_or_else(|| "Downloads".into())
            .trim_matches('/')
            .to_string(),
        max_upload_bytes: (range_max(a.get("max-upload-mb"), 0.0) * 1048576.0) as u64,
    });
    log::info!("file transfer: {transfers} under {}", files.root.display());
    // Dropping files into apps (xdnd.rs) needs X11.
    #[cfg(target_os = "linux")]
    let file_drop = backend.is_x11() && files.upload;
    #[cfg(not(target_os = "linux"))]
    let file_drop = false;
    let meet_video = !read_only && truthy(a.get("camera-extension"), false);
    let meet_audio = !read_only && truthy(a.get("microphone-extension"), false);
    let relay = if meet_video || meet_audio {
        extension::listen(hub.clone(), meet_video, meet_audio)
            .await
            .map_err(|e| log::warn!("Meet extension unavailable: {e}"))
            .ok()
    } else {
        None
    };
    let native_mic = !read_only && !meet_audio && truthy(a.get("microphone-enabled"), false);
    // --microphone-enabled (as in selkies): browser microphone -> a FIFO that a
    // PulseAudio module-pipe-source reads as the VM's microphone, or on macOS an
    // output device that loops back to an input (BlackHole and the like).
    #[cfg(target_os = "linux")]
    let mic_sink = Some(
        a.get("microphone-fifo")
            .cloned()
            .unwrap_or_else(|| "/tmp/voxl-mic.fifo".into()),
    );
    #[cfg(target_os = "macos")]
    let mic_sink = native_mic
        .then(|| mac::mic::find_device(a.get("microphone-device").map(|s| s.as_str())))
        .flatten();
    // Windows: a virtual audio cable's playback side (VB-CABLE and the like).
    #[cfg(windows)]
    let mic_sink = native_mic
        .then(|| win::mic::find_device(a.get("microphone-device").map(|s| s.as_str())))
        .flatten();
    // A desktop through the portal may have no pipe source: voxl loads its own there
    // (portal/mic.rs).
    #[cfg(all(target_os = "linux", feature = "portal", feature = "pulseaudio"))]
    let spawn_mic = |sink| {
        if backend.is_x11() {
            mic::spawn(sink, hub.clone())
        } else {
            mic::spawn_desktop(sink, hub.clone())
        }
    };
    #[cfg(not(all(target_os = "linux", feature = "portal", feature = "pulseaudio")))]
    let spawn_mic = |sink| mic::spawn(sink, hub.clone());
    let mic = if meet_audio {
        relay.as_ref().map(|r| r.microphone())
    } else {
        native_mic.then_some(()).and(mic_sink).map(spawn_mic)
    };
    let camera: Option<std::sync::Arc<dyn webcam::Camera>> = relay
        .clone()
        .filter(|_| meet_video)
        .map(|r| r as std::sync::Arc<dyn webcam::Camera>);
    #[cfg(all(target_os = "linux", feature = "camera"))]
    let mut camera = camera;
    #[cfg(all(target_os = "linux", feature = "camera"))]
    if !read_only && truthy(a.get("camera-enabled"), false) {
        if meet_video {
            log::warn!("--camera-extension takes precedence over --camera-enabled");
        } else {
            match camera::Camera::spawn(
                hub.clone(),
                camera::Output::from_flag(a.get("camera-device").map(String::as_str)),
            ) {
                Ok(native) => camera = Some(std::sync::Arc::new(native)),
                Err(e) => log::info!("camera unavailable: {e}"),
            }
        }
    }
    {
        let mut extra = hub.hello_extra.lock();
        extra.insert("os".into(), std::env::consts::OS.into());
        extra.insert("audio".into(), audio_on.into());
        extra.insert("maxFrameRate".into(), max_frame_rate.into());
        extra.insert("mic".into(), mic.is_some().into());
        if camera.is_some() {
            extra.insert(
                "camera".into(),
                serde_json::json!({"w": webcam::WIDTH, "h": webcam::HEIGHT, "fps": webcam::FPS, "flexible": meet_video}),
            );
        }
        if read_only {
            extra.insert("readOnly".into(), true.into());
        }
        extra.insert(
            "files".into(),
            serde_json::json!({"upload": files.upload, "download": files.download, "dir": files.default_dir, "drop": file_drop}),
        );
        if resize_on {
            extra.insert(
                "resize".into(),
                serde_json::json!({ "scale": resize_scale }),
            );
        }
    }
    // --favicon: the tab's icon (default: voxl's own).
    let (favicon, favicon_type) = server::favicon(a.get("favicon").map(|s| s.as_str()))
        .unwrap_or_else(|e| {
            log::error!("{e}");
            std::process::exit(1);
        });
    // voxl on a desktop through the portal runs in a terminal on that desktop: closing
    // the terminal (SIGHUP) releases held keys and removes voxl's microphone input, as
    // Ctrl+C does. X11 keeps SIGHUP's default.
    #[cfg(all(target_os = "linux", feature = "portal"))]
    let on_hangup = !backend.is_x11();
    // The login (see login.rs): a password, given or made up at startup, unless
    // --enable-basic-auth=false.
    let login =
        login::Login::from_args(&a).map(|(l, generated)| (std::sync::Arc::new(l), generated));
    // --allowed-hosts and --allowed-origins: the host names and other sites voxl answers
    // besides IP addresses, localhost and its own page (see access.rs).
    let access = std::sync::Arc::new(access::Access::new(
        a.get("allowed-hosts").map(|s| s.as_str()),
        a.get("allowed-origins").map(|s| s.as_str()),
    ));
    let quic = quic::Quic::new(hub.clone(), access.clone());
    let state = server::AppState {
        hub: hub.clone(),
        diagnostics: std::sync::Arc::new(diagnostics::Info::new(
            &a,
            login.as_ref().map(|(l, _)| l.password()),
        )),
        audio: audio_on,
        epoch: Instant::now(),
        files,
        #[cfg(target_os = "linux")]
        backend,
        mic,
        mic_relay: relay.filter(|_| meet_audio),
        camera,
        resize: enable_resize && !read_only,
        read_only,
        // GET /screenshot, /record; --max-record-seconds caps a recording's length.
        recorder: record::Recorder::new(
            hub.clone(),
            std::time::Duration::from_secs_f64(range_max(a.get("max-record-seconds"), 300.0)),
        ),
        quic: quic.clone(),
        // --title: the browser tab's title.
        index: server::index_html(
            a.get("title")
                .map_or("Voxl Computer Stream", |t| t.as_str()),
        ),
        favicon,
        favicon_type,
    };
    let mut app = server::router(state);
    if let Some((l, _)) = &login {
        app = app.layer(axum::middleware::from_fn_with_state(
            l.clone(),
            login::check,
        ));
    }
    // Added last, so it runs first: a request for the wrong host or from another site's
    // page is turned away before the login is asked for.
    let app = app.layer(axum::middleware::from_fn_with_state(access, access::check));
    // HTTPS (see tls.rs). A self-signed certificate names this machine, the bound address
    // and the --allowed-hosts names.
    let tls = {
        let mut names = vec!["localhost".to_string(), "127.0.0.1".into(), "::1".into()];
        for v in ["COMPUTERNAME", "HOSTNAME"] {
            if let Ok(h) = std::env::var(v) {
                names.push(h.to_ascii_lowercase());
            }
        }
        if !matches!(
            addr.as_str(),
            "0.0.0.0" | "::" | "127.0.0.1" | "::1" | "localhost"
        ) {
            names.push(addr.clone());
        }
        for h in a.get("allowed-hosts").map_or("", |s| s.as_str()).split(',') {
            let h = h.trim();
            if !h.is_empty() && h != "*" {
                names.push(
                    h.strip_prefix('.')
                        .map_or(h.to_string(), |d| format!("*.{d}")),
                );
            }
        }
        names.sort();
        names.dedup();
        tls::from_args(&a, names)
    };
    let scheme = if tls.is_some() { "https" } else { "http" };
    let listener = tokio::net::TcpListener::bind((addr.as_str(), port))
        .await
        .expect("bind");
    let bound = listener.local_addr().expect("local_addr");
    let port = bound.port();
    let advertiser = if advertise {
        let only_v6 = bound.is_ipv6() && mdns::listener_only_v6(&listener);
        let target = match mdns::select_target(bound, only_v6) {
            Ok(t) => t,
            Err(e) => {
                log::error!("{e}");
                std::process::exit(1);
            }
        };
        match mdns::start(target, port, tls.as_ref().map(|t| t.fingerprint.as_str())) {
            Ok(adv) => Some(adv),
            Err(e) => {
                log::warn!("mDNS advertising unavailable: {e}");
                None
            }
        }
    } else {
        None
    };
    log::info!("listening on {scheme}://{addr}:{port}");
    // --quic: video and audio over UDP, on the same port, for viewers that can reach it.
    // Without it they get everything over the WebSocket.
    if truthy(a.get("quic"), true) {
        let opened = listener.local_addr().map_err(|e| e.to_string());
        if let Err(e) = opened.and_then(|tcp| quic.listen(tcp)) {
            log::warn!("no QUIC, streaming over the WebSocket only: {e}");
        }
    }
    // Where to point a browser on this machine.
    let page = match addr.as_str() {
        "0.0.0.0" | "::" => format!("{scheme}://localhost:{port}/"),
        a if a.contains(':') => format!("{scheme}://[{a}]:{port}/"),
        a => format!("{scheme}://{a}:{port}/"),
    };
    match &login {
        Some((l, true)) => log::info!(
            "open {page}?token={} to sign in (the password is {0}; choose one with --basic-auth-password or VOXL_PASSWORD)",
            l.password()
        ),
        Some((_, false)) => log::info!(
            "login on: sign in at {page} with the password, or open {page}?token=<password>"
        ),
        None => log::info!("login off (--enable-basic-auth=false): anyone who reaches {page} can use this desktop"),
    }
    // --tray: an icon with voxl's settings, on a desktop somebody may be sitting at.
    #[cfg(target_os = "macos")]
    let live = true;
    #[cfg(all(target_os = "linux", feature = "portal"))]
    let live = on_hangup;
    #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
    if truthy(a.get("tray"), live) {
        let made_up = login.as_ref().filter(|(_, generated)| *generated);
        let password = made_up.map(|(l, _)| l.password().to_string());
        let place = match addr.parse::<std::net::IpAddr>() {
            Ok(ip) if !ip.is_loopback() => quic::addresses::candidates(ip)
                .first()
                .map(|ip| format!("{scheme}://{}/", std::net::SocketAddr::new(*ip, port))),
            _ => None,
        };
        let place = place.unwrap_or_else(|| page.clone());
        tray::start(hub.clone(), a.clone(), place, password);
    }
    let shutdown_hub = hub.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = signal(SignalKind::terminate()).unwrap();
            let mut int = signal(SignalKind::interrupt()).unwrap();
            #[cfg(not(all(target_os = "linux", feature = "portal")))]
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            #[cfg(all(target_os = "linux", feature = "portal"))]
            {
                let mut hup = on_hangup.then(|| signal(SignalKind::hangup()).unwrap());
                let hangup = async {
                    match hup.as_mut() {
                        Some(h) => drop(h.recv().await),
                        None => std::future::pending().await,
                    }
                };
                tokio::select! { _ = term.recv() => {}, _ = int.recv() => {}, _ = hangup => {} }
            }
        }
        #[cfg(windows)]
        let _ = tokio::signal::ctrl_c().await;
        log::info!("shutting down");
        #[cfg(any(target_os = "macos", all(target_os = "linux", feature = "portal")))]
        tray::stopping();
        if let Some(tx) = shutdown_hub.input.lock().as_ref() {
            let _ = tx.send(input::InputEvent::Shutdown);
        }
        if let Some(adv) = advertiser {
            adv.begin_withdraw();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            adv.finish_shutdown();
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        std::process::exit(0);
    });
    if let Some(tls) = tls {
        return tls::serve(listener, app, tls.config).await;
    }
    use axum::serve::ListenerExt;
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    #[test]
    fn wake_is_a_command_and_other_words_are_still_ignored() {
        let args = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        // Returns, so it started no server.
        super::run(args(&["wake", "--help"]));
        let flags = super::parse_args(args(&["wakeup", "--port", "1", "--title", "wake", "x"]));
        assert_eq!((&*flags["port"], &*flags["title"]), ("1", "wake"));
        assert_eq!(flags.len(), 2);
    }

    #[test]
    fn x264_after_four_quick_restarts() {
        let file = std::env::temp_dir().join(format!("voxl-starts-{}", std::process::id()));
        let starts = [0, 10, 20, 30, 40, 50, 1000].map(|t| super::restarting(&file, 5000 + t));
        let _ = std::fs::remove_file(&file);
        assert_eq!(starts, [false, false, false, false, true, true, false]);
    }
}
