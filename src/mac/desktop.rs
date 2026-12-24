//! Cursor shape tracking and two-way clipboard sync (text and images) on macOS.
//! Clients draw the cursor themselves from the images sent here, as on Linux.

use super::ffi::*;
use crate::hub::{Hub, Out};
use crate::rich::{self, Piece, Run};
use bytes::Bytes;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AnyThread;
#[allow(deprecated)]
use objc2_app_kit::{
    NSAttributedStringAppKitDocumentFormats as _, NSBitmapImageFileType, NSBitmapImageRep,
    NSCursor, NSFont, NSFontDescriptorSymbolicTraits, NSPasteboard, NSPasteboardTypePNG,
    NSPasteboardTypeString, NSPasteboardTypeTIFF, NSTextAttachment,
};
use objc2_foundation::{
    NSAttributedString, NSData, NSDictionary, NSRange, NSRect, NSSize, NSString,
};
use objc2_foundation::{NSNumber, NSURL};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

/// Clipboard contents exchanged with clients.
pub enum ClipContent {
    Text(String),
    /// PNG bytes.
    Image(Vec<u8>),
}

pub struct ClipboardMode {
    pub to_server: bool,
    pub to_client: bool,
}

/// Largest image moved through the clipboard.
const MAX_IMAGE: usize = 15 << 20;

/// What copied pictures come as, apart from PNG.
const IMAGES: [&str; 4] = [
    "public.tiff",
    "public.jpeg",
    "public.heic",
    "com.compuserve.gif",
];

/// Rich text with its attachments. Notes and TextEdit put a copied picture only in here.
const RTFD: &str = "com.apple.flat-rtfd";

/// Pictures sent inside text, all together. Base64 makes them a third larger.
const MAX_INLINE: usize = 7 << 20;
/// The first of them again as PNG, for apps that take only a picture.
const MAX_FIRST: usize = 4 << 20;
/// Pictures taken from one copy.
const MAX_PICTURES: usize = 50;
/// Largest HTML passed on from the app that was copied from.
const MAX_HTML: usize = 2 << 20;

/// Held around AppKit's pasteboard, rich text and picture code. The cursor, the clipboard
/// and pastes have threads of their own, and AppKit crashes when some of it overlaps.
static APPKIT: Mutex<()> = Mutex::new(());

/// How long a paste, or capture starting, waits for a copy being read. Input waits with a
/// paste, and reading can take as long as the app that was copied from likes.
const APPKIT_WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct ClipState {
    /// Pasteboard change count after our own last write (not echoed back to clients).
    own_change: isize,
}

/// Sets the Mac's clipboard; returns once it holds the new contents, so a paste
/// shortcut injected right afterwards pastes them.
#[derive(Clone)]
pub struct ClipboardHandle {
    hub: Arc<Hub>,
    state: Arc<Mutex<ClipState>>,
    to_server: bool,
}

impl ClipboardHandle {
    pub fn set_blocking(&self, content: ClipContent) {
        if !self.to_server {
            return;
        }
        let _one = APPKIT.try_lock_for(APPKIT_WAIT);
        let pb = NSPasteboard::generalPasteboard();
        let mut st = self.state.lock();
        pb.clearContents();
        match content {
            ClipContent::Text(t) => {
                unsafe { pb.setString_forType(&NSString::from_str(&t), NSPasteboardTypeString) };
                self.hub.paste_echo.note(t.as_bytes());
            }
            ClipContent::Image(png) => {
                self.hub.paste_echo.note(&png);
                let data = NSData::with_bytes(&png);
                unsafe { pb.setData_forType(Some(&data), NSPasteboardTypePNG) };
                // Many Mac apps only read TIFF images from the pasteboard.
                if let Some(tiff) = NSBitmapImageRep::imageRepWithData(&data)
                    .and_then(|rep| rep.TIFFRepresentation())
                {
                    unsafe { pb.setData_forType(Some(&tiff), NSPasteboardTypeTIFF) };
                }
            }
        }
        st.own_change = pb.changeCount();
    }
}

fn hash(data: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut h);
    h.finish()
}

