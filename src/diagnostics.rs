//! `GET /diagnostics`: what this voxl is, how it runs and its last log lines, for a bug
//! report ("Copy for AI" in the settings panel). It is made to be pasted elsewhere, so
//! private details stay out of it: flags are shown from an allow-list and only with a
//! value of the expected kind, and log lines are redacted.

use crate::server::AppState;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Shown in place of the value of a flag that isn't harmless or isn't as expected.
const HIDDEN: &str = "(set, value hidden)";
/// Longest log line returned, in characters.
const MAX_LINE: usize = 500;

/// The values a harmless flag can have. Anything else (a password that ended up after the
/// wrong flag, say) is hidden.
enum Kind {
    Bool,
    /// A number, or a range as selkies writes them ("30-60").
    Number,
    OneOf(&'static [&'static str]),
    /// A display: an index, `:1`, or a connector such as `DP-1`.
    Display,
}

/// The flags whose values are harmless.
const SHOWN: &[(&str, Kind)] = {
    use Kind::*;
    &[
        ("adaptive-threads", Bool),
        ("audio-bitrate", Number),
        ("audio-enabled", Bool),
        ("backend", OneOf(&["x11", "portal", "auto"])),
        ("camera-enabled", Bool),
        ("camera-extension", Bool),
        ("capture-scale", Number),
        ("coalesce-us", Number),
        ("convert-threads", Number),
        ("crf", Number),
        ("display", Display),
        ("enable-basic-auth", Bool),
        ("enable-clipboard", OneOf(&["true", "in", "out", "false"])),
        ("enable-resize", Bool),
        ("encoder", OneOf(&["auto", "nvenc", "x264", "videotoolbox"])),
        ("encoder-threads", Number),
        ("exact-text", Bool),
        (
            "file-transfers",
            OneOf(&[
                "upload",
                "download",
                "upload,download",
                "download,upload",
                "none",
            ]),
        ),
        ("framerate", Number),
        ("max-capture-pixels", Number),
        ("max-kbps", Number),
        ("max-record-seconds", Number),
        ("max-upload-mb", Number),
        ("microphone-enabled", Bool),
        ("microphone-extension", Bool),
        ("min-kbps", Number),
        ("paintover-burst", Number),
        ("paintover-crf", Number),
        ("paintover-delay-ms", Number),
        ("port", Number),
        ("portal-capture", OneOf(&["auto", "shm"])),
        (
            "preset",
            OneOf(&[
                "ultrafast",
                "superfast",
                "veryfast",
                "faster",
                "fast",
                "medium",
                "slow",
                "slower",
                "veryslow",
                "placebo",
            ]),
        ),
        ("quic", Bool),
        ("read-only", Bool),
        ("resize-scale", Number),
        ("rich-clipboard", Bool),
        ("round-corners", Number),
        ("scroll-px-per-notch", Number),
        ("show-cursor", Bool),
        ("stripes", Number),
        ("tls", Bool),
        ("tray", Bool),
        ("video-bitrate", Number),
        ("virtual-display", OneOf(&["auto", "on", "off"])),
    ]
};

impl Kind {
    fn fits(&self, v: &str) -> bool {
        let digits = |v: &str| {
            !v.is_empty() && v.len() <= 16 && v.chars().all(|c| matches!(c, '0'..='9' | '.' | '-'))
        };
        match self {
            Kind::Bool => matches!(
                v,
                "true" | "false" | "1" | "0" | "yes" | "no" | "on" | "off"
            ),
            Kind::Number => digits(v),
            Kind::OneOf(values) => values.contains(&v),
            Kind::Display => {
                const CONNECTORS: [&str; 7] = [
                    "DP-", "eDP-", "HDMI-A-", "HDMI-", "DVI-D-", "DVI-I-", "VGA-",
                ];
                digits(v.strip_prefix(':').unwrap_or(v))
                    || CONNECTORS
                        .iter()
                        .any(|c| v.strip_prefix(c).is_some_and(digits))
            }
        }
    }
}

/// What `/diagnostics` needs to know from the start of the server.
#[derive(Default)]
pub struct Info {
    flags: Map<String, Value>,
    os_version: Option<String>,
    /// Never returned in any form. Longest first, as one may be part of another.
    secrets: Vec<String>,
    /// Of this machine, its user and the hosts it answers for.
    names: Vec<String>,
    home: Option<String>,
    /// The log as last returned. Cleaning it takes a while, so many requests share one.
    kept: tokio::sync::Mutex<Option<(Instant, Vec<String>)>>,
}

