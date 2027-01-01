//! One GL context shared with GDK. Keep each stripe's textures between frames and only
//! upload changed planes. A single render target avoids any seams in GTK composition.

use super::super::{Matrix, Plane};
use super::{Picture, Pixels, VideoStream, dmabuf};
use glow::{HasContext, PixelUnpackData, TEXTURE_2D};
use gtk::{gdk, glib, prelude::*};
use std::rc::Rc;
use std::sync::{Arc, Weak};

const VERTEX: &str = r#"
uniform vec2 edges;
out vec2 uv;
void main() {
    uv = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    // Use the very same value for the bottom of one stripe and the top of the next.
    float y = uv.y == 0.0 ? edges.x : edges.y;
    gl_Position = vec4(uv.x * 2.0 - 1.0, y * 2.0 - 1.0, 0.0, 1.0);
}
"#;

struct Current(Option<gdk::GLContext>);
impl Current {
    fn enter(ctx: &gdk::GLContext) -> Self {
        let previous = gdk::GLContext::current();
        ctx.make_current();
        Self(previous)
    }
}
impl Drop for Current {
    fn drop(&mut self) {
        match &self.0 {
            Some(previous) => previous.make_current(),
            None => gdk::GLContext::clear_current(),
        }
    }
}

struct Device {
    ctx: gdk::GLContext,
    gl: glow::Context,
}

#[derive(Default)]
struct Stripe {
    picture: Weak<Picture>,
    planes: Vec<glow::Texture>,
    layout: Option<(i32, i32, bool, bool)>,
}

pub(super) struct Renderer {
    device: Rc<Device>,
    program: glow::Program,
    vao: glow::VertexArray,
    fbo: glow::Framebuffer,
    stripes: Vec<Stripe>,
    release: async_channel::Sender<(glow::Texture, usize)>,
}

