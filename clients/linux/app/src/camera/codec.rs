//! All libav objects stay on the capture thread.
use bytes::{BufMut, Bytes, BytesMut};
use ffmpeg_sys_next::{self as av, AVPixelFormat::*};
use pipewire::spa::param::video::{VideoFormat as V, VideoInfoRaw};
use std::ptr;
use voxl_client_core::protocol::{CAMERA, CameraFormat};

const FAILED: &str = "The camera picture couldn’t be converted.";
const ENCODE: &str = "The camera’s H.264 encoder failed.";
pub struct Preview {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u8>,
}

/// Copy the validated chunk with the padding expected by libswscale's SIMD reads.
#[derive(Default)]
pub struct Source {
    pixels: Vec<u8>,
    width: i32,
    height: i32,
    strides: [i32; 4],
    offsets: [usize; 4],
    format: Option<av::AVPixelFormat>,
    /// Luma from 0 to 255, as in a JPEG, not 16 to 235.
    full: bool,
}

/// Webcams send larger pictures at full speed only as JPEGs.
pub struct Jpeg {
    ctx: *mut av::AVCodecContext,
    frame: *mut av::AVFrame,
    packet: *mut av::AVPacket,
}

impl Drop for Jpeg {
    fn drop(&mut self) {
        unsafe {
            av::av_packet_free(&mut self.packet);
            av::av_frame_free(&mut self.frame);
            av::avcodec_free_context(&mut self.ctx);
        }
    }
}

impl Jpeg {
    pub fn new() -> Option<Self> {
        unsafe {
            let codec = av::avcodec_find_decoder(av::AVCodecID::AV_CODEC_ID_MJPEG);
            if codec.is_null() {
                return None;
            }
            let jpeg = Self {
                ctx: av::avcodec_alloc_context3(codec),
                frame: av::av_frame_alloc(),
                packet: av::av_packet_alloc(),
            };
            let ctx = jpeg.ctx.as_mut()?;
            if jpeg.frame.is_null() || jpeg.packet.is_null() {
                return None;
            }
            ctx.thread_count = 1;
            ctx.max_pixels = 4096 * 4096;
            // Cameras add their own data to every picture. Don't log that each time.
            ctx.log_level_offset = 32;
            (av::avcodec_open2(ctx, codec, ptr::null_mut()) >= 0).then_some(jpeg)
        }
    }

    /// False: this picture was damaged. That happens over USB, and the next one is fine.
    pub fn read(&mut self, bytes: &[u8], out: &mut Source) -> Result<bool, &'static str> {
        unsafe {
            let Ok(len) = i32::try_from(bytes.len()) else {
                return Ok(false);
            };
            av::av_packet_unref(self.packet);
            // This adds the padding that the decoder's reads need.
            if av::av_new_packet(self.packet, len) < 0 {
                return Err(FAILED);
            }
            ptr::copy_nonoverlapping(bytes.as_ptr(), (*self.packet).data, bytes.len());
            if av::avcodec_send_packet(self.ctx, self.packet) < 0
                || av::avcodec_receive_frame(self.ctx, self.frame) < 0
            {
                return Ok(false);
            }
            let f = &*self.frame;
            let (w, h) = (f.width, f.height);
            if !(2..=4096).contains(&w) || !(2..=4096).contains(&h) || (w | h) & 1 != 0 {
                return Err(FAILED);
            }
            // The format, and how far the colours are reduced in width and height.
            let (format, x, y) = [
                (AV_PIX_FMT_YUVJ422P, AV_PIX_FMT_YUV422P, 2, 1),
                (AV_PIX_FMT_YUVJ420P, AV_PIX_FMT_YUV420P, 2, 2),
                (AV_PIX_FMT_YUVJ444P, AV_PIX_FMT_YUV444P, 1, 1),
            ]
            .into_iter()
            .find(|&(j, p, ..)| f.format == j as i32 || f.format == p as i32)
            .map(|(_, p, x, y)| (p, x, y))
            .ok_or(FAILED)?;
            out.pixels.clear();
            out.strides = [0; 4];
            out.offsets = [0; 4];
            for i in 0..3 {
                let (w, h) = if i == 0 { (w, h) } else { (w / x, h / y) };
                if f.data[i].is_null() || f.linesize[i] < w {
                    return Err(FAILED);
                }
                out.offsets[i] = out.pixels.len();
                out.strides[i] = w;
                for row in 0..h as usize {
                    let line = f.data[i].add(row * f.linesize[i] as usize);
                    out.pixels
                        .extend_from_slice(std::slice::from_raw_parts(line, w as usize));
                }
            }
            out.pixels.resize(out.pixels.len() + 64, 0);
            (out.width, out.height, out.format, out.full) = (w, h, Some(format), true);
            Ok(true)
        }
    }
}

