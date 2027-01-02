//! 基于 `eframe::egui_glow` + `glow` 的零转色 GPU YUV（NV12 / I420 / I444）Fragment Shader 渲染器。
//!
//! - 零额外第三方 crate，直接复用 `eframe` 内置 OpenGL 3.3 Core / GLES 3.0 上下文；
//! - 原生 `NV12` / `I420` / `I444` 平面直接上传 `R8` / `RG8` 纹理，在 GPU 完成 BT.709/BT.601 矩阵变换；
//! - 4K 单帧上传带宽由 33.18 MB 降至 12.44 MB（-62.5%），彻底消除客户端 CPU 转色。

use std::sync::{Arc, Mutex};

use eframe::egui;
use eframe::egui_glow;
use eframe::glow::{self, HasContext};
use meshdesk_media::convert::ColorSpace;
use meshdesk_media::planar::{PlanarFrameLayout, PlanarPixelFormat};
use tracing::warn;

use crate::state::session::ViewportScaleMode;

/// 构建适配 OpenGL 3.3 Core（桌面端）与 OpenGL ES 3.0（Wayland/嵌入式）的顶点着色器源码。
pub(crate) fn build_vertex_shader_src(is_es: bool) -> String {
    let hdr = if is_es { "#version 300 es\nprecision highp float;\n" } else { "#version 330 core\n" };
    format!(
        "{hdr}out vec2 v_uv;\nvoid main() {{\n  vec2 p = vec2((gl_VertexID & 1) * 2 - 1, (gl_VertexID >> 1) * 2 - 1);\n  v_uv = vec2(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);\n  gl_Position = vec4(p, 0.0, 1.0);\n}}\n"
    )
}

/// 构建支持 NV12 / I420 / I444 与 BT.709 Full / BT.601 Studio 的片元着色器源码。
pub(crate) fn build_fragment_shader_src(is_es: bool) -> String {
    let hdr = if is_es { "#version 300 es\nprecision mediump float;\n" } else { "#version 330 core\n" };
    format!(
        "{hdr}in vec2 v_uv;\nout vec4 frag_color;\nuniform sampler2D u_tex_y;\nuniform sampler2D u_tex_u;\nuniform sampler2D u_tex_v;\nuniform int u_format;\nuniform int u_color_space;\nvoid main() {{\n  float y = texture(u_tex_y, v_uv).r;\n  float u; float v;\n  if (u_format == 0) {{ vec2 uv = texture(u_tex_u, v_uv).rg; u = uv.x; v = uv.y; }}\n  else {{ u = texture(u_tex_u, v_uv).r; v = texture(u_tex_v, v_uv).r; }}\n  float cb = u - 0.5; float cr = v - 0.5;\n  vec3 rgb;\n  if (u_color_space == 0) {{\n    rgb = vec3(y + 1.5748 * cr, y - 0.1873 * cb - 0.4681 * cr, y + 1.8556 * cb);\n  }} else {{\n    float yl = 1.16438 * (y - 0.062745);\n    rgb = vec3(yl + 1.59603 * cr, yl - 0.39176 * cb - 0.81297 * cr, yl + 2.01723 * cb);\n  }}\n  frag_color = vec4(clamp(rgb, 0.0, 1.0), 1.0);\n}}\n"
    )
}

struct GlResources {
    program: glow::Program,
    vao: glow::VertexArray,
    tex_y: glow::Texture,
    tex_u: glow::Texture,
    tex_v: glow::Texture,
    u_tex_y: Option<glow::UniformLocation>,
    u_tex_u: Option<glow::UniformLocation>,
    u_tex_v: Option<glow::UniformLocation>,
    u_format: Option<glow::UniformLocation>,
    u_color_space: Option<glow::UniformLocation>,
    allocated_layout: Option<PlanarFrameLayout>,
    uploaded_gen: u64,
    last_linear: Option<bool>,
}

struct YuvGlInner {
    layout: Option<PlanarFrameLayout>,
    staging: Vec<u8>,
    generation: u64,
    linear_filter: bool,
    gl_failed: bool,
    gl_res: Option<GlResources>,
}

/// 单会话 GPU YUV 渲染器句柄（通过 `Arc<Mutex<...>>` 安全跨 `PaintCallback` 共享）。
pub struct YuvGlRenderer {
    inner: Arc<Mutex<YuvGlInner>>,
}