impl Renderer {
    pub(super) fn new(display: &gdk::Display) -> Result<Self, String> {
        let ctx = display.create_gl_context().map_err(|e| e.to_string())?;
        ctx.realize().map_err(|e| e.to_string())?;
        let _guard = Current::enter(&ctx);
        let version = if ctx.uses_es() {
            "#version 300 es\nprecision highp float;\nprecision highp sampler2D;\n"
        } else {
            "#version 150\n"
        };
        // All GL calls use this dedicated context on the GTK thread. No GL state from
        // the compositor or another widget needs saving beyond the current context.
        unsafe {
            let gl =
                glow::Context::from_loader_function_cstr(|s| dmabuf::eglGetProcAddress(s.as_ptr()));
            let program = gl.create_program()?;
            for (kind, source) in [
                (glow::VERTEX_SHADER, VERTEX),
                (glow::FRAGMENT_SHADER, include_str!("video.frag")),
            ] {
                let shader = gl.create_shader(kind)?;
                gl.shader_source(shader, &format!("{version}{source}"));
                gl.compile_shader(shader);
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    let log = gl.get_shader_info_log(shader);
                    gl.delete_program(program);
                    return Err(log);
                }
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                let log = gl.get_program_info_log(program);
                gl.delete_program(program);
                return Err(log);
            }
            gl.use_program(Some(program));
            for (i, name) in ["luma", "chroma", "vPlane"].iter().enumerate() {
                gl.uniform_1_i32(gl.get_uniform_location(program, name).as_ref(), i as i32);
            }
            let vao = gl.create_vertex_array()?;
            gl.bind_vertex_array(Some(vao));
            let fbo = gl.create_framebuffer()?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.disable(glow::DITHER);
            let device = Rc::new(Device { ctx, gl });
            let (release, rx) = async_channel::unbounded();
            let owner = device.clone();
            // GDK may release a texture on another thread, even after the view is gone.
            glib::spawn_future_local(async move {
                while let Ok((texture, sync)) = rx.recv().await {
                    let _guard = Current::enter(&owner.ctx);
                    owner.gl.delete_sync(glow::NativeFence(sync as _));
                    owner.gl.delete_texture(texture);
                }
            });
            Ok(Self {
                device,
                program,
                vao,
                fbo,
                stripes: vec![],
                release,
            })
        }
    }

    pub(super) fn render(
        &mut self,
        stream: &VideoStream,
        pictures: &[Arc<Picture>],
        (w, h): (i32, i32),
        sharpen: bool,
    ) -> Result<gdk::Texture, String> {
        let device = self.device.clone();
        let Device { gl, ctx } = &*device;
        let _guard = Current::enter(ctx);
        unsafe {
            let output = texture(gl)?;
            gl.tex_image_2d(
                TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w,
                h,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                PixelUnpackData::Slice(None),
            );
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                TEXTURE_2D,
                Some(output),
                0,
            );
            // NV12 leaves the third sampler unused. Never leave the render target on it.
            gl.bind_texture(TEXTURE_2D, None);
            let result = self.compose(stream, pictures, w, h, sharpen);
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                TEXTURE_2D,
                None,
                0,
            );
            if let Err(error) = result {
                gl.delete_texture(output);
                return Err(error);
            }
            let fence = gl
                .fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0)
                .inspect_err(|_| {
                    gl.delete_texture(output);
                })?;
            gl.flush();
            let sync = fence.0 as usize;
            let release = self.release.clone();
            // Keep decoder surfaces alive while GPU commands may still be reading them.
            let held: Vec<_> = pictures
                .iter()
                .filter_map(|p| match &p.pixels {
                    Pixels::Dmabuf { keep, .. } => Some(keep.clone()),
                    _ => None,
                })
                .collect();
            Ok(gdk::GLTextureBuilder::new()
                .set_context(Some(ctx))
                .set_id(output.0.get())
                .set_width(w)
                .set_height(h)
                .set_format(gdk::MemoryFormat::R8g8b8a8Premultiplied)
                .set_sync(Some(fence.0.cast()))
                .build_with_release_func(move || {
                    let _ = release.try_send((output, sync));
                    drop(held);
                }))
        }
    }

    fn compose(
        &mut self,
        stream: &VideoStream,
        pictures: &[Arc<Picture>],
        w: i32,
        h: i32,
        sharpen: bool,
    ) -> Result<(), String> {
        let gl = &self.device.gl;
        unsafe {
            if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                return Err("incomplete desktop framebuffer".into());
            }
            gl.viewport(0, 0, w, h);
            let uniform = |name| gl.get_uniform_location(self.program, name);
            let scale = h as f32 / stream.height as f32;
            gl.uniform_1_f32(
                uniform("spread").as_ref(),
                if scale < 0.99 { 0.25 / scale } else { 0. },
            );
            gl.uniform_1_i32(uniform("sharpen").as_ref(), sharpen as i32);
            for stripe in self.stripes.drain(pictures.len().min(self.stripes.len())..) {
                for texture in stripe.planes {
                    gl.delete_texture(texture);
                }
            }
            self.stripes.resize_with(pictures.len(), Stripe::default);
            for ((p, rect), stripe) in pictures.iter().zip(&stream.stripes).zip(&mut self.stripes) {
                if p.width != stream.width || p.height != rect.height {
                    return Err("decoded picture does not fit the stripe".into());
                }
                let nv12 = stripe.bind(gl, p)?;
                let edge = |y: u32| y as f32 / stream.height as f32;
                gl.uniform_2_f32(
                    uniform("edges").as_ref(),
                    edge(rect.y),
                    edge(rect.y + rect.height),
                );
                gl.uniform_1_i32(
                    uniform("bt709").as_ref(),
                    (p.colour.matrix == Matrix::Bt709) as i32,
                );
                gl.uniform_1_i32(uniform("fullRange").as_ref(), p.colour.full_range as i32);
                gl.uniform_1_i32(uniform("nv12").as_ref(), nv12 as i32);
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
            check(gl)
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let Device { ctx, gl } = &*self.device;
        let _guard = Current::enter(ctx);
        unsafe {
            for stripe in &self.stripes {
                for &tex in &stripe.planes {
                    gl.delete_texture(tex);
                }
            }
            gl.delete_framebuffer(self.fbo);
            gl.delete_vertex_array(self.vao);
            gl.delete_program(self.program);
        }
    }
}