/// How long a cleaned log is good for.
const KEPT: Duration = Duration::from_secs(2);

impl Info {
    /// `password` is the one in use, which may have been made up here.
    pub fn new(args: &HashMap<String, String>, password: Option<&str>) -> Self {
        let mut secrets: Vec<String> = [
            password.map(str::to_string),
            args.get("basic-auth-password").cloned(),
            std::env::var("VOXL_PASSWORD").ok(),
            std::env::var("SELKIES_BASIC_AUTH_PASSWORD").ok(),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
        secrets.dedup();
        let home = ["HOME", "USERPROFILE"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .map(|h| h.trim_end_matches(['/', '\\']).to_string())
            .find(|h| h.len() > 1);
        Info {
            flags: flags(args, &secrets),
            os_version: os_version(),
            names: names(args, home.as_deref()),
            secrets,
            home,
            kept: Default::default(),
        }
    }

    /// The log, cleaned off the threads that serve the stream and once at a time.
    async fn recent(self: &Arc<Self>) -> Vec<String> {
        let mut kept = self.kept.lock().await;
        if let Some((at, log)) = kept.as_ref().filter(|(at, _)| at.elapsed() < KEPT) {
            let _ = at;
            return log.clone();
        }
        let info = self.clone();
        let log = tokio::task::spawn_blocking(move || info.log(&crate::logring::lines()))
            .await
            .unwrap_or_default();
        *kept = Some((Instant::now(), log.clone()));
        log
    }

    /// A log message as it may leave this machine, on one line.
    fn clean(&self, message: &str) -> String {
        // Before anything that could change part of it: the exact passwords.
        let mut s = message.to_string();
        for secret in &self.secrets {
            s = s.replace(secret.as_str(), "<secret>");
        }
        if let Some(home) = &self.home {
            s = s.replace(home.as_str(), "~");
        }
        let s = crate::redact::redact(&s, &self.names);
        // Shortened last, so that no cut-off half of something private slips through.
        let mut out: String = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_LINE)
            .collect();
        if s.chars().nth(MAX_LINE).is_some() {
            out.push_str(" ...");
        }
        out
    }

    fn log(&self, lines: &[crate::logring::Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                format!(
                    "+{:.3}s {} {}: {}",
                    l.at.as_secs_f64(),
                    l.level,
                    l.target,
                    self.clean(&l.message)
                )
            })
            .collect()
    }
}

/// The flags voxl was started with. One that isn't in voxl's help is only counted: what
/// looks like its name may be a password ("--basic-auth-password --hunter2").
fn flags(args: &HashMap<String, String>, secrets: &[String]) -> Map<String, Value> {
    let mut out = Map::new();
    let mut unknown = 0;
    for (name, value) in args {
        let kind = SHOWN.iter().find(|(n, _)| n == name).map(|(_, k)| k);
        if kind.is_none() && !crate::help::lists(name) {
            unknown += 1;
            continue;
        }
        let harmless =
            kind.is_some_and(|k| k.fits(value)) && !secrets.iter().any(|s| value.contains(s));
        let value = if harmless { value } else { HIDDEN };
        out.insert(name.clone(), value.into());
    }
    if unknown > 0 {
        out.insert("(unknown flags)".into(), unknown.to_string().into());
    }
    out
}

/// Names that say whose machine this is, for `redact`.
fn names(args: &HashMap<String, String>, home: Option<&str>) -> Vec<String> {
    let mut names: Vec<String> = ["USER", "LOGNAME", "USERNAME", "COMPUTERNAME", "HOSTNAME"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .collect();
    names.extend(hostname());
    names.extend(
        home.and_then(|h| h.rsplit(['/', '\\']).next())
            .map(str::to_string),
    );
    names.extend(args.get("basic-auth-user").cloned());
    names.extend(args.get("addr").cloned());
    for flag in ["allowed-hosts", "allowed-origins"] {
        for host in args.get(flag).map_or("", |s| s).split(',') {
            let host = host.trim();
            let host = host.split_once("://").map_or(host, |(_, h)| h);
            let host = host.split(['/', ':']).next().unwrap_or("");
            names.push(host.trim_start_matches(['*', '.']).to_string());
        }
    }
    // "studio" for "studio.local", too.
    let short: Vec<String> = names
        .iter()
        .filter(|n| n.parse::<std::net::IpAddr>().is_err())
        .filter_map(|n| n.split_once('.').map(|(first, _)| first.to_string()))
        .collect();
    names.extend(short);
    // Addresses are recognized without help.
    names.retain(|n| {
        let n = n.trim();
        !n.is_empty() && n != "localhost" && n.parse::<std::net::IpAddr>().is_err()
    });
    names.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    names.dedup();
    names
}

#[cfg(unix)]
fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is writable for the length given; the last byte stays 0.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0)?;
    String::from_utf8(buf[..end].to_vec()).ok()
}

