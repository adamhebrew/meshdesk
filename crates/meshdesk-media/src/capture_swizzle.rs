//! 跨平台 BGRA8888（带任意行步长 stride）→ 紧凑 RGBA8888 向量化友好转换工具。
//!
//! 供 Windows DXGI Desktop Duplication（`DXGI_FORMAT_B8G8R8A8_UNORM`）与 macOS 原生
//! CoreGraphics/IOSurface 采集共用，强制不透明 Alpha=255 并复用输出缓冲。

/// 将带行步长 `stride` 的 BGRA8 像素缓冲紧密转换为 RGBA8（`[R, G, B, 255]`），复用 `out` 容量。
pub fn bgra_strided_to_rgba_into(
    bgra: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    out: &mut Vec<u8>,
) -> bool {
    let row_bytes = width.saturating_mul(4);
    if width == 0 || height == 0 || stride < row_bytes {
        return false;
    }
    let required_src = stride
        .saturating_mul(height.saturating_sub(1))
        .saturating_add(row_bytes);
    if bgra.len() < required_src {
        return false;
    }
    let dst_len = row_bytes.saturating_mul(height);
    if out.len() != dst_len {
        out.resize(dst_len, 255);
    }

    if stride == row_bytes {
        for (src_px, dst_px) in bgra[..dst_len]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = 255;
        }
        return true;
    }

    for (row_idx, dst_row) in out.chunks_exact_mut(row_bytes).enumerate() {
        let src_start = row_idx * stride;
        let src_row = &bgra[src_start..src_start + row_bytes];
        for (src_px, dst_px) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = 255;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_swizzle_handles_compact_and_padded_strides_with_opaque_alpha() {
        let (w, h) = (4usize, 3usize);
        let stride = 24usize; // 16B 有效像素 + 8B 行尾 padding
        let mut bgra = vec![0xAAu8; stride * h];
        for y in 0..h {
            for x in 0..w {
                let off = y * stride + x * 4;
                bgra[off] = (10 + x) as u8; // B
                bgra[off + 1] = (100 + y) as u8; // G
                bgra[off + 2] = (200 + x + y) as u8; // R
                bgra[off + 3] = 0; // A=0 必须被修正为 255
            }
        }
        let mut out = Vec::new();
        assert!(bgra_strided_to_rgba_into(&bgra, w, h, stride, &mut out));
        assert_eq!(out.len(), w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                assert_eq!(out[off], (200 + x + y) as u8);
                assert_eq!(out[off + 1], (100 + y) as u8);
                assert_eq!(out[off + 2], (10 + x) as u8);
                assert_eq!(out[off + 3], 255);
            }
        }

        // 紧凑 stride 快路径与非法参数保护
        let compact = vec![30u8, 60, 90, 12, 40, 70, 100, 0];
        assert!(bgra_strided_to_rgba_into(&compact, 2, 1, 8, &mut out));
        assert_eq!(out, vec![90, 60, 30, 255, 100, 70, 40, 255]);
        assert!(!bgra_strided_to_rgba_into(&compact, 2, 1, 4, &mut out));
        assert!(!bgra_strided_to_rgba_into(&compact[..4], 2, 1, 8, &mut out));
    }
}
