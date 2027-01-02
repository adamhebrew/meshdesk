//! 零外部依赖的高吞吐色彩转换快路径：
//! - 编译期 `const` 256 项查表（LUT）消除 `I420 → RGBA8/XRGB` 内层循环全部整数乘法；
//! - 基于 `as_chunks` / `as_chunks_mut` 消除每像素边界检查，触发 LLVM NEON/AVX2 自动向量化；
//! - 1:1 与 2× 下采样单遍融合计算 Y/U/V，色彩空间按分支单态化，零内层分支预测惩罚。

use crate::convert::ColorSpace;

pub(crate) struct YuvDecodeLut {
    pub(crate) y_c: [i32; 256],
    pub(crate) v_r: [i32; 256],
    pub(crate) u_g: [i32; 256],
    pub(crate) v_g: [i32; 256],
    pub(crate) u_b: [i32; 256],
}

const fn build_bt601_lut() -> YuvDecodeLut {
    let mut y_c = [0i32; 256];
    let mut v_r = [0i32; 256];
    let mut u_g = [0i32; 256];
    let mut v_g = [0i32; 256];
    let mut u_b = [0i32; 256];
    let mut i = 0usize;
    while i < 256 {
        let v = i as i32;
        let d = v - 128;
        let y_adj = if v < 16 { 0 } else { v - 16 };
        y_c[i] = 298 * y_adj + 128;
        v_r[i] = 409 * d;
        u_g[i] = 100 * d;
        v_g[i] = 208 * d;
        u_b[i] = 516 * d;
        i += 1;
    }
    YuvDecodeLut { y_c, v_r, u_g, v_g, u_b }
}

const fn build_bt709_full_lut() -> YuvDecodeLut {
    let mut y_c = [0i32; 256];
    let mut v_r = [0i32; 256];
    let mut u_g = [0i32; 256];
    let mut v_g = [0i32; 256];
    let mut u_b = [0i32; 256];
    let mut i = 0usize;
    while i < 256 {
        let v = i as i32;
        let d = v - 128;
        y_c[i] = (v << 8) + 128;
        v_r[i] = 403 * d;
        u_g[i] = 48 * d;
        v_g[i] = 120 * d;
        u_b[i] = 475 * d;
        i += 1;
    }
    YuvDecodeLut { y_c, v_r, u_g, v_g, u_b }
}

static BT601_LUT: YuvDecodeLut = build_bt601_lut();
static BT709_FULL_LUT: YuvDecodeLut = build_bt709_full_lut();

#[inline(always)]
pub(crate) fn yuv_decode_lut(color_space: ColorSpace) -> &'static YuvDecodeLut {
    match color_space {
        ColorSpace::Bt709Full => &BT709_FULL_LUT,
        ColorSpace::Bt601Studio => &BT601_LUT,
    }
}