#[cfg(not(unix))]
fn hostname() -> Option<String> {
    None // COMPUTERNAME has it
}

/// "CachyOS, kernel 6.12.1".
#[cfg(target_os = "linux")]
fn os_version() -> Option<String> {
    let release = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default();
    let name = release
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map_or("Linux", |n| n.trim_matches('"'))
        .to_string();
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    Some(match kernel {
        Some(k) => format!("{name}, kernel {}", k.trim()),
        None => name,
    })
}

#[cfg(target_os = "macos")]
fn os_version() -> Option<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: writes at most `len` bytes to the buffer and says how many.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let version = buf.split(|b| *b == 0).next()?;
    String::from_utf8(version.to_vec()).ok()
}

#[cfg(windows)]
fn os_version() -> Option<String> {
    /// OSVERSIONINFOW
    #[repr(C)]
    struct Version {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }
    // GetVersionEx says Windows 8 to programs without a manifest; this one doesn't.
    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(version: *mut Version) -> i32;
    }
    let mut v = Version {
        size: std::mem::size_of::<Version>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        service_pack: [0; 128],
    };
    // SAFETY: the structure is writable and says its own size.
    (unsafe { RtlGetVersion(&mut v) } == 0).then(|| format!("{}.{}.{}", v.major, v.minor, v.build))
}

/// What the screen comes from.
fn capture(_s: &AppState) -> &'static str {
    #[cfg(target_os = "linux")]
    return if _s.backend.is_x11() { "x11" } else { "portal" };
    #[cfg(target_os = "macos")]
    return "ScreenCaptureKit";
    #[cfg(windows)]
    return "DXGI desktop duplication";
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    return "unknown";
}

