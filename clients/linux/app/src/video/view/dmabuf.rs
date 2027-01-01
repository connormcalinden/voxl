//! Import each plane separately so the same shader handles matrix and range on all drivers.

use super::super::DmabufPlane;
use std::ffi::{c_char, c_void};
use std::os::fd::AsRawFd;
use std::ptr;

#[link(name = "EGL")]
unsafe extern "C" {
    pub(super) fn eglGetProcAddress(name: *const c_char) -> *const c_void;
    fn eglGetCurrentDisplay() -> *mut c_void;
    fn eglGetError() -> i32;
}

type Handle = *mut c_void;
type Create = unsafe extern "C" fn(Handle, Handle, u32, Handle, *const i32) -> Handle;
type Destroy = unsafe extern "C" fn(Handle, Handle) -> u32;
type Bind = unsafe extern "C" fn(u32, Handle);

/// The renderer's GL context must be current with the destination texture bound.
pub(super) unsafe fn import(
    plane: &DmabufPlane,
    modifier: u64,
    width: i32,
    height: i32,
    uv: bool,
) -> Result<(), String> {
    unsafe {
        let display = eglGetCurrentDisplay();
        let create = eglGetProcAddress(c"eglCreateImageKHR".as_ptr());
        let destroy = eglGetProcAddress(c"eglDestroyImageKHR".as_ptr());
        let bind = eglGetProcAddress(c"glEGLImageTargetTexture2DOES".as_ptr());
        if display.is_null() || create.is_null() || destroy.is_null() || bind.is_null() {
            return Err("EGL image import unavailable".into());
        }
        let create = std::mem::transmute::<*const c_void, Create>(create);
        let destroy = std::mem::transmute::<*const c_void, Destroy>(destroy);
        let bind = std::mem::transmute::<*const c_void, Bind>(bind);

        // libva-nvidia-driver exports NV12 chroma as RG88; Mesa uses GR88 for
        // the same UV bytes. Prefer the native format for each modifier.
        let nvidia = modifier >> 56 == 3;
        let format = if !uv {
            b"R8  "
        } else if nvidia {
            b"RG88"
        } else {
            b"GR88"
        };
        let mut attrs = [
            0x3057,
            width,
            0x3056,
            height,
            0x3271,
            i32::from_le_bytes(*format), // EGL_LINUX_DRM_FOURCC_EXT
            0x3272,
            plane.fd.as_raw_fd(),
            0x3273,
            plane.offset as i32,
            0x3274,
            plane.stride as i32,
            0x3443,
            modifier as i32,
            0x3444,
            (modifier >> 32) as i32,
            0x3038, // EGL_NONE
        ];
        if modifier == 0 || modifier == 0x00ff_ffff_ffff_ffff {
            // Linear or implicit. Also works without EXT_image_dma_buf_import_modifiers.
            attrs[12] = 0x3038;
        }
        let import = |attrs: &[i32]| {
            create(
                display,
                ptr::null_mut(),
                0x3270,
                ptr::null_mut(),
                attrs.as_ptr(),
            )
        };
        let mut image = import(&attrs);
        if image.is_null() && uv {
            attrs[5] = i32::from_le_bytes(if nvidia { *b"GR88" } else { *b"RG88" });
            image = import(&attrs);
        }
        if image.is_null() {
            return Err(format!(
                "EGL rejected {width}x{height} DMA-BUF plane (error {:#x})",
                eglGetError()
            ));
        }
        bind(glow::TEXTURE_2D, image);
        destroy(display, image);
        Ok(())
    }
}