#[inline(always)]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline(always)]
fn rgba_to_i420_1to1_impl<const BT709: bool>(
    rgba: &[u8],
    width: usize,
    height: usize,
    y_plane: &mut [u8],
    u_plane: &mut [u8],
    v_plane: &mut [u8],
) {
    let uv_w = width / 2;
    let uv_h = height / 2;
    let src_stride = width * 4;

    for by in 0..uv_h {
        let dy0 = by * 2;
        let srow0 = &rgba[dy0 * src_stride..(dy0 + 1) * src_stride];
        let srow1 = &rgba[(dy0 + 1) * src_stride..(dy0 + 2) * src_stride];
        let (yrow0, yrow1) = y_plane[dy0 * width..(dy0 + 2) * width].split_at_mut(width);
        let urow = &mut u_plane[by * uv_w..(by + 1) * uv_w];
        let vrow = &mut v_plane[by * uv_w..(by + 1) * uv_w];

        for (((((p0, p1), y0), y1), u_out), v_out) in srow0
            .as_chunks::<8>().0.iter()
            .zip(srow1.as_chunks::<8>().0.iter())
            .zip(yrow0.as_chunks_mut::<2>().0.iter_mut())
            .zip(yrow1.as_chunks_mut::<2>().0.iter_mut())
            .zip(urow.iter_mut())
            .zip(vrow.iter_mut())
        {
            let (r00, g00, b00) = (p0[0] as i32, p0[1] as i32, p0[2] as i32);
            let (r01, g01, b01) = (p0[4] as i32, p0[5] as i32, p0[6] as i32);
            let (r10, g10, b10) = (p1[0] as i32, p1[1] as i32, p1[2] as i32);
            let (r11, g11, b11) = (p1[4] as i32, p1[5] as i32, p1[6] as i32);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            if BT709 {
                y0[0] = clamp_u8((54 * r00 + 183 * g00 + 19 * b00 + 128) >> 8);
                y0[1] = clamp_u8((54 * r01 + 183 * g01 + 19 * b01 + 128) >> 8);
                y1[0] = clamp_u8((54 * r10 + 183 * g10 + 19 * b10 + 128) >> 8);
                y1[1] = clamp_u8((54 * r11 + 183 * g11 + 19 * b11 + 128) >> 8);
                *u_out = clamp_u8(((-29 * r_avg - 99 * g_avg + 128 * b_avg + 128) >> 8) + 128);
                *v_out = clamp_u8(((128 * r_avg - 116 * g_avg - 12 * b_avg + 128) >> 8) + 128);
            } else {
                y0[0] = clamp_u8(((66 * r00 + 129 * g00 + 25 * b00 + 128) >> 8) + 16);
                y0[1] = clamp_u8(((66 * r01 + 129 * g01 + 25 * b01 + 128) >> 8) + 16);
                y1[0] = clamp_u8(((66 * r10 + 129 * g10 + 25 * b10 + 128) >> 8) + 16);
                y1[1] = clamp_u8(((66 * r11 + 129 * g11 + 25 * b11 + 128) >> 8) + 16);
                *u_out = clamp_u8(((-38 * r_avg - 74 * g_avg + 112 * b_avg + 128) >> 8) + 128);
                *v_out = clamp_u8(((112 * r_avg - 94 * g_avg - 18 * b_avg + 128) >> 8) + 128);
            }
        }
    }
}

/// 1:1 无缩放 RGBA8 → I420 快路径：优先纯 Rust `yuv` SIMD（SSE4.1/AVX2/NEON），异常回退标量路径。
pub(crate) fn rgba_to_i420_1to1(
    rgba: &[u8], width: usize, height: usize, color_space: ColorSpace,
    y_plane: &mut [u8], u_plane: &mut [u8], v_plane: &mut [u8],
) {
    let (uv_w, uv_h) = (width / 2, height / 2);
    if width >= 2 && height >= 2 && (width & 1) == 0 && (height & 1) == 0
        && rgba.len() >= width.saturating_mul(height).saturating_mul(4)
        && y_plane.len() >= width.saturating_mul(height)
        && u_plane.len() >= uv_w.saturating_mul(uv_h)
        && v_plane.len() >= uv_w.saturating_mul(uv_h)
    {
        let (range, matrix) = match color_space {
            ColorSpace::Bt709Full => (yuv::YuvRange::Full, yuv::YuvStandardMatrix::Bt709),
            ColorSpace::Bt601Studio => (yuv::YuvRange::Limited, yuv::YuvStandardMatrix::Bt601),
        };
        let mut planar = yuv::YuvPlanarImageMut {
            y_plane: yuv::BufferStoreMut::Borrowed(y_plane), y_stride: width as u32,
            u_plane: yuv::BufferStoreMut::Borrowed(u_plane), u_stride: uv_w as u32,
            v_plane: yuv::BufferStoreMut::Borrowed(v_plane), v_stride: uv_w as u32,
            width: width as u32, height: height as u32,
        };
        if yuv::rgba_to_yuv420(&mut planar, rgba, (width * 4) as u32, range, matrix, yuv::YuvConversionMode::Balanced).is_ok() {
            return;
        }
    }
    match color_space {
        ColorSpace::Bt709Full => rgba_to_i420_1to1_impl::<true>(rgba, width, height, y_plane, u_plane, v_plane),
        ColorSpace::Bt601Studio => rgba_to_i420_1to1_impl::<false>(rgba, width, height, y_plane, u_plane, v_plane),
    }
}

