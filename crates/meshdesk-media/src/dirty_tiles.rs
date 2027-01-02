//! 64×64 脏块哈希网格与零漏检静止帧跳过（Phase B1）。
//!
//! - 仅占用 `ceil(W/64) × ceil(H/64) × 8 B` 内存（4K 画面仅约 16 KB，零全帧影子拷贝）；
//! - 逐像素 64-bit 字宽混合哈希，彻底消除旧版 2048 点稀疏采样可能漏检 1px 光标闪烁/局部文字编辑的盲区；
//! - 输出 `dirty_tiles`、`dirty_ratio` 与像素级 `bounding_box`，既用于静止帧零拷贝跳过，也为 Phase C 4:4:4 局部锐化提供 ROI 基座。

/// 脏块网格边长（64×64 像素）。
pub const DIRTY_TILE_SIZE: usize = 64;

/// 像素坐标系下的脏区外接矩形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyTileRect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// 单帧 64×64 脏块比对结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DirtyFrameDiff {
    pub total_tiles: usize,
    pub dirty_tiles: usize,
    pub dirty_ratio: f32,
    pub bounding_box: Option<DirtyTileRect>,
    pub resolution_changed: bool,
}

impl DirtyFrameDiff {
    /// 当分辨率未变化且零个 64×64 块发生变化时判定为完全静止帧。
    pub const fn is_static(&self) -> bool {
        !self.resolution_changed && self.dirty_tiles == 0
    }
}

/// 64×64 RGBA 脏块追踪器（无锁单线程热路径，零堆重复分配）。
#[derive(Debug, Default)]
pub struct DirtyTileTracker {
    width: usize,
    height: usize,
    cols: usize,
    rows: usize,
    hashes: Vec<u64>,
}

impl DirtyTileTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空历史哈希（切换显示器、重配分辨率或强制关键帧后可选重置）。
    pub fn reset(&mut self) {
        self.width = 0;
        self.height = 0;
        self.cols = 0;
        self.rows = 0;
        self.hashes.clear();
    }

    /// 扫描 RGBA8 帧缓冲并返回 64×64 脏块差异摘要。
    pub fn inspect_rgba(&mut self, rgba: &[u8], width: usize, height: usize) -> DirtyFrameDiff {
        let Some(expected_len) = width.checked_mul(height).and_then(|px| px.checked_mul(4)) else {
            return DirtyFrameDiff {
                total_tiles: 0,
                dirty_tiles: 0,
                dirty_ratio: 0.0,
                bounding_box: None,
                resolution_changed: false,
            };
        };
        if width == 0 || height == 0 || rgba.len() < expected_len {
            return DirtyFrameDiff {
                total_tiles: 0,
                dirty_tiles: 0,
                dirty_ratio: 0.0,
                bounding_box: None,
                resolution_changed: false,
            };
        }

        let cols = width.div_ceil(DIRTY_TILE_SIZE);
        let rows = height.div_ceil(DIRTY_TILE_SIZE);
        let total_tiles = cols * rows;
        let resolution_changed =
            self.width != width || self.height != height || self.hashes.len() != total_tiles;

        if resolution_changed {
            self.width = width;
            self.height = height;
            self.cols = cols;
            self.rows = rows;
            self.hashes.resize(total_tiles, 0);
        }

        let stride = width * 4;
        let mut dirty_tiles = 0usize;
        let mut min_tx = cols;
        let mut min_ty = rows;
        let mut max_tx = 0usize;
        let mut max_ty = 0usize;

        for ty in 0..rows {
            let y0 = ty * DIRTY_TILE_SIZE;
            let y1 = (y0 + DIRTY_TILE_SIZE).min(height);
            for tx in 0..cols {
                let x0 = tx * DIRTY_TILE_SIZE;
                let x1 = (x0 + DIRTY_TILE_SIZE).min(width);
                let hash = hash_rgba_tile(rgba, stride, x0, y0, x1, y1);
                let idx = ty * cols + tx;
                let prev = self.hashes[idx];
                self.hashes[idx] = hash;
                if resolution_changed || prev != hash {
                    dirty_tiles += 1;
                    min_tx = min_tx.min(tx);
                    min_ty = min_ty.min(ty);
                    max_tx = max_tx.max(tx);
                    max_ty = max_ty.max(ty);
                }
            }
        }

        let bounding_box = if dirty_tiles > 0 {
            let bx = min_tx * DIRTY_TILE_SIZE;
            let by = min_ty * DIRTY_TILE_SIZE;
            let bw = ((max_tx + 1) * DIRTY_TILE_SIZE).min(width) - bx;
            let bh = ((max_ty + 1) * DIRTY_TILE_SIZE).min(height) - by;
            Some(DirtyTileRect {
                x: bx,
                y: by,
                width: bw,
                height: bh,
            })
        } else {
            None
        };

        let dirty_ratio = if total_tiles > 0 {
            dirty_tiles as f32 / total_tiles as f32
        } else {
            0.0
        };

        DirtyFrameDiff {
            total_tiles,
            dirty_tiles,
            dirty_ratio,
            bounding_box,
            resolution_changed,
        }
    }
}