pub fn spawn(
    _display: Option<String>,
    hub: Arc<Hub>,
    mode: ClipboardMode,
) -> Result<ClipboardHandle, String> {
    let state = Arc::new(Mutex::new(ClipState::default()));
    let handle = ClipboardHandle {
        hub: hub.clone(),
        state: state.clone(),
        to_server: mode.to_server,
    };
    if !super::show_cursor() {
        let h = hub.clone();
        std::thread::Builder::new()
            .name("cursor".into())
            .spawn(move || cursor_loop(h))
            .unwrap();
    }
    if mode.to_client {
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || clipboard_loop(hub, state))
            .unwrap();
    }
    Ok(handle)
}

/// Whether the system cursor can be read; if not, capture draws it into the video.
#[allow(deprecated)]
pub fn cursor_readable() -> bool {
    let _one = APPKIT.try_lock_for(APPKIT_WAIT);
    NSCursor::currentSystemCursor().is_some()
}

fn clipboard_loop(hub: Arc<Hub>, state: Arc<Mutex<ClipState>>) {
    let pb = NSPasteboard::generalPasteboard();
    let mut seen = pb.changeCount();
    loop {
        if hub.clients.lock().is_empty() {
            hub.wait_clients();
            seen = pb.changeCount();
            continue;
        }
        // The change count is cheap to read; a copy reaches viewers within 50 ms.
        std::thread::sleep(Duration::from_millis(50));
        let _one = APPKIT.lock();
        let n = pb.changeCount();
        if n == seen {
            continue;
        }
        seen = n;
        if state.lock().own_change == n {
            continue;
        }
        objc2::rc::autoreleasepool(|_| unsafe {
            let copied = pb
                .stringForType(NSPasteboardTypeString)
                .map(|s| s.to_string())
                .unwrap_or_default();
            let text = without_marks(&copied);
            let image = if blank(&text) {
                copied_image(&pb)
            } else {
                None
            };
            let Some(data) = image else {
                if text.is_empty() || hub.paste_echo.is_echo(copied.as_bytes()) {
                    return;
                }
                let msg = serde_json::json!({"t": "clip", "d": text}).to_string();
                hub.broadcast(|| Out::Text(msg.clone()));
                send_rich(&hub, &pb, &text, n);
                return;
            };
            if hub.paste_echo.is_echo(&data) {
                return;
            }
            let mut msg = Vec::with_capacity(data.len() + 1);
            msg.push(0x04);
            msg.extend_from_slice(&data);
            let b = Bytes::from(msg);
            hub.broadcast(|| Out::Bin(b.clone()));
            send_rich(&hub, &pb, "", n);
        });
    }
}

/// Follows the text or picture just sent with everything that was copied, if there is more
/// to it: formatting, or pictures and text together. `change` is the copy's change count.
fn send_rich(hub: &Hub, pb: &NSPasteboard, text: &str, change: isize) {
    let viewers = || -> Vec<_> {
        let all = hub.clients.lock();
        all.iter()
            .filter(|c| c.rich.load(std::sync::atomic::Ordering::Relaxed))
            .cloned()
            .collect()
    };
    if !super::rich_clipboard() || viewers().is_empty() {
        return;
    }
    let Some(msg) = rich_copy(pb, text) else {
        return;
    };
    // Something else may have been copied while the pictures were made ready.
    if pb.changeCount() == change {
        let b = Bytes::from(msg);
        for c in viewers() {
            c.send(Out::Bin(b.clone()));
        }
    }
}

