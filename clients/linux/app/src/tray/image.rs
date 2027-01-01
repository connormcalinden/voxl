//! The client's stack of screens, distinct from the server's blue mark.

use gtk::gdk_pixbuf::{Colorspace, Pixbuf};
use std::sync::LazyLock;

pub(super) fn screens() -> Vec<ksni::Icon> {
    static ICONS: LazyLock<Vec<ksni::Icon>> =
        LazyLock::new(|| [16, 22, 24, 32, 48, 64].map(screen).into());
    ICONS.clone()
}

// The 18-point template from MenuBarIcon.swift, snapped to whole pixels.
// A mid-tone ink keeps its shape on both light and dark panels.
fn screen(size: usize) -> ksni::Icon {
    let px = |n: usize| (size * n + 9) / 18;
    let mut data = vec![0; size * size * 4];
    let front = px(7);
    let step = px(2);
    let back = front - 2 * step;
    for (left, top, bottom, radius) in [
        (px(5), back, back + px(1), 0.5),
        (px(3), front - step, front - step + px(1), 0.5),
        (px(2), front, px(15), 2.0),
    ] {
        let r = radius * size as f32 / 18.0;
        for y in top..bottom {
            for x in left..size - left {
                let dx = (r - (x.min(size - 1 - x) - left) as f32 - 0.5).max(0.0);
                let dy = (r - (y - top).min(bottom - 1 - y) as f32 - 0.5).max(0.0);
                let alpha = coverage(r, dx, dy);
                let i = (y * size + x) * 4;
                data[i..i + 4].copy_from_slice(&[alpha, 0x78, 0x88, 0x99]);
            }
        }
    }
    ksni::Icon {
        width: size as i32,
        height: size as i32,
        data,
    }
}

fn coverage(r: f32, x: f32, y: f32) -> u8 {
    (255.0 * (r + 0.5 - x.hypot(y)).clamp(0.0, 1.0)) as u8
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dot {
    Grey,
    Yellow,
    Green,
    Orange,
}

impl Dot {
    pub(super) fn png(self) -> Vec<u8> {
        static DOTS: LazyLock<[Vec<u8>; 4]> = LazyLock::new(|| {
            [
                [139, 143, 150],
                [245, 190, 25],
                [41, 184, 95],
                [241, 123, 33],
            ]
            .map(dot)
        });
        DOTS[self as usize].clone()
    }
}

fn dot([r, g, b]: [u8; 3]) -> Vec<u8> {
    let pixels: Vec<_> = (0..256)
        .flat_map(|i| {
            let alpha = coverage(4.5, (i % 16) as f32 - 7.5, (i / 16) as f32 - 7.5);
            [r, g, b, alpha]
        })
        .collect();
    Pixbuf::from_mut_slice(pixels, Colorspace::Rgb, true, 8, 16, 16, 64)
        .save_to_bufferv("png", &[])
        .unwrap_or_default()
}
