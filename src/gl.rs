use std::ffi::c_void;

use glow::HasContext;
use khronos_egl as egl;
use wayland_client::{Proxy, protocol::wl_surface::WlSurface};
use wayland_egl::WlEglSurface;

use crate::capture::{CapturedFrame, PixelFormat};

type EglInstance = egl::DynamicInstance<egl::EGL1_4>;

pub struct DrawParams {
    pub width: i32,
    pub height: i32,
    pub cursor: [f32; 2],
    pub vel: [f32; 2],
    pub radius: f32,
    pub zoom: f32,
    pub open: f32,
    pub glass: f32,
    pub dim: f32,
    pub pick: bool,
}

pub struct GlRenderer {
    egl: EglInstance,
    display: egl::Display,
    context: egl::Context,
    egl_surface: egl::Surface,
    wl_egl: WlEglSurface,
    gl: glow::Context,
    program: glow::Program,
    vao: glow::VertexArray,
    screen_tex: Option<glow::Texture>,
    tex_size: [f32; 2],
    flip_y: f32,

    u_screen: Option<glow::UniformLocation>,
    u_res: Option<glow::UniformLocation>,
    u_tex_size: Option<glow::UniformLocation>,
    u_cursor: Option<glow::UniformLocation>,
    u_vel: Option<glow::UniformLocation>,
    u_radius: Option<glow::UniformLocation>,
    u_zoom: Option<glow::UniformLocation>,
    u_open: Option<glow::UniformLocation>,
    u_glass: Option<glow::UniformLocation>,
    u_dim: Option<glow::UniformLocation>,
    u_flip_y: Option<glow::UniformLocation>,
    u_pick: Option<glow::UniformLocation>,
}

impl GlRenderer {
    pub fn new(
        display_ptr: *mut c_void,
        surface: &WlSurface,
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        let egl = unsafe { EglInstance::load_required() }
            .map_err(|e| format!("failed to load libEGL: {e}"))?;
        let display = unsafe { egl.get_display(display_ptr as egl::NativeDisplayType) }
            .ok_or_else(|| "failed to get EGL display".to_string())?;
        egl.initialize(display)
            .map_err(|e| format!("failed to initialize EGL: {e}"))?;
        egl.bind_api(egl::OPENGL_ES_API)
            .map_err(|e| format!("failed to bind OpenGL ES API: {e}"))?;

        #[rustfmt::skip]
        let cfg_attribs = [
            egl::SURFACE_TYPE,    egl::WINDOW_BIT,
            egl::RENDERABLE_TYPE, egl::OPENGL_ES3_BIT,
            egl::RED_SIZE,        8,
            egl::GREEN_SIZE,      8,
            egl::BLUE_SIZE,       8,
            egl::ALPHA_SIZE,      8,
            egl::NONE,
        ];
        let config = egl
            .choose_first_config(display, &cfg_attribs)
            .map_err(|e| format!("eglChooseConfig failed: {e}"))?
            .ok_or_else(|| "no matching 8-bit RGBA GLES3 EGL config".to_string())?;

        let ctx_attribs = [
            egl::CONTEXT_MAJOR_VERSION,
            3,
            egl::CONTEXT_MINOR_VERSION,
            0,
            egl::NONE,
        ];
        let context = egl
            .create_context(display, config, None, &ctx_attribs)
            .map_err(|e| format!("failed to create GLES3 context: {e}"))?;

        let wl_egl = WlEglSurface::new(surface.id(), width.max(1), height.max(1))
            .map_err(|e| format!("failed to create WlEglSurface: {e}"))?;
        let egl_surface = unsafe {
            egl.create_window_surface(display, config, wl_egl.ptr() as egl::NativeWindowType, None)
        }
        .map_err(|e| format!("failed to create EGL window surface: {e}"))?;

        egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(context))
            .map_err(|e| format!("eglMakeCurrent failed: {e}"))?;
        let _ = egl.swap_interval(display, 0);

