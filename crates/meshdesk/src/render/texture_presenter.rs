//! 基于 `eframe/glow` GPU 纹理的零 CPU 缩放视频呈现器。
//!
//! - 仅在 `frame_id` 变化时上传新纹理，静止画面 0 上传、0 CPU 缩放；
//! - 支持自适应（GPU 硬件双线性）与 1:1 原始像素（GPU 最近邻锐利采样）；
//! - 切到后台或关闭标签时调用 `clear()` 立即释放 GPU 纹理显存。

use eframe::egui::{self, ColorImage, TextureFilter, TextureHandle, TextureOptions};

use crate::state::session::ViewportScaleMode;

use super::frame_pool::RgbaFrame;

/// 单个远控标签页对应的 GPU 视频纹理句柄包装器。
pub struct VideoTexturePresenter {
    texture: Option<TextureHandle>,
    last_frame_id: u64,
    width: usize,
    height: usize,
    last_filter: TextureFilter,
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
            width: 0,
            height: 0,
            last_filter: TextureFilter::Linear,
        }
    }

    pub fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn texture_id(&self) -> Option<egui::TextureId> {
        self.texture.as_ref().map(TextureHandle::id)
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
        if frame.width == 0 || frame.height == 0 || frame.rgba.len() < frame.width * frame.height * 4 {
            return false;
        }

        let image = ColorImage::from_rgba_unmultiplied(
            [frame.width, frame.height],
            &frame.rgba[..frame.width * frame.height * 4],
        );
        let opts = TextureOptions {
            magnification: filter,
            minification: filter,
            ..TextureOptions::LINEAR
        };

        match &mut self.texture {
            Some(handle) if self.width == frame.width && self.height == frame.height => {
                handle.set(image, opts);
            }
            slot => {
                *slot = Some(ctx.load_texture(tex_name, image, opts));
            }
        }

        self.last_frame_id = frame.frame_id;
        self.width = frame.width;
        self.height = frame.height;
        self.last_filter = filter;
        true
    }

    /// 后台暂停（1A）或关闭会话时立即释放 GPU 纹理。
    pub fn clear(&mut self) {
        self.texture = None;
        self.last_frame_id = 0;
        self.width = 0;
        self.height = 0;
    }
}
