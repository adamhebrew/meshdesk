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

/// 将 RGBA8 图像（可选缩放）直接转换为紧密排布的 I420 (YUV420p) 缓冲（BT.601 full-range 近似）。
pub fn rgba_to_i420_scaled(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    let y_size = dst_w * dst_h;
    let uv_w = dst_w / 2;
    let uv_h = dst_h / 2;
    let uv_size = uv_w * uv_h;

    let mut yuv = vec![0u8; y_size + uv_size * 2];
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
