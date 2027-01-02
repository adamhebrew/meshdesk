//! 基于 `eframe/glow` 的零 CPU 缩放视频呈现器（优先 GPU YUV Shader 直渲，兼容 RGBA8 局部脏矩形回退）。
//!
//! - 平面 YUV 帧（NV12 / I420 / I444）经 O(1) 指纹去重后直通 `YuvGlRenderer` 上传 GPU，
//!   彻底跳过客户端 CPU `YUV → RGBA8` 转色与 33.18 MB 纹理上传；
//! - RGBA8 回退路径保留 `<= 1080p` 像素级脏矩形局部上传与 `> 1080p` 直通上传；
//! - 切到后台或关闭标签时调用 `clear()` 立即释放 GPU 纹理、暂存区与影子对比缓冲。

use eframe::egui::{self, ColorImage, TextureFilter, TextureHandle, TextureOptions};
use meshdesk_media::convert::frame_fingerprint_rgba;
use meshdesk_media::planar::frame_fingerprint_planar;

use crate::state::session::ViewportScaleMode;

#[cfg(test)]
use super::frame_pool::RgbaFrame;
use super::frame_pool::{FramePayload, VideoFrame};
use super::yuv_gl_renderer::YuvGlRenderer;

/// 超过 1080p 的高分辨率 RGBA 帧（如 1440p/4K）启用直通上传快路径，避免每帧 33MB 影子缓冲全量扫描与拷贝。
const HIGH_RES_DIRECT_UPLOAD_PIXELS: usize = 1920 * 1080;

/// 计算两帧等尺寸 RGBA8 缓冲的最小变化包围盒 `[x, y, width, height]`。
/// 若像素完全一致（或尺寸无效）返回 `None`，调用方可跳过本次 GPU 上传。
pub fn compute_dirty_rect_rgba(
    prev: &[u8],
    curr: &[u8],
    width: usize,
    height: usize,
) -> Option<[usize; 4]> {
    let row_bytes = width.checked_mul(4)?;
    let expected = row_bytes.checked_mul(height)?;
    if width == 0 || height == 0 || prev.len() < expected || curr.len() < expected {
        return None;
    }

    let mut min_y = height;
    for y in 0..height {
        let off = y * row_bytes;
        if prev[off..off + row_bytes] != curr[off..off + row_bytes] {
            min_y = y;
            break;
        }
    }
    if min_y == height {
        return None;
    }

    let mut max_y = min_y;
    for y in (min_y..height).rev() {
        let off = y * row_bytes;
        if prev[off..off + row_bytes] != curr[off..off + row_bytes] {
            max_y = y;
            break;
        }
    }

    let mut min_x = width - 1;
    let mut max_x = 0usize;
    for y in min_y..=max_y {
        let off = y * row_bytes;
        let pr = &prev[off..off + row_bytes];
        let cr = &curr[off..off + row_bytes];
        if pr == cr {
            continue;
        }
        for x in 0..min_x {
            let p = x * 4;
            if pr[p..p + 4] != cr[p..p + 4] {
                min_x = x;
                break;
            }
        }
        for x in (max_x..width).rev() {
            let p = x * 4;
            if pr[p..p + 4] != cr[p..p + 4] {
                max_x = x;
                break;
            }
        }
        if min_x == 0 && max_x == width - 1 {
            break;
        }
    }

    if min_x > max_x {
        min_x = max_x;
    }
    Some([min_x, min_y, max_x - min_x + 1, max_y - min_y + 1])
}

/// GPU 纹理上传效率统计（局部脏矩形 / 全量上传 / 静止跳过计数）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UploadStats {
    pub partial_uploads: u64,
    pub full_uploads: u64,
    pub skipped_static: u64,
}

/// 单个远控标签页对应的 GPU 视频呈现器（支持原生平面 YUV Shader 与 RGBA8 纹理双路径）。
pub struct VideoTexturePresenter {
    yuv_gl: YuvGlRenderer,
    active_planar: bool,
    texture: Option<TextureHandle>,
    last_frame_id: u64,
    last_fingerprint: Option<u64>,
    width: usize,
    height: usize,
    last_filter: TextureFilter,
    prev_rgba: Vec<u8>,
    sub_rgba_scratch: Vec<u8>,
    stats: UploadStats,
}

