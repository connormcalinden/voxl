//! DMA-BUF frames on the GPU: a compute shader turns the changed rows of the compositor's
//! buffer into I420 (what x264 reads, the same luma as libyuv's), and only those come back
//! to memory. It keeps the frame's BGRx in a GPU buffer too, for screenshots
//! (`Gpu::read_rows`), since the compositor's own buffer is given back at once.
//!
//! This replaces the shared-memory way (pipewire.rs `copy_frame`), where KWin draws the
//! whole screen again for every frame and reads all of it back on its main thread. Any
//! failure here ends in an `Err`, on which pipewire.rs goes back to shared memory.
//!
//! libEGL is loaded at run time, so voxl starts on machines without it. Sampling the
//! imported buffer is what works everywhere: reading it through a framebuffer
//! (glReadPixels) returned wrong pixels on NVIDIA.

use std::ffi::{c_char, c_uint, c_void, CStr};
use std::time::Duration;

type Ptr = *mut c_void;

/// How long the GPU may take for a frame (about 0.3 ms; a game can hold it up).
const TIMEOUT: Duration = Duration::from_millis(400);

const SHADER: &CStr = c"#version 450
// One invocation converts 8x2 pixels.
layout(local_size_x = 16, local_size_y = 4) in;
layout(binding = 0) uniform sampler2D frame;
layout(std430, binding = 0) writeonly buffer I420 { uint i420[]; };
layout(std430, binding = 1) writeonly buffer Bgrx { uint bgrx[]; };
layout(location = 0) uniform int first;  // row of 8x2 cells to start at
layout(location = 1) uniform ivec4 size; // width, height, luma and chroma stride in uints
void main() {
    ivec2 cell = ivec2(gl_GlobalInvocationID.xy) + ivec2(0, first);
    int x = cell.x * 8, y = cell.y * 2;
    if (x >= size.x || y >= size.y) return;
    uint luma[4] = uint[4](0u, 0u, 0u, 0u);
    uint u = 0u, v = 0u;
    for (int k = 0; k < 4; k++) {
        vec3 sum = vec3(0.0);
        for (int j = 0; j < 2; j++) for (int i = 0; i < 2; i++) {
            ivec2 at = ivec2(x + k * 2 + i, y + j);
            vec3 c = floor(texelFetch(frame, min(at, size.xy - 1), 0).rgb * 255.0 + 0.5);
            sum += c;
            // BT.601 limited range, as libyuv's ARGBToI420.
            uint l = uint(dot(c, vec3(66.0, 129.0, 25.0)) + 4224.0) >> 8;
            luma[j * 2 + (k >> 1)] |= l << (8 * ((k & 1) * 2 + i));
            uvec3 p = uvec3(c);
            bgrx[at.y * size.z * 4 + at.x] = p.b | p.g << 8 | p.r << 16 | 0xff000000u;
        }
        vec3 a = floor((sum + 2.0) / 4.0);
        u |= (uint(dot(a, vec3(-38.0, -74.0, 112.0)) + 32896.0) >> 8) << (8 * k);
        v |= (uint(dot(a, vec3(112.0, -94.0, -18.0)) + 32896.0) >> 8) << (8 * k);
    }
    int at = y * size.z + cell.x * 2;
    i420[at] = luma[0];
    i420[at + 1] = luma[1];
    i420[at + size.z] = luma[2];
    i420[at + size.z + 1] = luma[3];
    at = size.z * size.y + cell.y * size.w + cell.x;
    i420[at] = u;
    i420[at + size.w * (size.y / 2)] = v;
}
";

const EGL_NONE: i32 = 0x3038;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_PLATFORM_DEVICE: c_uint = 0x313F;
const EGL_DRM_DEVICE_FILE: i32 = 0x3233;
const EGL_DRM_RENDER_NODE_FILE: i32 = 0x3377;
const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_SHADER_STORAGE_BUFFER: c_uint = 0x90D2;
const AR24: i32 = 0x3432_5241;
const XR24: i32 = 0x3432_5258;