impl Source {
    pub fn read(
        &mut self,
        info: &VideoInfoRaw,
        stride: i32,
        bytes: &[u8],
    ) -> Result<(), &'static str> {
        let (w, h) = (info.size().width as usize, info.size().height as usize);
        if !(2..=4096).contains(&w) || !(2..=4096).contains(&h) || (w | h) & 1 != 0 {
            return Err(FAILED);
        }
        let (format, bpp) = match info.format() {
            V::RGB => (AV_PIX_FMT_RGB24, 3),
            V::BGR => (AV_PIX_FMT_BGR24, 3),
            V::RGBx | V::RGBA => (AV_PIX_FMT_RGBA, 4),
            V::BGRx | V::BGRA => (AV_PIX_FMT_BGRA, 4),
            V::YUY2 => (AV_PIX_FMT_YUYV422, 2),
            V::UYVY => (AV_PIX_FMT_UYVY422, 2),
            V::NV12 => (AV_PIX_FMT_NV12, 1),
            V::I420 => (AV_PIX_FMT_YUV420P, 1),
            _ => return Err(FAILED),
        };
        let stride = if stride == 0 {
            w * bpp
        } else {
            stride as usize
        };
        if !(w * bpp..=16384).contains(&stride) || stride % 2 != 0 {
            return Err(FAILED);
        }
        self.width = w as i32;
        self.height = h as i32;
        self.format = Some(format);
        self.full = false;
        self.strides = [stride as i32, 0, 0, 0];
        self.offsets = [0; 4];
        let mut len = h * stride;
        if bpp == 1 {
            self.offsets[1] = len;
            if format == AV_PIX_FMT_YUV420P {
                self.offsets[2] = len + len / 4;
                self.strides[1] = stride as i32 / 2;
                self.strides[2] = self.strides[1];
            } else {
                self.strides[1] = stride as i32
            }
            len += len / 2;
        }
        self.pixels.clear();
        self.pixels
            .extend_from_slice(bytes.get(..len).ok_or(FAILED)?);
        self.pixels.resize(len + 64, 0);
        Ok(())
    }
}

type Conversion = (
    (i32, i32),
    av::AVPixelFormat,
    bool,
    (i32, i32),
    av::AVPixelFormat,
);

pub struct Scaler(*mut av::SwsContext, Option<Conversion>);
impl Default for Scaler {
    fn default() -> Self {
        Self(ptr::null_mut(), None)
    }
}
impl Drop for Scaler {
    fn drop(&mut self) {
        unsafe { av::sws_freeContext(self.0) }
    }
}