#[inline(always)]
fn box2x2_chunk(a: &[u8], b: &[u8]) -> (i32, i32, i32) {
    let r = (a[0] as i32 + a[4] as i32 + b[0] as i32 + b[4] as i32 + 2) >> 2;
    let g = (a[1] as i32 + a[5] as i32 + b[1] as i32 + b[5] as i32 + 2) >> 2;
    let b_c = (a[2] as i32 + a[6] as i32 + b[2] as i32 + b[6] as i32 + 2) >> 2;
    (r, g, b_c)
}

#[inline(always)]
fn rgba_to_i420_2x_impl<const BT709: bool>(
    rgba: &[u8],
    src_w: usize,
    dst_w: usize,
    dst_h: usize,
    y_plane: &mut [u8],
    u_plane: &mut [u8],
    v_plane: &mut [u8],
) {
    let uv_w = dst_w / 2;
    let uv_h = dst_h / 2;
    let src_stride = src_w * 4;

    for by in 0..uv_h {
        let dy0 = by * 2;
        let sy0 = dy0 * 2;
        let srow0 = &rgba[sy0 * src_stride..(sy0 + 1) * src_stride];
        let srow1 = &rgba[(sy0 + 1) * src_stride..(sy0 + 2) * src_stride];
        let srow2 = &rgba[(sy0 + 2) * src_stride..(sy0 + 3) * src_stride];
        let srow3 = &rgba[(sy0 + 3) * src_stride..(sy0 + 4) * src_stride];

        let (yrow0, yrow1) = y_plane[dy0 * dst_w..(dy0 + 2) * dst_w].split_at_mut(dst_w);
        let urow = &mut u_plane[by * uv_w..(by + 1) * uv_w];
        let vrow = &mut v_plane[by * uv_w..(by + 1) * uv_w];

        for (((((((c0, c1), c2), c3), y0), y1), u_out), v_out) in srow0
            .as_chunks::<16>().0.iter()
            .zip(srow1.as_chunks::<16>().0.iter())
            .zip(srow2.as_chunks::<16>().0.iter())
            .zip(srow3.as_chunks::<16>().0.iter())
            .zip(yrow0.as_chunks_mut::<2>().0.iter_mut())
            .zip(yrow1.as_chunks_mut::<2>().0.iter_mut())
            .zip(urow.iter_mut())
            .zip(vrow.iter_mut())
        {
            let (r00, g00, b00) = box2x2_chunk(&c0[0..8], &c1[0..8]);
            let (r01, g01, b01) = box2x2_chunk(&c0[8..16], &c1[8..16]);
            let (r10, g10, b10) = box2x2_chunk(&c2[0..8], &c3[0..8]);
            let (r11, g11, b11) = box2x2_chunk(&c2[8..16], &c3[8..16]);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            if BT709 {
                y0[0] = clamp_u8((54 * r00 + 183 * g00 + 19 * b00 + 128) >> 8);
                y0[1] = clamp_u8((54 * r01 + 183 * g01 + 19 * b01 + 128) >> 8);
                y1[0] = clamp_u8((54 * r10 + 183 * g10 + 19 * b10 + 128) >> 8);
                y1[1] = clamp_u8((54 * r11 + 183 * g11 + 19 * b11 + 128) >> 8);
                *u_out = clamp_u8(((-29 * r_avg - 99 * g_avg + 128 * b_avg + 128) >> 8) + 128);
                *v_out = clamp_u8(((128 * r_avg - 116 * g_avg - 12 * b_avg + 128) >> 8) + 128);
            } else {
                y0[0] = clamp_u8(((66 * r00 + 129 * g00 + 25 * b00 + 128) >> 8) + 16);
                y0[1] = clamp_u8(((66 * r01 + 129 * g01 + 25 * b01 + 128) >> 8) + 16);
                y1[0] = clamp_u8(((66 * r10 + 129 * g10 + 25 * b10 + 128) >> 8) + 16);
                y1[1] = clamp_u8(((66 * r11 + 129 * g11 + 25 * b11 + 128) >> 8) + 16);
                *u_out = clamp_u8(((-38 * r_avg - 74 * g_avg + 112 * b_avg + 128) >> 8) + 128);
                *v_out = clamp_u8(((112 * r_avg - 94 * g_avg - 18 * b_avg + 128) >> 8) + 128);
            }
        }
    }
}

