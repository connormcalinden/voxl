//! Lossless blocks of settled text over the video (web/src/exact.ts).
//! Apply the messages serially on a worker. A clear can never be undone by
//! a PNG that was still being decoded when the clear arrived.

use std::io::Cursor;
use std::sync::Arc;

const BLOCK: usize = 16;
const MAX_ROWS: usize = 8; // src/exact.rs
pub const BAND_HEIGHT: usize = BLOCK * MAX_ROWS;
pub const MAX_MESSAGE: usize = 8 << 20;

/// Patches share the frame counter with video. Even if the PNG is bad the
/// frame has to be acknowledged in order, so read the id separately.
pub fn frame(message: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(message.get(2..6)?.try_into().ok()?))
}

/// Full width, transparent outside the selected blocks. Copy only bands that
/// change while the display still has the previous snapshot.
#[derive(Clone)]
pub struct Layer {
    width: usize,
    height: usize,
    bands: Vec<Option<Arc<Vec<u8>>>>,
    counts: Vec<usize>,
}

impl Layer {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        if !(1..=16384).contains(&width)
            || !(1..=16384).contains(&height)
            || width * height > 8192 * 8192
        {
            return None;
        }
        let n = (height as usize).div_ceil(BAND_HEIGHT);
        Some(Self {
            width: width as usize,
            height: height as usize,
            bands: vec![None; n],
            counts: vec![0; n],
        })
    }

    pub fn bands(&self) -> &[Option<Arc<Vec<u8>>>] {
        &self.bands
    }

    pub fn is_empty(&self) -> bool {
        self.bands.iter().all(Option::is_none)
    }

    /// Reject malformed input, so the caller can turn patches off and get
    /// a fresh picture. Never partially apply a broken message.
    pub fn apply(&mut self, message: &[u8]) -> Option<()> {
        if message.len() > MAX_MESSAGE {
            return None;
        }
        match message {
            [6, 0] => {
                self.bands.fill(None);
                self.counts.fill(0);
                Some(())
            }
            [6, 0, runs @ ..] => self.clear(runs),
            [7, 0, ..] => self.patch(message),
            _ => None,
        }
    }

    fn clear(&mut self, runs: &[u8]) -> Option<()> {
        let cols = self.width.div_ceil(BLOCK);
        let blocks = cols * self.height.div_ceil(BLOCK);
        let (runs, tail) = runs.as_chunks::<6>();
        if !tail.is_empty() || runs.len() > blocks {
            return None;
        }
        let ranges = runs.iter().map(|&[a, b, c, d, e, f]| {
            let start = u32::from_be_bytes([a, b, c, d]) as usize;
            (start, u16::from_be_bytes([e, f]) as usize)
        });
        // The server walks the screen in order. Reject overlap too: a short
        // message repeating a long run mustn't turn into billions of clears.
        let mut end = 0;
        for (start, count) in ranges.clone() {
            if start < end || count == 0 || start.checked_add(count)? > blocks {
                return None;
            }
            end = start + count;
        }
        for (start, count) in ranges {
            for i in start..start + count {
                self.block(i % cols * BLOCK, i / cols * BLOCK, None);
            }
        }
        Some(())
    }

    fn patch(&mut self, b: &[u8]) -> Option<()> {
        let header = b.get(..14)?;
        let short = |i: usize| u16::from_be_bytes([header[i], header[i + 1]]) as usize;
        let (x, y) = (short(6) * BLOCK, short(8) * BLOCK);
        let (cols, rows) = (short(10), short(12));
        if cols == 0
            || !(1..=MAX_ROWS).contains(&rows)
            || x + cols * BLOCK > self.width.next_multiple_of(BLOCK)
            || y + rows * BLOCK > self.height.next_multiple_of(BLOCK)
        {
            return None;
        }
        let (mask, data) = b[14..].split_at_checked((cols * rows).div_ceil(8))?;
        let w = (self.width - x).min(cols * BLOCK);
        let h = (self.height - y).min(rows * BLOCK);
        let mut png =
            png::Decoder::new_with_limits(Cursor::new(data), png::Limits { bytes: 8 << 20 });
        png.set_ignore_text_chunk(true);
        png.set_ignore_iccp_chunk(true);
        let info = png.read_header_info().ok()?;
        if (info.width as usize, info.height as usize) != (w, h)
            || info.color_type != png::ColorType::Rgb
            || info.bit_depth != png::BitDepth::Eight
            || info.interlaced
        {
            return None;
        }
        let mut reader = png.read_info().ok()?;
        if reader.info().animation_control.is_some() || reader.info().frame_control.is_some() {
            return None;
        }
        let mut rgb = vec![0; w * h * 3];
        reader.next_frame(&mut rgb).ok()?;
        reader.finish().ok()?;
        for i in 0..cols * rows {
            if mask[i / 8] & (1 << (i % 8)) != 0 {
                let (dx, dy) = (i % cols * BLOCK, i / cols * BLOCK);
                self.block(x + dx, y + dy, Some((&rgb[(dy * w + dx) * 3..], w * 3)));
            }
        }
        Some(())
    }

    fn block(&mut self, x: usize, y: usize, src: Option<(&[u8], usize)>) {
        let i = y / BAND_HEIGHT;
        let stride = self.width * 4;
        let offset = y % BAND_HEIGHT * stride + x * 4;
        let band = &mut self.bands[i];
        let set = band.as_ref().is_some_and(|p| p[offset + 3] != 0);
        if src.is_none() {
            if !set {
                return;
            }
            self.counts[i] -= 1;
            if self.counts[i] == 0 {
                *band = None;
                return;
            }
        } else if !set {
            self.counts[i] += 1;
        }
        let height = BAND_HEIGHT.min(self.height - i * BAND_HEIGHT);
        let pixels = Arc::make_mut(band.get_or_insert_with(|| Arc::new(vec![0; stride * height])));
        let width = BLOCK.min(self.width - x);
        for row in 0..BLOCK.min(self.height - y) {
            let start = offset + row * stride;
            let to = &mut pixels[start..start + 4 * width];
            if let Some((rgb, pitch)) = src {
                let from = &rgb[row * pitch..][..3 * width];
                for (d, s) in to.chunks_exact_mut(4).zip(from.chunks_exact(3)) {
                    d.copy_from_slice(&[s[0], s[1], s[2], 255]);
                }
            } else {
                to.fill(0);
            }
        }
    }
}
