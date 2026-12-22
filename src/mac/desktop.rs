//! Cursor shape tracking and two-way clipboard sync (text and images) on macOS.
//! Clients draw the cursor themselves from the images sent here, as on Linux.

use super::ffi::*;
use crate::hub::{Hub, Out};
use bytes::Bytes;
use objc2::rc::Retained;
use objc2::AnyThread;
#[allow(deprecated)]
use objc2_app_kit::{
    NSAttributedStringAppKitDocumentFormats as _, NSBitmapImageFileType, NSBitmapImageRep,
    NSCursor, NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    NSTextAttachment,
};
use objc2_foundation::{
    NSAttributedString, NSData, NSDictionary, NSRange, NSRect, NSSize, NSString,
};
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
        let n = pb.changeCount();
        if n == seen {
            continue;
        }
        seen = n;
        if state.lock().own_change == n {
            continue;
        }
        objc2::rc::autoreleasepool(|_| unsafe {
            let text = pb
                .stringForType(NSPasteboardTypeString)
                .map(|s| s.to_string())
                .unwrap_or_default();
            let image = if blank(&text) {
                copied_image(&pb)
            } else {
                None
            };
            let Some(data) = image else {
                if text.is_empty() || hub.paste_echo.is_echo(text.as_bytes()) {
                    return;
                }
                let msg = serde_json::json!({"t": "clip", "d": text}).to_string();
                hub.broadcast(|| Out::Text(msg.clone()));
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
        });
    }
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
        if let Some(png) = to_png(&png) {
            return Some(png);
        }
    }
    IMAGES
        .iter()
        .find_map(|t| to_png(&*pb.dataForType(&NSString::from_str(t))?))
        .or_else(|| attached_image(&*pb.dataForType(&NSString::from_str(RTFD))?))
}

/// The first picture attached to rich text.
fn attached_image(rtfd: &NSData) -> Option<Vec<u8>> {
    let text = unsafe {
        NSAttributedString::initWithRTFD_documentAttributes(NSAttributedString::alloc(), rtfd, None)
    }?;
    let key = NSString::from_str("NSAttachment");
    let mut at = 0;
    while at < text.length() {
        let mut run = NSRange::new(at, 1);
        let found = unsafe { text.attribute_atIndex_effectiveRange(&key, at, &mut run) };
        let png = found
            .and_then(|a| a.downcast::<NSTextAttachment>().ok())
            .and_then(|a| a.fileWrapper())
            .filter(|f| f.isRegularFile())
            .and_then(|f| f.regularFileContents())
            .and_then(|data| to_png(&data));
        if png.is_some() {
            return png;
        }
        at = (run.location + run.length).max(at + 1);
    }
    None
}

/// Any picture macOS reads as PNG, made smaller if it would exceed MAX_IMAGE.
fn to_png(data: &NSData) -> Option<Vec<u8>> {
    let rep = NSBitmapImageRep::imageRepWithData(data)?;
    let png = unsafe {
        rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }?;
    if png.len() <= MAX_IMAGE {
        return Some(png.to_vec());
    }
    let (w, h) = (rep.pixelsWide() as f64, rep.pixelsHigh() as f64);
    let cg = rep.CGImage()?;
    let mut scale = (MAX_IMAGE as f64 / png.len() as f64).sqrt();
    for _ in 0..8 {
        scale *= 0.9;
        let (w, h) = ((w * scale).max(1.0) as usize, (h * scale).max(1.0) as usize);
        let rgba = render_cg(Retained::as_ptr(&cg) as CGImageRef, w, h)?;
        let png = encode_png(&rgba, w, h)?;
        if png.len() <= MAX_IMAGE {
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
        objc2::rc::autoreleasepool(|_| {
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
    use objc2_foundation::NSFileWrapper;

    /// A pasteboard of the test's own; the user's stays as it is.
    fn pasteboard(kind: &str, data: &NSData) -> Retained<NSPasteboard> {
        let pb = NSPasteboard::pasteboardWithUniqueName();
        pb.clearContents();
        assert!(pb.setData_forType(Some(data), &NSString::from_str(kind)));
        pb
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

    #[test]
    fn blank_text_gives_way_to_the_picture() {
        assert!(blank(""));
        assert!(blank("\u{fffc}\n"));
        assert!(!blank("a \u{fffc}"));
    }

    #[test]
    fn reads_a_picture_that_is_only_in_rich_text() {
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

    #[test]
    fn turns_a_photo_the_way_its_camera_was_held() {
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
        let (w, h) = (2600, 2000);
        let mut x = 1u32;
        let noise: Vec<u8> = (0..w * h * 4)
            .map(|i| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                if i % 4 == 3 {
                    255
                } else {
                    (x >> 24) as u8
                }
            })
            .collect();
        let pb = pasteboard(
            "public.png",
            &NSData::with_bytes(&encode_png(&noise, w, h).unwrap()),
        );
        let png = copied_image(&pb).unwrap();
        assert!(png.len() <= MAX_IMAGE);
        let (sw, sh) = size(&png);
        assert!(sw < 2600 && (sw as f64 / sh as f64 - 1.3).abs() < 0.01);
    }
}