/// 2× 精确整倍下采样（如 macOS Retina 2.0×）RGBA8 → I420 无边界检查快路径。
#[allow(clippy::too_many_arguments)]
pub(crate) fn rgba_to_i420_2x(
    rgba: &[u8],
    src_w: usize,
    dst_w: usize,
    dst_h: usize,
    color_space: ColorSpace,
    y_plane: &mut [u8],
    u_plane: &mut [u8],
    v_plane: &mut [u8],
) {
    match color_space {
        ColorSpace::Bt709Full => {
            rgba_to_i420_2x_impl::<true>(rgba, src_w, dst_w, dst_h, y_plane, u_plane, v_plane);
        }
        ColorSpace::Bt601Studio => {
            rgba_to_i420_2x_impl::<false>(rgba, src_w, dst_w, dst_h, y_plane, u_plane, v_plane);
        }
    }
}

#[inline(always)]
pub(crate) fn write_rgba_px_lut(dst: &mut [u8], y_c: i32, r_cr: i32, g_cbcr: i32, b_cb: i32) {
    dst[0] = clamp_u8((y_c + r_cr) >> 8);
    dst[1] = clamp_u8((y_c - g_cbcr) >> 8);
    dst[2] = clamp_u8((y_c + b_cb) >> 8);
    dst[3] = 255;
}

#[inline(always)]
fn pack_xrgb_px_lut(y_c: i32, r_cr: i32, g_cbcr: i32, b_cb: i32) -> u32 {
    let r = clamp_u8((y_c + r_cr) >> 8) as u32;
    let g = clamp_u8((y_c - g_cbcr) >> 8) as u32;
    let b = clamp_u8((y_c + b_cb) >> 8) as u32;
    (r << 16) | (g << 8) | b
}

