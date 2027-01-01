//! 纯 Rust I420 (YUV420p) ↔ NV12（半平面交错 UV）复用缓冲转换工具。
//!
//! 供 Windows Media Foundation 硬件 H.264 编解码器（原生 `MFVideoFormat_NV12`）与
//! `convert.rs` 的高精 BT.709/BT.601 LUT 管线零分配衔接，全平台参与单元测试。

/// 将紧密排布的 I420 缓冲（`Y + U + V`）转换为紧密排布的 NV12（`Y + UV 交错`），原地复用 `out_nv12`。
pub fn i420_to_nv12_into(i420: &[u8], width: usize, height: usize, out_nv12: &mut Vec<u8>) {
    let y_size = width.saturating_mul(height);
    let uv_size = (width / 2).saturating_mul(height / 2);
    let total = y_size + uv_size * 2;
    if y_size == 0 || i420.len() < total {
        out_nv12.clear();
        return;
    }
    if out_nv12.len() != total {
        out_nv12.resize(total, 0);
    }
    out_nv12[..y_size].copy_from_slice(&i420[..y_size]);
    let u_src = &i420[y_size..y_size + uv_size];
    let v_src = &i420[y_size + uv_size..total];
    let uv_dst = &mut out_nv12[y_size..total];
    for ((&u, &v), dst) in u_src
        .iter()
        .zip(v_src.iter())
        .zip(uv_dst.as_chunks_mut::<2>().0.iter_mut())
    {
        dst[0] = u;
        dst[1] = v;
    }
}

/// 将带任意行步长 `stride` 的 NV12 帧拆分出 Y 平面切片并反交错填充紧凑 `u_out` / `v_out` 复用缓冲。
///
/// 返回 `(y_plane, y_stride, uv_stride)`；若输入缓冲不足返回 `None`。
pub fn nv12_to_i420_planes<'a>(
    nv12: &'a [u8],
    width: usize,
    height: usize,
    stride: usize,
    u_out: &mut Vec<u8>,
    v_out: &mut Vec<u8>,
) -> Option<(&'a [u8], usize, usize)> {
    let stride = stride.max(width);
    let uv_w = width / 2;
    let uv_h = height / 2;
    if width < 2 || height < 2 {
        return None;
    }
    let y_bytes = stride.saturating_mul(height);
    let uv_bytes = stride.saturating_mul(uv_h);
    if nv12.len() < y_bytes.saturating_add(uv_bytes) {
        return None;
    }

    let uv_plane = &nv12[y_bytes..y_bytes + uv_bytes];
    let uv_compact = uv_w * uv_h;
    if u_out.len() != uv_compact {
        u_out.resize(uv_compact, 128);
    }
    if v_out.len() != uv_compact {
        v_out.resize(uv_compact, 128);
    }

    for row in 0..uv_h {
        let srow = &uv_plane[row * stride..row * stride + uv_w * 2];
        let urow = &mut u_out[row * uv_w..(row + 1) * uv_w];
        let vrow = &mut v_out[row * uv_w..(row + 1) * uv_w];
        for ((pair, u), v) in srow
            .as_chunks::<2>()
            .0
            .iter()
            .zip(urow.iter_mut())
            .zip(vrow.iter_mut())
        {
            *u = pair[0];
            *v = pair[1];
        }
    }

    Some((&nv12[..y_bytes], stride, uv_w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i420_nv12_roundtrip_handles_compact_and_padded_strides() {
        let (w, h) = (16usize, 8usize);
        let y_size = w * h;
        let uv_w = w / 2;
        let uv_h = h / 2;
        let uv_size = uv_w * uv_h;
        let mut i420 = vec![0u8; y_size + uv_size * 2];
        for (i, b) in i420[..y_size].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        for i in 0..uv_size {
            i420[y_size + i] = (10 + i) as u8;
            i420[y_size + uv_size + i] = (200 - i) as u8;
        }

        let mut nv12 = Vec::new();
        i420_to_nv12_into(&i420, w, h, &mut nv12);
        assert_eq!(nv12.len(), i420.len());

        // 构造带 16 字节对齐填充步长的 NV12 验证 stride 反交错
        let stride = w + 16;
        let mut padded = vec![0u8; stride * (h + uv_h)];
        for r in 0..h {
            padded[r * stride..r * stride + w].copy_from_slice(&nv12[r * w..(r + 1) * w]);
        }
        for r in 0..uv_h {
            padded[stride * h + r * stride..stride * h + r * stride + w]
                .copy_from_slice(&nv12[y_size + r * w..y_size + (r + 1) * w]);
        }

        let mut u_out = Vec::new();
        let mut v_out = Vec::new();
        let (y_slice, y_stride, uv_stride) =
            nv12_to_i420_planes(&padded, w, h, stride, &mut u_out, &mut v_out).expect("nv12");
        assert_eq!(y_stride, stride);
        assert_eq!(uv_stride, uv_w);
        for r in 0..h {
            assert_eq!(
                &y_slice[r * y_stride..r * y_stride + w],
                &i420[r * w..(r + 1) * w]
            );
        }
        assert_eq!(u_out.as_slice(), &i420[y_size..y_size + uv_size]);
        assert_eq!(v_out.as_slice(), &i420[y_size + uv_size..]);
    }
}