fn rich_copy(pb: &NSPasteboard, text: &str) -> Option<Vec<u8>> {
    let data = |kind: &str| pb.dataForType(&NSString::from_str(kind));
    let rtfd = data(RTFD).and_then(|d| unsafe {
        NSAttributedString::initWithRTFD_documentAttributes(NSAttributedString::alloc(), &d, None)
    });
    let (parts, pictures) = rtfd.as_deref().map(read_rich).unwrap_or_default();
    if pictures.is_empty() || (text.is_empty() && pictures.len() == 1) {
        if text.is_empty() {
            return None;
        }
        if let Some(html) = data("public.html").filter(|d| (1..=MAX_HTML).contains(&d.len())) {
            let html = String::from_utf8(html.to_vec()).ok()?;
            return rich::message(text, &html, None);
        }
        let parts = if parts.is_empty() {
            let rtf = data("public.rtf")?;
            let rtf = unsafe {
                NSAttributedString::initWithRTF_documentAttributes(
                    NSAttributedString::alloc(),
                    &rtf,
                    None,
                )
            }?;
            read_rich(&rtf).0
        } else {
            parts
        };
        let pieces = parts.into_iter().filter_map(|p| p.map(Piece::Text));
        return rich::message(text, &rich::to_html(pieces.collect()), None);
    }
    let first = to_png(&pictures[0], MAX_FIRST);
    let (mut room, mut left) = (MAX_INLINE, pictures.len());
    let mut pictures = pictures.into_iter();
    let pieces = parts
        .into_iter()
        .filter_map(|part| {
            if let Some(run) = part {
                return Some(Piece::Text(run));
            }
            let picture = web_picture(&*pictures.next()?, room / left);
            left -= 1;
            let (mime, data) = picture?;
            room -= data.len();
            Some(Piece::Picture { mime, data })
        })
        .collect();
    rich::message(text, &rich::to_html(pieces), first.as_deref())
}

/// The runs of rich text, None where one of the pictures goes, and the pictures.
#[allow(clippy::type_complexity)]
fn read_rich(text: &NSAttributedString) -> (Vec<Option<Run>>, Vec<Retained<NSData>>) {
    let units: Vec<u16> = text.string().to_string().encode_utf16().collect();
    let (mut parts, mut pictures) = (Vec::new(), Vec::new());
    let mut at = 0;
    while at < units.len().min(text.length()) {
        let mut range = NSRange::new(at, 1);
        let attributes = unsafe { text.attributesAtIndex_effectiveRange(at, &mut range) };
        let end = (range.location + range.length).clamp(at + 1, units.len());
        let get = |key: &str| attributes.objectForKey(&NSString::from_str(key));
        let picture = get("NSAttachment").and_then(attached_picture);
        if let Some(picture) = picture.filter(|_| pictures.len() < MAX_PICTURES) {
            pictures.push(picture);
            parts.push(None);
            at = end;
            continue;
        }
        let traits = get("NSFont")
            .and_then(|f| f.downcast::<NSFont>().ok())
            .map(|f| f.fontDescriptor().symbolicTraits())
            .unwrap_or(NSFontDescriptorSymbolicTraits::empty());
        let line = |key| {
            get(key)
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .is_some_and(|n| n.integerValue() != 0)
        };
        let link = get("NSLink").and_then(|l| match l.downcast::<NSURL>() {
            Ok(url) => url.absoluteString(),
            Err(l) => l.downcast::<NSString>().ok(),
        });
        parts.push(Some(Run {
            text: String::from_utf16_lossy(&units[at..end]),
            bold: traits.contains(NSFontDescriptorSymbolicTraits::TraitBold),
            italic: traits.contains(NSFontDescriptorSymbolicTraits::TraitItalic),
            underline: line("NSUnderline"),
            strike: line("NSStrikethrough"),
            link: link.map(|l| l.to_string()),
        }));
        at = end;
    }
    (parts, pictures)
}

/// Plain text has a mark where each picture was, which other systems show as a box ("OBJ").
fn without_marks(text: &str) -> String {
    text.replace('\u{fffc}', "")
}

/// Whether copied text says nothing itself: only spaces and the placeholders of pictures.
fn blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || c == '\u{fffc}')
}

/// The picture on the pasteboard as a PNG that fits MAX_IMAGE.
fn copied_image(pb: &NSPasteboard) -> Option<Vec<u8>> {
    if let Some(png) = pb.dataForType(unsafe { NSPasteboardTypePNG }) {
        if (1..=MAX_IMAGE).contains(&png.len()) {
            return Some(png.to_vec());
        }
        if let Some(png) = to_png(&png, MAX_IMAGE) {
            return Some(png);
        }
    }
    IMAGES
        .iter()
        .find_map(|t| to_png(&*pb.dataForType(&NSString::from_str(t))?, MAX_IMAGE))
        .or_else(|| attached_image(&*pb.dataForType(&NSString::from_str(RTFD))?))
}

/// The first picture attached to rich text.
fn attached_image(rtfd: &NSData) -> Option<Vec<u8>> {
    let text = unsafe {
        NSAttributedString::initWithRTFD_documentAttributes(NSAttributedString::alloc(), rtfd, None)
    }?;
    let (_, pictures) = read_rich(&text);
    pictures.iter().find_map(|p| to_png(p, MAX_IMAGE))
}