impl Scaler {
    // The caller supplies enough writable storage for the requested geometry.
    unsafe fn scale(
        &mut self,
        src: &Source,
        size: (i32, i32),
        format: av::AVPixelFormat,
        out: &[*mut u8; 4],
        lines: &[i32; 4],
    ) -> Result<(), &'static str> {
        let input = src.offsets.map(|i| src.pixels.as_ptr().wrapping_add(i));
        let from = src.format.ok_or(FAILED)?;
        let conversion = ((src.width, src.height), from, src.full, size, format);
        unsafe {
            if self.1 != Some(conversion) {
                av::sws_freeContext(self.0);
                self.1 = Some(conversion);
                self.0 = av::sws_getContext(
                    src.width,
                    src.height,
                    from,
                    size.0,
                    size.1,
                    format,
                    2,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                );
                if src.full && !self.0.is_null() {
                    let table = av::sws_getCoefficients(av::SWS_CS_DEFAULT);
                    av::sws_setColorspaceDetails(self.0, table, 1, table, 0, 0, 1 << 16, 1 << 16);
                }
            }
            if self.0.is_null()
                || av::sws_scale(
                    self.0,
                    input.as_ptr(),
                    src.strides.as_ptr(),
                    0,
                    src.height,
                    out.as_ptr(),
                    lines.as_ptr(),
                ) != size.1
            {
                return Err(FAILED);
            }
        }
        Ok(())
    }

    pub fn preview(&mut self, src: &Source) -> Result<Preview, &'static str> {
        let width = 384.min((384 * src.width / src.height).max(2));
        let height = (width * src.height / src.width).clamp(2, 384);
        let mut pixels = vec![0; (width * height * 4) as usize + 64];
        let mut out = [ptr::null_mut(); 4];
        out[0] = pixels.as_mut_ptr();
        unsafe {
            self.scale(
                src,
                (width, height),
                AV_PIX_FMT_RGBA,
                &out,
                &[width * 4, 0, 0, 0],
            )?;
        }
        Ok(Preview {
            width,
            height,
            pixels,
        })
    }
}

pub struct Encoder {
    ctx: *mut av::AVCodecContext,
    frame: *mut av::AVFrame,
    packet: *mut av::AVPacket,
    scaler: Scaler,
    base: i64,
    seq: u32,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            av::av_packet_free(&mut self.packet);
            av::av_frame_free(&mut self.frame);
            av::avcodec_free_context(&mut self.ctx);
        }
    }
}