        let gl = unsafe {
            glow::Context::from_loader_function(|sym| {
                egl.get_proc_address(sym)
                    .map_or(std::ptr::null(), |p| p as *const c_void)
            })
        };

        let (program, vao) = unsafe {
            let program = compile_program(
                &gl,
                include_str!("shaders/quad.vert"),
                include_str!("shaders/lens.frag"),
            )?;
            let vao = gl
                .create_vertex_array()
                .map_err(|e| format!("create_vertex_array failed: {e}"))?;
            gl.bind_vertex_array(Some(vao));
            gl.viewport(0, 0, width.max(1), height.max(1));
            (program, vao)
        };

        let u_screen = unsafe { gl.get_uniform_location(program, "u_screen") };
        let u_res = unsafe { gl.get_uniform_location(program, "u_res") };
        let u_tex_size = unsafe { gl.get_uniform_location(program, "u_tex_size") };
        let u_cursor = unsafe { gl.get_uniform_location(program, "u_cursor") };
        let u_vel = unsafe { gl.get_uniform_location(program, "u_vel") };
        let u_radius = unsafe { gl.get_uniform_location(program, "u_radius") };
        let u_zoom = unsafe { gl.get_uniform_location(program, "u_zoom") };
        let u_open = unsafe { gl.get_uniform_location(program, "u_open") };
        let u_glass = unsafe { gl.get_uniform_location(program, "u_glass") };
        let u_dim = unsafe { gl.get_uniform_location(program, "u_dim") };
        let u_flip_y = unsafe { gl.get_uniform_location(program, "u_flip_y") };
        let u_pick = unsafe { gl.get_uniform_location(program, "u_pick") };

        Ok(Self {
            egl,
            display,
            context,
            egl_surface,
            wl_egl,
            gl,
            program,
            vao,
            screen_tex: None,
            tex_size: [1.0, 1.0],
            flip_y: 0.0,
            u_screen,
            u_res,
            u_tex_size,
            u_cursor,
            u_vel,
            u_radius,
            u_zoom,
            u_open,
            u_glass,
            u_dim,
            u_flip_y,
            u_pick,
        })
    }

    pub fn upload_frame(&mut self, frame: &mut CapturedFrame) -> Result<(), String> {
        let tex = unsafe { upload_frame_texture(&self.gl, frame)? };
        unsafe {
            if let Some(old) = self.screen_tex.take() {
                self.gl.delete_texture(old);
            }
        }
        self.screen_tex = Some(tex);
        self.tex_size = [frame.width as f32, frame.height as f32];
        self.flip_y = if frame.y_invert { 1.0 } else { 0.0 };
        Ok(())
    }

    pub fn resize(&self, width: i32, height: i32) {
        let (w, h) = (width.max(1), height.max(1));
        self.wl_egl.resize(w, h, 0, 0);
        unsafe {
            self.gl.viewport(0, 0, w, h);
        }
    }

    pub fn draw_transparent(&self) -> Result<(), String> {
        unsafe {
            self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
        }
        self.egl
            .swap_buffers(self.display, self.egl_surface)
            .map_err(|e| format!("eglSwapBuffers failed: {e}"))
    }

    pub fn draw(&self, p: &DrawParams) -> Result<(), String> {
        let Some(tex) = self.screen_tex else {
            return self.draw_transparent();
        };

        unsafe {
            self.gl.use_program(Some(self.program));
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));

            self.gl.uniform_1_i32(self.u_screen.as_ref(), 0);
            self.gl
                .uniform_2_f32(self.u_res.as_ref(), p.width as f32, p.height as f32);
            self.gl
                .uniform_2_f32(self.u_tex_size.as_ref(), self.tex_size[0], self.tex_size[1]);
            self.gl
                .uniform_2_f32(self.u_cursor.as_ref(), p.cursor[0], p.cursor[1]);
            self.gl
                .uniform_2_f32(self.u_vel.as_ref(), p.vel[0], p.vel[1]);
            self.gl.uniform_1_f32(self.u_radius.as_ref(), p.radius);
            self.gl.uniform_1_f32(self.u_zoom.as_ref(), p.zoom);
            self.gl.uniform_1_f32(self.u_open.as_ref(), p.open);
            self.gl.uniform_1_f32(self.u_glass.as_ref(), p.glass);
            self.gl.uniform_1_f32(self.u_dim.as_ref(), p.dim);
            self.gl.uniform_1_f32(self.u_flip_y.as_ref(), self.flip_y);
            self.gl
                .uniform_1_f32(self.u_pick.as_ref(), if p.pick { 1.0 } else { 0.0 });

            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
        self.egl
            .swap_buffers(self.display, self.egl_surface)
            .map_err(|e| format!("eglSwapBuffers failed: {e}"))
    }
}

