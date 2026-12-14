//! The picture the camera shows (the newest decoded one, or black), shared by its
//! outputs: the PipeWire node (node.rs) and the V4L2 loopback device (device.rs). Each
//! copies it into its buffers in the pixel format the reader takes (libyuv).

use super::h264;
use crate::convert::I420;
use parking_lot::Mutex;

extern "C" {
    fn I420Copy(
        src_y: *const u8,
        src_stride_y: i32,
        src_u: *const u8,
        src_stride_u: i32,
        src_v: *const u8,
        src_stride_v: i32,
        dst_y: *mut u8,
        dst_stride_y: i32,
        dst_u: *mut u8,
        dst_stride_u: i32,
        dst_v: *mut u8,
        dst_stride_v: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn I420Scale(
        src_y: *const u8,
        src_stride_y: i32,
        src_u: *const u8,
        src_stride_u: i32,
        src_v: *const u8,
        src_stride_v: i32,
        src_width: i32,
        src_height: i32,
        dst_y: *mut u8,
        dst_stride_y: i32,
        dst_u: *mut u8,
        dst_stride_u: i32,
        dst_v: *mut u8,
        dst_stride_v: i32,
        dst_width: i32,
        dst_height: i32,
        filtering: i32,
    ) -> i32;
    fn I420ToYUY2(
        src_y: *const u8,
        src_stride_y: i32,
        src_u: *const u8,
        src_stride_u: i32,
        src_v: *const u8,
        src_stride_v: i32,
        dst_yuy2: *mut u8,
        dst_stride_yuy2: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn I420ToNV12(
        src_y: *const u8,
        src_stride_y: i32,
        src_u: *const u8,
        src_stride_u: i32,
        src_v: *const u8,
        src_stride_v: i32,
        dst_y: *mut u8,
        dst_stride_y: i32,
        dst_uv: *mut u8,
        dst_stride_uv: i32,
        width: i32,
        height: i32,
    ) -> i32;
}

/// libyuv's kFilterBox: the best quality when scaling down.
const FILTER_BOX: i32 = 3;

/// The picture the camera shows, at the camera's size.
pub struct Picture {
    inner: Mutex<Shown>,
    width: u32,
    height: u32,
}

struct Shown {
    /// Changes with the picture (buffers remember which one they hold).
    serial: u64,
    img: I420,
    black: bool,
}

impl Picture {
    pub fn new(width: u32, height: u32) -> Self {
        Picture {
            inner: Mutex::new(Shown {
                serial: 1,
                // I420::new is black (Y 16, U and V 128).
                img: I420::new(width as usize, height as usize),
                black: true,
            }),
            width,
            height,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Writes the picture into `dst` in format `f`, unless `dst` already holds it: `held`
    /// is the serial of the picture `dst` holds (0: none). Returns the serial it holds
    /// now. `dst` must hold a whole picture (Format::layout).
    pub fn write_if_new(&self, f: Format, held: u64, dst: &mut [u8]) -> u64 {
        let g = self.inner.lock();
        if held == g.serial {
            held
        } else if f.write(&g.img, self.height, dst) {
            g.serial
        } else {
            0
        }
    }

    /// Back to black (no picture).
    pub fn black(&self) {
        let mut g = self.inner.lock();
        if g.black {
            return;
        }
        g.serial += 1;
        g.black = true;
        g.img.y.fill(16);
        g.img.u.fill(128);
        g.img.v.fill(128);
    }

    /// A decoded picture, scaled to the camera's size if it is another size.
    pub fn show(&self, p: &h264::Picture) {
        let mut g = self.inner.lock();
        g.serial += 1;
        g.black = false;
        let dst = &mut g.img;
        let (w, h) = (self.width as i32, self.height as i32);
        let suv = dst.stride_uv() as i32;
        let (sy, ssuv) = (p.stride_y as i32, p.stride_uv as i32);
        // h264.rs checked the planes hold p.width x p.height at these strides; dst is
        // the camera's size.
        unsafe {
            if (p.width, p.height) == (self.width, self.height) {
                I420Copy(
                    p.y.as_ptr(),
                    sy,
                    p.u.as_ptr(),
                    ssuv,
                    p.v.as_ptr(),
                    ssuv,
                    dst.y.as_mut_ptr(),
                    w,
                    dst.u.as_mut_ptr(),
                    suv,
                    dst.v.as_mut_ptr(),
                    suv,
                    w,
                    h,
                );
            } else {
                I420Scale(
                    p.y.as_ptr(),
                    sy,
                    p.u.as_ptr(),
                    ssuv,
                    p.v.as_ptr(),
                    ssuv,
                    p.width as i32,
                    p.height as i32,
                    dst.y.as_mut_ptr(),
                    w,
                    dst.u.as_mut_ptr(),
                    suv,
                    dst.v.as_mut_ptr(),
                    suv,
                    w,
                    h,
                    FILTER_BOX,
                );
            }
        }
    }
}

/// The pixel formats the camera's outputs write: the PipeWire node offers all three,
/// the V4L2 device YUY2.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Yuy2,
    I420,
    Nv12,
}

impl Format {
    pub const ALL: [Format; 3] = [Format::Yuy2, Format::I420, Format::Nv12];

    /// (stride of the first plane, bytes of a frame), planes packed one after another.
    pub fn layout(self, w: u32, h: u32) -> (usize, usize) {
        let (w, h) = (w as usize, h as usize);
        let chroma = w.div_ceil(2) * h.div_ceil(2);
        match self {
            Format::Yuy2 => (w.div_ceil(2) * 4, w.div_ceil(2) * 4 * h),
            Format::I420 => (w, w * h + 2 * chroma),
            Format::Nv12 => (w, w * h + 2 * chroma),
        }
    }

    /// Writes `src` into `dst` in this format; false if `dst` is too small.
    pub fn write(self, src: &I420, h: u32, dst: &mut [u8]) -> bool {
        let w = src.width as u32;
        let (stride, size) = self.layout(w, h);
        if dst.len() < size || src.y.len() < (w * h) as usize {
            return false;
        }
        let (wi, hi, suv) = (w as i32, h as i32, src.stride_uv() as i32);
        let (y, u, v) = (src.y.as_ptr(), src.u.as_ptr(), src.v.as_ptr());
        let luma = (w * h) as usize;
        let chroma = src.u.len();
        // Sizes checked above.
        unsafe {
            match self {
                Format::Yuy2 => {
                    I420ToYUY2(
                        y,
                        wi,
                        u,
                        suv,
                        v,
                        suv,
                        dst.as_mut_ptr(),
                        stride as i32,
                        wi,
                        hi,
                    );
                }
                Format::I420 => {
                    let (dy, rest) = dst.split_at_mut(luma);
                    let (du, dv) = rest.split_at_mut(chroma);
                    I420Copy(
                        y,
                        wi,
                        u,
                        suv,
                        v,
                        suv,
                        dy.as_mut_ptr(),
                        wi,
                        du.as_mut_ptr(),
                        suv,
                        dv.as_mut_ptr(),
                        suv,
                        wi,
                        hi,
                    );
                }
                Format::Nv12 => {
                    let (dy, duv) = dst.split_at_mut(luma);
                    I420ToNV12(
                        y,
                        wi,
                        u,
                        suv,
                        v,
                        suv,
                        dy.as_mut_ptr(),
                        wi,
                        duv.as_mut_ptr(),
                        2 * suv,
                        wi,
                        hi,
                    );
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4x2 I420 picture: Y 0..8, U 100/101, V 200/201.
    fn sample() -> I420 {
        let mut p = I420::new(4, 2);
        p.y = (0..8).collect();
        p.u = vec![100, 101];
        p.v = vec![200, 201];
        p
    }

    #[test]
    fn converts_to_each_format() {
        let p = sample();
        assert_eq!(Format::Yuy2.layout(4, 2), (8, 16));
        let mut out = vec![0; 16];
        assert!(Format::Yuy2.write(&p, 2, &mut out));
        assert_eq!(
            out,
            [0, 100, 1, 200, 2, 101, 3, 201, 4, 100, 5, 200, 6, 101, 7, 201]
        );
        let mut out = vec![0; 12];
        assert!(Format::I420.write(&p, 2, &mut out));
        assert_eq!(out, [0, 1, 2, 3, 4, 5, 6, 7, 100, 101, 200, 201]);
        assert!(Format::Nv12.write(&p, 2, &mut out));
        assert_eq!(out, [0, 1, 2, 3, 4, 5, 6, 7, 100, 200, 101, 201]);
        // Too small a buffer: nothing written.
        let mut short = vec![9; 11];
        assert!(!Format::I420.write(&p, 2, &mut short));
        assert!(short.iter().all(|&b| b == 9));
        assert_eq!(Format::Nv12.layout(1280, 720), (1280, 1280 * 720 * 3 / 2));
        assert_eq!(Format::Yuy2.layout(1280, 720), (2560, 2560 * 720));
    }

    #[test]
    fn pictures_are_scaled_to_the_camera() {
        let pic = Picture::new(4, 2);
        // An 8x4 grey picture with odd strides, shown at 4x2.
        let (y, u, v) = (vec![90u8; 10 * 3 + 8], vec![60u8; 6 + 4], vec![30u8; 6 + 4]);
        pic.show(&h264::Picture {
            width: 8,
            height: 4,
            y: &y,
            u: &u,
            v: &v,
            stride_y: 10,
            stride_uv: 6,
        });
        let g = pic.inner.lock();
        assert_eq!(g.serial, 2);
        assert!(g.img.y.iter().all(|&b| b == 90));
        assert!(g.img.u.iter().all(|&b| b == 60));
        assert!(g.img.v.iter().all(|&b| b == 30));
        drop(g);
        pic.black();
        let g = pic.inner.lock();
        assert_eq!(
            (g.serial, g.img.y[0], g.img.u[0], g.black),
            (3, 16, 128, true)
        );
        drop(g);
        // Already black: nothing to redo, and buffers keep what they hold.
        pic.black();
        assert_eq!(pic.inner.lock().serial, 3);
    }

    #[test]
    fn buffers_are_written_once_per_picture() {
        let pic = Picture::new(4, 2);
        let (_, size) = Format::Yuy2.layout(4, 2);
        let mut buf = vec![0u8; size];
        // A fresh buffer gets the (black) picture; the same serial again writes nothing.
        let held = pic.write_if_new(Format::Yuy2, 0, &mut buf);
        assert_eq!(held, 1);
        assert_eq!(buf, [16, 128].repeat(8));
        buf.fill(7);
        assert_eq!(pic.write_if_new(Format::Yuy2, held, &mut buf), 1);
        assert!(buf.iter().all(|&b| b == 7));
        // A new picture is written; a buffer too small for it holds none.
        pic.show(&h264::Picture {
            width: 4,
            height: 2,
            y: &[50; 8],
            u: &[60; 2],
            v: &[70; 2],
            stride_y: 4,
            stride_uv: 2,
        });
        assert_eq!(pic.write_if_new(Format::Yuy2, held, &mut buf), 2);
        assert_eq!(buf, [50, 60, 50, 70].repeat(4));
        assert_eq!(pic.write_if_new(Format::Yuy2, held, &mut [0; 3]), 0);
    }
}
