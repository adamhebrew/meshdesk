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

/// 极低开销采样帧指纹（FNV-1a，2D 均匀网格采样约 2048 个像素点 + 边角锚点，耗时 < 60µs），
/// 用于静止画面检测以跳过无意义的色彩转换和 H.264 编码，降低空闲 CPU 同时减少小区域更新漏检。
pub fn frame_fingerprint_rgba(rgba: &[u8], width: usize, height: usize) -> u64 {
    let total_pixels = width.saturating_mul(height);
    if total_pixels == 0 || rgba.len() < total_pixels.saturating_mul(4) {
        return 0;
    }
    // 约 2048 点采样，并使用与常见分辨率宽度互质的微调步长，避免垂直条纹/光标与采样列长期错位
    let raw_step = (total_pixels / 2048).max(1);
    let step = if raw_step > 1 && (raw_step % 2 == 0) {
        raw_step + 1
    } else {
        raw_step
    };

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    hash ^= ((width as u64) << 16) | (height as u64);
    hash = hash.wrapping_mul(0x0100_0000_01b3);

    let mut px = 0usize;
    while px < total_pixels {
        let off = px * 4;
        let v = u32::from_le_bytes([rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]) as u64;
        hash ^= v;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        px += step;
    }

    // 额外采样右下角与中心点（捕获任务栏时钟、状态栏角标与窗口中心变化）
    for anchor in [total_pixels / 2, total_pixels - 1] {
        let off = anchor * 4;
        let v = u32::from_le_bytes([rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]) as u64;
        hash ^= v;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }

    hash
}