impl Encoder {
    pub fn new(config: CameraFormat) -> Result<Self, &'static str> {
        if (config.width | config.height) & 1 != 0 {
            return Err("The machine requested an unsupported camera size.");
        }
        for name in [c"libx264", c"libopenh264"] {
            if let Some(encoder) = Self::open(config, name) {
                return Ok(encoder);
            }
        }
        Err(
            "No compatible H.264 encoder. Install FFmpeg with libx264 or libopenh264 to share your camera.",
        )
    }

    fn open(c: CameraFormat, name: &std::ffi::CStr) -> Option<Self> {
        let base = match c.height.cmp(&720) {
            std::cmp::Ordering::Less => 800_000,
            std::cmp::Ordering::Equal => 1_500_000,
            _ => 3_000_000,
        };
        unsafe {
            let codec = av::avcodec_find_encoder_by_name(name.as_ptr());
            if codec.is_null() {
                return None;
            }
            let enc = Self {
                ctx: av::avcodec_alloc_context3(codec),
                frame: av::av_frame_alloc(),
                packet: av::av_packet_alloc(),
                scaler: Scaler::default(),
                base,
                seq: 0,
            };
            let ctx = enc.ctx.as_mut()?;
            let frame = enc.frame.as_mut()?;
            if enc.packet.is_null() {
                return None;
            }
            ctx.width = c.width as i32;
            ctx.height = c.height as i32;
            ctx.pix_fmt = AV_PIX_FMT_YUV420P;
            ctx.time_base = av::AVRational {
                num: 1,
                den: c.fps as i32,
            };
            ctx.framerate = av::AVRational {
                num: c.fps as i32,
                den: 1,
            };
            ctx.bit_rate = base;
            ctx.max_b_frames = 0;
            ctx.thread_count = 2;
            ctx.gop_size = 900;
            ctx.flags |= av::AV_CODEC_FLAG_LOW_DELAY as i32;
            // FF_PROFILE_H264_CONSTRAINED_BASELINE was renamed in FFmpeg 7.
            ctx.profile = 66 | (1 << 9);
            if name == c"libx264" {
                for (key, value) in [
                    (c"preset", c"veryfast"),
                    (c"tune", c"zerolatency"),
                    (c"profile", c"baseline"),
                    (c"forced-idr", c"1"),
                    (c"x264-params", c"annexb=1:repeat-headers=1:scenecut=0"),
                ] {
                    if av::av_opt_set(ctx.priv_data, key.as_ptr(), value.as_ptr(), 0) < 0 {
                        return None;
                    }
                }
            }
            if av::avcodec_open2(ctx, codec, ptr::null_mut()) < 0 {
                return None;
            }
            frame.format = ctx.pix_fmt as i32;
            frame.width = ctx.width;
            frame.height = ctx.height;
            (av::av_frame_get_buffer(frame, 32) >= 0).then_some(enc)
        }
    }

    pub fn encode(&mut self, src: &Source, key: bool, quality: f64) -> Result<Bytes, &'static str> {
        unsafe {
            let ctx = &mut *self.ctx;
            ctx.bit_rate = ((self.base as f64 * quality).round() as i64).max(180_000);
            if av::av_frame_make_writable(self.frame) < 0 {
                return Err(ENCODE);
            }
            let f = &mut *self.frame;
            let scale =
                (f.width as f64 / src.width as f64).min(f.height as f64 / src.height as f64);
            let w = ((src.width as f64 * scale).round() as i32 & !1).max(2);
            let h = ((src.height as f64 * scale).round() as i32 & !1).max(2);
            let x = ((f.width - w) / 2) & !1;
            let y = ((f.height - h) / 2) & !1;
            let mut out = [ptr::null_mut(); 4];
            let mut lines = [0; 4];
            for i in 0..3 {
                let div = if i == 0 { 1 } else { 2 };
                let stride = f.linesize[i];
                if w != f.width || h != f.height {
                    ptr::write_bytes(
                        f.data[i],
                        if i == 0 { 16 } else { 128 },
                        (stride * (f.height / div)) as usize,
                    );
                }
                out[i] = f.data[i].add(((y / div) * stride + x / div) as usize);
                lines[i] = stride;
            }
            self.scaler
                .scale(src, (w, h), AV_PIX_FMT_YUV420P, &out, &lines)?;
            f.pts = i64::from(self.seq);
            f.pict_type = if key || self.seq.is_multiple_of(900) {
                av::AVPictureType::AV_PICTURE_TYPE_I
            } else {
                av::AVPictureType::AV_PICTURE_TYPE_NONE
            };
            if av::avcodec_send_frame(self.ctx, self.frame) < 0
                || av::avcodec_receive_packet(self.ctx, self.packet) < 0
            {
                return Err(ENCODE);
            }
            let packet = &*self.packet;
            if packet.size <= 0 || packet.data.is_null() {
                return Err(ENCODE);
            }
            let mut data = BytesMut::with_capacity(packet.size as usize + 6);
            data.put_u8(CAMERA);
            data.put_u8(u8::from(packet.flags & av::AV_PKT_FLAG_KEY != 0));
            data.put_u32(self.seq);
            data.extend_from_slice(std::slice::from_raw_parts(
                packet.data,
                packet.size as usize,
            ));
            av::av_packet_unref(self.packet);
            self.seq = self.seq.wrapping_add(1);
            Ok(data.freeze())
        }
    }
}

/// A grey JPEG with its darker right half, as a webcam sends it.
#[cfg(test)]
pub fn test_jpeg(width: i32, height: i32) -> Vec<u8> {
    unsafe {
        let codec = av::avcodec_find_encoder(av::AVCodecID::AV_CODEC_ID_MJPEG);
        let mut ctx = av::avcodec_alloc_context3(codec);
        (*ctx).width = width;
        (*ctx).height = height;
        (*ctx).pix_fmt = AV_PIX_FMT_YUVJ422P;
        (*ctx).color_range = av::AVColorRange::AVCOL_RANGE_JPEG;
        (*ctx).time_base = av::AVRational { num: 1, den: 30 };
        assert_eq!(av::avcodec_open2(ctx, codec, ptr::null_mut()), 0);
        let mut frame = av::av_frame_alloc();
        (*frame).format = AV_PIX_FMT_YUVJ422P as i32;
        (*frame).width = width;
        (*frame).height = height;
        (*frame).color_range = av::AVColorRange::AVCOL_RANGE_JPEG;
        assert!(av::av_frame_get_buffer(frame, 0) >= 0);
        for i in 0..3 {
            let stride = (*frame).linesize[i] as usize;
            let w = width as usize / if i == 0 { 1 } else { 2 };
            for y in 0..height as usize {
                let line = (*frame).data[i].add(y * stride);
                ptr::write_bytes(line, if i == 0 { 200 } else { 128 }, stride);
                if i == 0 {
                    ptr::write_bytes(line.add(w / 2), 40, w / 2);
                }
            }
        }
        let mut packet = av::av_packet_alloc();
        assert_eq!(av::avcodec_send_frame(ctx, frame), 0);
        assert_eq!(av::avcodec_receive_packet(ctx, packet), 0);
        let data = std::slice::from_raw_parts((*packet).data, (*packet).size as usize).to_vec();
        av::av_packet_free(&mut packet);
        av::av_frame_free(&mut frame);
        av::avcodec_free_context(&mut ctx);
        data
    }
}