impl Default for VideoTexturePresenter {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoTexturePresenter {
    pub fn new() -> Self {
        Self {
            yuv_gl: YuvGlRenderer::new(),
            active_planar: false,
            texture: None,
            last_frame_id: 0,
            last_fingerprint: None,
            width: 0,
            height: 0,
            last_filter: TextureFilter::Linear,
            prev_rgba: Vec::new(),
            sub_rgba_scratch: Vec::new(),
            stats: UploadStats::default(),
        }
    }

    pub fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn has_frame(&self) -> bool {
        self.active_planar || self.texture.is_some()
    }

    pub fn texture_id(&self) -> Option<egui::TextureId> {
        self.texture.as_ref().map(TextureHandle::id)
    }

    pub fn paint_callback(&self, rect: egui::Rect) -> Option<egui::PaintCallback> {
        self.active_planar.then(|| self.yuv_gl.paint_callback(rect))
    }

    pub fn upload_stats(&self) -> UploadStats {
        self.stats
    }

    /// 统一接收平面 YUV 或 RGBA8 视频帧并按需上传至 GPU。
    pub fn present_video_if_newer(
        &mut self,
        ctx: &egui::Context,
        tex_name: &str,
        frame: &VideoFrame,
        scale_mode: ViewportScaleMode,
    ) -> bool {
        match frame.payload {
            FramePayload::Planar(layout) => {
                let filter = match scale_mode {
                    ViewportScaleMode::Adaptive => TextureFilter::Linear,
                    ViewportScaleMode::Original => TextureFilter::Nearest,
                };
                if frame.frame_id == self.last_frame_id && filter == self.last_filter && self.active_planar {
                    return false;
                }
                if !layout.is_valid_buffer(&frame.data) {
                    return false;
                }
                let fp = Some(frame_fingerprint_planar(&frame.data, layout));
                if self.active_planar
                    && self.width == layout.width
                    && self.height == layout.height
                    && self.last_fingerprint == fp
                {
                    if self.last_filter != filter {
                        self.yuv_gl.set_scale_mode(scale_mode);
                        self.last_filter = filter;
                    }
                    self.last_frame_id = frame.frame_id;
                    self.stats.skipped_static = self.stats.skipped_static.saturating_add(1);
                    return false;
                }
                if !self.yuv_gl.stage_frame(layout, &frame.data, scale_mode) {
                    return false;
                }
                if !self.active_planar {
                    tracing::debug!(
                        tex_name,
                        width = layout.width,
                        height = layout.height,
                        format = ?layout.format,
                        frame_id = frame.frame_id,
                        "hop6: staged first GPU planar YUV frame"
                    );
                }
                self.texture = None;
                self.prev_rgba.clear();
                self.active_planar = true;
                self.last_frame_id = frame.frame_id;
                self.last_fingerprint = fp;
                self.width = layout.width;
                self.height = layout.height;
                self.last_filter = filter;
                self.stats.full_uploads = self.stats.full_uploads.saturating_add(1);
                true
            }
            FramePayload::Rgba { width, height } => {
                self.active_planar = false;
                self.present_rgba_slice(ctx, tex_name, frame.frame_id, width, height, &frame.data, scale_mode)
            }
        }
    }

