//! Only the decode thread owns or calls libavcodec. One packet in, one picture out.

use super::vaapi;
use crate::video::{Colour, Matrix, Picture, Pixels, Plane};
use ffmpeg_sys_next::{self as av, AVPixelFormat::*};
use std::ptr;

pub(super) struct Codec {
    context: *mut av::AVCodecContext,
    packet: *mut av::AVPacket,
    frame: *mut av::AVFrame,
    width: u32,
    height: u32,
}

impl Drop for Codec {
    fn drop(&mut self) {
        // All three free functions accept a null allocation.
        unsafe {
            av::av_frame_free(&mut self.frame);
            av::av_packet_free(&mut self.packet);
            av::avcodec_free_context(&mut self.context);
        }
    }
}

impl Codec {
    pub(super) fn open(width: u32, height: u32, device: Option<&vaapi::Device>) -> Option<Self> {
        // Allow for macroblock padding, but don't allocate for a larger desktop
        // just because an SPS says so.
        let pixels = i64::from(width.checked_next_multiple_of(64)?)
            .checked_mul(i64::from(height.checked_next_multiple_of(64)?))?;
        if pixels == 0 || pixels > 8192 * 8192 {
            return None;
        }
        unsafe {
            let codec = av::avcodec_find_decoder(av::AVCodecID::AV_CODEC_ID_H264);
            if codec.is_null() {
                return None;
            }
            let this = Self {
                context: av::avcodec_alloc_context3(codec),
                packet: av::av_packet_alloc(),
                frame: av::av_frame_alloc(),
                width,
                height,
            };
            let ctx = this.context.as_mut()?;
            if this.packet.is_null() || this.frame.is_null() {
                return None;
            }
            ctx.thread_count = 1;
            ctx.thread_type = 0;
            ctx.flags |= av::AV_CODEC_FLAG_LOW_DELAY as i32;
            ctx.err_recognition |= av::AV_EF_EXPLODE;
            ctx.max_pixels = pixels;
            if let Some(device) = device {
                device.attach(ctx, width as i32, height as i32)?;
            }
            (av::avcodec_open2(ctx, codec, ptr::null_mut()) >= 0).then_some(this)
        }
    }

    pub(super) fn hardware(&self) -> bool {
        unsafe { !(*self.context).hw_device_ctx.is_null() }
    }

    pub(super) fn decode(&mut self, payload: &[u8]) -> Option<Picture> {
        // AVPackets need zero padding past the end. A WebSocket slice has none.
        unsafe {
            if payload.is_empty()
                || av::av_new_packet(self.packet, payload.len().try_into().ok()?) < 0
            {
                return None;
            }
            ptr::copy_nonoverlapping(payload.as_ptr(), (*self.packet).data, payload.len());
            let sent = av::avcodec_send_packet(self.context, self.packet);
            av::av_packet_unref(self.packet);
            if sent < 0 || av::avcodec_receive_frame(self.context, self.frame) < 0 {
                return None;
            }
            let f = &*self.frame;
            if f.flags & av::AV_FRAME_FLAG_CORRUPT != 0
                || f.decode_error_flags != 0
                || f.width < self.width as i32
                || f.height < self.height as i32
                || (*self.context).has_b_frames != 0
            {
                return None;
            }
            let picture = Picture {
                width: self.width,
                height: self.height,
                colour: Colour {
                    matrix: if f.colorspace == av::AVColorSpace::AVCOL_SPC_BT709 {
                        Matrix::Bt709
                    } else {
                        Matrix::Bt601
                    },
                    full_range: f.color_range == av::AVColorRange::AVCOL_RANGE_JPEG
                        || f.format == AV_PIX_FMT_YUVJ420P as i32
                        || f.format == AV_PIX_FMT_YUVJ444P as i32,
                },
                pixels: if f.format == AV_PIX_FMT_VAAPI as i32 {
                    vaapi::export(f)?
                } else {
                    pixels(f, self.width as i32, self.height as i32)?
                },
            };
            av::av_frame_unref(self.frame);
            Some(picture)
        }
    }
}

// Keep a read-only reference to a tightly packed plane until its last upload.
// av_buffer_ref prevents the decoder from recycling this memory in the meantime.
struct PackedPlane {
    buffer: *mut av::AVBufferRef,
    data: *const u8,
    len: usize,
}

// FFmpeg's AVBuffer references are thread-safe. Only the visible bytes of a
// finished frame are shared, never the decoder's AVFrame or its row padding.
unsafe impl Send for PackedPlane {}

impl AsRef<[u8]> for PackedPlane {
    fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.data, self.len) }
    }
}

impl Drop for PackedPlane {
    fn drop(&mut self) {
        unsafe { av::av_buffer_unref(&mut self.buffer) }
    }
}

fn pixels(f: &av::AVFrame, w: i32, h: i32) -> Option<Pixels> {
    let format = f.format;
    let chroma_444 = format == AV_PIX_FMT_YUV444P as i32 || format == AV_PIX_FMT_YUVJ444P as i32;
    let (cw, ch) = if chroma_444 {
        (w, h)
    } else {
        ((w + 1) / 2, (h + 1) / 2)
    };
    let plane = |i: usize, width: i32, height: i32| {
        if f.data[i].is_null() || f.linesize[i].unsigned_abs() < width as u32 {
            return None;
        }
        let len = width as usize * height as usize;
        if f.linesize[i] == width {
            unsafe {
                let owner = av::av_frame_get_plane_buffer(f, i as i32);
                let buffer = owner.as_ref()?;
                let offset = (f.data[i] as usize).checked_sub(buffer.data as usize)?;
                if offset.checked_add(len)? > buffer.size {
                    return None;
                }
                let reference = av::av_buffer_ref(owner);
                if reference.is_null() {
                    return None;
                }
                return Some(Plane {
                    data: bytes::Bytes::from_owner(PackedPlane {
                        buffer: reference,
                        data: f.data[i],
                        len,
                    }),
                    stride: width as usize,
                });
            }
        }
        // Negative strides and padded rows need packing: their gaps can be uninitialised.
        let mut data = Vec::with_capacity(len);
        // Only called for the formats below, with their subsampled dimensions. The
        // frame is still referenced and av_image_copy_plane writes every byte.
        unsafe {
            av::av_image_copy_plane(
                data.as_mut_ptr(),
                width,
                f.data[i],
                f.linesize[i],
                width,
                height,
            );
            data.set_len(len);
        }
        Some(Plane {
            data: data.into(),
            stride: width as usize,
        })
    };
    if format == AV_PIX_FMT_NV12 as i32 {
        Some(Pixels::Nv12([plane(0, w, h)?, plane(1, cw * 2, ch)?]))
    } else if chroma_444
        || format == AV_PIX_FMT_YUV420P as i32
        || format == AV_PIX_FMT_YUVJ420P as i32
    {
        Some(Pixels::Planar {
            planes: [plane(0, w, h)?, plane(1, cw, ch)?, plane(2, cw, ch)?],
            chroma_444,
        })
    } else {
        None
    }
}