fn check(gl: &glow::Context) -> Result<(), String> {
    let error = unsafe { gl.get_error() };
    if error == glow::NO_ERROR {
        Ok(())
    } else {
        Err(format!("GL error {error:#x}"))
    }
}

fn texture(gl: &glow::Context) -> Result<glow::Texture, String> {
    unsafe {
        let tex = gl.create_texture()?;
        gl.bind_texture(TEXTURE_2D, Some(tex));
        for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(TEXTURE_2D, param, glow::LINEAR as i32);
        }
        for param in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
            gl.tex_parameter_i32(TEXTURE_2D, param, glow::CLAMP_TO_EDGE as i32);
        }
        Ok(tex)
    }
}

impl Stripe {
    fn bind(&mut self, gl: &glow::Context, picture: &Arc<Picture>) -> Result<bool, String> {
        let (nv12, full) = match &picture.pixels {
            Pixels::Nv12(_) => (true, false),
            Pixels::Planar { chroma_444, .. } => (false, *chroma_444),
            Pixels::Dmabuf { fourcc, planes, .. } => match (&fourcc.to_le_bytes(), planes.len()) {
                (b"NV12", 2) => (true, false),
                (b"YU12", 3) => (false, false),
                (b"YU24", 3) => (false, true),
                _ => return Err("unsupported DMA-BUF format".into()),
            },
        };
        let (width, height) = (picture.width as i32, picture.height as i32);
        let layout = (width, height, nv12, full);
        let changed = !self.picture.ptr_eq(&Arc::downgrade(picture));
        let allocate = self.layout != Some(layout);
        if changed {
            self.picture = Weak::new();
            self.layout = None;
        }
        for i in 0..if nv12 { 2 } else { 3 } {
            unsafe {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                if self.planes.len() == i {
                    self.planes.push(texture(gl)?);
                } else {
                    gl.bind_texture(TEXTURE_2D, Some(self.planes[i]));
                }
                if !changed {
                    continue;
                }
                let (w, h) = if i == 0 || full {
                    (width, height)
                } else {
                    ((width + 1) / 2, (height + 1) / 2)
                };
                match &picture.pixels {
                    Pixels::Dmabuf {
                        planes, modifier, ..
                    } => dmabuf::import(&planes[i], *modifier, w, h, i == 1 && nv12)?,
                    Pixels::Nv12(planes) => upload(gl, &planes[i], w, h, i == 1, allocate)?,
                    Pixels::Planar { planes, .. } => upload(gl, &planes[i], w, h, false, allocate)?,
                }
            }
        }
        if changed {
            check(gl)?;
            self.picture = Arc::downgrade(picture);
            if !matches!(picture.pixels, Pixels::Dmabuf { .. }) {
                self.layout = Some(layout);
            }
        }
        Ok(nv12)
    }
}

fn upload(
    gl: &glow::Context,
    plane: &Plane,
    w: i32,
    h: i32,
    uv: bool,
    allocate: bool,
) -> Result<(), String> {
    let (internal, format, channels) = if uv {
        (glow::RG8, glow::RG, 2)
    } else {
        (glow::R8, glow::RED, 1)
    };
    let row = w as usize * channels;
    if w <= 0
        || h <= 0
        || plane.stride < row
        || plane.stride > i32::MAX as usize
        || !plane.stride.is_multiple_of(channels)
        || plane.data.len() < plane.stride * (h as usize - 1) + row
    {
        return Err("invalid decoder plane".into());
    }
    // UNPACK_ROW_LENGTH skips the decoder's row padding, including coded-width padding.
    unsafe {
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (plane.stride / channels) as i32);
        let data = PixelUnpackData::Slice(Some(&plane.data));
        if allocate {
            gl.tex_image_2d(
                TEXTURE_2D,
                0,
                internal as i32,
                w,
                h,
                0,
                format,
                glow::UNSIGNED_BYTE,
                data,
            );
        } else {
            gl.tex_sub_image_2d(TEXTURE_2D, 0, 0, 0, w, h, format, glow::UNSIGNED_BYTE, data);
        }
    }
    Ok(())
}
