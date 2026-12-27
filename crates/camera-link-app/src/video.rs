//! Live preview surface.
//!
//! The decoder hands over the three YUV planes untouched; they are uploaded
//! to single-channel textures and converted to RGB by a fragment shader, so
//! the CPU never touches individual pixels. When the shader cannot be built
//! (very old OpenGL drivers) the decoder converts to RGB on the CPU instead
//! and the frame goes through a regular egui texture.

use crate::stream::{recycle, FramePool, PreviewFrame};
use eframe::egui;
use eframe::egui_glow;
use eframe::glow::{self, HasContext};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const VERTEX: &str = r#"
out vec2 uv;
void main() {
    vec2 p = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    uv = vec2(p.x, 1.0 - p.y);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

/// BT.709 limited range, same coefficients as `stream::yuv_to_rgb`.
const FRAGMENT: &str = r#"
#ifdef GL_ES
precision mediump float;
#endif
uniform sampler2D tex_y;
uniform sampler2D tex_u;
uniform sampler2D tex_v;
in vec2 uv;
out vec4 color;
void main() {
    float y = (texture(tex_y, uv).r - 16.0 / 255.0) * (298.0 / 256.0);
    float u = texture(tex_u, uv).r - 128.0 / 255.0;
    float v = texture(tex_v, uv).r - 128.0 / 255.0;
    color = vec4(
        clamp(y + (459.0 / 256.0) * v, 0.0, 1.0),
        clamp(y - (55.0 / 256.0) * u - (136.0 / 256.0) * v, 0.0, 1.0),
        clamp(y + (541.0 / 256.0) * u, 0.0, 1.0),
        1.0);
}
"#;

struct Gpu {
    program: glow::Program,
    vao: glow::VertexArray,
    textures: [glow::Texture; 3],
    /// Size of the allocated textures.
    allocated: (usize, usize),
    /// Frame waiting to be uploaded by the next paint.
    pending: Option<PreviewFrame>,
    pool: FramePool,
}

impl Gpu {
    fn new(gl: &glow::Context, pool: FramePool) -> Result<Self, String> {
        let version = egui_glow::ShaderVersion::get(gl);
        if !version.is_new_shader_interface() {
            return Err("OpenGL too old for the video shader".into());
        }
        // SAFETY: called with the eframe GL context current; every object
        // created here is deleted in `destroy`.
        unsafe {
            let program = gl.create_program()?;
            for (kind, source) in [
                (glow::VERTEX_SHADER, VERTEX),
                (glow::FRAGMENT_SHADER, FRAGMENT),
            ] {
                let shader = gl.create_shader(kind)?;
                gl.shader_source(
                    shader,
                    &format!("{}\n{source}", version.version_declaration()),
                );
                gl.compile_shader(shader);
                let ok = gl.get_shader_compile_status(shader);
                let info = gl.get_shader_info_log(shader);
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
                if !ok {
                    gl.delete_program(program);
                    return Err(info);
                }
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                let info = gl.get_program_info_log(program);
                gl.delete_program(program);
                return Err(info);
            }
            gl.use_program(Some(program));
            for (unit, name) in ["tex_y", "tex_u", "tex_v"].iter().enumerate() {
                let location = gl.get_uniform_location(program, name);
                gl.uniform_1_i32(location.as_ref(), unit as i32);
            }
            gl.use_program(None);
            let vao = gl.create_vertex_array()?;
            let textures = [
                gl.create_texture()?,
                gl.create_texture()?,
                gl.create_texture()?,
            ];
            for texture in textures {
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                for (parameter, value) in [
                    // Mipmaps keep a 4K picture clean in a small window.
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR_MIPMAP_LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                ] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, value as i32);
                }
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            Ok(Self {
                program,
                vao,
                textures,
                allocated: (0, 0),
                pending: None,
                pool,
            })
        }
    }

    /// Uploads the pending frame (if any) and draws into the current viewport.
    fn paint(&mut self, gl: &glow::Context) {
        // SAFETY: runs inside an egui paint callback, so the GL context is
        // current; plane sizes are checked before every upload.
        unsafe {
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            if let Some(frame) = self.pending.take() {
                self.upload(gl, &frame);
                recycle(&self.pool, frame);
            }
            if self.allocated != (0, 0) {
                for (unit, texture) in (0u32..).zip(self.textures) {
                    gl.active_texture(glow::TEXTURE0 + unit);
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                }
                gl.disable(glow::BLEND);
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                gl.enable(glow::BLEND);
            }
            gl.active_texture(glow::TEXTURE0);
            gl.bind_vertex_array(None);
        }
    }

    unsafe fn upload(&mut self, gl: &glow::Context, frame: &PreviewFrame) {
        let (width, height) = (frame.width, frame.height);
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        if frame.data.len() != width * height + 2 * cw * ch {
            return;
        }
        let (y, chroma) = frame.data.split_at(width * height);
        let (u, v) = chroma.split_at(cw * ch);
        let resize = self.allocated != (width, height);
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.active_texture(glow::TEXTURE0);
        for (texture, (data, w, h)) in
            self.textures
                .into_iter()
                .zip([(y, width, height), (u, cw, ch), (v, cw, ch)])
        {
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            if resize {
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::R8 as i32,
                    w as i32,
                    h as i32,
                    0,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
            }
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                w as i32,
                h as i32,
                glow::RED,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(data)),
            );
            gl.generate_mipmap(glow::TEXTURE_2D);
        }
        self.allocated = (width, height);
    }

    fn destroy(&self, gl: &glow::Context) {
        // SAFETY: objects were created on this context.
        unsafe {
            gl.delete_program(self.program);
            gl.delete_vertex_array(self.vao);
            for texture in self.textures {
                gl.delete_texture(texture);
            }
        }
    }
}