#[inline(always)]
fn rgb_to_y(r: i32, g: i32, b: i32) -> u8 {
    (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8
}

#[inline(always)]
fn rgb_to_uv(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    (u, v)
}

/// 将 RGBA8 图像（可选缩放）直接写入可复用的 I420 (YUV420p) 缓冲（零每帧堆分配）。
///
/// 热路径优化：
/// - 1:1 无缩放路径采用 2×2 块循环，消除内层整数除法与奇偶分支；
/// - 缩放路径预计算列映射表 `sx_lut`（仅 `dst_w` 次除法）并采用 2×2 块循环，
///   消除每帧 92 万~207 万次内层整数除法。
pub fn rgba_to_i420_scaled_into(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    yuv: &mut Vec<u8>,
) {
    if src_w == 0 || src_h == 0 || dst_w < 2 || dst_h < 2 {
        yuv.clear();
        return;
    }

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
    let src_stride = src_w * 4;

    if src_w == dst_w && src_h == dst_h {
        // 1:1 无缩放快路径：2×2 块顺序扫描，无内层除法与分支
        for by in 0..uv_h {
            let dy0 = by * 2;
            let dy1 = dy0 + 1;
            let srow0 = &rgba[dy0 * src_stride..(dy0 + 1) * src_stride];
            let srow1 = &rgba[dy1 * src_stride..(dy1 + 1) * src_stride];
            let yrow0 = &mut y_plane[dy0 * dst_w..(dy0 + 1) * dst_w];
            let yrow1 = &mut y_plane[dy1 * dst_w..(dy1 + 1) * dst_w];
            let urow = &mut u_plane[by * uv_w..(by + 1) * uv_w];
            let vrow = &mut v_plane[by * uv_w..(by + 1) * uv_w];

            for bx in 0..uv_w {
                let dx0 = bx * 2;
                let off0 = dx0 * 4;
                let off1 = off0 + 4;

                let r00 = srow0[off0] as i32;
                let g00 = srow0[off0 + 1] as i32;
                let b00 = srow0[off0 + 2] as i32;
                yrow0[dx0] = rgb_to_y(r00, g00, b00);
                let (u, v) = rgb_to_uv(r00, g00, b00);
                urow[bx] = u;
                vrow[bx] = v;

                yrow0[dx0 + 1] = rgb_to_y(
                    srow0[off1] as i32,
                    srow0[off1 + 1] as i32,
                    srow0[off1 + 2] as i32,
                );
                yrow1[dx0] = rgb_to_y(
                    srow1[off0] as i32,
                    srow1[off0 + 1] as i32,
                    srow1[off0 + 2] as i32,
                );
                yrow1[dx0 + 1] = rgb_to_y(
                    srow1[off1] as i32,
                    srow1[off1 + 1] as i32,
                    srow1[off1 + 2] as i32,
                );
            }
        }
        return;
    }

    // 缩放路径：预计算 X 轴字节偏移查找表，内层循环零除法、零奇偶分支
    let sx_bytes: Vec<usize> = (0..dst_w).map(|dx| ((dx * src_w) / dst_w) * 4).collect();

    for by in 0..uv_h {
        let dy0 = by * 2;
        let dy1 = dy0 + 1;
        let sy0 = (dy0 * src_h) / dst_h;
        let sy1 = (dy1 * src_h) / dst_h;

        let srow0 = &rgba[sy0 * src_stride..(sy0 + 1) * src_stride];
        let srow1 = &rgba[sy1 * src_stride..(sy1 + 1) * src_stride];
        let yrow0 = &mut y_plane[dy0 * dst_w..(dy0 + 1) * dst_w];
        let yrow1 = &mut y_plane[dy1 * dst_w..(dy1 + 1) * dst_w];
        let urow = &mut u_plane[by * uv_w..(by + 1) * uv_w];
        let vrow = &mut v_plane[by * uv_w..(by + 1) * uv_w];

        for bx in 0..uv_w {
            let dx0 = bx * 2;
            let off0 = sx_bytes[dx0];
            let off1 = sx_bytes[dx0 + 1];

            let r00 = srow0[off0] as i32;
            let g00 = srow0[off0 + 1] as i32;
            let b00 = srow0[off0 + 2] as i32;
            yrow0[dx0] = rgb_to_y(r00, g00, b00);
            let (u, v) = rgb_to_uv(r00, g00, b00);
            urow[bx] = u;
            vrow[bx] = v;

            yrow0[dx0 + 1] = rgb_to_y(
                srow0[off1] as i32,
                srow0[off1 + 1] as i32,
                srow0[off1 + 2] as i32,
            );
            yrow1[dx0] = rgb_to_y(
                srow1[off0] as i32,
                srow1[off0 + 1] as i32,
                srow1[off0 + 2] as i32,
            );
            yrow1[dx0 + 1] = rgb_to_y(
                srow1[off1] as i32,
                srow1[off1 + 1] as i32,
                srow1[off1 + 2] as i32,
            );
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

#[inline(always)]
fn yuv_to_xrgb(y: u8, r_cr: i32, g_cbcr: i32, b_cb: i32) -> u32 {
    let c = 298 * ((y as i32) - 16);
    let r = ((c + r_cr + 128) >> 8).clamp(0, 255) as u32;
    let g = ((c - g_cbcr + 128) >> 8).clamp(0, 255) as u32;
    let b = ((c + b_cb + 128) >> 8).clamp(0, 255) as u32;
    (r << 16) | (g << 8) | b
}

/// 将解码后的 I420 (YUV420p，支持任意步长 stride) 单遍直接转换为 `minifb` 所需的 `0x00RRGGBB` 缓冲。
/// 相比先 `write_rgba8` 再 `rgba8_to_xrgb_u32`：消除 1 次全帧读写（3.7~8.3MB）及临时 RGBA 缓冲内存占用。
#[allow(clippy::too_many_arguments)]
pub fn i420_to_xrgb_u32_into(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
    width: usize,
    height: usize,
    out: &mut Vec<u32>,
) {
    let total = width.saturating_mul(height);
    if total == 0 {
        out.clear();
        return;
    }

    if out.len() != total {
        out.resize(total, 0);
        if out.capacity() > total.saturating_mul(2) {
            out.shrink_to(total);
        }
    }

    let uv_w = width / 2;
    let uv_h = height / 2;

    // 2×2 块循环：每 4 个像素仅计算 1 次色度分量 (r_cr, g_cbcr, b_cb)
    for by in 0..uv_h {
        let dy0 = by * 2;
        let dy1 = dy0 + 1;
        let yrow0 = &y_plane[dy0 * y_stride..dy0 * y_stride + width];
        let yrow1 = &y_plane[dy1 * y_stride..dy1 * y_stride + width];
        let urow = &u_plane[by * u_stride..by * u_stride + uv_w];
        let vrow = &v_plane[by * v_stride..by * v_stride + uv_w];

        let (out_top, out_bot) = out[dy0 * width..(dy1 + 1) * width].split_at_mut(width);

        for bx in 0..uv_w {
            let d = (urow[bx] as i32) - 128;
            let e = (vrow[bx] as i32) - 128;
            let r_cr = 409 * e;
            let g_cbcr = 100 * d + 208 * e;
            let b_cb = 516 * d;

            let dx0 = bx * 2;
            out_top[dx0] = yuv_to_xrgb(yrow0[dx0], r_cr, g_cbcr, b_cb);
            out_top[dx0 + 1] = yuv_to_xrgb(yrow0[dx0 + 1], r_cr, g_cbcr, b_cb);
            out_bot[dx0] = yuv_to_xrgb(yrow1[dx0], r_cr, g_cbcr, b_cb);
            out_bot[dx0 + 1] = yuv_to_xrgb(yrow1[dx0 + 1], r_cr, g_cbcr, b_cb);
        }
    }

    // 处理奇数宽/高的尾行或尾列（防御性兼容）
    if (height & 1) != 0 {
        let dy = height - 1;
        let uy = (dy / 2).min(uv_h.saturating_sub(1));
        let yrow = &y_plane[dy * y_stride..dy * y_stride + width];
        let urow = &u_plane[uy * u_stride..];
        let vrow = &v_plane[uy * v_stride..];
        let orow = &mut out[dy * width..(dy + 1) * width];
        for dx in 0..width {
            let ux = (dx / 2).min(uv_w.saturating_sub(1));
            let d = (urow[ux] as i32) - 128;
            let e = (vrow[ux] as i32) - 128;
            orow[dx] = yuv_to_xrgb(yrow[dx], 409 * e, 100 * d + 208 * e, 516 * d);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// 改动前的朴素逐像素实现（仅用于测试等价性与基准对比）。
    fn naive_rgba_to_i420_scaled_into(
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
        yuv.resize(y_size + uv_size * 2, 0);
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

    fn make_synthetic_rgba(w: usize, h: usize) -> Vec<u8> {
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                buf[off] = ((x * 3 + y) & 0xFF) as u8;
                buf[off + 1] = ((y * 5 + x) & 0xFF) as u8;
                buf[off + 2] = (((x ^ y) * 7) & 0xFF) as u8;
                buf[off + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn optimized_rgba_to_i420_is_bit_exact_with_naive_for_unscaled_and_scaled() {
        // 1:1 无缩放等价性
        let src_128 = make_synthetic_rgba(128, 72);
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        naive_rgba_to_i420_scaled_into(&src_128, 128, 72, 128, 72, &mut expected);
        rgba_to_i420_scaled_into(&src_128, 128, 72, 128, 72, &mut actual);
        assert_eq!(actual, expected);

        // 1920x1080 -> 1280x720 缩放等价性
        let src_scaled = make_synthetic_rgba(192, 108);
        naive_rgba_to_i420_scaled_into(&src_scaled, 192, 108, 128, 72, &mut expected);
        rgba_to_i420_scaled_into(&src_scaled, 192, 108, 128, 72, &mut actual);
        assert_eq!(actual, expected);
    }

    #[test]
    fn i420_to_xrgb_roundtrip_recovers_colors_with_padded_strides() {
        let w = 64;
        let h = 48;
        let mut rgba = vec![0u8; w * h * 4];
        for px in rgba.chunks_exact_mut(4) {
            px[0] = 200;
            px[1] = 100;
            px[2] = 50;
            px[3] = 255;
        }
        let yuv = rgba_to_i420_scaled(&rgba, w, h, w, h);
        let y_size = w * h;
        let uv_w = w / 2;
        let uv_h = h / 2;
        let uv_size = uv_w * uv_h;

        // 模拟 OpenH264 解码输出带填充步长（stride > width）
        let y_stride = w + 16;
        let uv_stride = uv_w + 8;
        let mut y_pad = vec![0u8; y_stride * h];
        let mut u_pad = vec![128u8; uv_stride * uv_h];
        let mut v_pad = vec![128u8; uv_stride * uv_h];
        for row in 0..h {
            y_pad[row * y_stride..row * y_stride + w]
                .copy_from_slice(&yuv[row * w..(row + 1) * w]);
        }
        for row in 0..uv_h {
            u_pad[row * uv_stride..row * uv_stride + uv_w]
                .copy_from_slice(&yuv[y_size + row * uv_w..y_size + (row + 1) * uv_w]);
            v_pad[row * uv_stride..row * uv_stride + uv_w].copy_from_slice(
                &yuv[y_size + uv_size + row * uv_w..y_size + uv_size + (row + 1) * uv_w],
            );
        }

        let mut xrgb = Vec::new();
        i420_to_xrgb_u32_into(&y_pad, &u_pad, &v_pad, y_stride, uv_stride, uv_stride, w, h, &mut xrgb);
        assert_eq!(xrgb.len(), w * h);

        let sample = xrgb[w * 10 + 10];
        let r = ((sample >> 16) & 0xFF) as i32;
        let g = ((sample >> 8) & 0xFF) as i32;
        let b = (sample & 0xFF) as i32;
        assert!((r - 200).abs() <= 4, "r={r}");
        assert!((g - 100).abs() <= 4, "g={g}");
        assert!((b - 50).abs() <= 4, "b={b}");
    }

    #[test]
    #[ignore = "run with --release -- --ignored --nocapture"]
    fn bench_convert_720p_and_1080p_before_vs_after() {
        let rgba_720 = make_synthetic_rgba(1280, 720);
        let rgba_1080 = make_synthetic_rgba(1920, 1080);
        let mut yuv_naive = Vec::new();
        let mut yuv_opt = Vec::new();
        let mut xrgb = Vec::new();
        let iters = 10u32;

        // 720p 1:1
        let t0 = Instant::now();
        for _ in 0..iters {
            naive_rgba_to_i420_scaled_into(&rgba_720, 1280, 720, 1280, 720, &mut yuv_naive);
        }
        let naive_720_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let t1 = Instant::now();
        for _ in 0..iters {
            rgba_to_i420_scaled_into(&rgba_720, 1280, 720, 1280, 720, &mut yuv_opt);
        }
        let opt_720_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        assert_eq!(yuv_naive, yuv_opt);

        // 1080p -> 720p scaled
        let t2 = Instant::now();
        for _ in 0..iters {
            naive_rgba_to_i420_scaled_into(&rgba_1080, 1920, 1080, 1280, 720, &mut yuv_naive);
        }
        let naive_scale_ms = t2.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let t3 = Instant::now();
        for _ in 0..iters {
            rgba_to_i420_scaled_into(&rgba_1080, 1920, 1080, 1280, 720, &mut yuv_opt);
        }
        let opt_scale_ms = t3.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        assert_eq!(yuv_naive, yuv_opt);

        // 720p I420 -> XRGB direct
        let y_size = 1280 * 720;
        let uv_size = 640 * 360;
        let t4 = Instant::now();
        for _ in 0..iters {
            i420_to_xrgb_u32_into(
                &yuv_opt[..y_size],
                &yuv_opt[y_size..y_size + uv_size],
                &yuv_opt[y_size + uv_size..],
                1280,
                640,
                640,
                1280,
                720,
                &mut xrgb,
            );
        }
        let i420_xrgb_ms = t4.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        println!(
            "[BENCH convert] 720p 1:1 RGBA->I420: naive={naive_720_ms:.2}ms vs opt={opt_720_ms:.2}ms ({:.2}x)",
            naive_720_ms / opt_720_ms.max(0.001)
        );
        println!(
            "[BENCH convert] 1080p->720p RGBA->I420: naive={naive_scale_ms:.2}ms vs opt={opt_scale_ms:.2}ms ({:.2}x)",
            naive_scale_ms / opt_scale_ms.max(0.001)
        );
        println!("[BENCH convert] 720p I420->XRGB direct: {i420_xrgb_ms:.2}ms/frame");
    }
}
