//! Messages over `/ws`. Mirrors VoxlProtocol/{ServerMessage,Command,FileRequest}.swift and
//! web/src/protocol.ts. Unknown messages and fields are ignored.

use bytes::Bytes;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;

#[derive(Debug, Clone, PartialEq)]
pub enum ServerMessage {
    Hello(Hello),
    Ping(Ping),
    Clipboard(String),
    /// The server drops this connection; reconnect.
    Close,
    Video(VideoPacket),
    /// One Opus packet of desktop audio.
    Audio(Bytes),
    Cursor(CursorImage),
    ClipboardImage(Bytes),
    /// Everything of the copy whose text or picture came just before.
    ClipboardRich(RichText),
    /// This client has the machine's microphone, or lost it to another one.
    Microphone(bool),
    /// This client has the machine's camera, or lost it. `want`: an app there reads it.
    Camera {
        on: bool,
        want: bool,
    },
    /// Send a camera keyframe next.
    CameraKeyframe,
    /// A key for a socket of its own for the microphone (`/voice`) or camera (`/camera`).
    MediaKey {
        camera: bool,
        key: String,
    },
    /// The display that matches this window couldn't be made or resized.
    DisplayError(String),
    /// A second connection for video and sound over UDP.
    QuicOffer(QuicOffer),
    /// Video goes that way from its message with this number on.
    QuicEpoch(u32),
    /// Exact pixels to show over the video (the whole message), if `px,1` was sent.
    Patch(Bytes),
    /// Exact blocks to take back (the whole message).
    ClearPatches(Bytes),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ping {
    /// The server's timestamp as the exact text it sent; the pong echoes it.
    pub stamp: String,
    /// The round trip it measured, in milliseconds.
    pub rtt: Option<f64>,
    /// An app there reads the microphone. None if it can't tell.
    pub microphone_used: Option<bool>,
    pub encoder: Option<String>,
    /// The last video message sent over QUIC, while video goes that way.
    pub quic: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuicOffer {
    pub port: u16,
    /// SHA-256 of its certificates, base64.
    pub hashes: Vec<String>,
    pub addrs: Vec<String>,
    pub key: String,
}

/// Copied text with its formatting and pictures; `png` is the first picture, or empty.
#[derive(Clone, PartialEq, Eq)]
pub struct RichText {
    pub text: String,
    pub html: String,
    pub png: Bytes,
}

// Never in a log.
impl std::fmt::Debug for RichText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RichText")
    }
}

/// The camera the machine's apps see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct CameraFormat {
    #[serde(rename = "w")]
    pub width: u32,
    #[serde(rename = "h")]
    pub height: u32,
    pub fps: u32,
    /// It takes other sizes too.
    #[serde(default)]
    pub flexible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Display {
    pub id: u32,
    pub name: String,
}

/// A Mac's displays, one of which is streamed to everyone.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Displays {
    pub selected: u32,
    pub available: Vec<Display>,
    /// It can add a display that matches this client's window.
    #[serde(rename = "virtual")]
    pub matching: Option<MatchingDisplay>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct MatchingDisplay {
    pub on: bool,
}

/// A horizontal band of the screen, encoded as its own H.264 stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "(u32, u32)")]
pub struct Stripe {
    pub y: u32,
    pub height: u32,
}

impl From<(u32, u32)> for Stripe {
    fn from((y, height): (u32, u32)) -> Self {
        Self { y, height }
    }
}

/// What the machine does with files. Mirrors FileAccess in FileRequest.swift.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileAccess {
    pub upload: bool,
    pub download: bool,
    /// Name of the upload folder.
    pub folder: String,
    /// Files can be dropped into the app under the pointer.
    pub drops_into_apps: bool,
}