macro_rules! functions {
    ($($name:ident($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// EGL and OpenGL functions, looked up by name.
        #[allow(non_snake_case)]
        #[derive(Clone, Copy)]
        struct Api { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }
        impl Api {
            unsafe fn load(get: impl Fn(&CStr) -> Ptr) -> Result<Api, String> {
                Ok(Api { $($name: {
                    let name = concat!(stringify!($name), "\0");
                    let p = get(CStr::from_bytes_with_nul_unchecked(name.as_bytes()));
                    if p.is_null() {
                        return Err(concat!("no ", stringify!($name)).into());
                    }
                    std::mem::transmute::<Ptr, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p)
                },)* })
            }
        }
    };
}
functions! {
    eglQueryString(Ptr, i32) -> *const c_char;
    eglInitialize(Ptr, *mut i32, *mut i32) -> c_uint;
    eglBindAPI(c_uint) -> c_uint;
    eglCreateContext(Ptr, Ptr, Ptr, *const i32) -> Ptr;
    eglDestroyContext(Ptr, Ptr) -> c_uint;
    eglMakeCurrent(Ptr, Ptr, Ptr, Ptr) -> c_uint;
    eglGetPlatformDisplayEXT(c_uint, Ptr, *const i32) -> Ptr;
    eglQueryDevicesEXT(i32, *mut Ptr, *mut i32) -> c_uint;
    eglQueryDeviceStringEXT(Ptr, i32) -> *const c_char;
    eglQueryDmaBufModifiersEXT(Ptr, i32, i32, *mut u64, *mut c_uint, *mut i32) -> c_uint;
    eglCreateImageKHR(Ptr, Ptr, c_uint, Ptr, *const i32) -> Ptr;
    eglDestroyImageKHR(Ptr, Ptr) -> c_uint;
    glEGLImageTargetTexture2DOES(c_uint, Ptr);
    glGetError() -> c_uint;
    glGetGraphicsResetStatus() -> c_uint;
    glGetString(c_uint) -> *const c_char;
    glCreateShader(c_uint) -> c_uint;
    glShaderSource(c_uint, i32, *const *const c_char, *const i32);
    glCompileShader(c_uint);
    glCreateProgram() -> c_uint;
    glAttachShader(c_uint, c_uint);
    glLinkProgram(c_uint);
    glGetProgramiv(c_uint, c_uint, *mut i32);
    glUseProgram(c_uint);
    glUniform1i(i32, i32);
    glUniform4i(i32, i32, i32, i32, i32);
    glGenTextures(i32, *mut c_uint);
    glDeleteTextures(i32, *const c_uint);
    glBindTexture(c_uint, c_uint);
    glTexParameteri(c_uint, c_uint, i32);
    glBindTextureUnit(c_uint, c_uint);
    glCreateBuffers(i32, *mut c_uint);
    glDeleteBuffers(i32, *const c_uint);
    glNamedBufferStorage(c_uint, isize, *const c_void, c_uint);
    glMapNamedBufferRange(c_uint, isize, isize, c_uint) -> Ptr;
    glBindBufferBase(c_uint, c_uint, c_uint);
    glDispatchCompute(c_uint, c_uint, c_uint);
    glMemoryBarrier(c_uint);
    glCopyNamedBufferSubData(c_uint, c_uint, isize, isize, isize);
    glFenceSync(c_uint, c_uint) -> Ptr;
    glClientWaitSync(Ptr, c_uint, u64) -> c_uint;
    glDeleteSync(Ptr);
}

/// Whether `list` (an EGL extension string, or null) has all of `names`.
unsafe fn has(list: *const c_char, names: &[&str]) -> bool {
    if list.is_null() {
        return false;
    }
    let list = CStr::from_ptr(list).to_string_lossy();
    names.iter().all(|n| list.split(' ').any(|e| e == *n))
}

/// A GPU that can import DMA-BUFs, with the layouts (DRM modifiers) it reads.
#[derive(Clone)]
pub struct Device {
    api: Api,
    display: Ptr,
    /// Its render node, for the log.
    pub node: String,
    pub modifiers: Vec<u64>,
}

/// The GPUs to offer the compositor: the one it renders on (`gpu`, a DRM device number) if
/// that is known, or every one. Then a layout only one of them has tells which GPU it is
/// (NVIDIA's and AMD's differ), so those that several have are left out.
pub fn devices(gpu: Option<libc::dev_t>) -> Result<Vec<Device>, String> {
    let mut all = unsafe { probe(gpu)? };
    if all.len() > 1 {
        let lists: Vec<Vec<u64>> = all.iter().map(|d| d.modifiers.clone()).collect();
        for (i, d) in all.iter_mut().enumerate() {
            d.modifiers.retain(|m| {
                let mut others = lists.iter().enumerate().filter(|(j, _)| *j != i);
                !others.any(|(_, l)| l.contains(m))
            });
        }
        all.retain(|d| !d.modifiers.is_empty());
    }
    if all.is_empty() {
        return Err(match gpu {
            Some(_) => "EGL can't use the compositor's GPU".into(),
            None => "no GPU that can import DMA-BUFs".into(),
        });
    }
    Ok(all)
}

unsafe fn probe(gpu: Option<libc::dev_t>) -> Result<Vec<Device>, String> {
    // Never closed: drivers don't survive that.
    let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
    if lib.is_null() {
        return Err("no libEGL.so.1".into());
    }
    let get = libc::dlsym(lib, c"eglGetProcAddress".as_ptr());
    if get.is_null() {
        return Err("no eglGetProcAddress".into());
    }
    let get = std::mem::transmute::<Ptr, unsafe extern "C" fn(*const c_char) -> Ptr>(get);
    let api = Api::load(|name| {
        let p = libc::dlsym(lib, name.as_ptr());
        if p.is_null() {
            get(name.as_ptr())
        } else {
            p
        }
    })?;
    let null = std::ptr::null_mut();
    let client = (api.eglQueryString)(null, EGL_EXTENSIONS);
    if !has(client, &["EGL_EXT_platform_device"])
        || !(has(client, &["EGL_EXT_device_base"]) || has(client, &["EGL_EXT_device_enumeration"]))
    {
        return Err("EGL can't list GPUs".into());
    }
    let (mut found, mut n) = ([null; 16], 0);
    if (api.eglQueryDevicesEXT)(found.len() as i32, found.as_mut_ptr(), &mut n) == 0 {
        return Err("EGL can't list GPUs".into());
    }
    let mut out = Vec::new();
    for &dev in &found[..n.clamp(0, found.len() as i32) as usize] {
        match device(api, dev, gpu) {
            Ok(d) => out.push(d),
            Err(e) => log::debug!("portal: a GPU is not used for capture: {e}"),
        }
    }
    Ok(out)
}

unsafe fn device(api: Api, dev: Ptr, gpu: Option<libc::dev_t>) -> Result<Device, String> {
    let ext = (api.eglQueryDeviceStringEXT)(dev, EGL_EXTENSIONS);
    if has(ext, &["EGL_MESA_device_software"]) {
        return Err("software renderer".into());
    }
    let path = |ext_name, what| {
        let p = if has(ext, &[ext_name]) {
            (api.eglQueryDeviceStringEXT)(dev, what)
        } else {
            std::ptr::null()
        };
        (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
    };
    let nodes = [
        path("EGL_EXT_device_drm_render_node", EGL_DRM_RENDER_NODE_FILE),
        path("EGL_EXT_device_drm", EGL_DRM_DEVICE_FILE),
    ];
    let node = nodes.iter().flatten().next().ok_or("no DRM node")?.clone();
    if let Some(want) = gpu {
        use std::os::unix::fs::MetadataExt;
        let same = |p: &String| std::fs::metadata(p).is_ok_and(|m| m.rdev() == want);
        if !nodes.iter().flatten().any(same) {
            return Err(format!("{node} isn't the compositor's"));
        }
    }
    let display = (api.eglGetPlatformDisplayEXT)(EGL_PLATFORM_DEVICE, dev, std::ptr::null());
    let none = std::ptr::null_mut();
    if display.is_null() || (api.eglInitialize)(display, none, none) == 0 {
        return Err(format!("{node}: EGL doesn't start"));
    }
    if !has(
        (api.eglQueryString)(display, EGL_EXTENSIONS),
        &[
            "EGL_EXT_image_dma_buf_import",
            "EGL_EXT_image_dma_buf_import_modifiers",
            "EGL_KHR_no_config_context",
            "EGL_KHR_surfaceless_context",
        ],
    ) {
        return Err(format!("{node}: EGL extensions missing"));
    }
    let list = |format| {
        let (mut mods, mut external, mut n) = (vec![0u64; 512], vec![0 as c_uint; 512], 0);
        let ok = (api.eglQueryDmaBufModifiersEXT)(
            display,
            format,
            mods.len() as i32,
            mods.as_mut_ptr(),
            external.as_mut_ptr(),
            &mut n,
        );
        let n = if ok == 0 { 0 } else { n.clamp(0, 512) as usize };
        // The "external only" ones can't be sampled as a plain texture.
        (0..n)
            .filter(|&i| external[i] == 0)
            .map(|i| mods[i])
            .collect::<Vec<_>>()
    };
    let x = list(XR24);
    let modifiers: Vec<u64> = list(AR24).into_iter().filter(|m| x.contains(m)).collect();
    if modifiers.is_empty() {
        return Err(format!("{node}: no DMA-BUF layouts"));
    }
    Ok(Device {
        api,
        display,
        node,
        modifiers,
    })
}

/// A compositor buffer, as PipeWire describes it.
pub struct Buffer {
    /// Tells the stream's buffers apart (`forget` when one goes away).
    pub id: usize,
    /// File descriptor, offset and stride of each memory plane: compressed layouts (AMD's,
    /// Intel's) have more than one, at most `PLANES`.
    pub planes: Vec<(i32, u32, i32)>,
    pub modifier: u64,
    /// BGRA rather than BGRx.
    pub alpha: bool,
}

/// Most memory planes a DMA-BUF has.
pub const PLANES: usize = 4;

/// GPU buffers for one frame size (even, `w` x `h`).
struct Buffers {
    w: usize,
    h: usize,
    /// The frame as I420 and as BGRx, on the GPU.
    i420: c_uint,
    bgrx: c_uint,
    /// Host memory the changed rows are copied to, mapped for good.
    host: c_uint,
    map: *const u8,
    /// The same for `read_rows`, made at its first use.
    shot: Option<(c_uint, *const u8)>,
}

impl Buffers {
    /// Bytes per row of the luma and chroma planes: whole 8-pixel cells.
    fn strides(&self) -> (usize, usize) {
        let cells = self.w.div_ceil(8);
        (cells * 8, cells * 4)
    }
}

/// Converts frames on one GPU. Belongs to the thread that made it: its context stays
/// current there.
pub struct Gpu {
    api: Api,
    display: Ptr,
    context: Ptr,
    program: c_uint,
    /// Imported buffers, by `Buffer::id`.
    textures: Vec<(usize, c_uint)>,
    buffers: Option<Buffers>,
    /// The GPU didn't answer: cleaning up could block, so nothing is.
    hung: bool,
}

impl Gpu {
    pub fn new(device: &Device) -> Result<Gpu, String> {
        let (api, display) = (device.api, device.display);
        let null = std::ptr::null_mut();
        unsafe {
            // OpenGL 4.5 core, telling of a GPU reset where that is supported.
            (api.eglBindAPI)(0x30A2);
            let version = [0x3098, 4, 0x30FB, 5, 0x30FD, 1];
            let robust = [&version[..], &[0x31B2, 1, 0x31BD, 0x31BF, EGL_NONE]].concat();
            let plain = [&version[..], &[EGL_NONE]].concat();
            let context = [robust, plain]
                .iter()
                .map(|a| (api.eglCreateContext)(display, null, null, a.as_ptr()))
                .find(|c| !c.is_null())
                .ok_or("no OpenGL 4.5 context")?;
            let mut gpu = Gpu {
                api,
                display,
                context,
                program: 0,
                textures: Vec::new(),
                buffers: None,
                hung: false,
            };
            if (api.eglMakeCurrent)(display, null, null, context) == 0 {
                return Err("can't use the OpenGL context".into());
            }
            let name = (api.glGetString)(0x1F01);
            if name.is_null() {
                return Err("no OpenGL".into());
            }
            log::info!(
                "portal: frames are converted on the GPU: {} ({})",
                CStr::from_ptr(name).to_string_lossy(),
                device.node
            );
            let shader = (api.glCreateShader)(0x91B9);
            (api.glShaderSource)(shader, 1, &SHADER.as_ptr(), std::ptr::null());
            (api.glCompileShader)(shader);
            gpu.program = (api.glCreateProgram)();
            (api.glAttachShader)(gpu.program, shader);
            (api.glLinkProgram)(gpu.program);
            let mut linked = 0;
            (api.glGetProgramiv)(gpu.program, 0x8B82, &mut linked);
            if linked == 0 {
                return Err("the shader doesn't compile".into());
            }
            gpu.check("setup")?;
            Ok(gpu)
        }
    }

    /// Err if a GL call failed or the context is lost.
    unsafe fn check(&self, what: &str) -> Result<(), String> {
        let e = (self.api.glGetError)();
        if e != 0 {
            return Err(format!("{what}: OpenGL error {e:#x}"));
        }
        match (self.api.glGetGraphicsResetStatus)() {
            0 => Ok(()),
            r => Err(format!("{what}: the GPU was reset ({r:#x})")),
        }
    }

    /// Waits for everything asked of the GPU so far.
    unsafe fn finish(&mut self, what: &str) -> Result<(), String> {
        let fence = (self.api.glFenceSync)(0x9117, 0);
        if fence.is_null() {
            return Err(format!("{what}: no fence"));
        }
        let r = (self.api.glClientWaitSync)(fence, 1, TIMEOUT.as_nanos() as u64);
        (self.api.glDeleteSync)(fence);
        match r {
            0x911A | 0x911C => self.check(what),
            0x911B => {
                self.hung = true;
                Err(format!("{what}: no answer in {} ms", TIMEOUT.as_millis()))
            }
            r => Err(format!("{what}: waiting failed ({r:#x})")),
        }
    }

    /// Host memory the GPU can copy to, and its address.
    unsafe fn host_buffer(&self, len: usize) -> Result<(c_uint, *const u8), String> {
        let api = &self.api;
        let mut b = 0;
        (api.glCreateBuffers)(1, &mut b);
        // MAP_READ | PERSISTENT | COHERENT, and CLIENT_STORAGE.
        let map = 0x1 | 0x40 | 0x80;
        (api.glNamedBufferStorage)(b, len as isize, std::ptr::null(), map | 0x200);
        let p = (api.glMapNamedBufferRange)(b, 0, len as isize, map);
        if p.is_null() {
            (api.glDeleteBuffers)(1, &b);
            return Err("no memory to read frames back into".into());
        }
        Ok((b, p as *const u8))
    }

    unsafe fn resize(&mut self, w: usize, h: usize) -> Result<(), String> {
        if self.buffers.as_ref().is_some_and(|b| (b.w, b.h) == (w, h)) {
            return Ok(());
        }
        self.drop_buffers();
        let mut b = Buffers {
            w,
            h,
            i420: 0,
            bgrx: 0,
            host: 0,
            map: std::ptr::null(),
            shot: None,
        };
        let (y, c) = b.strides();
        let len = y * h + c * h;
        (b.host, b.map) = self.host_buffer(len)?;
        let mut made = [0; 2];
        (self.api.glCreateBuffers)(2, made.as_mut_ptr());
        [b.i420, b.bgrx] = made;
        for (id, len) in [(b.i420, len), (b.bgrx, y * 4 * h)] {
            (self.api.glNamedBufferStorage)(id, len as isize, std::ptr::null(), 0);
        }
        self.buffers = Some(b);
        self.check("buffers")
    }

    unsafe fn drop_buffers(&mut self) {
        if let Some(b) = self.buffers.take() {
            let ids = [b.i420, b.bgrx, b.host, b.shot.map_or(0, |s| s.0)];
            (self.api.glDeleteBuffers)(ids.len() as i32, ids.as_ptr());
        }
    }

    /// The texture of a compositor buffer of `w` x `h` pixels.
    unsafe fn texture(&mut self, b: &Buffer, w: u32, h: u32) -> Result<c_uint, String> {
        if let Some(t) = self.textures.iter().find(|t| t.0 == b.id) {
            return Ok(t.1);
        }
        let mut attributes = vec![
            0x3057,
            w as i32,
            0x3056,
            h as i32,
            0x3271,
            if b.alpha { AR24 } else { XR24 },
        ];
        // EGL_DMA_BUF_PLANEn_FD_EXT (then OFFSET and PITCH) and _MODIFIER_LO_EXT (then HI).
        let names = [
            (0x3272, 0x3443),
            (0x3275, 0x3445),
            (0x3278, 0x3447),
            (0x3440, 0x3449),
        ];
        for ((plane, modifier), &(fd, offset, stride)) in names.into_iter().zip(&b.planes) {
            attributes.extend([plane, fd, plane + 1, offset as i32, plane + 2, stride]);
            let (lo, hi) = (b.modifier as i32, (b.modifier >> 32) as i32);
            attributes.extend([modifier, lo, modifier + 1, hi]);
        }
        attributes.push(EGL_NONE);
        let null = std::ptr::null_mut();
        let api = &self.api;
        let image = (api.eglCreateImageKHR)(self.display, null, 0x3270, null, attributes.as_ptr());
        if image.is_null() {
            return Err("the compositor's buffer can't be imported".into());
        }
        let mut t = 0;
        (api.glGenTextures)(1, &mut t);
        (api.glBindTexture)(GL_TEXTURE_2D, t);
        (api.glEGLImageTargetTexture2DOES)(GL_TEXTURE_2D, image);
        (api.glTexParameteri)(GL_TEXTURE_2D, 0x2801, 0x2600);
        (api.eglDestroyImageKHR)(self.display, image);
        self.textures.push((b.id, t));
        self.check("import")?;
        Ok(t)
    }

    /// A compositor buffer is going away (None: all of them).
    pub fn forget(&mut self, id: Option<usize>) {
        if self.hung {
            return;
        }
        self.textures.retain(|&(i, t)| {
            let gone = id.is_none_or(|id| id == i);
            if gone {
                unsafe { (self.api.glDeleteTextures)(1, &t) };
            }
            !gone
        });
    }

    /// Takes in a frame of `w` x `h` pixels of which rows [y0, y1) (even) changed, and
    /// fills `out` with those rows as I420: the planes one after the other, without
    /// padding, of the frame's even size. The first frame of a size has to be whole.
    #[allow(clippy::too_many_arguments)]
    pub fn convert(
        &mut self,
        buffer: &Buffer,
        w: u32,
        h: u32,
        y0: usize,
        y1: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        if y1 <= y0 {
            out.clear();
            return Ok(());
        }
        unsafe {
            let t = self.texture(buffer, w, h)?;
            self.convert_texture(t, w as usize & !1, h as usize & !1, y0, y1, out)
        }
    }

    unsafe fn convert_texture(
        &mut self,
        texture: c_uint,
        w: usize,
        h: usize,
        y0: usize,
        y1: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        self.resize(w, h)?;
        let (api, b) = (&self.api, self.buffers.as_ref().ok_or("no buffers")?);
        let (sy, sc) = b.strides();
        let rows = (y1 - y0) / 2;
        (api.glUseProgram)(self.program);
        (api.glBindTextureUnit)(0, texture);
        (api.glBindBufferBase)(GL_SHADER_STORAGE_BUFFER, 0, b.i420);
        (api.glBindBufferBase)(GL_SHADER_STORAGE_BUFFER, 1, b.bgrx);
        (api.glUniform1i)(0, (y0 / 2) as i32);
        (api.glUniform4i)(1, w as i32, h as i32, (sy / 4) as i32, (sc / 4) as i32);
        (api.glDispatchCompute)(
            w.div_ceil(8).div_ceil(16) as c_uint,
            rows.div_ceil(4) as c_uint,
            1,
        );
        // Let the copies (BUFFER_UPDATE) and the mapping (CLIENT_MAPPED_BUFFER) see it.
        (api.glMemoryBarrier)(0x200);
        // (offset, bytes, stride, row) of the rows in each plane.
        let chroma = |plane: usize| {
            let at = sy * h + plane * sc * (h / 2) + y0 / 2 * sc;
            (at, rows * sc, sc, w / 2)
        };
        let spans = [(y0 * sy, rows * 2 * sy, sy, w), chroma(0), chroma(1)];
        for (at, len, ..) in spans {
            (api.glCopyNamedBufferSubData)(b.i420, b.host, at as isize, at as isize, len as isize);
        }
        (api.glMemoryBarrier)(0x4000);
        let map = b.map;
        self.finish("converting a frame")?;
        out.clear();
        out.reserve(rows * w * 3);
        for (at, len, stride, row) in spans {
            let plane = std::slice::from_raw_parts(map.add(at), len);
            if stride == row {
                out.extend_from_slice(plane);
            } else {
                for line in plane.chunks_exact(stride) {
                    out.extend_from_slice(&line[..row]);
                }
            }
        }
        Ok(())
    }

    /// Rows [y0, y1) of the last frame taken in, as BGRx without padding (of its even
    /// size). None if there is no such frame.
    pub fn read_rows(
        &mut self,
        size: (u32, u32),
        y0: usize,
        y1: usize,
    ) -> Result<Option<Vec<u8>>, String> {
        let size = (size.0 as usize & !1, size.1 as usize & !1);
        let fits = |b: &&Buffers| (b.w, b.h) == size && y0 < y1 && y1 <= b.h;
        let Some(b) = self.buffers.as_ref().filter(fits) else {
            return Ok(None);
        };
        let (stride, row, h) = (b.strides().0 * 4, b.w * 4, b.h);
        let (bgrx, len) = (b.bgrx, (y1 - y0) * stride);
        unsafe {
            let (host, map) = match b.shot {
                Some(s) => s,
                None => {
                    let s = self.host_buffer(stride * h)?;
                    if let Some(b) = &mut self.buffers {
                        b.shot = Some(s);
                    }
                    s
                }
            };
            let at = (y0 * stride) as isize;
            (self.api.glCopyNamedBufferSubData)(bgrx, host, at, 0, len as isize);
            (self.api.glMemoryBarrier)(0x4000);
            self.finish("reading a frame")?;
            let px = std::slice::from_raw_parts(map, len);
            let mut out = Vec::with_capacity(row * (y1 - y0));
            for line in px.chunks_exact(stride) {
                out.extend_from_slice(&line[..row]);
            }
            Ok(Some(out))
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if self.hung {
            return;
        }
        let null = std::ptr::null_mut();
        unsafe {
            // Frees everything made in it.
            (self.api.eglMakeCurrent)(self.display, null, null, null);
            (self.api.eglDestroyContext)(self.display, self.context);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::{convert_band, I420};

    /// A texture holding `px` (BGRx).
    unsafe fn texture(px: &[u8], w: usize, h: usize) -> c_uint {
        let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW);
        let get = libc::dlsym(lib, c"eglGetProcAddress".as_ptr());
        let get = std::mem::transmute::<Ptr, unsafe extern "C" fn(*const c_char) -> Ptr>(get);
        type Create = unsafe extern "C" fn(c_uint, i32, *mut c_uint);
        type Storage = unsafe extern "C" fn(c_uint, i32, c_uint, i32, i32);
        #[allow(clippy::type_complexity)]
        type Upload =
            unsafe extern "C" fn(c_uint, i32, i32, i32, i32, i32, c_uint, c_uint, *const c_void);
        let create = std::mem::transmute::<Ptr, Create>(get(c"glCreateTextures".as_ptr()));
        let storage = std::mem::transmute::<Ptr, Storage>(get(c"glTextureStorage2D".as_ptr()));
        let upload = std::mem::transmute::<Ptr, Upload>(get(c"glTextureSubImage2D".as_ptr()));
        let mut t = 0;
        create(GL_TEXTURE_2D, 1, &mut t);
        storage(t, 1, 0x8058, w as i32, h as i32);
        upload(
            t,
            0,
            0,
            0,
            w as i32,
            h as i32,
            0x80E1,
            0x1401,
            px.as_ptr().cast(),
        );
        t
    }

    fn noise(len: usize, mut seed: u32) -> Vec<u8> {
        std::iter::repeat_with(|| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .take(len)
        .collect()
    }

    /// Checks rows [y0, y1) of `got` (planes one after the other) against libyuv's.
    fn same(got: &[u8], px: &[u8], w: usize, h: usize, y0: usize, y1: usize) {
        let mut want = I420::new(w, h);
        convert_band(px, w * 4, &mut want, y0, y1, 1);
        let (n, c) = ((y1 - y0) * w, (y1 - y0) / 2 * (w / 2));
        assert_eq!(got.len(), n + 2 * c);
        assert!(got[..n] == want.y[y0 * w..y1 * w], "luma differs");
        let at = y0 / 2 * (w / 2);
        for (got, want) in [(&got[n..n + c], &want.u), (&got[n + c..], &want.v)] {
            let off = got
                .iter()
                .zip(&want[at..at + c])
                .map(|(a, b)| a.abs_diff(*b));
            assert!(off.max() <= Some(1), "chroma differs");
        }
    }

    /// Every GPU here gives the luma libyuv gives, and the pixels back as they were.
    #[test]
    fn gpu_frames_match_the_cpu() {
        let devices = match devices(None) {
            Ok(d) => d,
            Err(e) => return eprintln!("skipped: {e}"),
        };
        for d in devices {
            let mut gpu = match Gpu::new(&d) {
                Ok(g) => g,
                Err(e) => {
                    eprintln!("skipped {}: {e}", d.node);
                    continue;
                }
            };
            eprintln!("checking {}", d.node);
            // A width that isn't whole 8-pixel cells too.
            for (w, h) in [(1920, 1080), (1366, 770), (2, 2)] {
                let mut px = noise(w * h * 4, w as u32);
                let mut out = Vec::new();
                unsafe {
                    let t = texture(&px, w, h);
                    gpu.convert_texture(t, w, h, 0, h, &mut out).unwrap();
                }
                same(&out, &px, w, h, 0, h);
                if h < 64 {
                    continue;
                }
                // Then a band: only it changes in what is kept.
                let (y0, y1) = (30, 58);
                px[y0 * w * 4..y1 * w * 4].copy_from_slice(&noise((y1 - y0) * w * 4, 9));
                unsafe {
                    let t = texture(&px, w, h);
                    gpu.convert_texture(t, w, h, y0, y1, &mut out).unwrap();
                }
                same(&out, &px, w, h, y0, y1);
                px.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                for (a, b) in [(0, h), (31, 33)] {
                    let rows = gpu.read_rows((w as u32, h as u32), a, b).unwrap().unwrap();
                    assert!(rows == px[a * w * 4..b * w * 4], "rows {a}..{b} differ");
                }
                assert!(gpu
                    .read_rows((w as u32, h as u32), 0, h + 1)
                    .unwrap()
                    .is_none());
            }
        }
    }

    #[test]
    fn a_gpu_that_is_not_there_is_an_error() {
        assert!(devices(Some(libc::makedev(4095, 1))).is_err());
    }
}