/// The file of an attachment, if it's a picture.
fn attached_picture(attachment: Retained<AnyObject>) -> Option<Retained<NSData>> {
    let file = attachment
        .downcast::<NSTextAttachment>()
        .ok()?
        .fileWrapper()?;
    if !file.isRegularFile() {
        return None;
    }
    let data = file.regularFileContents()?;
    NSBitmapImageRep::imageRepWithData(&data)?;
    Some(data)
}

/// A picture as something every browser shows, in at most `limit` bytes.
fn web_picture(data: &NSData, limit: usize) -> Option<(&'static str, Vec<u8>)> {
    let bytes = data.to_vec();
    let jpeg = bytes.starts_with(b"\xff\xd8");
    // Not every app turns a photo the way its Exif data says, so those are written again.
    let turned = jpeg
        && bytes[..bytes.len().min(1 << 16)]
            .windows(4)
            .any(|w| w == b"Exif");
    if bytes.len() <= limit && !turned {
        for (start, mime) in [
            (&b"\x89PNG"[..], "image/png"),
            (b"GIF8", "image/gif"),
            (b"\xff\xd8", "image/jpeg"),
        ] {
            if bytes.starts_with(start) {
                return Some((mime, bytes));
            }
        }
    }
    let rep = NSBitmapImageRep::imageRepWithData(data)?;
    if !rep.hasAlpha() {
        for quality in [0.85, 0.5] {
            let quality = NSNumber::new_f64(quality);
            let options = NSDictionary::<NSString, AnyObject>::from_slices(
                &[&*NSString::from_str("NSImageCompressionFactor")],
                &[&*quality],
            );
            let jpeg = unsafe {
                rep.representationUsingType_properties(NSBitmapImageFileType::JPEG, &options)
            }?;
            if jpeg.len() <= limit {
                return Some(("image/jpeg", jpeg.to_vec()));
            }
        }
    }
    Some(("image/png", to_png(data, limit)?))
}

/// Any picture macOS reads as PNG, made smaller if it would exceed `limit` bytes.
fn to_png(data: &NSData, limit: usize) -> Option<Vec<u8>> {
    let rep = NSBitmapImageRep::imageRepWithData(data)?;
    let png = unsafe {
        rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }?;
    if png.len() <= limit {
        return Some(png.to_vec());
    }
    let (w, h) = (rep.pixelsWide() as f64, rep.pixelsHigh() as f64);
    let cg = rep.CGImage()?;
    let mut scale = (limit as f64 / png.len() as f64).sqrt();
    for _ in 0..8 {
        scale *= 0.9;
        let (w, h) = ((w * scale).max(1.0) as usize, (h * scale).max(1.0) as usize);
        let rgba = render_cg(Retained::as_ptr(&cg) as CGImageRef, w, h)?;
        let png = encode_png(&rgba, w, h)?;
        if png.len() <= limit {
            log::info!("copied image is too large; sending it at {w}x{h}");
            return Some(png);
        }
    }
    None
}

fn encode_png(rgba: &[u8], w: usize, h: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().ok()?.write_image_data(rgba).ok()?;
    Some(out)
}