/// The desktop, sent on connect and after every resize.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Hello {
    pub width: u32,
    pub height: u32,
    /// Never empty.
    pub stripes: Vec<Stripe>,
    /// "linux", "macos" or "windows".
    pub os: Option<String>,
    pub read_only: bool,
    pub files: Option<FileAccess>,
    /// It takes this client's microphone.
    pub microphone: bool,
    /// It takes this client's camera.
    pub camera: Option<CameraFormat>,
    /// Its --framerate; 0 if it doesn't take `Command::FrameRate`.
    pub max_frame_rate: u32,
    /// It resizes its desktop to the client's window: desktop pixels per point.
    pub resize: Option<f64>,
    pub displays: Option<Displays>,
    /// Large clipboard images go in parts.
    pub clipboard_parts: bool,
    /// The microphone and camera can have sockets of their own.
    pub media_sockets: bool,
}

/// One stripe's update: a 16-byte header, then Annex B H.264.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPacket {
    pub keyframe: bool,
    pub frame: u32,
    /// From the change on the desktop until it was sent, in 0.1 ms.
    pub pipeline: u32,
    pub stripe: usize,
    /// How many stripe updates make up this frame. Never 0.
    pub parts: usize,
    pub y: u32,
    pub payload: Bytes,
}

/// The remote cursor; drawn locally so the pointer has no stream latency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    /// RGBA rows, not premultiplied. Empty when the remote hides its cursor.
    pub rgba: Bytes,
}

impl ServerMessage {
    /// None for a message that isn't understood.
    pub fn parse_text(text: &str) -> Option<Self> {
        // A field for another message may have a different type in a newer protocol.
        #[derive(Deserialize)]
        struct Envelope<'a> {
            #[serde(borrow)]
            t: Cow<'a, str>,
            #[serde(borrow)]
            s: Option<&'a RawValue>,
            #[serde(borrow)]
            d: Option<&'a RawValue>,
            #[serde(borrow)]
            on: Option<&'a RawValue>,
            #[serde(borrow)]
            key: Option<&'a RawValue>,
        }
        // serde also accepts structs as positional arrays. Only objects are messages.
        if !text.trim_start().starts_with('{') {
            return None;
        }
        let m: Envelope = serde_json::from_str(text).ok()?;
        match m.t.as_ref() {
            "hello" => Hello::parse(text).map(Self::Hello),
            "ping" => {
                let stamp = m.s?.get();
                if stamp.len() > 256 {
                    return None;
                }
                // Never round a timestamp through a floating-point number.
                let stamp = if stamp.starts_with('"') {
                    serde_json::from_str(stamp).ok()?
                } else {
                    stamp.parse::<u64>().ok()?.to_string()
                };
                #[derive(Deserialize, Default)]
                #[serde(rename_all = "camelCase", default)]
                struct Raw {
                    rtt: Option<f64>,
                    mic_used: Option<bool>,
                    encoder: Option<String>,
                    quic: Option<u32>,
                }
                let raw: Raw = serde_json::from_str(text).unwrap_or_default();
                Some(Self::Ping(Ping {
                    stamp,
                    rtt: raw.rtt.filter(|ms| *ms > 0. && ms.is_finite()),
                    microphone_used: raw.mic_used,
                    encoder: raw
                        .encoder
                        .filter(|s| s.len() <= 200 && !s.contains(char::is_control)),
                    quic: raw.quic,
                }))
            }
            "clip" => {
                let text: String = serde_json::from_str(m.d?.get()).ok()?;
                (text.len() <= crate::clipboard::ClipboardItem::MAX_BYTES)
                    .then_some(Self::Clipboard(text))
            }
            "mic" => Some(Self::Microphone(serde_json::from_str(m.on?.get()).ok()?)),
            "cam" => {
                #[derive(Deserialize)]
                struct Raw {
                    on: bool,
                    #[serde(default)]
                    want: bool,
                }
                let raw: Raw = serde_json::from_str(text).ok()?;
                Some(Self::Camera {
                    on: raw.on,
                    want: raw.on && raw.want,
                })
            }
            "camkf" => Some(Self::CameraKeyframe),
            kind @ ("voice" | "webcam") => {
                let key: String = serde_json::from_str(m.key?.get()).ok()?;
                (key.len() <= 256).then_some(Self::MediaKey {
                    camera: kind == "webcam",
                    key,
                })
            }
            "vdisp" => {
                #[derive(Deserialize)]
                struct Raw {
                    error: String,
                }
                let raw: Raw = serde_json::from_str(text).ok()?;
                Some(Self::DisplayError(
                    raw.error
                        .chars()
                        .take(200)
                        .filter(|c| !c.is_control())
                        .collect(),
                ))
            }
            "quic" => {
                #[derive(Deserialize)]
                struct Raw {
                    port: u16,
                    hashes: Vec<String>,
                    addrs: Vec<String>,
                    key: String,
                }
                if text.len() > 16 << 10 {
                    return None;
                }
                let r: Raw = serde_json::from_str(text).ok()?;
                Some(Self::QuicOffer(QuicOffer {
                    port: r.port,
                    hashes: r.hashes,
                    addrs: r.addrs,
                    key: r.key,
                }))
            }
            "quicEpoch" => {
                #[derive(Deserialize)]
                struct Raw {
                    seq: u32,
                }
                let raw: Raw = serde_json::from_str(text).ok()?;
                Some(Self::QuicEpoch(raw.seq))
            }
            "close" => Some(Self::Close),
            _ => None,
        }
    }

    /// None for a message that isn't understood or is cut short.
    pub fn parse_binary(b: Bytes) -> Option<Self> {
        match *b.first()? {
            1 => VideoPacket::parse(b).map(Self::Video),
            2 if (2..=4001).contains(&b.len()) => Some(Self::Audio(b.slice(1..))),
            3 => CursorImage::parse(b).map(Self::Cursor),
            4 if (2..=crate::clipboard::ClipboardItem::MAX_BYTES + 1).contains(&b.len()) => {
                Some(Self::ClipboardImage(b.slice(1..)))
            }
            8 => RichText::parse(b).map(Self::ClipboardRich),
            6 => Some(Self::ClearPatches(b)),
            7 => Some(Self::Patch(b)),
            _ => None,
        }
    }
}