impl Default for YuvGlRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl YuvGlRenderer {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(YuvGlInner {
                layout: None,
                staging: Vec::new(),
                generation: 0,
                linear_filter: true,
                gl_failed: false,
                gl_res: None,
            })),
        }
    }

    /// 写入最新紧凑平面 YUV 帧到暂存区，等待本帧 GPU `PaintCallback` 零转色上传并绘制。
    pub fn stage_frame(
        &self,
        layout: PlanarFrameLayout,
        data: &[u8],
        scale_mode: ViewportScaleMode,
    ) -> bool {
        if !layout.is_valid_buffer(data) {
            return false;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let len = layout.total_bytes();
        guard.staging.clear();
        guard.staging.extend_from_slice(&data[..len]);
        guard.layout = Some(layout);
        guard.linear_filter = matches!(scale_mode, ViewportScaleMode::Adaptive);
        guard.generation = guard.generation.wrapping_add(1);
        true
    }

    /// 仅更新采样过滤模式（不重新拷贝像素）。
    pub fn set_scale_mode(&self, scale_mode: ViewportScaleMode) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.linear_filter = matches!(scale_mode, ViewportScaleMode::Adaptive);
    }

    /// 清空暂存帧数据并重置上传代次（切后台或断连时调用）。
    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.layout = None;
        guard.staging.clear();
        guard.staging.shrink_to_fit();
        guard.generation = guard.generation.wrapping_add(1);
    }

    /// 构造当前视口矩形的 `egui::PaintCallback`，交由 `egui_glow` 在主渲染通道直接绘制 YUV。
    pub fn paint_callback(&self, rect: egui::Rect) -> egui::PaintCallback {
        let inner = Arc::clone(&self.inner);
        let cb = egui_glow::CallbackFn::new(move |info, painter| {
            let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.paint(painter.gl(), &info);
        });
        egui::PaintCallback { rect, callback: Arc::new(cb) }
    }
}

impl YuvGlInner {
    fn paint(&mut self, gl: &glow::Context, info: &egui::PaintCallbackInfo) {
        let Some(layout) = self.layout else { return; };
        if self.gl_failed || !layout.is_valid_buffer(&self.staging) {
            return;
        }
        if self.gl_res.is_none() {
            match init_gl_resources(gl) {
                Ok(res) => self.gl_res = Some(res),
                Err(err) => {
                    warn!(%err, "failed to initialize GPU YUV shader; disabling GL YUV path");
                    self.gl_failed = true;
                    return;
                }
            }
        }
        let Some(res) = self.gl_res.as_mut() else { return; };

        let needs_upload = res.uploaded_gen != self.generation;
        let realloc = res.allocated_layout != Some(layout);
        let filter_changed = res.last_linear != Some(self.linear_filter);
        let filter = if self.linear_filter { glow::LINEAR as i32 } else { glow::NEAREST as i32 };

        // SAFETY: 所有 GL 对象均由当前线程 egui_glow 上下文创建并受 Mutex 独占保护。
        unsafe {
            if needs_upload || filter_changed {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                upload_plane_tex(
                    gl, res.tex_y, layout.width, layout.height, glow::R8, glow::RED,
                    layout.y_slice(&self.staging), realloc, needs_upload, filter_changed, filter,
                );
                let (uv_w, uv_h) = layout.uv_dims();
                match layout.format {
                    PlanarPixelFormat::Nv12 => upload_plane_tex(
                        gl, res.tex_u, uv_w, uv_h, glow::RG8, glow::RG,
                        layout.uv_slice(&self.staging), realloc, needs_upload, filter_changed, filter,
                    ),
                    PlanarPixelFormat::I420 | PlanarPixelFormat::I444 => {
                        upload_plane_tex(
                            gl, res.tex_u, uv_w, uv_h, glow::R8, glow::RED,
                            layout.u_slice(&self.staging), realloc, needs_upload, filter_changed, filter,
                        );
                        upload_plane_tex(
                            gl, res.tex_v, uv_w, uv_h, glow::R8, glow::RED,
                            layout.v_slice(&self.staging), realloc, needs_upload, filter_changed, filter,
                        );
                    }
                }
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                res.allocated_layout = Some(layout);
                res.uploaded_gen = self.generation;
                res.last_linear = Some(self.linear_filter);
            }

            let vp = info.viewport_in_pixels();
            let clip = info.clip_rect_in_pixels();
            gl.viewport(vp.left_px, vp.from_bottom_px, vp.width_px, vp.height_px);
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(clip.left_px, clip.from_bottom_px, clip.width_px, clip.height_px);
            gl.disable(glow::BLEND);

            gl.use_program(Some(res.program));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(res.tex_y));
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(res.tex_u));
            gl.active_texture(glow::TEXTURE2);
            gl.bind_texture(glow::TEXTURE_2D, Some(res.tex_v));

            let fmt_id = match layout.format {
                PlanarPixelFormat::Nv12 => 0,
                PlanarPixelFormat::I420 => 1,
                PlanarPixelFormat::I444 => 2,
            };
            let cs_id = match layout.color_space {
                ColorSpace::Bt709Full => 0,
                ColorSpace::Bt601Studio => 1,
            };
            gl.uniform_1_i32(res.u_tex_y.as_ref(), 0);
            gl.uniform_1_i32(res.u_tex_u.as_ref(), 1);
            gl.uniform_1_i32(res.u_tex_v.as_ref(), 2);
            gl.uniform_1_i32(res.u_format.as_ref(), fmt_id);
            gl.uniform_1_i32(res.u_color_space.as_ref(), cs_id);

