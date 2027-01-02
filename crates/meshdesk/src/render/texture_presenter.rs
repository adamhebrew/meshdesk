//! 基于 `eframe/glow` GPU 纹理的零 CPU 缩放视频呈现器（支持像素级脏矩形局部上传）。
//!
//! - 仅在 `frame_id` 变化且像素确实改变时上传 GPU 纹理，静止或像素无变化帧 0 上传；
//! - 局部变化（面积 < 50%）通过 `TextureHandle::set_partial` 仅上传最小脏包围盒，大幅降低显存带宽占用；
//! - 支持自适应（GPU 硬件双线性）与 1:1 原始像素（GPU 最近邻锐利采样）；
//! - 切到后台或关闭标签时调用 `clear()` 立即释放 GPU 纹理显存与影子对比缓冲。

use eframe::egui::{self, ColorImage, TextureFilter, TextureHandle, TextureOptions};
use meshdesk_media::convert::frame_fingerprint_rgba;

use crate::state::session::ViewportScaleMode;

use super::frame_pool::RgbaFrame;

/// 超过 1080p 的高分辨率帧（如 1440p/4K）启用直通上传快路径，避免每帧 33MB 影子缓冲全量扫描与拷贝。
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
        // 退化保护（例如单像素恰好位于最右列导致 min_x 未更新但 max_x 命中）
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

/// 单个远控标签页对应的 GPU 视频纹理句柄包装器。
pub struct VideoTexturePresenter {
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

    pub fn texture_id(&self) -> Option<egui::TextureId> {
        self.texture.as_ref().map(TextureHandle::id)
    }

    pub fn upload_stats(&self) -> UploadStats {
        self.stats
    }

    /// 仅当新帧到达或采样模式变更时上传 GPU 纹理，返回是否发生了上传。
    pub fn present_if_newer(
        &mut self,
        ctx: &egui::Context,
        tex_name: &str,
        frame: &RgbaFrame,
        scale_mode: ViewportScaleMode,
    ) -> bool {
        let filter = match scale_mode {
            ViewportScaleMode::Adaptive => TextureFilter::Linear,
            ViewportScaleMode::Original => TextureFilter::Nearest,
        };
        if frame.frame_id == self.last_frame_id && filter == self.last_filter && self.texture.is_some()
        {
            return false;
        }
        let byte_len = frame.width.saturating_mul(frame.height).saturating_mul(4);
        if frame.width == 0 || frame.height == 0 || frame.rgba.len() < byte_len {
            return false;
        }
        let curr = &frame.rgba[..byte_len];
        let opts = TextureOptions {
            magnification: filter,
            minification: filter,
            ..TextureOptions::LINEAR
        };
        let high_res_direct = frame.width.saturating_mul(frame.height) > HIGH_RES_DIRECT_UPLOAD_PIXELS;
        let fp = high_res_direct.then(|| frame_fingerprint_rgba(curr, frame.width, frame.height));

        if high_res_direct {
            if !self.prev_rgba.is_empty() {
                self.prev_rgba.clear();
                self.prev_rgba.shrink_to_fit();
            }
            if self.width == frame.width
                && self.height == frame.height
                && self.last_filter == filter
                && self.texture.is_some()
                && self.last_fingerprint == fp
            {
                self.last_frame_id = frame.frame_id;
                self.stats.skipped_static = self.stats.skipped_static.saturating_add(1);
                return false;
            }
        } else if self.width == frame.width
            && self.height == frame.height
            && self.last_filter == filter
            && self.prev_rgba.len() == byte_len
            && let Some(handle) = self.texture.as_mut()
        {
            // <=1080p 走脏矩形局部上传；像素零变化则直接跳过 GPU 上传
            match compute_dirty_rect_rgba(&self.prev_rgba, curr, frame.width, frame.height) {
                None => {
                    self.last_frame_id = frame.frame_id;
                    self.stats.skipped_static = self.stats.skipped_static.saturating_add(1);
                    return false;
                }
                Some([x0, y0, dw, dh]) if dw * dh * 2 < frame.width * frame.height => {
                    let row_bytes = frame.width * 4;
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
                    self.last_frame_id = frame.frame_id;
                    self.stats.partial_uploads = self.stats.partial_uploads.saturating_add(1);
                    return true;
                }
                Some(_) => {}
            }
        }

        let image = ColorImage::from_rgba_unmultiplied([frame.width, frame.height], curr);
        match &mut self.texture {
            Some(handle) if self.width == frame.width && self.height == frame.height => {
                handle.set(image, opts);
            }
            slot => {
                if slot.is_none() {
                    tracing::debug!(
                        tex_name,
                        width = frame.width,
                        height = frame.height,
                        frame_id = frame.frame_id,
                        high_res_direct,
                        "hop6: uploaded first GPU video texture"
                    );
                }
                *slot = Some(ctx.load_texture(tex_name, image, opts));
            }
        }

        if !high_res_direct {
            self.prev_rgba.clear();
            self.prev_rgba.extend_from_slice(curr);
        }
        self.last_frame_id = frame.frame_id;
        self.last_fingerprint = fp;
        self.width = frame.width;
        self.height = frame.height;
        self.last_filter = filter;
        self.stats.full_uploads = self.stats.full_uploads.saturating_add(1);
        true
    }

    /// 后台暂停（1A）或关闭会话时立即释放 GPU 纹理与影子对比缓冲。
    pub fn clear(&mut self) {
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
    use super::*;

    #[test]
    fn high_res_fast_path_skips_shadow_copy_and_dedups_static_frames() {
        let ctx = egui::Context::default();
        let mut presenter = VideoTexturePresenter::new();
        // 2048x1080 = 2_211_840 > HIGH_RES_DIRECT_UPLOAD_PIXELS (2_073_600),
        // 同时单边 <= 2048 以兼容无 GPU 上下文的 headless egui::Context::default() 纹理上限。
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
        assert!(presenter.prev_rgba.is_empty(), "high-res fast path must not keep shadow buffer");
        assert_eq!(presenter.upload_stats().full_uploads, 1);

        // 像素完全一致但 frame_id 递增 -> 经 O(1) 指纹跳过上传
        let frame2 = RgbaFrame {
            frame_id: 2,
            pts_us: 2000,
            width: w,
            height: h,
            rgba: rgba.clone(),
        };
        assert!(!presenter.present_if_newer(&ctx, "test-4k", &frame2, ViewportScaleMode::Adaptive));
        assert_eq!(presenter.upload_stats().skipped_static, 1);

        // 修改像素 -> 触发直通上传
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
        assert!(presenter.prev_rgba.is_empty());
    }
}