impl RichText {
    fn parse(b: Bytes) -> Option<Self> {
        if b.len() < 9 || b.len() > crate::clipboard::ClipboardItem::MAX_BYTES {
            return None;
        }
        let size = |i| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
        let html = size(1).checked_add(9)?;
        let png = html.checked_add(size(5))?;
        if png > b.len() {
            return None;
        }
        let text = |part: &[u8]| Some(std::str::from_utf8(part).ok()?.to_owned());
        Some(Self {
            text: text(&b[9..html])?,
            html: text(&b[html..png])?,
            png: b.slice(png..),
        })
    }
}

impl Hello {
    fn parse(text: &str) -> Option<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw<'a> {
            w: u32,
            h: u32,
            stripes: Option<Vec<Stripe>>,
            os: Option<String>,
            read_only: Option<bool>,
            #[serde(borrow)]
            files: Option<&'a RawValue>,
            mic: Option<bool>,
            #[serde(borrow)]
            camera: Option<&'a RawValue>,
            #[serde(borrow)]
            resize: Option<&'a RawValue>,
            #[serde(borrow)]
            displays: Option<&'a RawValue>,
            max_frame_rate: Option<u32>,
            clip_chunks: Option<bool>,
            media_uplinks: Option<bool>,
        }
        #[derive(Deserialize)]
        struct Resize {
            scale: f64,
        }
        // As with files, one that isn't understood is only missing itself.
        fn part<'a, T: Deserialize<'a>>(value: Option<&'a RawValue>) -> Option<T> {
            serde_json::from_str(value?.get()).ok()
        }
        // A hello describes the desktop and is copied into the session and saved library.
        if text.len() > 64 << 10 {
            return None;
        }
        let r: Raw = serde_json::from_str(text).ok()?;
        if r.w == 0
            || r.h == 0
            || r.w > 65535
            || r.h > 65535
            || u64::from(r.w) * u64::from(r.h) > 8192 * 8192
            || r.os
                .as_ref()
                .is_some_and(|s| s.len() > 64 || s.contains(char::is_control))
        {
            return None;
        }
        let mut stripes = r.stripes.unwrap_or_default();
        if stripes.is_empty() {
            stripes.push(Stripe { y: 0, height: r.h });
        }
        // As in the server's stripe_layout: at most 16 adjacent, nonempty bands.
        if stripes.len() > 16 {
            return None;
        }
        let mut y = 0;
        for stripe in &stripes {
            if stripe.y != y || stripe.height == 0 {
                return None;
            }
            y = stripe.y.checked_add(stripe.height)?;
        }
        if y != r.h {
            return None;
        }
        let read_only = r.read_only.unwrap_or_default();
        let mut files = r.files.and_then(FileAccess::parse);
        if read_only && let Some(f) = &mut files {
            f.upload = false;
            f.drops_into_apps = false;
        }
        Some(Self {
            width: r.w,
            height: r.h,
            stripes,
            os: r.os,
            read_only,
            files,
            microphone: r.mic.unwrap_or_default() && !read_only,
            camera: part(r.camera).filter(|c: &CameraFormat| {
                !read_only
                    && (16..=4096).contains(&c.width)
                    && (16..=4096).contains(&c.height)
                    && (1..=240).contains(&c.fps)
            }),
            max_frame_rate: r.max_frame_rate.unwrap_or_default().min(1000),
            resize: part(r.resize)
                .map(|r: Resize| r.scale)
                .filter(|scale| !read_only && (0.25..=8.).contains(scale)),
            displays: part(r.displays).filter(|d: &Displays| {
                d.available.len() <= 32
                    && d.available
                        .iter()
                        .all(|d| d.name.len() <= 200 && !d.name.contains(char::is_control))
            }),
            clipboard_parts: r.clip_chunks.unwrap_or_default(),
            media_sockets: r.media_uplinks.unwrap_or_default() && !read_only,
        })
    }
}