#[cfg(test)]
pub fn assert_test_picture(p: &Preview) {
    let at = |x: i32| p.pixels[((p.height / 2 * p.width + x) * 4) as usize];
    // 200 and 40 in full range. Read as 16 to 235 they would be 214 and 28.
    assert!(at(p.width / 4).abs_diff(200) < 5, "{}", at(p.width / 4));
    assert!(
        at(p.width * 3 / 4).abs_diff(40) < 5,
        "{}",
        at(p.width * 3 / 4)
    );
}

#[test]
fn jpegs_keep_their_brightness_and_damaged_ones_are_skipped() {
    let (mut jpeg, mut source) = (Jpeg::new().unwrap(), Source::default());
    let good = test_jpeg(1280, 720);
    assert_eq!(jpeg.read(b"not a picture", &mut source), Ok(false));
    assert_eq!(jpeg.read(&[], &mut source), Ok(false));
    for _ in 0..2 {
        assert_eq!(jpeg.read(&good, &mut source), Ok(true));
    }
    let picture = Scaler::default().preview(&source).unwrap();
    assert_eq!((picture.width, picture.height), (384, 216));
    assert_test_picture(&picture);
}

#[test]
fn generated_pictures_decode_with_black_bars_and_requested_idrs() {
    let c = CameraFormat {
        width: 854,
        height: 480,
        fps: 30,
        flexible: true,
    };
    let mut enc = Encoder::new(c).unwrap();
    let mut source = Source::default();
    let mut info = VideoInfoRaw::default();
    info.set_size(pipewire::spa::utils::Rectangle {
        width: 320,
        height: 240,
    });
    info.set_format(V::RGB);
    assert!(source.read(&info, 960, &[0; 3]).is_err());
    unsafe {
        let codec = av::avcodec_find_decoder(av::AVCodecID::AV_CODEC_ID_H264);
        let mut decoder = av::avcodec_alloc_context3(codec);
        assert!(!decoder.is_null());
        (*decoder).thread_count = 1;
        assert_eq!(av::avcodec_open2(decoder, codec, ptr::null_mut()), 0);
        let mut packet = av::av_packet_alloc();
        let mut frame = av::av_frame_alloc();
        for i in 0..5 {
            source
                .read(&info, 960, &vec![180 + i * 5; 960 * 240])
                .unwrap();
            let msg = enc
                .encode(&source, i == 3, if i > 1 { 0.5 } else { 1. })
                .unwrap();
            assert_eq!(&msg[..6], &[CAMERA, u8::from(i == 0 || i == 3), 0, 0, 0, i]);
            assert!(msg[6..].starts_with(&[0, 0, 0, 1]));
            assert_eq!(av::av_new_packet(packet, (msg.len() - 6) as i32), 0);
            ptr::copy_nonoverlapping(msg[6..].as_ptr(), (*packet).data, msg.len() - 6);
            assert_eq!(av::avcodec_send_packet(decoder, packet), 0);
            av::av_packet_unref(packet);
            assert_eq!(av::avcodec_receive_frame(decoder, frame), 0);
            assert_eq!(((*frame).width, (*frame).height), (854, 480));
            assert_eq!((*decoder).has_b_frames, 0);
            assert_eq!((*decoder).profile, 578);
            assert!(*(*frame).data[0] < 24);
            assert!(*(*frame).data[0].add(420) > 150);
        }
        av::av_frame_free(&mut frame);
        av::av_packet_free(&mut packet);
        av::avcodec_free_context(&mut decoder);
    }
}
