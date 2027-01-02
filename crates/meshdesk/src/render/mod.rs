//! 零分配视频帧缓冲池与 GPU 纹理/Shader 呈现模块（基于 `eframe/glow`）。

pub mod frame_pool;
pub mod texture_presenter;
pub mod yuv_gl_renderer;

#[cfg(test)]
mod frame_pool_test;