impl FileAccess {
    // An unrecognized file configuration mustn't cost the whole hello.
    fn parse(value: &RawValue) -> Option<Self> {
        #[derive(Deserialize)]
        struct Raw {
            upload: Option<bool>,
            download: Option<bool>,
            dir: Option<String>,
            drop: Option<bool>,
        }
        if !value.get().starts_with('{') {
            return None;
        }
        let r: Raw = serde_json::from_str(value.get()).ok()?;
        Some(Self {
            upload: r.upload.unwrap_or_default(),
            download: r.download.unwrap_or_default(),
            folder: r.dir.unwrap_or_default(),
            drops_into_apps: r.drop.unwrap_or_default(),
        })
    }
}

fn u16_at(b: &[u8], i: usize) -> u32 {
    u16::from_be_bytes([b[i], b[i + 1]]).into()
}

impl VideoPacket {
    pub const HEADER: usize = 16;

    pub fn parse(b: Bytes) -> Option<Self> {
        if b.len() <= Self::HEADER || b[0] != 1 || b[12] == 0 {
            return None;
        }
        Some(Self {
            keyframe: b[1] & 1 == 1,
            frame: u32::from_be_bytes([b[2], b[3], b[4], b[5]]),
            pipeline: u32::from_be_bytes([b[6], b[7], b[8], b[9]]),
            stripe: b[10].into(),
            parts: b[12].into(),
            y: u16_at(&b, 14),
            payload: b.slice(Self::HEADER..),
        })
    }
}

impl CursorImage {
    pub fn is_hidden(&self) -> bool {
        self.rgba.is_empty()
    }

    pub fn parse(b: Bytes) -> Option<Self> {
        if b.len() < 14 || b[0] != 3 {
            return None;
        }
        let (width, height) = (u16_at(&b, 2), u16_at(&b, 4));
        let end = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?
            .checked_add(14)?;
        (b.len() == end && width <= 1024 && height <= 1024).then(|| Self {
            width,
            height,
            hot_x: u16_at(&b, 6),
            hot_y: u16_at(&b, 8),
            rgba: b.slice(14..end),
        })
    }
}

