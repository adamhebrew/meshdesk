//! 全局共享有界视频帧缓冲池（同时承载原生平面 YUV 与 RGBA8 回退帧）。
//!
//! 针对多标签 4K 远控场景设计：
//! - 平面 YUV（NV12 / I420）单帧 4K 仅占 11.86 MiB（较 RGBA8 31.64 MiB 降低 62.5%）；
//! - 全进程所有远控标签共享同一有界池（默认最多缓存 3 块缓冲），热路径零堆分配；
//! - 全部远控标签关闭后调用 `shrink_unused()` 确定性释放闲置缓冲。

use std::sync::Mutex;

use meshdesk_media::planar::PlanarFrameLayout;

/// 可直接上传给 `egui::ColorImage` 的 RGBA8 视频帧（兼容回退路径）。
#[derive(Debug)]
pub struct RgbaFrame {
    pub frame_id: u64,
    pub pts_us: u64,
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// 统一客户端视频帧载体：优先原生平面 YUV（GPU Shader 零转色直渲），兼容 RGBA8 回退。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramePayload {
    Rgba { width: usize, height: usize },
    Planar(PlanarFrameLayout),
}

/// 解码线程投递给 GPU 呈现器的统一帧结构（共享同一 `FrameBufferPool`）。
#[derive(Debug)]
pub struct VideoFrame {
    pub frame_id: u64,
    pub pts_us: u64,
    pub payload: FramePayload,
    pub data: Vec<u8>,
}

impl VideoFrame {
    pub fn dimensions(&self) -> (usize, usize) {
        match self.payload {
            FramePayload::Rgba { width, height } => (width, height),
            FramePayload::Planar(layout) => (layout.width, layout.height),
        }
    }
}

/// 全局共享有界帧缓冲池。
pub struct FrameBufferPool {
    max_buffers: usize,
    free_list: Mutex<Vec<Vec<u8>>>,
}

impl FrameBufferPool {
    /// 创建最多保留 `max_buffers` 块可复用帧缓冲的全局池（建议 2..=3）。
    pub fn new(max_buffers: usize) -> Self {
        Self {
            max_buffers: max_buffers.max(1),
            free_list: Mutex::new(Vec::with_capacity(max_buffers.max(1))),
        }
    }

    /// 获取一块长度恰好为 `byte_len` 的可写缓冲；优先复用池中已有容量，避免热路径分配。
    pub fn acquire(&self, byte_len: usize) -> Vec<u8> {
        let mut guard = self.free_list.lock().unwrap_or_else(|e| e.into_inner());
        let mut buf = guard.pop().unwrap_or_default();
        drop(guard);

        if buf.capacity() < byte_len {
            buf.reserve_exact(byte_len - buf.len());
        }
        buf.resize(byte_len, 0);
        buf
    }

    /// 归还不再使用的帧缓冲；若池已满或缓冲为空则直接释放。
    pub fn release(&self, buf: Vec<u8>) {
        if buf.capacity() == 0 {
            return;
        }
        let mut guard = self.free_list.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < self.max_buffers {
            guard.push(buf);
        }
        // 超过 max_buffers 时在锁外自动 drop
    }

    /// 清空池中所有闲置缓冲（全部远控标签关闭时调用，促进内存回落）。
    pub fn shrink_unused(&self) -> usize {
        let mut guard = self.free_list.lock().unwrap_or_else(|e| e.into_inner());
        let count = guard.len();
        guard.clear();
        guard.shrink_to_fit();
        count
    }

    /// 当前池内缓存的闲置缓冲数量（用于监控与单元测试）。
    pub fn cached_count(&self) -> usize {
        self.free_list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

/// 将解码器输出的 `0x00RRGGBB` 像素切片原地写入复用 `rgba` 缓冲（零额外分配）。
pub fn pack_xrgb_into_rgba(xrgb: &[u32], rgba: &mut [u8]) {
    let pixels = xrgb.len().min(rgba.len() / 4);
    for (i, &px) in xrgb[..pixels].iter().enumerate() {
        let o = i * 4;
        rgba[o] = ((px >> 16) & 0xff) as u8;
        rgba[o + 1] = ((px >> 8) & 0xff) as u8;
        rgba[o + 2] = (px & 0xff) as u8;
        rgba[o + 3] = 0xff;
    }
}