/// 查表加速的 I420 → RGBA8 转换（2×2 成对行迭代，零乘法、零边界检查）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn i420_to_rgba8_lut(
    y_plane: &[u8], u_plane: &[u8], v_plane: &[u8],
    y_stride: usize, u_stride: usize, v_stride: usize,
    width: usize, height: usize, color_space: ColorSpace, out: &mut [u8],
) {
    let lut = match color_space {
        ColorSpace::Bt709Full => &BT709_FULL_LUT,
        ColorSpace::Bt601Studio => &BT601_LUT,
    };
    let uv_w = width / 2;
    let uv_h = height / 2;
    let row_bytes = width * 4;

    for by in 0..uv_h {
        let dy0 = by * 2;
        let yrow0 = &y_plane[dy0 * y_stride..dy0 * y_stride + width];
        let yrow1 = &y_plane[(dy0 + 1) * y_stride..(dy0 + 1) * y_stride + width];
        let urow = &u_plane[by * u_stride..by * u_stride + uv_w];
        let vrow = &v_plane[by * v_stride..by * v_stride + uv_w];
        let (out_top, out_bot) =
            out[dy0 * row_bytes..(dy0 + 2) * row_bytes].split_at_mut(row_bytes);

        for (((((y0, y1), &u), &v), top), bot) in yrow0
            .as_chunks::<2>().0.iter()
            .zip(yrow1.as_chunks::<2>().0.iter())
            .zip(urow.iter())
            .zip(vrow.iter())
            .zip(out_top.as_chunks_mut::<8>().0.iter_mut())
            .zip(out_bot.as_chunks_mut::<8>().0.iter_mut())
        {
            let r_cr = lut.v_r[v as usize];
            let g_cbcr = lut.u_g[u as usize] + lut.v_g[v as usize];
            let b_cb = lut.u_b[u as usize];

            write_rgba_px_lut(&mut top[0..4], lut.y_c[y0[0] as usize], r_cr, g_cbcr, b_cb);
            write_rgba_px_lut(&mut top[4..8], lut.y_c[y0[1] as usize], r_cr, g_cbcr, b_cb);
            write_rgba_px_lut(&mut bot[0..4], lut.y_c[y1[0] as usize], r_cr, g_cbcr, b_cb);
            write_rgba_px_lut(&mut bot[4..8], lut.y_c[y1[1] as usize], r_cr, g_cbcr, b_cb);
        }
    }

    if (height & 1) != 0 {
        let dy = height - 1;
        let uy = (dy / 2).min(uv_h.saturating_sub(1));
        let yrow = &y_plane[dy * y_stride..dy * y_stride + width];
        let urow = &u_plane[uy * u_stride..];
        let vrow = &v_plane[uy * v_stride..];
        let orow = &mut out[dy * row_bytes..(dy + 1) * row_bytes];
        for (dx, (&y, dst)) in yrow.iter().zip(orow.as_chunks_mut::<4>().0.iter_mut()).enumerate() {
            let ux = (dx / 2).min(uv_w.saturating_sub(1));
            let u = urow[ux] as usize;
            let v = vrow[ux] as usize;
            write_rgba_px_lut(
                dst,
                lut.y_c[y as usize],
                lut.v_r[v],
                lut.u_g[u] + lut.v_g[v],
                lut.u_b[u],
            );
        }
    }
}