/// What the client sends: short comma-separated text messages.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Acknowledges a frame and every one before it. The server's rate control runs on these.
    Ack(u32),
    Pong(String),
    Video(bool),
    /// Desktop audio starts off until the client requests it.
    Audio(bool),
    Keyframe,
    /// Desktop pixels.
    Move {
        x: i32,
        y: i32,
    },
    /// X button numbers: 1 left, 2 middle, 3 right, 8 back, 9 forward.
    Button {
        number: u32,
        down: bool,
    },
    /// Desktop pixels; positive `dy` scrolls down.
    Scroll {
        dx: f64,
        dy: f64,
    },
    /// An X keysym.
    Key {
        keysym: u32,
        down: bool,
    },
    /// Lets go of every viewer's keys and buttons.
    ReleaseAll,
    Clipboard(String),
    Microphone(bool),
    /// The most frames per second this screen can show. Servers that don't know it ignore it.
    FrameRate(u32),
    /// All of a frame is here; `Ack` follows once it's decoded.
    Received(u32),
    Camera(bool),
    /// New keys for the microphone's or camera's own socket.
    RenewMicrophone,
    RenewCamera,
    /// A desktop of this size, in pixels.
    Resize {
        width: u32,
        height: u32,
    },
    ShowDisplay(u32),
    /// Make, or resize, a display of this many points for this window.
    MatchDisplay {
        width: u32,
        height: u32,
        hidpi: bool,
    },
    LeaveMatchingDisplay,
    /// This client shows exact patches.
    Exact(bool),
    ClipboardParts,
    /// This client takes `ServerMessage::ClipboardRich`.
    ClipboardRich,
}

impl Command {
    pub fn text(&self) -> String {
        let on = |b: &bool| u8::from(*b);
        let tenths = |v: &f64| (v * 10.0).round() / 10.0 + 0.0;
        match self {
            Self::Ack(f) => format!("a,{f}"),
            Self::Pong(s) => format!("po,{s}"),
            Self::Video(b) => format!("v,{}", on(b)),
            Self::Audio(b) => format!("au,{}", on(b)),
            Self::Keyframe => "kf".into(),
            Self::Move { x, y } => format!("m,{x},{y}"),
            Self::Button { number, down } => format!("b,{number},{}", on(down)),
            Self::Scroll { dx, dy } => format!("sp,{:.1},{:.1}", tenths(dx), tenths(dy)),
            Self::Key { keysym, down } => format!("k,{keysym},{}", on(down)),
            Self::ReleaseAll => "r".into(),
            Self::Clipboard(t) => format!("c,{t}"),
            Self::Microphone(b) => format!("mi,{}", on(b)),
            Self::FrameRate(n) => format!("fr,{n}"),
            Self::Received(f) => format!("g,{f}"),
            Self::Camera(b) => format!("ca,{}", on(b)),
            Self::RenewMicrophone => "vr".into(),
            Self::RenewCamera => "cr".into(),
            Self::Resize { width, height } => format!("sz,{width},{height}"),
            Self::ShowDisplay(id) => format!("ds,{id}"),
            Self::MatchDisplay {
                width,
                height,
                hidpi,
            } => format!("vd,1,{width},{height},{}", on(hidpi)),
            Self::LeaveMatchingDisplay => "vd,0".into(),
            Self::Exact(b) => format!("px,{}", on(b)),
            Self::ClipboardParts => "cc".into(),
            Self::ClipboardRich => "rc".into(),
        }
    }
}

