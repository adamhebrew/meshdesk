//! 紧凑平面 YUV（NV12 / I420 / I444）零拷贝布局、打包、指纹与回退转换工具。
//!
//! 供解码器直接输出原生 YUV 平面至客户端 GPU Fragment Shader 渲染（消除客户端每帧
//! 33.18 MB CPU 转色与 RGBA 上传），并在无 GPU 上下文时提供无缝回退。

use crate::convert::{ColorSpace, i420_to_rgba8_with_color_into};
use crate::convert_fast::{write_rgba_px_lut, yuv_decode_lut};
use crate::nv12::nv12_to_rgba8_with_color_into;

/// 紧凑平面 YUV 像素格式（供 GPU Shader 采样与硬件/软件解码器直出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanarPixelFormat {
    /// 半平面 4:2:0：`Y (W×H)` + 交错 `UV (W×H/2)`（Windows MF / macOS VT 原生输出）。
    Nv12,
    /// 三平面 4:2:0：`Y (W×H)` + `U (W/2×H/2)` + `V (W/2×H/2)`（OpenH264 原生输出）。
    I420,
    /// 三平面 4:4:4：`Y (W×H)` + `U (W×H)` + `V (W×H)`（Phase C 4:4:4 文字锐化预留）。
    I444,
}

/// 紧凑排列（无行尾 padding）的平面 YUV 帧布局描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanarFrameLayout {
    pub format: PlanarPixelFormat,
    pub width: usize,
    pub height: usize,
    pub color_space: ColorSpace,
}

impl PlanarFrameLayout {
    pub const fn y_len(self) -> usize {
        self.width.saturating_mul(self.height)
    }

    pub const fn uv_dims(self) -> (usize, usize) {
        match self.format {
            PlanarPixelFormat::Nv12 | PlanarPixelFormat::I420 => (self.width / 2, self.height / 2),
            PlanarPixelFormat::I444 => (self.width, self.height),
        }
    }

    pub const fn u_len(self) -> usize {
        match self.format {
            PlanarPixelFormat::Nv12 => 0,
            PlanarPixelFormat::I420 => (self.width / 2).saturating_mul(self.height / 2),
            PlanarPixelFormat::I444 => self.width.saturating_mul(self.height),
        }
    }

    pub const fn v_len(self) -> usize {
        self.u_len()
    }

    pub const fn uv_interleaved_len(self) -> usize {
        match self.format {
            PlanarPixelFormat::Nv12 => (self.width / 2)
                .saturating_mul(2)
                .saturating_mul(self.height / 2),
            PlanarPixelFormat::I420 | PlanarPixelFormat::I444 => 0,
        }
    }

    pub const fn total_bytes(self) -> usize {
        match self.format {
            PlanarPixelFormat::Nv12 => self.y_len().saturating_add(self.uv_interleaved_len()),
            PlanarPixelFormat::I420 | PlanarPixelFormat::I444 => self
                .y_len()
                .saturating_add(self.u_len())
                .saturating_add(self.v_len()),
        }
    }

    pub fn is_valid_buffer(self, buf: &[u8]) -> bool {
        self.width >= 2 && self.height >= 2 && buf.len() >= self.total_bytes()
    }

    pub fn y_slice<'a>(self, buf: &'a [u8]) -> &'a [u8] {
        &buf[..self.y_len()]
    }

    pub fn uv_slice<'a>(self, buf: &'a [u8]) -> &'a [u8] {
        let y = self.y_len();
        &buf[y..y + self.uv_interleaved_len()]
    }

    pub fn u_slice<'a>(self, buf: &'a [u8]) -> &'a [u8] {
        let y = self.y_len();
        &buf[y..y + self.u_len()]
    }

    pub fn v_slice<'a>(self, buf: &'a [u8]) -> &'a [u8] {
        let start = self.y_len() + self.u_len();
        &buf[start..start + self.v_len()]
    }
}

/// 将可能带行步长（stride）的 I420 三平面紧密打包写入复用 `out` 缓冲。
#[allow(clippy::too_many_arguments)]
pub fn pack_i420_planes_into(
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
) -> Option<PlanarFrameLayout> {
    if width < 2 || height < 2 {
        return None;
    }
    let uv_w = width / 2;
    let uv_h = height / 2;
    if y_stride < width
        || u_stride < uv_w
        || v_stride < uv_w
        || y_plane.len() < y_stride.saturating_mul(height)
        || u_plane.len() < u_stride.saturating_mul(uv_h)
        || v_plane.len() < v_stride.saturating_mul(uv_h)
    {
        return None;
    }
    let layout = PlanarFrameLayout {
        format: PlanarPixelFormat::I420,
        width,
        height,
        color_space,
    };
    let y_len = layout.y_len();
    let uv_len = layout.u_len();
    let total = layout.total_bytes();
    if out.len() != total {
        out.resize(total, 0);
    }

    if y_stride == width {
        out[..y_len].copy_from_slice(&y_plane[..y_len]);
    } else {
        for r in 0..height {
            out[r * width..(r + 1) * width]
                .copy_from_slice(&y_plane[r * y_stride..r * y_stride + width]);
        }
    }
    let (u_dst, v_dst) = out[y_len..total].split_at_mut(uv_len);
    if u_stride == uv_w {
        u_dst.copy_from_slice(&u_plane[..uv_len]);
    } else {
        for r in 0..uv_h {
            u_dst[r * uv_w..(r + 1) * uv_w]
                .copy_from_slice(&u_plane[r * u_stride..r * u_stride + uv_w]);
        }
    }
    if v_stride == uv_w {
        v_dst.copy_from_slice(&v_plane[..uv_len]);
    } else {
        for r in 0..uv_h {
            v_dst[r * uv_w..(r + 1) * uv_w]
                .copy_from_slice(&v_plane[r * v_stride..r * v_stride + uv_w]);
        }
    }
    Some(layout)
}