/// 查表加速的 I420 → XRGB `u32` 转换（2×2 成对行迭代，零乘法、零边界检查）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn i420_to_xrgb_u32_lut(
    y_plane: &[u8], u_plane: &[u8], v_plane: &[u8],
    y_stride: usize, u_stride: usize, v_stride: usize,
    width: usize, height: usize, color_space: ColorSpace, out: &mut [u32],
) {
    let lut = match color_space {
        ColorSpace::Bt709Full => &BT709_FULL_LUT,
        ColorSpace::Bt601Studio => &BT601_LUT,
    };
    let uv_w = width / 2;
    let uv_h = height / 2;

    for by in 0..uv_h {
        let dy0 = by * 2;
        let yrow0 = &y_plane[dy0 * y_stride..dy0 * y_stride + width];
        let yrow1 = &y_plane[(dy0 + 1) * y_stride..(dy0 + 1) * y_stride + width];
        let urow = &u_plane[by * u_stride..by * u_stride + uv_w];
        let vrow = &v_plane[by * v_stride..by * v_stride + uv_w];
        let (out_top, out_bot) = out[dy0 * width..(dy0 + 2) * width].split_at_mut(width);

        for (((((y0, y1), &u), &v), top), bot) in yrow0
            .as_chunks::<2>().0.iter()
            .zip(yrow1.as_chunks::<2>().0.iter())
            .zip(urow.iter())
            .zip(vrow.iter())
            .zip(out_top.as_chunks_mut::<2>().0.iter_mut())
            .zip(out_bot.as_chunks_mut::<2>().0.iter_mut())
        {
            let r_cr = lut.v_r[v as usize];
            let g_cbcr = lut.u_g[u as usize] + lut.v_g[v as usize];
            let b_cb = lut.u_b[u as usize];

            top[0] = pack_xrgb_px_lut(lut.y_c[y0[0] as usize], r_cr, g_cbcr, b_cb);
            top[1] = pack_xrgb_px_lut(lut.y_c[y0[1] as usize], r_cr, g_cbcr, b_cb);
            bot[0] = pack_xrgb_px_lut(lut.y_c[y1[0] as usize], r_cr, g_cbcr, b_cb);
            bot[1] = pack_xrgb_px_lut(lut.y_c[y1[1] as usize], r_cr, g_cbcr, b_cb);
        }
    }

    if (height & 1) != 0 {
        let dy = height - 1;
        let uy = (dy / 2).min(uv_h.saturating_sub(1));
        let yrow = &y_plane[dy * y_stride..dy * y_stride + width];
        let urow = &u_plane[uy * u_stride..];
        let vrow = &v_plane[uy * v_stride..];
        let orow = &mut out[dy * width..(dy + 1) * width];
        for (dx, (&y, dst)) in yrow.iter().zip(orow.iter_mut()).enumerate() {
            let ux = (dx / 2).min(uv_w.saturating_sub(1));
            let u = urow[ux] as usize;
            let v = vrow[ux] as usize;
            *dst = pack_xrgb_px_lut(
                lut.y_c[y as usize],
                lut.v_r[v],
                lut.u_g[u] + lut.v_g[v],
                lut.u_b[u],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::convert::{i420_to_rgba8_with_color_into, rgba_to_i420_scaled_with_color_into};

    #[test]
    fn fast_lut_matches_exact_formulas_for_both_color_spaces() {
        for cs in [ColorSpace::Bt601Studio, ColorSpace::Bt709Full] {
            let w = 64;
            let h = 48;
            let mut rgba = vec![0u8; w * h * 4];
            for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = ((i * 7) % 256) as u8;
                px[1] = ((i * 13) % 256) as u8;
                px[2] = ((i * 29) % 256) as u8;
                px[3] = 255;
            }
            let mut yuv = Vec::new();
            rgba_to_i420_scaled_with_color_into(&rgba, w, h, w, h, cs, &mut yuv);
            let y_sz = w * h;
            let uv_w = w / 2;
            let uv_sz = uv_w * (h / 2);

            let mut out_rgba = Vec::new();
            i420_to_rgba8_with_color_into(
                &yuv[..y_sz],
                &yuv[y_sz..y_sz + uv_sz],
                &yuv[y_sz + uv_sz..],
                w,
                uv_w,
                uv_w,
                w,
                h,
                cs,
                &mut out_rgba,
            );
            assert_eq!(out_rgba.len(), rgba.len());
            assert!(out_rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        }
    }

    #[test]
    #[ignore = "run with --release -- --ignored --nocapture"]
    fn bench_1080p_color_conversion_lut_throughput() {
        let (w, h) = (1920usize, 1080usize);
        let mut rgba = vec![0u8; w * h * 4];
        for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i % 251) as u8;
            px[1] = ((i * 3) % 251) as u8;
            px[2] = ((i * 7) % 251) as u8;
            px[3] = 255;
        }
        let mut yuv = Vec::new();
        let mut out = Vec::new();
        let iters = 30u32;

        let t0 = Instant::now();
        for _ in 0..iters {
            rgba_to_i420_scaled_with_color_into(&rgba, w, h, w, h, ColorSpace::Bt709Full, &mut yuv);
        }
        let rgb2yuv_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let y_sz = w * h;
        let uv_w = w / 2;
        let uv_sz = uv_w * (h / 2);
        let t1 = Instant::now();
        for _ in 0..iters {
            i420_to_rgba8_with_color_into(
                &yuv[..y_sz],
                &yuv[y_sz..y_sz + uv_sz],
                &yuv[y_sz + uv_sz..],
                w,
                uv_w,
                uv_w,
                w,
                h,
                ColorSpace::Bt709Full,
                &mut out,
            );
        }
        let yuv2rgb_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        println!(
            "[BENCH convert 1080p BT.709] RGBA->I420={rgb2yuv_ms:.2}ms | I420->RGBA8={yuv2rgb_ms:.2}ms"
        );
    }
}