/// First byte of binary messages to the server.
pub const CLIPBOARD_IMAGE: u8 = 0x11;
pub const MICROPHONE: u8 = 0x12;
pub const CAMERA: u8 = 0x14;
/// Intermediate parts of a clipboard message, from the server and to it.
pub const CLIPBOARD_PART: u8 = 0x05;
pub const CLIPBOARD_PART_UP: u8 = 0x15;
/// The payload bytes of every part but the last.
pub const PART_BYTES: usize = 64 << 10;
/// A microphone or camera message on the main socket, with a u32 timestamp in front.
pub const TIMED_MEDIA: u8 = 0x16;

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(fields: &str) -> Hello {
        let json = format!(r#"{{"t":"hello","w":640,"h":480{fields}}}"#);
        let Some(ServerMessage::Hello(h)) = ServerMessage::parse_text(&json) else {
            panic!("not a hello")
        };
        h
    }

    #[test]
    fn hello_describes_the_desktop() {
        let text = r#"{"audio":true,"files":{"dir":"Downloads","drop":true},"h":800,"mic":false,"os":"linux","stripes":[[0,400],[400,400]],"t":"hello","w":1280,"future":[1]}"#;
        let Some(ServerMessage::Hello(h)) = ServerMessage::parse_text(text) else {
            panic!("not a hello")
        };
        assert_eq!((h.width, h.height), (1280, 800));
        assert_eq!(
            h.stripes,
            [Stripe::from((0, 400)), Stripe::from((400, 400))]
        );
        assert_eq!(h.os.as_deref(), Some("linux"));
        assert!(!h.read_only);
    }

    #[test]
    fn hello_without_stripes_is_one_stripe() {
        let h = hello("");
        assert_eq!(h.stripes, [Stripe { y: 0, height: 480 }]);
        assert!(!h.read_only && !h.microphone && h.files.is_none());
        assert_eq!(hello(r#","stripes":null,"mic":null,"readOnly":null"#), h);
        let watched = hello(r#","readOnly":true"#);
        assert!(watched.read_only);
        assert_eq!(watched.stripes, h.stripes);
    }

    #[test]
    fn file_permissions_and_folder() {
        let linux =
            hello(r#","files":{"upload":true,"download":false,"dir":"Downloads","drop":true}"#);
        assert_eq!(
            linux.files,
            Some(FileAccess {
                upload: true,
                download: false,
                folder: "Downloads".into(),
                drops_into_apps: true,
            })
        );
        assert_eq!(hello(r#","files":{}"#).files, Some(FileAccess::default()));
        let watched = hello(
            r#","readOnly":true,"files":{"upload":true,"download":true,"dir":"Home","drop":true}"#,
        );
        assert_eq!(
            watched.files,
            Some(FileAccess {
                download: true,
                folder: "Home".into(),
                ..FileAccess::default()
            })
        );
        for bad in ["7", "[]", "null", r#"{"upload":"yes"}"#, r#"{"dir":false}"#] {
            assert_eq!(hello(&format!(r#","files":{bad}"#)).files, None);
        }
    }

    #[test]
    fn microphone_is_for_viewers_who_may_use_it() {
        for (fields, takes) in [
            (r#","mic":true"#, true),
            (r#","mic":false"#, false),
            (r#","os":"linux""#, false),
            (r#","mic":true,"readOnly":true"#, false),
        ] {
            assert_eq!(hello(fields).microphone, takes);
        }
        for on in [true, false] {
            let text = format!(r#"{{"t":"mic","on":{on}}}"#);
            assert_eq!(
                ServerMessage::parse_text(&text),
                Some(ServerMessage::Microphone(on))
            );
        }
    }

    #[test]
    fn display_error_is_safe_for_a_desktop_label() {
        assert_eq!(
            ServerMessage::parse_text(r#"{"t":"vdisp","error":"bad\u0000display"}"#),
            Some(ServerMessage::DisplayError("baddisplay".into()))
        );
    }

    #[test]
    fn ping_is_echoed_exactly() {
        for (sent, text) in [
            (
                r#"{"t":"ping","s":18446744073709551615}"#,
                "18446744073709551615",
            ),
            (
                r#"{"t":"ping","s":9007199254740993,"rtt":0,"quic":null}"#,
                "9007199254740993",
            ),
            (r#"{"t":"ping","s":"00ff00ff00ff00ff"}"#, "00ff00ff00ff00ff"),
            (r#"{"t":"ping","s":"\u0061\"b"}"#, "a\"b"),
        ] {
            assert_eq!(
                ServerMessage::parse_text(sent),
                Some(ServerMessage::Ping(Ping {
                    stamp: text.into(),
                    ..Ping::default()
                }))
            );
        }
        assert_eq!(
            Command::Pong("9007199254740993".into()).text(),
            "po,9007199254740993"
        );
    }

    #[test]
    fn unknown_and_broken_text_is_ignored() {
        for bad in [
            "",
            "{",
            "[]",
            r#"["close"]"#,
            r#"{"t":"later"}"#,
            r#"{"t":"hello"}"#,
            r#"{"t":"hello","w":-1,"h":1}"#,
            r#"{"t":"hello","w":1,"h":1,"stripes":[[0]]}"#,
            r#"{"t":"hello","w":1,"h":1,"stripes":[[1,4294967295]]}"#,
            r#"{"t":"hello","w":1,"h":1,"stripes":[[0,2]]}"#,
            r#"{"t":"ping"}"#,
            r#"{"t":"ping","s":-1}"#,
            r#"{"t":"ping","s":[]}"#,
            r#"{"t":"ping","s":18446744073709551616}"#,
            r#"{"t":"ping","s":1.5}"#,
            r#"{"t":"clip"}"#,
            r#"{"t":"clip","d":false}"#,
            r#"{"t":"mic","on":"yes"}"#,
        ] {
            assert_eq!(ServerMessage::parse_text(bad), None);
        }
        assert_eq!(
            ServerMessage::parse_text(r#"{"t":"close","reason":"stalled","on":"future"}"#),
            Some(ServerMessage::Close)
        );
    }

    #[test]
    fn commands() {
        use Command::*;
        for (command, text) in [
            (Ack(u32::MAX), "a,4294967295"),
            (Video(true), "v,1"),
            (Video(false), "v,0"),
            (Audio(true), "au,1"),
            (Audio(false), "au,0"),
            (Move { x: 10, y: 20 }, "m,10,20"),
            (
                Button {
                    number: 3,
                    down: true,
                },
                "b,3,1",
            ),
            (
                Scroll {
                    dx: 0.0,
                    dy: -12.34,
                },
                "sp,0.0,-12.3",
            ),
            (
                Scroll {
                    dx: -0.01,
                    dy: 12.34,
                },
                "sp,0.0,12.3",
            ),
            (
                Key {
                    keysym: 65,
                    down: false,
                },
                "k,65,0",
            ),
            (Clipboard("hello, 世界\n📝".into()), "c,hello, 世界\n📝"),
            (Microphone(true), "mi,1"),
            (Microphone(false), "mi,0"),
            (FrameRate(144), "fr,144"),
            (Keyframe, "kf"),
            (ReleaseAll, "r"),
        ] {
            assert_eq!(command.text(), text);
        }
    }

    fn as_bytes_and_slice(data: &[u8]) -> [Bytes; 2] {
        let padded = Bytes::from([&[9, 9, 9][..], data].concat());
        [Bytes::copy_from_slice(data), padded.slice(3..)]
    }

    #[test]
    fn clipboard_text_and_image() {
        assert_eq!(
            ServerMessage::parse_text(r#"{"t":"clip","d":"hello, 世界\n📝"}"#),
            Some(ServerMessage::Clipboard("hello, 世界\n📝".into()))
        );
        let png = Bytes::from_static(b"\x89PNG\r\n\x1a\n");
        for msg in as_bytes_and_slice(&[&[4][..], &png].concat()) {
            assert_eq!(
                ServerMessage::parse_binary(msg),
                Some(ServerMessage::ClipboardImage(png.clone()))
            );
        }
    }

    #[test]
    fn audio_keeps_the_whole_opus_packet() {
        let packet = Bytes::from_static(&[2, 0xf8, 0xff, 0xfe]);
        assert_eq!(
            ServerMessage::parse_binary(packet.clone()),
            Some(ServerMessage::Audio(packet.slice(1..)))
        );
    }

    #[test]
    fn video_header() {
        // Keyframe and paintover, pipeline time 123, stripe 2 of 4, 3 updates.
        let msg = [
            1, 3, 0xfe, 0xed, 0xbe, 0xef, 0, 0, 0, 123, 2, 4, 3, 0, 4, 0xb0, 0, 0, 1, 0x65,
        ];
        for data in as_bytes_and_slice(&msg) {
            assert_eq!(
                ServerMessage::parse_binary(data),
                Some(ServerMessage::Video(VideoPacket {
                    keyframe: true,
                    pipeline: 123,
                    frame: 0xfeed_beef,
                    stripe: 2,
                    parts: 3,
                    y: 1200,
                    payload: Bytes::from_static(&[0, 0, 1, 0x65]),
                }))
            );
        }
    }

    #[test]
    fn cursor_pixels_and_hidden_cursor() {
        let msg = Bytes::from_static(&[
            3, 0, 0, 2, 0, 1, 0, 1, 0, 0, 0, 0, 0, 7, 1, 2, 3, 4, 5, 6, 7, 8,
        ]);
        assert_eq!(
            ServerMessage::parse_binary(msg.clone()),
            Some(ServerMessage::Cursor(CursorImage {
                width: 2,
                height: 1,
                hot_x: 1,
                hot_y: 0,
                rgba: msg.slice(14..),
            }))
        );
        let hidden = Bytes::from_static(&[3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(
            ServerMessage::parse_binary(hidden),
            Some(ServerMessage::Cursor(c)) if c.is_hidden()
        ));
    }

    #[test]
    fn truncated_and_hostile_binary() {
        for whole in [
            Bytes::from_static(&[1, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 1]),
            Bytes::from_static(&[3, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4]),
            Bytes::from_static(&[4, 1]),
        ] {
            for n in 0..whole.len() {
                assert_eq!(ServerMessage::parse_binary(whole.slice(..n)), None);
            }
            assert!(ServerMessage::parse_binary(whole).is_some());
        }
        for bad in [
            &[0xff][..],
            &[1, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1], // no parts
            &[3, 0, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0],  // huge cursor
            &[3, 0, 128, 0, 128, 0, 0, 0, 0, 0, 0, 0, 0, 0],      // 4 GiB
        ] {
            assert_eq!(
                ServerMessage::parse_binary(Bytes::copy_from_slice(bad)),
                None
            );
        }

        // Reproducible short packets, including unknown tags.
        let mut seed = 0x1234_5678u32;
        for i in 0..2000 {
            let mut data = vec![0; 1 + i % 41];
            data[0] = (i % 6) as u8;
            for byte in &mut data[1..] {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *byte = seed as u8;
            }
            let _ = ServerMessage::parse_binary(data.into());
        }
    }

    #[test]
    fn hostile_metadata_does_not_reach_the_decoder_or_saved_machines() {
        for text in [
            r#"{"t":"hello","w":4294967295,"h":10}"#,
            r#"{"t":"hello","w":10,"h":10,"stripes":[[0,10],[0,10]]}"#,
            r#"{"t":"hello","w":10,"h":10,"stripes":[[0,0]]}"#,
            &format!(
                r#"{{"t":"hello","w":10,"h":10,"os":"{}"}}"#,
                "x".repeat(100000)
            ),
            &format!(r#"{{"t":"ping","s":"{}"}}"#, "x".repeat(100000)),
        ] {
            assert!(ServerMessage::parse_text(text).is_none());
        }
        let mut cursor = vec![0; 1024 * 1024];
        cursor[0] = 3;
        assert!(ServerMessage::parse_binary(cursor.into()).is_none());
    }
}