/// 将单块连续、可能带行步长 `stride` 的 NV12 缓冲紧密打包写入复用 `out` 缓冲。
pub fn pack_nv12_strided_into(
    nv12: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    color_space: ColorSpace,
    out: &mut Vec<u8>,
) -> Option<PlanarFrameLayout> {
    if width < 2 || height < 2 {
        return None;
    }
    let stride = stride.max(width);
    let uv_h = height / 2;
    let y_bytes = stride.saturating_mul(height);
    let uv_bytes = stride.saturating_mul(uv_h);
    if nv12.len() < y_bytes.saturating_add(uv_bytes) {
        return None;
    }
    pack_nv12_two_planes_into(
        &nv12[..y_bytes],
        stride,
        &nv12[y_bytes..y_bytes + uv_bytes],
        stride,
        width,
        height,
        color_space,
        out,
    )
}

/// 将独立 Y 平面与 UV 交错平面（如 macOS `CVPixelBuffer` `420f`）紧密打包写入复用 `out` 缓冲。
#[allow(clippy::too_many_arguments)]
pub fn pack_nv12_two_planes_into(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
    color_space: ColorSpace,
    out: &mut Vec<u8>,
) -> Option<PlanarFrameLayout> {
    if width < 2 || height < 2 {
        return None;
    }
    let uv_row_bytes = (width / 2) * 2;
    let uv_h = height / 2;
    if y_stride < width
        || uv_stride < uv_row_bytes
        || y_plane.len() < y_stride.saturating_mul(height)
        || uv_plane.len() < uv_stride.saturating_mul(uv_h)
    {
        return None;
    }
    let layout = PlanarFrameLayout {
        format: PlanarPixelFormat::Nv12,
        width,
        height,
        color_space,
    };
    let y_len = layout.y_len();
    let uv_len = layout.uv_interleaved_len();
    let total = layout.total_bytes();
    if out.len() != total {
        out.resize(total, 0);
    }

    if y_stride == width {
        out[..y_len].copy_from_slice(&y_plane[..y_len]);
    } else {
        for r in 0..height {
            out[r * width..(r + 1) * width]
                .copy_from_slice(&y_plane[r * y_stride..r * y_stride + width]);
        }
    }
    let uv_dst = &mut out[y_len..y_len + uv_len];
    if uv_stride == uv_row_bytes {
        uv_dst.copy_from_slice(&uv_plane[..uv_len]);
    } else {
        for r in 0..uv_h {
            uv_dst[r * uv_row_bytes..(r + 1) * uv_row_bytes]
                .copy_from_slice(&uv_plane[r * uv_stride..r * uv_stride + uv_row_bytes]);
        }
    }
    Some(layout)
}

/// O(1) 采样计算紧凑平面 YUV 帧的 64 位 FNV-1a 内容指纹（用于客户端静止帧去重，避免重复上传 GPU）。
pub fn frame_fingerprint_planar(buf: &[u8], layout: PlanarFrameLayout) -> u64 {
    let total = layout.total_bytes();
    if total == 0 || buf.len() < total {
        return 0;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(&mut hash, layout.width as u64);
    mix(&mut hash, layout.height as u64);
    mix(&mut hash, layout.format as u64);
    mix(&mut hash, layout.color_space as u64);

    // 等距采样 256 个 8 字节窗口覆盖 Y + UV 全平面，兼顾极速与局部微变敏感度
    let step = (total / 256).max(8);
    let mut off = 0usize;
    while off + 8 <= total {
        let word = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap_or([0; 8]));
        mix(&mut hash, word);
        off += step;
    }
    if total >= 8 {
        let tail = u64::from_le_bytes(buf[total - 8..total].try_into().unwrap_or([0; 8]));
        mix(&mut hash, tail);
    }
    hash
}

