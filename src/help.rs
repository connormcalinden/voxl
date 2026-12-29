//! `--help` and `--version`: printed instead of starting the server.

const USAGE: &str = "
Usage: voxl [--flag=value]...
       voxl wake <name|MAC>   wake a sleeping machine on this network, then exit
                              (voxl wake --help)

Streams this machine's desktop to a browser at http://ADDR:PORT/ as H.264 over a
WebSocket, and prints a link that signs you in. Flags take --name=value or
--name value; true/false flags also work on their own (--read-only).

Server:
  --addr, --port                listen address (default ADDR_DEFAULT, 6901)
  --title                       the page's title (default: Voxl Computer Stream)
  --favicon                     the page's icon: an .ico, .png, .gif, .webp or .svg
                                file (default: voxl's own)
  --allowed-hosts               host names to answer for besides IP addresses and
                                localhost (.example.com covers subdomains, * any)
  --allowed-origins             other sites whose pages may connect (* any)
  --tls                         serve HTTPS with a self-signed certificate, made once
                                and kept (VOXL_TLS_DIR, else %LOCALAPPDATA%\\voxl or
                                ~/.config/voxl)
  --tls-cert, --tls-key         serve HTTPS with this PEM certificate chain and key
  --advertise                   announce voxl on the local network over
                                mDNS/Bonjour as _voxl._tcp (default false)
  --quic                        video and audio over UDP, on the same port, to viewers
                                that can reach it; the rest get them over the
                                WebSocket (default true)

Google Meet devices (Chrome, Brave or Edge on this desktop):
  --install-camera-extension    unpack and open setup, then exit (optional value
                                chrome, brave, edge or files for extraction only)
  --microphone-extension        relay a viewer's microphone to Meet (default false)
  --camera-extension            relay a viewer's webcam to the extension (default false)

Login:
  --enable-basic-auth           ask for a password (default true)
  --basic-auth-password         the password (default: $VOXL_PASSWORD, else one is
                                made up and printed at startup)
  --basic-auth-user             the user name a browser's sign-in has to give
                                (default: any)

Video:
  --framerate                   max frames per second (default 60); viewers ask for
                                fewer when their screen can't show that many
  --crf                         base quality (default 24)
  --max-kbps, --min-kbps        adaptive bitrate ceiling and floor
                                (default 30000, 2000)
  --preset                      x264 preset (default ultrafast)
  --encoder-threads             x264 sliced threads (default min(4, cores/4))
  --adaptive-threads            encode on one thread, fanning out only under
                                sustained heavy motion (default false)
  --paintover-crf, --paintover-burst, --paintover-delay-ms
                                sharpening once the screen goes still
                                (default 16, 3, 150)
  --exact-text                  send settled text losslessly, over the video, to
                                viewers that can show it (default on)
  --stripes                     encode the screen as N independent streams
                                (experimental, default 1)
  --convert-threads, --coalesce-us
                                tuning (default 4, 0)
";

#[cfg(not(any(target_os = "macos", windows)))]
const DESKTOP: &str = "
Desktop (the X11 display in $DISPLAY):
  --encoder                     auto (default: an NVIDIA GPU's encoder if there is one,
                                else x264), nvenc or x264 (never the GPU)
  --check-encoder               test x264 and NVENC, without capturing, and exit
  --enable-clipboard            true, in, out or false (default true)
  --audio-enabled               desktop audio (default true)
  --audio-device-name           PulseAudio source (default output.monitor)
  --audio-bitrate               Opus bitrate (default 128000)
  --microphone-enabled          the browser's microphone into the desktop
                                (default false)
  --microphone-fifo             FIFO a PulseAudio pipe source reads
                                (default /tmp/voxl-mic.fifo)
  --enable-resize               the desktop follows the viewer's window
                                (default false)
  --resize-scale                desktop pixels per CSS pixel (default 1.5)
  --read-only                   viewers only watch (default false)
  --scroll-px-per-notch         desktop pixels one wheel notch scrolls (default 180)
  --round-corners               corner radius for top-level windows (default 0)
  --round-windows               title:radius,... rounds windows with that title
";

/// --camera-enabled and --camera-device, in a build that has them, listed after the
/// microphone's flags.
#[cfg(all(target_os = "linux", feature = "camera"))]
const CAMERA: &str =
    "  --camera-enabled              the browser's camera as a 'Voxl Camera' for apps on
                                the desktop (default false; needs PipeWire)
  --camera-device               write it to this v4l2loopback device, or auto,
                                instead of PipeWire (default none)
";
#[cfg(all(test, not(all(target_os = "linux", feature = "camera"))))]
const CAMERA: &str = "";

/// The experimental portal backend's flags, in a build that has it.
#[cfg(all(target_os = "linux", feature = "portal"))]
const PORTAL: &str = "
A Wayland desktop through the XDG desktop portal (experimental):
  --backend                     x11, portal or auto (default: $VOXL_BACKEND, else
                                auto: portal on a Wayland session, unless --display
                                or a $DISPLAY that isn't XWayland's points at X11)
  --display                     with portal: the monitor to stream, by connector
                                name (DP-1) or index from the left (default: all)
  --tray                        with portal: an icon in the system tray with voxl's
                                settings (default true). What is picked there
                                applies instead of the flags; false also ignores that
  --show-cursor                 with portal: draw the cursor into the video
                                (default: true with --read-only, else false)
  --portal-capture              auto: convert frames on the GPU where that works,
                                shm: always go through shared memory (default: auto)
  With portal, voxl listens on 127.0.0.1 unless --addr says otherwise and asks the
  desktop once for permission (the grant is kept in $XDG_STATE_HOME/voxl).
  --enable-resize adds a virtual screen (KDE Plasma); without --audio-device-name,
  audio is the default output's; --microphone-enabled adds a 'Voxl Microphone' input.
";
#[cfg(not(all(target_os = "linux", feature = "portal")))]
const PORTAL: &str = "";

#[cfg(target_os = "macos")]
const DESKTOP: &str = "
Desktop (this Mac's screen):
  --check-mic-clock             test the Meet relay timer for four seconds and exit
  --check-encoder               test x264 and the media engine, without
                                capturing, and exit
  --display                     display to stream: an index (0 is the main
                                display) or a display ID
  --capture-scale               streamed pixels per point (default: native,
                                within the budget)
  --virtual-display             auto: viewers can have an extra display with the
                                shape of their window, and a Mac without any
                                display gets one; on: a viewer that connects
                                gets it at once; off (default auto)
  --check-virtual-display       test adding, capturing and removing an extra
                                display, and exit
  --tray                        an icon in the menu bar with voxl's settings
                                (default true). What is picked there applies
                                instead of the flags; false also ignores that
  --max-capture-pixels          pixel budget for the automatic scale
                                (default 4096000)
  --encoder                     x264 (default) or videotoolbox (the Mac's media
                                engine, experimental; falls back to x264)
  --enable-clipboard            true, in, out or false (default true)
  --rich-clipboard              send copied text with its formatting and
                                pictures (default true)
  --audio-enabled               system audio (default true)
  --audio-bitrate               Opus bitrate (default 128000)
  --microphone-enabled          the browser's microphone into the Mac
                                (default false)
  --microphone-device           output device to play it into (default: the
                                first loopback device found)
  --enable-resize               the display follows the viewer's window
                                (default false)
  --resize-scale                display pixels per CSS pixel (default: the
                                capture scale)
  --read-only                   viewers only watch (default false)
  --show-cursor                 include the host cursor in the video stream
                                (default: true with --read-only, else false)
  --scroll-px-per-notch         pixels one wheel notch scrolls (default 180)
";

#[cfg(windows)]
const DESKTOP: &str = "
Desktop (this PC's screen):
  --display                     display to stream, by index (0 is the primary)
  --enable-clipboard            true, in, out or false (default true)
  --audio-enabled               system audio (default true)
  --audio-device-name           output device whose sound to stream
                                (default: the default output device)
  --audio-bitrate               Opus bitrate (default 128000)
  --microphone-enabled          the browser's microphone into the PC
                                (default false)
  --microphone-device           output device to play it into (default: the
                                first virtual cable found)
  --enable-resize               the display follows the viewer's window
                                (default false)
  --resize-scale                display pixels per CSS pixel (default: the
                                display's scaling)
  --read-only                   viewers only watch (default false)
  --scroll-px-per-notch         pixels one wheel notch scrolls (default 180)
";

const FILES: &str = "
Files and recordings:
  --file-transfers              upload, download, upload,download or none
                                (default upload,download)
  --files-root                  folder the Files panel can see (default $HOME)
  --upload-dir                  folder under the root that uploads go to
                                (default Downloads)
  --max-upload-mb               largest upload, 0 for no limit (default 0)
  --max-record-seconds          longest recording (default 300)

  -h, --help                    print this and exit
  -V, --version                 print the version and exit

Agents and scripts can use GET /screenshot, /record, /wait and /diagnostics (how voxl
runs and its last log lines, without private details, for a bug report); see
https://github.com/tembo/voxl#for-agents-and-scripts
";

/// The desktop's flags, with the camera's after the microphone's where they apply.
fn desktop() -> String {
    #[cfg(all(target_os = "linux", feature = "camera"))]
    if let Some(i) = DESKTOP.find("  --enable-resize") {
        return format!("{}{CAMERA}{}", &DESKTOP[..i], &DESKTOP[i..]);
    }
    DESKTOP.to_string()
}

/// Whether this voxl's help has a flag of that name.
pub fn lists(flag: &str) -> bool {
    [USAGE, &desktop(), PORTAL, FILES]
        .iter()
        .flat_map(|text| text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')))
        .any(|word| word.strip_prefix("--") == Some(flag))
}

/// Which of the two the arguments ask for, if either. Help wins over version.
#[derive(Debug, PartialEq)]
enum Request {
    Help,
    Version,
}

fn request(args: &[String]) -> Option<Request> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        Some(Request::Help)
    } else if args.iter().any(|a| a == "--version" || a == "-V") {
        Some(Request::Version)
    } else {
        None
    }
}

/// Prints the help or the version if the arguments ask for either, and says whether it did.
pub fn print_if_asked(args: &[String]) -> bool {
    let version = env!("CARGO_PKG_VERSION");
    match request(args) {
        Some(Request::Help) => {
            // A Mac's or a PC's own screen is only served locally by default (see serve()).
            let addr = if cfg!(target_os = "linux") {
                "0.0.0.0"
            } else {
                "127.0.0.1"
            };
            print!(
                "voxl {version}: low-latency desktop streaming for the browser.\n{}{}{PORTAL}{FILES}",
                USAGE.replace("ADDR_DEFAULT", addr),
                desktop()
            );
            true
        }
        Some(Request::Version) => {
            println!("voxl {version}");
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn help_and_version_flags_are_recognized_anywhere() {
        assert_eq!(request(&args(&["--help"])), Some(Request::Help));
        assert_eq!(request(&args(&["--port=6901", "-h"])), Some(Request::Help));
        assert_eq!(request(&args(&["-V"])), Some(Request::Version));
        assert_eq!(
            request(&args(&["--version", "--port", "6901"])),
            Some(Request::Version)
        );
        assert_eq!(
            request(&args(&["--version", "--help"])),
            Some(Request::Help)
        );
    }

    #[test]
    fn lists_whole_flag_names_only() {
        assert!(lists("port") && lists("basic-auth-password") && lists("read-only"));
        assert!(lists("max-kbps") && lists("min-kbps"));
        assert!(!lists("por") && !lists("") && !lists("hunter2") && !lists("true"));
    }

    #[test]
    fn camera_flag_is_listed_only_where_built() {
        let built = cfg!(all(target_os = "linux", feature = "camera"));
        let d = desktop();
        assert_eq!(d.contains("--camera-enabled"), built);
        assert_eq!(d.contains("--camera-device"), built);
        assert_eq!(d.len(), DESKTOP.len() + CAMERA.len());
        if built {
            assert!(d.find("--microphone-fifo") < d.find("--camera-enabled"));
            assert!(d.find("--camera-enabled") < d.find("--enable-resize"));
        }
    }

    #[test]
    fn other_flags_start_the_server() {
        assert_eq!(request(&args(&[])), None);
        assert_eq!(
            request(&args(&["--port=6901", "--read-only", "--title", "help"])),
            None
        );
    }
}
