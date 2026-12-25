/// 计算目标编码尺寸：按 `max_width` 等比缩放，并向下对齐到 8 的倍数
/// （满足 H.264 I420 偶数对齐要求及 OpenH264 SIMD 快速路径）。
pub fn compute_target_dims(src_w: usize, src_h: usize, max_width: usize) -> (usize, usize) {
    let (raw_w, raw_h) = if max_width > 0 && src_w > max_width {
        let scaled_h = (src_h * max_width) / src_w;
        (max_width, scaled_h)
    } else {
        (src_w, src_h)
    };

    let dst_w = (raw_w & !7).max(16);
    let dst_h = (raw_h & !1).max(16);
    (dst_w, dst_h)
}

/// 极低开销采样帧指纹（FNV-1a，均匀采样约 512 个像素点，耗时 < 30µs），
/// 用于静止画面检测以跳过无意义的色彩转换和 H.264 编码，大幅降低空闲 CPU。
pub fn frame_fingerprint_rgba(rgba: &[u8], width: usize, height: usize) -> u64 {
    let total_pixels = width.saturating_mul(height);
    if total_pixels == 0 || rgba.len() < total_pixels.saturating_mul(4) {
        return 0;
    }
    let step = (total_pixels / 512).max(1);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    hash ^= (width as u64) << 16 | (height as u64);
    hash = hash.wrapping_mul(0x0100_0000_01b3);

    let mut px = 0usize;
    while px < total_pixels {
        let off = px * 4;
        let v = u32::from_le_bytes([rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]) as u64;
        hash ^= v;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        px += step;
    }
    hash
}

/// 将 RGBA8 图像（可选缩放）直接写入可复用的 I420 (YUV420p) 缓冲（零每帧堆分配）。
pub fn rgba_to_i420_scaled_into(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    yuv: &mut Vec<u8>,
) {
    let y_size = dst_w * dst_h;
    let uv_w = dst_w / 2;
    let uv_h = dst_h / 2;
    let uv_size = uv_w * uv_h;
    let total = y_size + uv_size * 2;

    if yuv.len() != total {
        yuv.resize(total, 0);
        // 若分辨率显著缩小，及时释放多余堆内存
        if yuv.capacity() > total.saturating_mul(2) {
            yuv.shrink_to(total);
        }
    }

    let (y_plane, uv_planes) = yuv.split_at_mut(y_size);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_size);

    for dy in 0..dst_h {
        let sy = (dy * src_h) / dst_h;
        let src_row = sy * src_w * 4;
        let y_row = dy * dst_w;

        for dx in 0..dst_w {
            let sx = (dx * src_w) / dst_w;
            let idx = src_row + sx * 4;
            let r = rgba[idx] as i32;
            let g = rgba[idx + 1] as i32;
            let b = rgba[idx + 2] as i32;

            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[y_row + dx] = y.clamp(0, 255) as u8;

            if (dy & 1) == 0 && (dx & 1) == 0 {
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                let uv_idx = (dy / 2) * uv_w + (dx / 2);
                u_plane[uv_idx] = u.clamp(0, 255) as u8;
                v_plane[uv_idx] = v.clamp(0, 255) as u8;
            }
        }
    }
}

/// 将 RGBA8 图像（可选缩放）直接转换为紧密排布的 I420 (YUV420p) 缓冲（兼容接口）。
pub fn rgba_to_i420_scaled(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    let mut yuv = Vec::new();
    rgba_to_i420_scaled_into(rgba, src_w, src_h, dst_w, dst_h, &mut yuv);
    yuv
}

/// 将 RGBA8 字节流转换为 `minifb` 所需的 `0x00RRGGBB` u32 帧缓冲。
pub fn rgba8_to_xrgb_u32(rgba: &[u8], out: &mut Vec<u32>) {
    let pixel_count = rgba.len() / 4;
    out.clear();
    out.reserve(pixel_count);
    for px in rgba.chunks_exact(4) {
        let r = px[0] as u32;
        let g = px[1] as u32;
        let b = px[2] as u32;
        out.push((r << 16) | (g << 8) | b);
    }
}