impl Drop for GlRenderer {
    fn drop(&mut self) {
        unsafe {
            if let Some(tex) = self.screen_tex.take() {
                self.gl.delete_texture(tex);
            }
            self.gl.delete_vertex_array(self.vao);
            self.gl.delete_program(self.program);
        }
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_surface(self.display, self.egl_surface);
        let _ = self.egl.destroy_context(self.display, self.context);
        let _ = self.egl.terminate(self.display);
    }
}

unsafe fn upload_frame_texture(
    gl: &glow::Context,
    frame: &mut CapturedFrame,
) -> Result<glow::Texture, String> {
    let (internal_fmt, pixel_type, swap_rb) = match frame.format {
        PixelFormat::Rgba8 => (glow::RGBA8 as i32, glow::UNSIGNED_BYTE, false),
        PixelFormat::Bgra8 => (glow::RGBA8 as i32, glow::UNSIGNED_BYTE, true),
        PixelFormat::Rgb10A2 => (
            glow::RGB10_A2 as i32,
            glow::UNSIGNED_INT_2_10_10_10_REV,
            false,
        ),
        PixelFormat::Bgr10A2 => (
            glow::RGB10_A2 as i32,
            glow::UNSIGNED_INT_2_10_10_10_REV,
            true,
        ),
    };

    let width = frame.width as i32;
    let height = frame.height as i32;
    let row_len = (frame.stride / 4) as i32;
    let pixels = frame.data();

    unsafe {
        let tex = gl
            .create_texture()
            .map_err(|e| format!("create_texture failed: {e}"))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));

        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );

        if swap_rb {
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_SWIZZLE_R, glow::BLUE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_SWIZZLE_B, glow::RED as i32);
        }
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_SWIZZLE_A, glow::ONE as i32);

        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row_len);
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            internal_fmt,
            width,
            height,
            0,
            glow::RGBA,
            pixel_type,
            glow::PixelUnpackData::Slice(Some(pixels)),
        );
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        Ok(tex)
    }
}

unsafe fn compile_program(
    gl: &glow::Context,
    vert_src: &str,
    frag_src: &str,
) -> Result<glow::Program, String> {
    unsafe {
        let vert = compile_shader(gl, glow::VERTEX_SHADER, vert_src)?;
        let frag = compile_shader(gl, glow::FRAGMENT_SHADER, frag_src)?;
        let prog = gl
            .create_program()
            .map_err(|e| format!("create_program failed: {e}"))?;
        gl.attach_shader(prog, vert);
        gl.attach_shader(prog, frag);
        gl.link_program(prog);
        let ok = gl.get_program_link_status(prog);
        let log = if ok {
            String::new()
        } else {
            gl.get_program_info_log(prog)
        };
        gl.delete_shader(vert);
        gl.delete_shader(frag);
        if !ok {
            gl.delete_program(prog);
            return Err(format!("shader link error: {log}"));
        }
        Ok(prog)
    }
}

unsafe fn compile_shader(gl: &glow::Context, kind: u32, src: &str) -> Result<glow::Shader, String> {
    unsafe {
        let shader = gl
            .create_shader(kind)
            .map_err(|e| format!("create_shader failed: {e}"))?;
        gl.shader_source(shader, src);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            return Err(format!("shader compile error: {log}"));
        }
        Ok(shader)
    }
}
