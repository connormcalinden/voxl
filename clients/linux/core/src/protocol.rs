//! Messages over `/ws`. Mirrors VoxlProtocol/{ServerMessage,Command,FileRequest}.swift and
//! web/src/protocol.ts. Unknown messages and fields are ignored.

use bytes::Bytes;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq)]
pub enum ServerMessage {
    Hello(Hello),
    /// The server's timestamp as the exact text it sent; the pong echoes it.
    Ping(String),
    Clipboard(String),
    /// The server drops this connection; reconnect.
    Close,
    Video(VideoPacket),
    /// One Opus packet of desktop audio.
    Audio(Bytes),
    Cursor(CursorImage),
    ClipboardImage(Bytes),
    /// This client has the machine's microphone, or lost it to another one.
    Microphone(bool),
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
#[derive(Debug, Clone, PartialEq)]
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
}

/// One stripe's update: a 16-byte header, then Annex B H.264.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPacket {
    pub keyframe: bool,
    pub frame: u32,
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
        #[derive(Deserialize)]
        struct Envelope<'a> {
            t: &'a str,
            #[serde(borrow)]
            s: Option<&'a serde_json::value::RawValue>,
            d: Option<serde_json::Value>,
            on: Option<bool>,
        }
        let m: Envelope = serde_json::from_str(text).ok()?;
        match m.t {
            "hello" => Hello::parse(text).map(Self::Hello),
            "ping" => Some(Self::Ping(m.s?.get().trim_matches('"').to_owned())),
            "clip" => Some(Self::Clipboard(m.d?.as_str()?.to_owned())),
            "mic" => Some(Self::Microphone(m.on?)),
            "close" => Some(Self::Close),
            _ => None,
        }
    }

    /// None for a message that isn't understood or is cut short.
    pub fn parse_binary(b: Bytes) -> Option<Self> {
        match *b.first()? {
            1 => VideoPacket::parse(b).map(Self::Video),
            2 => Some(Self::Audio(b.slice(1..))),
            3 => CursorImage::parse(b).map(Self::Cursor),
            4 if b.len() > 1 => Some(Self::ClipboardImage(b.slice(1..))),
            _ => None,
        }
    }
}

impl Hello {
    fn parse(text: &str) -> Option<Self> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            w: u32,
            h: u32,
            #[serde(default)]
            stripes: Vec<Stripe>,
            os: Option<String>,
            #[serde(default)]
            read_only: bool,
            files: Option<serde_json::Value>,
            #[serde(default)]
            mic: bool,
        }
        let r: Raw = serde_json::from_str(text).ok()?;
        let stripes = if r.stripes.is_empty() {
            vec![Stripe { y: 0, height: r.h }]
        } else {
            r.stripes
        };
        let files = r.files.as_ref().and_then(FileAccess::parse).map(|mut f| {
            f.upload &= !r.read_only;
            f.drops_into_apps &= !r.read_only;
            f
        });
        Some(Self {
            width: r.w,
            height: r.h,
            stripes,
            os: r.os,
            read_only: r.read_only,
            files: files.filter(|f| f.upload || f.download),
            microphone: r.mic && !r.read_only,
        })
    }
}

impl FileAccess {
    /// TODO(protocol): match FileRequest.swift and the server's hello exactly.
    fn parse(_v: &serde_json::Value) -> Option<Self> {
        None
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
        let end = 14 + width as usize * height as usize * 4;
        (b.len() >= end).then(|| Self {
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
}

impl Command {
    pub fn text(&self) -> String {
        let on = |b: &bool| u8::from(*b);
        let tenths = |v: &f64| (v * 10.0).round() / 10.0 + 0.0;
        match self {
            Self::Ack(f) => format!("a,{f}"),
            Self::Pong(s) => format!("po,{s}"),
            Self::Video(b) => format!("v,{}", on(b)),
            Self::Keyframe => "kf".into(),
            Self::Move { x, y } => format!("m,{x},{y}"),
            Self::Button { number, down } => format!("b,{number},{}", on(down)),
            Self::Scroll { dx, dy } => format!("sp,{},{}", tenths(dx), tenths(dy)),
            Self::Key { keysym, down } => format!("k,{keysym},{}", on(down)),
            Self::ReleaseAll => "r".into(),
            Self::Clipboard(t) => format!("c,{t}"),
            Self::Microphone(b) => format!("mi,{}", on(b)),
        }
    }
}

/// First byte of binary messages to the server.
pub const CLIPBOARD_IMAGE: u8 = 0x11;
pub const MICROPHONE: u8 = 0x12;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_with_defaults() {
        let Some(ServerMessage::Hello(h)) =
            ServerMessage::parse_text(r#"{"t":"hello","w":800,"h":600,"new":[1]}"#)
        else {
            panic!("not a hello")
        };
        assert_eq!(h.stripes, [Stripe { y: 0, height: 600 }]);
        assert!(!h.read_only && !h.microphone && h.files.is_none());
    }

    #[test]
    fn ping_is_echoed_exactly() {
        for (sent, text) in [
            (
                r#"{"t":"ping","s":18446744073709551615}"#,
                "18446744073709551615",
            ),
            (r#"{"t":"ping","s":"a1"}"#, "a1"),
        ] {
            assert_eq!(
                ServerMessage::parse_text(sent),
                Some(ServerMessage::Ping(text.into()))
            );
        }
    }

    #[test]
    fn scroll_is_rounded_to_tenths() {
        assert_eq!(
            Command::Scroll {
                dx: -0.01,
                dy: 12.34
            }
            .text(),
            "sp,0,12.3"
        );
    }
}
