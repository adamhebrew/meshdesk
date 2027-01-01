/// YUV 色彩矩阵与动态范围：
/// - `Bt601Studio`：兼容旧版 v0.1.8 及以下对端的 BT.601 Studio-Range (16..=235)
/// - `Bt709Full`：高精度桌面模式 BT.709 Full-Range (0..=255)，消除灰阶压缩与红蓝彩边偏色
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpace {
    #[default]
    Bt601Studio,
    Bt709Full,
}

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
    let step = if raw_step > 1 && raw_step.is_multiple_of(2) {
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
fn rgb_to_y(r: i32, g: i32, b: i32, color_space: ColorSpace) -> u8 {
    match color_space {
        ColorSpace::Bt601Studio => {
            (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8
        }
        ColorSpace::Bt709Full => ((54 * r + 183 * g + 19 * b + 128) >> 8).clamp(0, 255) as u8,
    }
}

#[inline(always)]
fn rgb_to_uv(r: i32, g: i32, b: i32, color_space: ColorSpace) -> (u8, u8) {
    match color_space {
        ColorSpace::Bt601Studio => {
            let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            (u, v)
        }
        ColorSpace::Bt709Full => {
            let u = (((-29 * r - 99 * g + 128 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            let v = (((128 * r - 116 * g - 12 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            (u, v)
        }
    }
}


const RECIP16_LUT: [u32; 65] = {
    let mut lut = [0u32; 65];
    let mut i = 1usize;
    while i <= 64 {
        lut[i] = ((1u32 << 16) + (i as u32 / 2)) / (i as u32);
        i += 1;
    }
    lut
};

#[inline(always)]
fn sample_box_rgb(
    rgba: &[u8],
    src_stride: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> (i32, i32, i32) {
    let w = x1 - x0;
    let h = y1 - y0;
    let count = w * h;
    if count == 1 {
        let off = y0 * src_stride + x0 * 4;
        return (rgba[off] as i32, rgba[off + 1] as i32, rgba[off + 2] as i32);
    }
    let mut r_sum = 0u32;
    let mut g_sum = 0u32;
    let mut b_sum = 0u32;
    for sy in y0..y1 {
        let row = &rgba[sy * src_stride + x0 * 4..sy * src_stride + x1 * 4];
        for px in row.as_chunks::<4>().0 {
            r_sum += px[0] as u32;
            g_sum += px[1] as u32;
            b_sum += px[2] as u32;
        }
    }
    match count {
        2 => (
            ((r_sum + 1) >> 1) as i32,
            ((g_sum + 1) >> 1) as i32,
            ((b_sum + 1) >> 1) as i32,
        ),
        4 => (
            ((r_sum + 2) >> 2) as i32,
            ((g_sum + 2) >> 2) as i32,
            ((b_sum + 2) >> 2) as i32,
        ),
        n if n <= 64 => {
            let inv = RECIP16_LUT[n];
            (
                ((r_sum * inv + 32_768) >> 16) as i32,
                ((g_sum * inv + 32_768) >> 16) as i32,
                ((b_sum * inv + 32_768) >> 16) as i32,
            )
        }
        n => {
            let c = n as u32;
            let half = c >> 1;
            (
                ((r_sum + half) / c) as i32,
                ((g_sum + half) / c) as i32,
                ((b_sum + half) / c) as i32,
            )
        }
    }
}

/// 缩放查找表复用缓存，消除非 1:1 / 非 2× 缩放路径每帧 `Vec` 堆分配与重复除法。
#[derive(Debug, Default, Clone)]
pub struct ScaleLutCache {
    dims: (usize, usize, usize, usize),
    x_ranges: Vec<(usize, usize)>,
    sx_bytes: Vec<usize>,
}

impl ScaleLutCache {
    fn ensure_downscale_ranges(
        &mut self,
        src_w: usize,
        src_h: usize,
        dst_w: usize,
        dst_h: usize,
    ) -> &[(usize, usize)] {
        let key = (src_w, src_h, dst_w, dst_h);
        if self.dims != key || self.x_ranges.len() != dst_w {
            self.dims = key;
            self.x_ranges.clear();
            self.x_ranges.reserve(dst_w);
            for dx in 0..dst_w {
                let x0 = (dx * src_w) / dst_w;
                let x1 = (((dx + 1) * src_w) / dst_w).clamp(x0 + 1, src_w);
                self.x_ranges.push((x0, x1));
            }
        }
        &self.x_ranges
    }

    fn ensure_upscale_offsets(
        &mut self,
        src_w: usize,
        src_h: usize,
        dst_w: usize,
        dst_h: usize,
    ) -> &[usize] {
        let key = (src_w, src_h, dst_w, dst_h);
        if self.dims != key || self.sx_bytes.len() != dst_w {
            self.dims = key;
            self.sx_bytes.clear();
            self.sx_bytes.reserve(dst_w);
            for dx in 0..dst_w {
                self.sx_bytes.push(((dx * src_w) / dst_w) * 4);
            }
        }
        &self.sx_bytes
    }
}

/// 将 RGBA8 图像（可选缩放）直接写入可复用的 I420 (YUV420p) 缓冲（零每帧堆分配），
/// 支持指定色彩空间与 2×2 色度均值 + Area/Box 抗锯齿下采样。
///
/// 热路径策略：
/// - 1:1 无缩放路径：2×2 块循环 + 2×2 均值 UV；
/// - 2× 整倍下采样（如 macOS Retina 2.0×）：2×2 整数位移盒滤波快路径，零除法；
/// - 通用下采样（`src >= dst`）：预计算列区间 LUT 的 Area/Box 盒滤波，保留 1px 细线与文字笔画；
/// - 放大回退路径：LUT 映射 + 2×2 均值 UV。
pub fn rgba_to_i420_scaled_with_color_into(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    color_space: ColorSpace,
    yuv: &mut Vec<u8>,
) {
    let mut lut = ScaleLutCache::default();
    rgba_to_i420_scaled_with_color_cached_into(
        rgba,
        src_w,
        src_h,
        dst_w,
        dst_h,
        color_space,
        &mut lut,
        yuv,
    );
}

/// 带可复用 [`ScaleLutCache`] 的 RGBA8 → I420 转换热路径，编码器循环中完全消除每帧 LUT 分配。
#[allow(clippy::too_many_arguments)]
pub fn rgba_to_i420_scaled_with_color_cached_into(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    color_space: ColorSpace,
    lut: &mut ScaleLutCache,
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
        crate::convert_fast::rgba_to_i420_1to1(
            rgba,
            dst_w,
            dst_h,
            color_space,
            y_plane,
            u_plane,
            v_plane,
        );
        return;
    }

    if src_w == dst_w * 2 && src_h == dst_h * 2 {
        crate::convert_fast::rgba_to_i420_2x(
            rgba,
            src_w,
            dst_w,
            dst_h,
            color_space,
            y_plane,
            u_plane,
            v_plane,
        );
        return;
    }

    if src_w >= dst_w && src_h >= dst_h {
        // 通用 Area/Box 抗锯齿下采样路径：复用 X 轴覆盖区间 LUT，避免每帧分配与丢弃 1px 细线
        let x_ranges = lut.ensure_downscale_ranges(src_w, src_h, dst_w, dst_h);

        for by in 0..uv_h {
            let dy0 = by * 2;
            let dy1 = dy0 + 1;
            let y00 = (dy0 * src_h) / dst_h;
            let y01 = (((dy0 + 1) * src_h) / dst_h).clamp(y00 + 1, src_h);
            let y10 = (dy1 * src_h) / dst_h;
            let y11 = (((dy1 + 1) * src_h) / dst_h).clamp(y10 + 1, src_h);

            let (yrow0, yrow1) = y_plane[dy0 * dst_w..(dy1 + 1) * dst_w].split_at_mut(dst_w);
            let urow = &mut u_plane[by * uv_w..(by + 1) * uv_w];
            let vrow = &mut v_plane[by * uv_w..(by + 1) * uv_w];

            for bx in 0..uv_w {
                let dx0 = bx * 2;
                let (x00, x01) = x_ranges[dx0];
                let (x10, x11) = x_ranges[dx0 + 1];

                let (r00, g00, b00) = sample_box_rgb(rgba, src_stride, x00, x01, y00, y01);
                let (r01, g01, b01) = sample_box_rgb(rgba, src_stride, x10, x11, y00, y01);
                let (r10, g10, b10) = sample_box_rgb(rgba, src_stride, x00, x01, y10, y11);
                let (r11, g11, b11) = sample_box_rgb(rgba, src_stride, x10, x11, y10, y11);

                yrow0[dx0] = rgb_to_y(r00, g00, b00, color_space);
                yrow0[dx0 + 1] = rgb_to_y(r01, g01, b01, color_space);
                yrow1[dx0] = rgb_to_y(r10, g10, b10, color_space);
                yrow1[dx0 + 1] = rgb_to_y(r11, g11, b11, color_space);

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
                let (u, v) = rgb_to_uv(r_avg, g_avg, b_avg, color_space);
                urow[bx] = u;
                vrow[bx] = v;
            }
        }
        return;
    }

    // 放大回退路径：复用 X 轴字节偏移查找表 + 2×2 均值 UV
    let sx_bytes = lut.ensure_upscale_offsets(src_w, src_h, dst_w, dst_h);

    for by in 0..uv_h {
        let dy0 = by * 2;
        let dy1 = dy0 + 1;
        let sy0 = (dy0 * src_h) / dst_h;
        let sy1 = (dy1 * src_h) / dst_h;

        let srow0 = &rgba[sy0 * src_stride..(sy0 + 1) * src_stride];
        let srow1 = &rgba[sy1 * src_stride..(sy1 + 1) * src_stride];
        let (yrow0, yrow1) = y_plane[dy0 * dst_w..(dy1 + 1) * dst_w].split_at_mut(dst_w);
        let urow = &mut u_plane[by * uv_w..(by + 1) * uv_w];
        let vrow = &mut v_plane[by * uv_w..(by + 1) * uv_w];

        for bx in 0..uv_w {
            let dx0 = bx * 2;
            let off0 = sx_bytes[dx0];
            let off1 = sx_bytes[dx0 + 1];

            let r00 = srow0[off0] as i32;
            let g00 = srow0[off0 + 1] as i32;
            let b00 = srow0[off0 + 2] as i32;
            let r01 = srow0[off1] as i32;
            let g01 = srow0[off1 + 1] as i32;
            let b01 = srow0[off1 + 2] as i32;
            let r10 = srow1[off0] as i32;
            let g10 = srow1[off0 + 1] as i32;
            let b10 = srow1[off0 + 2] as i32;
            let r11 = srow1[off1] as i32;
            let g11 = srow1[off1 + 1] as i32;
            let b11 = srow1[off1 + 2] as i32;

            yrow0[dx0] = rgb_to_y(r00, g00, b00, color_space);
            yrow0[dx0 + 1] = rgb_to_y(r01, g01, b01, color_space);
            yrow1[dx0] = rgb_to_y(r10, g10, b10, color_space);
            yrow1[dx0 + 1] = rgb_to_y(r11, g11, b11, color_space);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
            let (u, v) = rgb_to_uv(r_avg, g_avg, b_avg, color_space);
            urow[bx] = u;
            vrow[bx] = v;
        }
    }
}

/// 将 RGBA8 图像（可选缩放）直接写入可复用的 I420 (YUV420p) 缓冲（兼容接口，默认 BT.601 Studio-Range）。
pub fn rgba_to_i420_scaled_into(
    rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    yuv: &mut Vec<u8>,
) {
    rgba_to_i420_scaled_with_color_into(
        rgba,
        src_w,
        src_h,
        dst_w,
        dst_h,
        ColorSpace::Bt601Studio,
        yuv,
    );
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

/// 将解码后的 I420 (YUV420p，支持任意步长 stride) 按指定色彩空间单遍直接转换为 `0x00RRGGBB` 缓冲。
#[allow(clippy::too_many_arguments)]
pub fn i420_to_xrgb_u32_with_color_into(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
    width: usize,
    height: usize,
    color_space: ColorSpace,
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
    crate::convert_fast::i420_to_xrgb_u32_lut(
        y_plane,
        u_plane,
        v_plane,
        y_stride,
        u_stride,
        v_stride,
        width,
        height,
        color_space,
        out,
    );
}

/// 将解码后的 I420 (YUV420p，支持任意步长 stride) 单遍直接转换为渲染表面所需的 `0x00RRGGBB` 缓冲
/// （兼容接口，默认 BT.601 Studio-Range）。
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
    i420_to_xrgb_u32_with_color_into(
        y_plane,
        u_plane,
        v_plane,
        y_stride,
        u_stride,
        v_stride,
        width,
        height,
        ColorSpace::Bt601Studio,
        out,
    );
}

/// 将解码后的 I420 (YUV420p，支持任意步长 stride) 单遍直接写入紧凑 RGBA8 缓冲（`[R, G, B, 255]`），
/// 彻底消除 `I420 → XRGB u32 → RGBA8` 二次内存遍历与额外 16~33MB/帧 带宽开销。
#[allow(clippy::too_many_arguments)]
pub fn i420_to_rgba8_with_color_into(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
    width: usize,
    height: usize,
    color_space: ColorSpace,
    out: &mut Vec<u8>,
) {
    let byte_len = width.saturating_mul(height).saturating_mul(4);
    if byte_len == 0 {
        out.clear();
        return;
    }
    if out.len() != byte_len {
        out.resize(byte_len, 255);
        if out.capacity() > byte_len.saturating_mul(2) {
            out.shrink_to(byte_len);
        }
    }
    crate::convert_fast::i420_to_rgba8_lut(
        y_plane,
        u_plane,
        v_plane,
        y_stride,
        u_stride,
        v_stride,
        width,
        height,
        color_space,
        out,
    );
}

/// 将 RGBA8 字节流转换为渲染表面所需的 `0x00RRGGBB` u32 帧缓冲。
pub fn rgba8_to_xrgb_u32(rgba: &[u8], out: &mut Vec<u32>) {
    let pixel_count = rgba.len() / 4;
    out.clear();
    out.reserve(pixel_count);
    for px in rgba.as_chunks::<4>().0 {
        let r = px[0] as u32;
        let g = px[1] as u32;
        let b = px[2] as u32;
        out.push((r << 16) | (g << 8) | b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_solid_color(r: u8, g: u8, b: u8, color_space: ColorSpace) -> (i32, i32, i32) {
        let w = 16;
        let h = 16;
        let mut rgba = vec![0u8; w * h * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 255;
        }
        let mut yuv = Vec::new();
        rgba_to_i420_scaled_with_color_into(&rgba, w, h, w, h, color_space, &mut yuv);
        let y_size = w * h;
        let uv_w = w / 2;
        let uv_size = uv_w * (h / 2);
        let mut xrgb = Vec::new();
        i420_to_xrgb_u32_with_color_into(
            &yuv[..y_size],
            &yuv[y_size..y_size + uv_size],
            &yuv[y_size + uv_size..],
            w,
            uv_w,
            uv_w,
            w,
            h,
            color_space,
            &mut xrgb,
        );
        let sample = xrgb[w * 4 + 4];
        (
            ((sample >> 16) & 0xFF) as i32,
            ((sample >> 8) & 0xFF) as i32,
            (sample & 0xFF) as i32,
        )
    }

    #[test]
    fn bt709_full_and_bt601_studio_roundtrip_preserve_neutral_and_saturated_colors() {
        for color_space in [ColorSpace::Bt601Studio, ColorSpace::Bt709Full] {
            for (r, g, b) in [
                (0u8, 0u8, 0u8),
                (255, 255, 255),
                (128, 128, 128),
                (200, 100, 50),
                (40, 180, 220),
                (235, 65, 85),
            ] {
                let (rr, gg, bb) = roundtrip_solid_color(r, g, b, color_space);
                let tol = if color_space == ColorSpace::Bt709Full {
                    3
                } else {
                    4
                };
                assert!(
                    (rr - r as i32).abs() <= tol
                        && (gg - g as i32).abs() <= tol
                        && (bb - b as i32).abs() <= tol,
                    "color_space={color_space:?} src=({r},{g},{b}) got=({rr},{gg},{bb})"
                );
            }
        }
    }

    #[test]
    fn downscale_2x_fast_path_preserves_1px_white_grid_lines() {
        // 构造深色背景上的 1px 奇数坐标白线（最近邻下采样会完全丢失，Area/Box 必须保留可见亮度）
        let src_w = 64;
        let src_h = 64;
        let mut rgba = vec![0u8; src_w * src_h * 4];
        for y in 0..src_h {
            for x in 0..src_w {
                let off = (y * src_w + x) * 4;
                let is_line = x == 15 || y == 21;
                let v = if is_line { 255 } else { 20 };
                rgba[off] = v;
                rgba[off + 1] = v;
                rgba[off + 2] = v;
                rgba[off + 3] = 255;
            }
        }

        let mut yuv_2x = Vec::new();
        rgba_to_i420_scaled_with_color_into(
            &rgba,
            src_w,
            src_h,
            src_w / 2,
            src_h / 2,
            ColorSpace::Bt709Full,
            &mut yuv_2x,
        );
        // 源列 x=15 落入目标列 dx=7，源行 y=21 落入目标行 dy=10，亮度应明显高于背景 20
        let bg_y = yuv_2x[0];
        let vline_y = yuv_2x[4 * 32 + 7];
        let hline_y = yuv_2x[10 * 32 + 4];
        assert!(
            vline_y > bg_y + 80 && hline_y > bg_y + 80,
            "1px lines must survive 2x box downscale: bg={bg_y}, vline={vline_y}, hline={hline_y}"
        );
    }

    #[test]
    fn i420_to_xrgb_roundtrip_recovers_colors_with_padded_strides() {
        let w = 64;
        let h = 48;
        let mut rgba = vec![0u8; w * h * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 200;
            px[1] = 100;
            px[2] = 50;
            px[3] = 255;
        }
        for color_space in [ColorSpace::Bt601Studio, ColorSpace::Bt709Full] {
            let mut yuv = Vec::new();
            rgba_to_i420_scaled_with_color_into(&rgba, w, h, w, h, color_space, &mut yuv);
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
            i420_to_xrgb_u32_with_color_into(
                &y_pad,
                &u_pad,
                &v_pad,
                y_stride,
                uv_stride,
                uv_stride,
                w,
                h,
                color_space,
                &mut xrgb,
            );
            assert_eq!(xrgb.len(), w * h);

            let sample = xrgb[w * 10 + 10];
            let r = ((sample >> 16) & 0xFF) as i32;
            let g = ((sample >> 8) & 0xFF) as i32;
            let b = (sample & 0xFF) as i32;
            assert!((r - 200).abs() <= 4, "color_space={color_space:?} r={r}");
            assert!((g - 100).abs() <= 4, "color_space={color_space:?} g={g}");
            assert!((b - 50).abs() <= 4, "color_space={color_space:?} b={b}");

            let mut rgba_direct = Vec::new();
            i420_to_rgba8_with_color_into(
                &y_pad,
                &u_pad,
                &v_pad,
                y_stride,
                uv_stride,
                uv_stride,
                w,
                h,
                color_space,
                &mut rgba_direct,
            );
            assert_eq!(rgba_direct.len(), w * h * 4);
            let off = (w * 10 + 10) * 4;
            assert_eq!(rgba_direct[off] as i32, r);
            assert_eq!(rgba_direct[off + 1] as i32, g);
            assert_eq!(rgba_direct[off + 2] as i32, b);
            assert_eq!(rgba_direct[off + 3], 255);
        }
    }

    #[test]
    fn scale_lut_cache_produces_identical_i420_across_repeated_frames() {
        let (src_w, src_h, dst_w, dst_h) = (96, 54, 64, 36);
        let mut rgba = vec![0u8; src_w * src_h * 4];
        for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i % 251) as u8;
            px[1] = ((i * 3) % 251) as u8;
            px[2] = ((i * 7) % 251) as u8;
            px[3] = 255;
        }
        let mut lut = ScaleLutCache::default();
        let mut yuv1 = Vec::new();
        let mut yuv2 = Vec::new();
        rgba_to_i420_scaled_with_color_cached_into(
            &rgba,
            src_w,
            src_h,
            dst_w,
            dst_h,
            ColorSpace::Bt709Full,
            &mut lut,
            &mut yuv1,
        );
        rgba_to_i420_scaled_with_color_cached_into(
            &rgba,
            src_w,
            src_h,
            dst_w,
            dst_h,
            ColorSpace::Bt709Full,
            &mut lut,
            &mut yuv2,
        );
        assert_eq!(yuv1, yuv2);
    }

    #[test]
    #[ignore = "run with --release -- --ignored --nocapture"]
    fn bench_1440p_to_1080p_downscale_i420() {
        let (sw, sh, dw, dh) = (2560usize, 1440usize, 1920usize, 1080usize);
        let mut rgba = vec![0u8; sw * sh * 4];
        for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i % 251) as u8;
            px[1] = ((i * 5) % 251) as u8;
            px[2] = ((i * 11) % 251) as u8;
            px[3] = 255;
        }
        let mut lut = ScaleLutCache::default();
        let mut yuv = Vec::new();
        let iters = 20u32;
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            rgba_to_i420_scaled_with_color_cached_into(
                &rgba,
                sw,
                sh,
                dw,
                dh,
                ColorSpace::Bt709Full,
                &mut lut,
                &mut yuv,
            );
        }
        let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        println!("[BENCH downscale 1440p->1080p BT.709] avg={avg_ms:.2}ms");
    }
}