/// Fast fingerprint of an NSImage's backing bitmap representation before creating a
/// CoreGraphics context and rasterizing/unpremultiplying it.
fn raw_image_hash(
    image: &objc2_app_kit::NSImage,
    w: usize,
    h: usize,
    hot_x: u16,
    hot_y: u16,
) -> Option<u64> {
    let reps = image.representations();
    if reps.len() != 1 {
        return None;
    }
    let rep = reps.objectAtIndex(0).downcast::<NSBitmapImageRep>().ok()?;
    let bpr = rep.bytesPerRow();
    let rows = rep.pixelsHigh();
    if bpr <= 0 || rows <= 0 {
        return None;
    }
    let len = (bpr as usize).checked_mul(rows as usize)?;
    if len > 4 * 1024 * 1024 {
        return None;
    }
    let ptr = rep.bitmapData();
    if ptr.is_null() {
        return None;
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (w, h, bpr, rows, hot_x, hot_y).hash(&mut hasher);
    unsafe { std::slice::from_raw_parts(ptr, len) }.hash(&mut hasher);
    Some(hasher.finish())
}

/// Polls the system cursor and sends its image whenever the shape changes.
#[allow(deprecated)]
fn cursor_loop(hub: Arc<Hub>) {
    let mut last_raw: Option<u64> = None;
    let mut last: Option<u64> = None;
    let mut serial = 0u32;
    loop {
        if hub.clients.lock().is_empty() {
            hub.wait_clients();
            continue;
        }
        let scale = super::GEOMETRY.lock().map(|g| g.scale()).unwrap_or(1.0);
        // While a copy is being read, the cursor keeps its shape.
        let one = APPKIT.try_lock_for(Duration::from_millis(5));
        objc2::rc::autoreleasepool(|_| {
            if one.is_none() {
                return;
            }
            let Some(cursor) = NSCursor::currentSystemCursor() else {
                return;
            };
            let image = cursor.image();
            let hot = cursor.hotSpot();
            let size: NSSize = image.size();
            let (w, h) = (
                (size.width * scale).round().max(1.0) as usize,
                (size.height * scale).round().max(1.0) as usize,
            );
            if w > 256 || h > 256 {
                return;
            }
            let hot_x = (hot.x * scale).round() as u16;
            let hot_y = (hot.y * scale).round() as u16;
            // Short-circuit unchanged bitmap cursors without creating a CGBitmapContext.
            let raw_key = raw_image_hash(&image, w, h, hot_x, hot_y);
            if raw_key.is_some() && last_raw == raw_key {
                return;
            }
            let mut rect = NSRect::new(
                objc2_foundation::NSPoint::new(0.0, 0.0),
                NSSize::new(w as f64, h as f64),
            );
            let Some(cg) =
                (unsafe { image.CGImageForProposedRect_context_hints(&mut rect, None, None) })
            else {
                return;
            };
            let cg_ref = Retained::as_ptr(&cg) as CGImageRef;
            let Some(rgba) = render_cg(cg_ref, w, h) else {
                return;
            };
            let key = hash(&rgba) ^ ((hot_x as u64) << 32) ^ (hot_y as u64);
            if last == Some(key) {
                last_raw = raw_key;
                return;
            }
            last = Some(key);
            last_raw = raw_key;
            serial = serial.wrapping_add(1);
            let mut msg = Vec::with_capacity(14 + rgba.len());
            msg.push(0x03);
            msg.push(0);
            msg.extend_from_slice(&(w as u16).to_be_bytes());
            msg.extend_from_slice(&(h as u16).to_be_bytes());
            msg.extend_from_slice(&hot_x.to_be_bytes());
            msg.extend_from_slice(&hot_y.to_be_bytes());
            msg.extend_from_slice(&serial.to_be_bytes());
            msg.extend_from_slice(&rgba);
            let b = Bytes::from(msg);
            *hub.cursor.lock() = Some(b.clone());
            hub.broadcast(|| Out::Bin(b.clone()));
        });
        drop(one);
        std::thread::sleep(Duration::from_millis(33));
    }
}

/// Rasterize `cg` at `w`x`h` pixels, as straight (not premultiplied) RGBA.
fn render_cg(cg: CGImageRef, w: usize, h: usize) -> Option<Vec<u8>> {
    let mut px = vec![0u8; w * h * 4];
    unsafe {
        let cs = CGColorSpaceCreateDeviceRGB();
        let ctx = CGBitmapContextCreate(
            px.as_mut_ptr() as *mut _,
            w,
            h,
            8,
            w * 4,
            cs,
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
        );
        CGColorSpaceRelease(cs);
        if ctx.is_null() {
            return None;
        }
        CGContextDrawImage(
            ctx,
            CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: w as f64,
                    height: h as f64,
                },
            },
            cg,
        );
        CGContextRelease(ctx);
    }
    for p in px.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Some(px)
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_app_kit::NSAttributedStringAttachmentConveniences as _;
    use objc2_foundation::{NSFileWrapper, NSMutableAttributedString};

    /// A pasteboard of the test's own; the user's stays as it is. Named after the process,
    /// so test runs side by side can't share one.
    struct Board(Retained<NSPasteboard>);

    impl std::ops::Deref for Board {
        type Target = NSPasteboard;
        fn deref(&self) -> &NSPasteboard {
            &self.0
        }
    }

    impl Drop for Board {
        fn drop(&mut self) {
            let _: () = unsafe { objc2::msg_send![&*self.0, releaseGlobally] };
        }
    }

    fn pasteboard(kind: &str, data: &NSData) -> Board {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("voxl-test-{}-{n}", std::process::id());
        let pb = NSPasteboard::pasteboardWithName(&NSString::from_str(&name));
        let count = pb.clearContents();
        assert!(
            pb.setData_forType(Some(data), &NSString::from_str(kind)),
            "{name}: change count {count}, now {}",
            pb.changeCount()
        );
        Board(pb)
    }

    fn size(png: &[u8]) -> (u32, u32) {
        let reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        (reader.info().width, reader.info().height)
    }

    fn picture(w: usize, h: usize) -> Retained<NSData> {
        NSData::with_bytes(&encode_png(&vec![200; w * h * 4], w, h).unwrap())
    }

    fn noise(w: usize, h: usize) -> Vec<u8> {
        let mut x = 1u32;
        (0..w * h * 4)
            .map(|i| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                if i % 4 == 3 {
                    255
                } else {
                    (x >> 24) as u8
                }
            })
            .collect()
    }

    #[test]
    fn blank_text_gives_way_to_the_picture() {
        assert!(blank(""));
        assert!(blank("\u{fffc}\n"));
        assert!(!blank("a \u{fffc}"));
        assert_eq!(without_marks("a \u{fffc}b"), "a b");
    }

    #[test]
    fn reads_a_picture_that_is_only_in_rich_text() {
        let _one = APPKIT.lock();
        let file =
            NSFileWrapper::initRegularFileWithContents(NSFileWrapper::alloc(), &picture(40, 20));
        file.setPreferredFilename(Some(&NSString::from_str("a.png")));
        let attachment =
            NSTextAttachment::initWithFileWrapper(NSTextAttachment::alloc(), Some(&file));
        let text = NSAttributedString::attributedStringWithAttachment(&attachment);
        let rtfd = unsafe {
            text.RTFDFromRange_documentAttributes(
                NSRange::new(0, text.length()),
                &NSDictionary::new(),
            )
        }
        .unwrap();
        let pb = pasteboard(RTFD, &rtfd);
        assert_eq!(copied_image(&pb).map(|p| size(&p)), Some((40, 20)));
    }

    fn attach(name: &str, data: &NSData) -> Retained<NSAttributedString> {
        let file = NSFileWrapper::initRegularFileWithContents(NSFileWrapper::alloc(), data);
        file.setPreferredFilename(Some(&NSString::from_str(name)));
        let attachment =
            NSTextAttachment::initWithFileWrapper(NSTextAttachment::alloc(), Some(&file));
        NSAttributedString::attributedStringWithAttachment(&attachment)
    }

    fn rtfd(parts: &[Retained<NSAttributedString>]) -> Retained<NSData> {
        let all = NSMutableAttributedString::new();
        for part in parts {
            all.appendAttributedString(part);
        }
        unsafe {
            all.RTFDFromRange_documentAttributes(
                NSRange::new(0, all.length()),
                &NSDictionary::new(),
            )
        }
        .unwrap()
    }

    fn styled(text: &str, key: &str, value: &AnyObject) -> Retained<NSAttributedString> {
        let attributes = NSDictionary::<NSString, AnyObject>::from_slices(
            &[&*NSString::from_str(key)],
            &[value],
        );
        unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &NSString::from_str(text),
                Some(&attributes),
            )
        }
    }

    /// Text, HTML and picture of a message, as the viewer takes them apart.
    fn split(msg: &[u8]) -> (String, String, Vec<u8>) {
        let len = |at: usize| u32::from_be_bytes(msg[at..at + 4].try_into().unwrap()) as usize;
        let html = 9 + len(1);
        let png = html + len(5);
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
        (
            text(&msg[9..html]),
            text(&msg[html..png]),
            msg[png..].to_vec(),
        )
    }

    #[test]
    fn sends_text_and_pictures_together() {
        let _one = APPKIT.lock();
        let bold = NSFont::boldSystemFontOfSize(13.0);
        let link = NSURL::URLWithString(&NSString::from_str("https://example.com/")).unwrap();
        let data = rtfd(&[
            styled("Title\n", "NSFont", &bold),
            attach("a.png", &picture(40, 20)),
            styled("\n\u{1f600} site", "NSLink", &link),
            attach("b.txt", &NSData::with_bytes(b"not a picture")),
            attach("c.png", &picture(10, 30)),
        ]);
        let pb = pasteboard(RTFD, &data);
        let (text, html, png) = split(&rich_copy(&pb, "Title site").unwrap());
        assert_eq!(text, "Title site");
        assert_eq!(size(&png), (40, 20));
        let order = [
            "<b>Title</b>",
            "<img src=\"data:image/png;base64,",
            "<a href=\"https://example.com/\">\u{1f600} site</a>",
            "<img src=\"data:image/png;base64,",
        ];
        let mut rest = html.as_str();
        for part in order {
            let at = rest.find(part);
            assert!(at.is_some(), "no {part} in order in {html}");
            rest = &rest[at.unwrap() + part.len()..];
        }
        assert!(!rest.contains("<img"));
    }

    #[test]
    fn sends_more_than_a_picture_only_if_there_is_more() {
        let _one = APPKIT.lock();
        let one = pasteboard(RTFD, &rtfd(&[attach("a.png", &picture(40, 20))]));
        assert!(rich_copy(&one, "").is_none());
        let two = pasteboard(
            RTFD,
            &rtfd(&[
                attach("a.png", &picture(40, 20)),
                attach("b.png", &picture(4, 2)),
            ]),
        );
        let (_, html, _) = split(&rich_copy(&two, "").unwrap());
        assert_eq!(html.matches("<img").count(), 2);
        let plain = pasteboard("public.utf8-plain-text", &NSData::with_bytes(b"a"));
        assert!(rich_copy(&plain, "a").is_none());
        let page = pasteboard("public.html", &NSData::with_bytes(b"<i>a</i>"));
        assert_eq!(split(&rich_copy(&page, "a").unwrap()).1, "<i>a</i>");
    }

    #[test]
    fn makes_large_pictures_small_enough_to_go_together() {
        let _one = APPKIT.lock();
        let (w, h) = (2000, 1500);
        let noise = NSData::with_bytes(&encode_png(&noise(w, h), w, h).unwrap());
        let parts: Vec<_> = (0..3)
            .map(|i| attach(&format!("{i}.png"), &noise))
            .collect();
        let pb = pasteboard(RTFD, &rtfd(&parts));
        let msg = rich_copy(&pb, "x").unwrap();
        assert!(msg.len() <= rich::MAX_MESSAGE);
        let (_, html, png) = split(&msg);
        assert_eq!(html.matches("<img").count(), 3);
        assert!(html.len() <= MAX_INLINE / 3 * 4 + 1000);
        assert!(!png.is_empty() && png.len() <= MAX_FIRST);
    }

    #[test]
    fn turns_a_photo_the_way_its_camera_was_held() {
        let _one = APPKIT.lock();
        let rep = NSBitmapImageRep::imageRepWithData(&picture(40, 20)).unwrap();
        let jpeg = unsafe {
            rep.representationUsingType_properties(
                NSBitmapImageFileType::JPEG,
                &NSDictionary::new(),
            )
        }
        .unwrap()
        .to_vec();
        // Right after the start marker: Exif with nothing but orientation 6 (a quarter turn).
        let exif = b"\xff\xe1\0\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let photo = [&jpeg[..2], exif, &jpeg[2..]].concat();
        let pb = pasteboard("public.jpeg", &NSData::with_bytes(&photo));
        assert_eq!(copied_image(&pb).map(|p| size(&p)), Some((20, 40)));
    }

    #[test]
    fn shrinks_a_picture_that_is_too_large() {
        let _one = APPKIT.lock();
        let (w, h) = (2600, 2000);
        let pb = pasteboard(
            "public.png",
            &NSData::with_bytes(&encode_png(&noise(w, h), w, h).unwrap()),
        );
        let png = copied_image(&pb).unwrap();
        assert!(png.len() <= MAX_IMAGE);
        let (sw, sh) = size(&png);
        assert!(sw < 2600 && (sw as f64 / sh as f64 - 1.3).abs() < 0.01);
    }
}