/// 对单个 RGBA 矩形区域执行 64-bit 字宽快速全像素哈希（无 unsafe，易于 LLVM 自动向量化）。
#[inline]
fn hash_rgba_tile(
    rgba: &[u8],
    stride: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) -> u64 {
    const MUL: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut acc: u64 = 0xCBF2_9CE4_8422_2325
        ^ ((x1 - x0) as u64).wrapping_mul(0x517C_C1B7_2722_0A95)
        ^ ((y1 - y0) as u64);

    let byte_x0 = x0 * 4;
    let byte_x1 = x1 * 4;

    for y in y0..y1 {
        let row_start = y * stride;
        let row = &rgba[row_start + byte_x0..row_start + byte_x1];
        let mut chunks = row.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_ne_bytes(chunk.try_into().unwrap());
            acc = acc.rotate_left(5) ^ word;
            acc = acc.wrapping_mul(MUL);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                tail |= (b as u64) << (i * 8);
            }
            acc = (acc.rotate_left(5) ^ tail).wrapping_mul(MUL);
        }
    }
    acc ^ (acc >> 33)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_frames_are_detected_as_static_and_single_pixel_change_is_never_missed() {
        let w = 200;
        let h = 140;
        let mut frame = vec![42u8; w * h * 4];
        let mut tracker = DirtyTileTracker::new();

        // 首帧视为分辨率变更 + 全脏
        let first = tracker.inspect_rgba(&frame, w, h);
        assert!(first.resolution_changed);
        assert!(!first.is_static());
        assert_eq!(first.total_tiles, 4 * 3); // ceil(200/64)=4, ceil(140/64)=3
        assert_eq!(first.dirty_tiles, 12);
        assert_eq!(
            first.bounding_box,
            Some(DirtyTileRect {
                x: 0,
                y: 0,
                width: 200,
                height: 140
            })
        );

        // 完全相同的第二帧应被精确判定为静止
        let second = tracker.inspect_rgba(&frame, w, h);
        assert!(second.is_static());
        assert_eq!(second.dirty_tiles, 0);
        assert_eq!(second.bounding_box, None);

        // 仅修改右下边缘非对齐 tile 内的 1 个像素（坐标 (199, 139)）
        let px_off = (139 * w + 199) * 4;
        frame[px_off] ^= 1;
        let third = tracker.inspect_rgba(&frame, w, h);
        assert!(!third.is_static());
        assert_eq!(third.dirty_tiles, 1);
        assert_eq!(
            third.bounding_box,
            Some(DirtyTileRect {
                x: 192,
                y: 128,
                width: 8,
                height: 12
            })
        );

        // 修改后再保持静止，立刻恢复 0 脏块
        let fourth = tracker.inspect_rgba(&frame, w, h);
        assert!(fourth.is_static());
    }

    #[test]
    fn resolution_change_and_reset_mark_full_frame_dirty() {
        let mut tracker = DirtyTileTracker::new();
        let f1 = vec![7u8; 128 * 128 * 4];
        let _ = tracker.inspect_rgba(&f1, 128, 128);
        assert!(tracker.inspect_rgba(&f1, 128, 128).is_static());

        let f2 = vec![7u8; 192 * 128 * 4];
        let diff = tracker.inspect_rgba(&f2, 192, 128);
        assert!(diff.resolution_changed);
        assert_eq!(diff.dirty_tiles, 6);

        tracker.reset();
        let after_reset = tracker.inspect_rgba(&f2, 192, 128);
        assert!(after_reset.resolution_changed);
        assert_eq!(after_reset.dirty_tiles, 6);
    }
}