pub async fn get(State(s): State<AppState>, headers: HeaderMap) -> Response {
    // Another site's page can't read the answer, but shouldn't be able to ask for it either.
    let site = headers.get("sec-fetch-site").map(|v| v.as_bytes());
    if matches!(site, Some(b"cross-site" | b"same-site")) && !headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (hub, info) = (&s.hub, &s.diagnostics);
    #[allow(unused_mut)]
    let mut body = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "viewer": env!("VOXL_VIEWER"),
        "os": std::env::consts::OS,
        "os_version": info.os_version,
        "arch": std::env::consts::ARCH,
        "uptime_s": s.epoch.elapsed().as_secs(),
        "encoder": hub.encoder(),
        "hardware": hub.hardware_stripes.load(Ordering::Relaxed) > 0,
        "capture": capture(&s),
        "size": {
            "w": hub.width.load(Ordering::Relaxed),
            "h": hub.height.load(Ordering::Relaxed),
        },
        "frame_rate": hub.frame_rate.load(Ordering::Relaxed),
        "target_kbps": hub.target_kbps.load(Ordering::Relaxed),
        "read_only": s.read_only,
        "flags": info.flags,
        "stats": crate::server::stats_json(&s),
        "log": info.recent().await,
    });
    #[cfg(target_os = "macos")]
    {
        // SAFETY: both only ask, and never prompt.
        body["permissions"] = unsafe {
            json!({
                "screen_recording": crate::mac::ffi::CGPreflightScreenCaptureAccess(),
                "accessibility": crate::mac::ffi::AXIsProcessTrusted(),
            })
        };
    }
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> HashMap<String, String> {
        crate::parse_args(v.iter().map(|s| s.to_string()))
    }

    fn line(message: &str) -> crate::logring::Line {
        crate::logring::Line {
            at: std::time::Duration::from_millis(1500),
            level: log::Level::Info,
            target: "voxl".into(),
            message: message.into(),
        }
    }

    #[test]
    fn harmless_flags_have_their_value_and_others_only_their_name() {
        let info = Info::new(
            &args(&[
                "--framerate=60-120",
                "--read_only",
                "--encoder",
                "nvenc",
                "--display=DP-1",
                "--title=Bank of Connor",
                "--allowed-hosts=desk.example.com",
                "--files-root=/srv/private",
            ]),
            None,
        );
        assert_eq!(
            Value::from(info.flags),
            json!({
                "framerate": "60-120", "read-only": "true", "encoder": "nvenc",
                "display": "DP-1", "title": HIDDEN, "allowed-hosts": HIDDEN,
                "files-root": HIDDEN,
            })
        );
    }

    #[test]
    fn a_password_never_appears_whatever_flag_it_was_given_with() {
        const PASSWORD: &str = "hunter2-Correct";
        for given in [
            &["--basic-auth-password=hunter2-Correct"][..],
            &["--basic-auth-password", "hunter2-Correct"],
            // Mistakes: taken for a flag, or for the value of another one.
            &["--basic-auth-password", "--hunter2-Correct"],
            &["--read-only", "hunter2-Correct"],
            &["--encoder=hunter2-Correct"],
            &["--display=hunter2-Correct"],
            &["--basic-auth-pasword=hunter2-Correct"],
            &["--title=hunter2-Correct", "--preset=hunter2-Correct"],
        ] {
            let info = Info::new(&args(given), None);
            let flags = Value::from(info.flags).to_string();
            assert!(!flags.contains(PASSWORD), "{given:?}: {flags}");
        }
        // One that looks like a harmless value.
        let info = Info::new(&args(&["--port=6901", "--basic-auth-password=6901"]), None);
        assert!(!Value::from(info.flags).to_string().contains("6901"));
    }

    #[test]
    fn every_shown_flag_is_shown_only_with_a_value_of_its_kind() {
        for (name, _) in SHOWN {
            for value in ["hunter2", "a b", "", "desk.example.com", "/home/connor"] {
                let flags = flags(&args(&[&format!("--{name}={value}")]), &[]);
                assert_eq!(flags[*name], HIDDEN, "--{name}={value}");
            }
        }
        // The password's own flags aren't among them.
        assert!(!SHOWN.iter().any(|(n, _)| n.contains("password")
            || n.contains("user")
            || n.contains("key")
            || n.contains("host")));
    }

    #[test]
    fn log_lines_lose_the_password_the_home_folder_and_file_names() {
        let password = "s3cret (with) spaces";
        let mut info = Info::new(&args(&["--basic-auth-password=other-one"]), Some(password));
        info.home = Some("/data/people/someone".into());
        let log = info.log(&[
            line(&format!(
                "open http://localhost:6901/?token={password} to sign in (the password is {password}; choose one)"
            )),
            line("retry with other-one"),
            line("file transfer: upload under /data/people/someone"),
            line("uploaded /data/people/someone/My tax (2026): final.pdf (123 bytes)"),
            line("two\nlines"),
            line(&"long ".repeat(400)),
        ]);
        let all = log.join("\n");
        for private in [password, "s3cret", "other-one", "someone", "tax", "final"] {
            assert!(!all.contains(private), "{private} in {all}");
        }
        assert!(log[0].starts_with("+1.500s INFO voxl: open http"), "{all}");
        assert_eq!(log[3], "+1.500s INFO voxl: uploaded <path> (123 bytes)");
        assert!(log[4].ends_with("two lines"));
        assert!(log[5].len() < MAX_LINE + 40 && log[5].ends_with(" ..."));
    }

    #[test]
    fn names_cover_hosts_and_users_but_not_addresses() {
        let names = names(
            &args(&[
                "--allowed-hosts=.example.com, desk.lan,*",
                "--allowed-origins=https://app.test:8443",
                "--basic-auth-user=somebody",
                "--addr=192.168.1.5",
            ]),
            Some("/home/homename"),
        );
        for n in [
            "example.com",
            "desk.lan",
            "desk",
            "app.test",
            "somebody",
            "homename",
        ] {
            assert!(names.iter().any(|x| x == n), "{n} not in {names:?}");
        }
        assert!(!names.iter().any(|n| n.is_empty() || n.contains("192")));
    }
}