/// 无 GPU Shader 上下文时的平面 YUV → RGBA8 统一回退转换。
pub fn planar_to_rgba8_into(
    buf: &[u8],
    layout: PlanarFrameLayout,
    out_rgba: &mut Vec<u8>,
) -> bool {
    if !layout.is_valid_buffer(buf) {
        return false;
    }
    match layout.format {
        PlanarPixelFormat::Nv12 => nv12_to_rgba8_with_color_into(
            buf,
            layout.width,
            layout.height,
            layout.width,
            layout.color_space,
            out_rgba,
        ),
        PlanarPixelFormat::I420 => {
            let uv_w = layout.width / 2;
            i420_to_rgba8_with_color_into(
                layout.y_slice(buf),
                layout.u_slice(buf),
                layout.v_slice(buf),
                layout.width,
                uv_w,
                uv_w,
                layout.width,
                layout.height,
                layout.color_space,
                out_rgba,
            );
            true
        }
        PlanarPixelFormat::I444 => {
            let pixels = layout.width * layout.height;
            let out_len = pixels * 4;
            if out_rgba.len() != out_len {
                out_rgba.resize(out_len, 0);
            }
            let lut = yuv_decode_lut(layout.color_space);
            let y_s = layout.y_slice(buf);
            let u_s = layout.u_slice(buf);
            let v_s = layout.v_slice(buf);
            for (((&y, &u), &v), dst) in y_s
                .iter()
                .zip(u_s.iter())
                .zip(v_s.iter())
                .zip(out_rgba.as_chunks_mut::<4>().0.iter_mut())
            {
                let ui = u as usize;
                let vi = v as usize;
                write_rgba_px_lut(
                    dst,
                    lut.y_c[y as usize],
                    lut.v_r[vi],
                    lut.u_g[ui] + lut.v_g[vi],
                    lut.u_b[ui],
                );
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planar_layout_sizes_and_strided_pack_roundtrip() {
        let (w, h) = (16usize, 8usize);
        let y_stride = 24usize;
        let uv_stride = 16usize;
        let mut y_src = vec![0u8; y_stride * h];
        let mut u_src = vec![128u8; uv_stride * (h / 2)];
        let mut v_src = vec![128u8; uv_stride * (h / 2)];
        for r in 0..h {
            for c in 0..w {
                y_src[r * y_stride + c] = ((r * 16 + c) & 0xFF) as u8;
            }
        }
        for r in 0..h / 2 {
            for c in 0..w / 2 {
                u_src[r * uv_stride + c] = (80 + r * 8 + c) as u8;
                v_src[r * uv_stride + c] = (180 - r * 8 - c) as u8;
            }
        }

        let mut packed = Vec::new();
        let layout = pack_i420_planes_into(
            &y_src,
            &u_src,
            &v_src,
            y_stride,
            uv_stride,
            uv_stride,
            w,
            h,
            ColorSpace::Bt709Full,
            &mut packed,
        )
        .expect("pack i420");
        assert_eq!(layout.total_bytes(), w * h * 3 / 2);
        assert_eq!(packed.len(), layout.total_bytes());

        let fp1 = frame_fingerprint_planar(&packed, layout);
        assert_ne!(fp1, 0);
        let mut rgba = Vec::new();
        assert!(planar_to_rgba8_into(&packed, layout, &mut rgba));
        assert_eq!(rgba.len(), w * h * 4);
        assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        packed[0] ^= 0x55;
        assert_ne!(frame_fingerprint_planar(&packed, layout), fp1);
    }

    #[test]
    fn nv12_two_planes_pack_and_i444_fallback_produce_opaque_rgba() {
        let (w, h) = (8usize, 4usize);
        let y_stride = 16usize;
        let uv_stride = 16usize;
        let y = vec![200u8; y_stride * h];
        let uv = vec![128u8; uv_stride * (h / 2)];
        let mut packed = Vec::new();
        let layout = pack_nv12_two_planes_into(
            &y,
            y_stride,
            &uv,
            uv_stride,
            w,
            h,
            ColorSpace::Bt709Full,
            &mut packed,
        )
        .expect("pack nv12");
        assert_eq!(layout.total_bytes(), w * h * 3 / 2);
        let mut rgba = Vec::new();
        assert!(planar_to_rgba8_into(&packed, layout, &mut rgba));
        assert_eq!(rgba.len(), w * h * 4);
        assert!(rgba[0] >= 195 && rgba[1] >= 195 && rgba[2] >= 195 && rgba[3] == 255);

        let i444_layout = PlanarFrameLayout {
            format: PlanarPixelFormat::I444,
            width: w,
            height: h,
            color_space: ColorSpace::Bt709Full,
        };
        assert_eq!(i444_layout.total_bytes(), w * h * 3);
        let mut i444_buf = vec![128u8; i444_layout.total_bytes()];
        i444_buf[..w * h].fill(210);
        assert!(planar_to_rgba8_into(&i444_buf, i444_layout, &mut rgba));
        assert!(rgba[0] >= 205 && rgba[3] == 255);
    }
}