            gl.bind_vertex_array(Some(res.vao));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn upload_plane_tex(
    gl: &glow::Context,
    tex: glow::Texture,
    width: usize,
    height: usize,
    internal_fmt: u32,
    fmt: u32,
    bytes: &[u8],
    realloc: bool,
    needs_upload: bool,
    filter_changed: bool,
    filter: i32,
) {
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        if realloc || filter_changed {
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, filter);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, filter);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
        }
        let data = glow::PixelUnpackData::Slice(Some(bytes));
        if realloc {
            gl.tex_image_2d(
                glow::TEXTURE_2D, 0, internal_fmt as i32, width as i32, height as i32,
                0, fmt, glow::UNSIGNED_BYTE, data,
            );
        } else if needs_upload {
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D, 0, 0, 0, width as i32, height as i32,
                fmt, glow::UNSIGNED_BYTE, data,
            );
        }
    }
}

fn init_gl_resources(gl: &glow::Context) -> Result<GlResources, String> {
    let is_es = gl.version().is_embedded;
    let vs_src = build_vertex_shader_src(is_es);
    let fs_src = build_fragment_shader_src(is_es);
    // SAFETY: 在当前 OpenGL 上下文中编译链接着色器并创建 VAO 与 3 张平面纹理。
    unsafe {
        let program = gl.create_program()?;
        let vs = compile_shader(gl, glow::VERTEX_SHADER, &vs_src)?;
        let fs = match compile_shader(gl, glow::FRAGMENT_SHADER, &fs_src) {
            Ok(s) => s,
            Err(err) => {
                gl.delete_shader(vs);
                gl.delete_program(program);
                return Err(err);
            }
        };
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        let linked = gl.get_program_link_status(program);
        let log = gl.get_program_info_log(program);
        gl.detach_shader(program, vs);
        gl.detach_shader(program, fs);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !linked {
            gl.delete_program(program);
            return Err(format!("YUV shader link failed: {log}"));
        }
        Ok(GlResources {
            program,
            vao: gl.create_vertex_array()?,
            tex_y: gl.create_texture()?,
            tex_u: gl.create_texture()?,
            tex_v: gl.create_texture()?,
            u_tex_y: gl.get_uniform_location(program, "u_tex_y"),
            u_tex_u: gl.get_uniform_location(program, "u_tex_u"),
            u_tex_v: gl.get_uniform_location(program, "u_tex_v"),
            u_format: gl.get_uniform_location(program, "u_format"),
            u_color_space: gl.get_uniform_location(program, "u_color_space"),
            allocated_layout: None,
            uploaded_gen: 0,
            last_linear: None,
        })
    }
}

unsafe fn compile_shader(gl: &glow::Context, kind: u32, src: &str) -> Result<glow::Shader, String> {
    unsafe {
        let shader = gl.create_shader(kind)?;
        gl.shader_source(shader, src);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            return Err(format!("shader compile failed: {log}"));
        }
        Ok(shader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_sources_cover_desktop_gl330_and_gles300_with_all_uniforms() {
        for is_es in [false, true] {
            let vs = build_vertex_shader_src(is_es);
            let fs = build_fragment_shader_src(is_es);
            if is_es {
                assert!(vs.starts_with("#version 300 es"));
                assert!(fs.starts_with("#version 300 es"));
            } else {
                assert!(vs.starts_with("#version 330 core"));
                assert!(fs.starts_with("#version 330 core"));
            }
            for uniform in ["u_tex_y", "u_tex_u", "u_tex_v", "u_format", "u_color_space"] {
                assert!(fs.contains(uniform), "fragment shader missing {uniform}");
            }
        }
    }

    #[test]
    fn staging_lifecycle_validates_bounds_and_clears_memory() {
        let renderer = YuvGlRenderer::new();
        let layout = PlanarFrameLayout {
            format: PlanarPixelFormat::Nv12,
            width: 16,
            height: 8,
            color_space: ColorSpace::Bt709Full,
        };
        assert!(!renderer.stage_frame(layout, &[0u8; 10], ViewportScaleMode::Adaptive));

        let valid = vec![128u8; layout.total_bytes()];
        assert!(renderer.stage_frame(layout, &valid, ViewportScaleMode::Original));
        {
            let guard = renderer.inner.lock().unwrap();
            assert_eq!(guard.layout, Some(layout));
            assert_eq!(guard.staging.len(), layout.total_bytes());
            assert!(!guard.linear_filter);
            assert_eq!(guard.generation, 1);
        }

        renderer.set_scale_mode(ViewportScaleMode::Adaptive);
        assert!(renderer.inner.lock().unwrap().linear_filter);

        renderer.clear();
        let guard = renderer.inner.lock().unwrap();
        assert!(guard.layout.is_none());
        assert!(guard.staging.is_empty());
    }
}