fn lock(gpu: &Mutex<Gpu>) -> MutexGuard<'_, Gpu> {
    gpu.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Cheap to clone (shared GPU state), so secondary viewports can draw it.
#[derive(Clone)]
pub struct Video {
    gpu: Option<Arc<Mutex<Gpu>>>,
    /// CPU fallback only.
    texture: Option<egui::TextureHandle>,
    /// Size of the latest frame; `None` until the first one arrives.
    size: Option<[usize; 2]>,
    pool: FramePool,
}

impl Video {
    pub fn new(gl: Option<&Arc<glow::Context>>) -> Self {
        let pool = FramePool::default();
        let gpu = gl
            .ok_or_else(|| "no OpenGL context".to_string())
            .and_then(|gl| Gpu::new(gl, Arc::clone(&pool)));
        let gpu = match gpu {
            Ok(gpu) => {
                link_core::log("video renderer: GPU");
                Some(Arc::new(Mutex::new(gpu)))
            }
            Err(error) => {
                link_core::log(&format!("video renderer: CPU fallback ({error})"));
                None
            }
        };
        Self {
            gpu,
            texture: None,
            size: None,
            pool,
        }
    }

    /// True when frames must arrive as YUV planes rather than RGB.
    pub fn wants_planes(&self) -> bool {
        self.gpu.is_some()
    }

    pub fn pool(&self) -> FramePool {
        Arc::clone(&self.pool)
    }

    pub fn has_frame(&self) -> bool {
        self.size.is_some()
    }

    pub fn submit(&mut self, ctx: &egui::Context, frame: PreviewFrame) {
        // Display aspect, not texture size: after a rotation the
        // announced aspect unsqueezes frames the phone encoded in
        // the old orientation. The GPU upload still uses the real
        // frame dimensions.
        self.size = Some([frame.display_width, frame.display_height]);
        if let Some(gpu) = &self.gpu {
            if let Some(stale) = lock(gpu).pending.replace(frame) {
                recycle(&self.pool, stale);
            }
            return;
        }
        let image = egui::ColorImage::from_rgb([frame.width, frame.height], &frame.data);
        match &mut self.texture {
            Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
            None => {
                self.texture =
                    Some(ctx.load_texture("live-preview", image, egui::TextureOptions::LINEAR));
            }
        }
        recycle(&self.pool, frame);
    }

    /// Forgets the picture at the end of a session.
    pub fn clear(&mut self) {
        self.size = None;
        self.texture = None;
        if let Some(gpu) = &self.gpu {
            let mut gpu = lock(gpu);
            gpu.pending = None;
            gpu.allocated = (0, 0);
        }
        if let Ok(mut pool) = self.pool.lock() {
            pool.clear();
        }
    }

    pub fn destroy(&self, gl: &glow::Context) {
        if let Some(gpu) = &self.gpu {
            lock(gpu).destroy(gl);
        }
    }

    /// Fills the available space, preserving the frame's aspect ratio.
    pub fn draw(&self, ui: &mut egui::Ui) {
        let Some([width, height]) = self.size else {
            return;
        };
        let available = ui.available_size();
        let size = egui::vec2(width as f32, height as f32);
        if size.x <= 0.0 || size.y <= 0.0 || available.x <= 0.0 || available.y <= 0.0 {
            return;
        }
        let scale = (available.x / size.x).min(available.y / size.y);
        let (rect, _) = ui.allocate_exact_size(available, egui::Sense::hover());
        let image_rect = egui::Rect::from_center_size(rect.center(), size * scale);
        if let Some(gpu) = &self.gpu {
            let gpu = Arc::clone(gpu);
            ui.painter().add(egui::PaintCallback {
                rect: image_rect,
                callback: Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
                    lock(&gpu).paint(painter.gl());
                })),
            });
        } else if let Some(texture) = &self.texture {
            ui.painter().image(
                texture.id(),
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
    }
}