    /// 兼容 RGBA8 帧直接上传入口（供单测验证高分直通与脏矩形逻辑）。
    #[cfg(test)]
    pub fn present_if_newer(
        &mut self,
        ctx: &egui::Context,
        tex_name: &str,
        frame: &RgbaFrame,
        scale_mode: ViewportScaleMode,
    ) -> bool {
        self.active_planar = false;
        self.present_rgba_slice(
            ctx,
            tex_name,
            frame.frame_id,
            frame.width,
            frame.height,
            &frame.rgba,
            scale_mode,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn present_rgba_slice(
        &mut self,
        ctx: &egui::Context,
        tex_name: &str,
        frame_id: u64,
        width: usize,
        height: usize,
        rgba: &[u8],
        scale_mode: ViewportScaleMode,
    ) -> bool {
        let filter = match scale_mode {
            ViewportScaleMode::Adaptive => TextureFilter::Linear,
            ViewportScaleMode::Original => TextureFilter::Nearest,
        };
        if frame_id == self.last_frame_id && filter == self.last_filter && self.texture.is_some() {
            return false;
        }
        let byte_len = width.saturating_mul(height).saturating_mul(4);
        if width == 0 || height == 0 || rgba.len() < byte_len {
            return false;
        }
        let curr = &rgba[..byte_len];
        let opts = TextureOptions {
            magnification: filter,
            minification: filter,
            ..TextureOptions::LINEAR
        };
        let high_res_direct = width.saturating_mul(height) > HIGH_RES_DIRECT_UPLOAD_PIXELS;
        let fp = high_res_direct.then(|| frame_fingerprint_rgba(curr, width, height));

        if high_res_direct {
            if !self.prev_rgba.is_empty() {
                self.prev_rgba.clear();
                self.prev_rgba.shrink_to_fit();
            }
            if self.width == width
                && self.height == height
                && self.last_filter == filter
                && self.texture.is_some()
                && self.last_fingerprint == fp
            {
                self.last_frame_id = frame_id;
                self.stats.skipped_static = self.stats.skipped_static.saturating_add(1);
                return false;
            }
        } else if self.width == width
            && self.height == height
            && self.last_filter == filter
            && self.prev_rgba.len() == byte_len
            && let Some(handle) = self.texture.as_mut()
        {
            match compute_dirty_rect_rgba(&self.prev_rgba, curr, width, height) {
                None => {
                    self.last_frame_id = frame_id;
                    self.stats.skipped_static = self.stats.skipped_static.saturating_add(1);
                    return false;
                }
                Some([x0, y0, dw, dh]) if dw * dh * 2 < width * height => {
                    let row_bytes = width * 4;
                    let sub_row_bytes = dw * 4;
                    self.sub_rgba_scratch.clear();
                    self.sub_rgba_scratch.reserve(sub_row_bytes * dh);
                    for y in y0..y0 + dh {
                        let start = y * row_bytes + x0 * 4;
                        let end = start + sub_row_bytes;
                        let slice = &curr[start..end];
                        self.sub_rgba_scratch.extend_from_slice(slice);
                        self.prev_rgba[start..end].copy_from_slice(slice);
                    }
                    let sub_image =
                        ColorImage::from_rgba_unmultiplied([dw, dh], &self.sub_rgba_scratch);
                    handle.set_partial([x0, y0], sub_image, opts);
                    self.last_frame_id = frame_id;
                    self.stats.partial_uploads = self.stats.partial_uploads.saturating_add(1);
                    return true;
                }
                Some(_) => {}
            }
        }

        let image = ColorImage::from_rgba_unmultiplied([width, height], curr);
        match &mut self.texture {
            Some(handle) if self.width == width && self.height == height => {
                handle.set(image, opts);
            }
            slot => {
                *slot = Some(ctx.load_texture(tex_name, image, opts));
            }
        }

        if !high_res_direct {
            self.prev_rgba.clear();
            self.prev_rgba.extend_from_slice(curr);
        }
        self.last_frame_id = frame_id;
        self.last_fingerprint = fp;
        self.width = width;
        self.height = height;
        self.last_filter = filter;
        self.stats.full_uploads = self.stats.full_uploads.saturating_add(1);
        true
    }

    /// 后台暂停（1A）或关闭会话时立即释放 GPU 纹理、YUV 暂存区与影子对比缓冲。
    pub fn clear(&mut self) {
        self.yuv_gl.clear();
        self.active_planar = false;
        self.texture = None;
        self.last_frame_id = 0;
        self.last_fingerprint = None;
        self.width = 0;
        self.height = 0;
        self.prev_rgba.clear();
        self.prev_rgba.shrink_to_fit();
        self.sub_rgba_scratch.clear();
        self.sub_rgba_scratch.shrink_to_fit();
        self.stats = UploadStats::default();
    }
}

#[cfg(test)]
mod tests {
    use meshdesk_media::convert::ColorSpace;
    use meshdesk_media::planar::{PlanarFrameLayout, PlanarPixelFormat};

    use super::*;

    #[test]
    fn high_res_fast_path_skips_shadow_copy_and_dedups_static_frames() {
        let ctx = egui::Context::default();
        let mut presenter = VideoTexturePresenter::new();
        let (w, h) = (2048, 1080);
        assert!(w * h > HIGH_RES_DIRECT_UPLOAD_PIXELS);
        let mut rgba = vec![128u8; w * h * 4];

        let frame1 = RgbaFrame {
            frame_id: 1,
            pts_us: 1000,
            width: w,
            height: h,
            rgba: rgba.clone(),
        };
        assert!(presenter.present_if_newer(&ctx, "test-4k", &frame1, ViewportScaleMode::Adaptive));
        assert!(presenter.prev_rgba.is_empty());
        assert_eq!(presenter.upload_stats().full_uploads, 1);

        let frame2 = RgbaFrame {
            frame_id: 2,
            pts_us: 2000,
            width: w,
            height: h,
            rgba: rgba.clone(),
        };
        assert!(!presenter.present_if_newer(&ctx, "test-4k", &frame2, ViewportScaleMode::Adaptive));
        assert_eq!(presenter.upload_stats().skipped_static, 1);

        rgba.fill(64);
        let frame3 = RgbaFrame {
            frame_id: 3,
            pts_us: 3000,
            width: w,
            height: h,
            rgba,
        };
        assert!(presenter.present_if_newer(&ctx, "test-4k", &frame3, ViewportScaleMode::Adaptive));
        assert_eq!(presenter.upload_stats().full_uploads, 2);
    }

    #[test]
    fn planar_4k_path_skips_rgba_texture_and_dedups_static_frames() {
        let ctx = egui::Context::default();
        let mut presenter = VideoTexturePresenter::new();
        let layout = PlanarFrameLayout {
            format: PlanarPixelFormat::Nv12,
            width: 3840,
            height: 2160,
            color_space: ColorSpace::Bt709Full,
        };
        let mut buf = vec![120u8; layout.total_bytes()];
        let f1 = VideoFrame {
            frame_id: 1,
            pts_us: 1000,
            payload: FramePayload::Planar(layout),
            data: buf.clone(),
        };
        assert!(presenter.present_video_if_newer(
            &ctx,
            "test-planar-4k",
            &f1,
            ViewportScaleMode::Adaptive
        ));
        assert!(presenter.has_frame());
        assert!(presenter.texture_id().is_none(), "planar path must not allocate RGBA TextureHandle");
        assert!(presenter.paint_callback(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 100.0))).is_some());
        assert_eq!(presenter.dimensions(), (3840, 2160));
        assert_eq!(presenter.upload_stats().full_uploads, 1);

        let f2 = VideoFrame {
            frame_id: 2,
            pts_us: 2000,
            payload: FramePayload::Planar(layout),
            data: buf.clone(),
        };
        assert!(!presenter.present_video_if_newer(
            &ctx,
            "test-planar-4k",
            &f2,
            ViewportScaleMode::Adaptive
        ));
        assert_eq!(presenter.upload_stats().skipped_static, 1);

        buf[0] = 240;
        let f3 = VideoFrame {
            frame_id: 3,
            pts_us: 3000,
            payload: FramePayload::Planar(layout),
            data: buf,
        };
        assert!(presenter.present_video_if_newer(
            &ctx,
            "test-planar-4k",
            &f3,
            ViewportScaleMode::Original
        ));
        assert_eq!(presenter.upload_stats().full_uploads, 2);
    }
}
