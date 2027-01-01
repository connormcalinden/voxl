//! One VA display shared by the stripes. On Nvidia this uses libva-nvidia-driver (NVDEC).
//! Open render nodes directly, without a connection to X11 or Wayland.

use crate::video::{DmabufPlane, Pixels};
use ffmpeg_sys_next::{self as av, AVPixelFormat::*};
use std::ffi::CString;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::ptr;
use std::sync::Arc;

pub(super) struct Device(*mut av::AVBufferRef);

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { av::av_buffer_unref(&mut self.0) }
    }
}

impl Device {
    pub(super) fn find() -> Option<Self> {
        let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
            .ok()?
            .flatten()
            .filter(|e| e.file_name().as_encoded_bytes().starts_with(b"renderD"))
            .collect();
        nodes.sort_by_key(|e| e.file_name());
        nodes.iter().find_map(|e| Self::open(&e.path()))
    }

    pub(super) fn open(node: &Path) -> Option<Self> {
        let name = CString::new(node.as_os_str().as_encoded_bytes()).ok()?;
        let mut device = ptr::null_mut();
        unsafe {
            if av::av_hwdevice_ctx_create(
                &mut device,
                av::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                name.as_ptr(),
                ptr::null_mut(),
                0,
            ) < 0
            {
                return None;
            }
        }
        log::debug!("VAAPI decoder on {}", node.display());
        Some(Self(device))
    }

    pub(super) fn attach(&self, ctx: &mut av::AVCodecContext, w: i32, h: i32) -> Option<()> {
        unsafe {
            let mut limits = av::av_hwdevice_get_hwframe_constraints(self.0, ptr::null());
            if let Some(l) = limits.as_ref() {
                let fits = (l.min_width..=l.max_width).contains(&w)
                    && (l.min_height..=l.max_height).contains(&h);
                av::av_hwframe_constraints_free(&mut limits);
                if !fits {
                    return None;
                }
            }
            ctx.hw_device_ctx = av::av_buffer_ref(self.0);
            if ctx.hw_device_ctx.is_null() {
                return None;
            }
            ctx.get_format = Some(select);
            // The view holds the previous surfaces until their replacements are drawn.
            ctx.extra_hw_frames = 3;
            Some(())
        }
    }
}

// FFmpeg calls this again without VAAPI when session creation fails. Return NONE
// then: the caller can discard the entire failed context and replay the IDR in software.
unsafe extern "C" fn select(
    ctx: *mut av::AVCodecContext,
    mut formats: *const av::AVPixelFormat,
) -> av::AVPixelFormat {
    unsafe {
        if matches!((*ctx).sw_pix_fmt, AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P) {
            while *formats != AV_PIX_FMT_NONE {
                if *formats == AV_PIX_FMT_VAAPI {
                    return *formats;
                }
                formats = formats.add(1);
            }
        }
        AV_PIX_FMT_NONE
    }
}

// Only holds an immutable FFmpeg mapping and its reference to the source surface.
// AVBuffer references may be released on any thread. No codec context escapes.
struct Mapping(*mut av::AVFrame);
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { av::av_frame_free(&mut self.0) }
    }
}

pub(super) fn export(surface: &av::AVFrame) -> Option<Pixels> {
    unsafe {
        let map = Mapping(av::av_frame_alloc());
        let frame = map.0.as_mut()?;
        frame.format = AV_PIX_FMT_DRM_PRIME as i32;
        if av::av_hwframe_map(frame, surface, av::AV_HWFRAME_MAP_READ as i32) < 0 {
            return None;
        }
        let drm = frame.data[0].cast::<av::AVDRMFrameDescriptor>().as_ref()?;
        let objects = drm.objects.get(..drm.nb_objects as usize)?;
        let modifier = objects.first()?.format_modifier;
        let layers = drm.layers.get(..drm.nb_layers as usize)?;
        // NV12 can be exported as a single layer or two independent images.
        // Mesa labels the chroma plane GR88, libva-nvidia-driver labels it RG88.
        match layers {
            [a] if a.format.to_le_bytes() == *b"NV12" && a.nb_planes == 2 => {}
            [y, uv]
                if y.format.to_le_bytes() == *b"R8  "
                    && y.nb_planes == 1
                    && matches!(&uv.format.to_le_bytes(), b"GR88" | b"RG88")
                    && uv.nb_planes == 1 => {}
            _ => return None,
        }
        let mut planes = Vec::with_capacity(2);
        for layer in layers {
            for plane in layer.planes.get(..layer.nb_planes as usize)? {
                let object = objects.get(plane.object_index as usize)?;
                if object.fd < 0 || object.format_modifier != modifier || plane.pitch <= 0 {
                    return None;
                }
                planes.push(DmabufPlane {
                    fd: BorrowedFd::borrow_raw(object.fd)
                        .try_clone_to_owned()
                        .ok()?,
                    stride: plane.pitch.try_into().ok()?,
                    offset: plane.offset.try_into().ok()?,
                });
            }
        }
        Some(Pixels::Dmabuf {
            fourcc: u32::from_le_bytes(*b"NV12"),
            modifier,
            planes: Arc::new(planes),
            keep: Arc::new(map),
        })
    }
}
