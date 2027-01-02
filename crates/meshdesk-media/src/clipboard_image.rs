//! 剪贴板 PNG 图像高速编解码、安全分块与 SHA-256 重组器（纯 Rust，零 C 依赖）。
//!
//! - 编码端使用 `png::Compression::Fast`（实测 1080p IDE 截图约 42 KiB / 43 ms，自然图 < 1 MiB / 91 ms）；
//! - 强制单图上限 `MAX_CLIPBOARD_IMAGE_BYTES`（8 MiB）与解码像素上限 64M px，防止内存炸弹；
//! - 按 `CLIPBOARD_IMAGE_CHUNK_BYTES`（192 KiB）切片，远低于控制帧 512 KiB 限额，不阻塞鼠标/键盘热路径。

use std::io::Cursor;

use anyhow::{Context, Result, bail};
use meshdesk_proto::{
    CLIPBOARD_IMAGE_CHUNK_BYTES, ControlMessage, MAX_CLIPBOARD_IMAGE_BYTES, Sha256,
};

/// 剪贴板图像解码最大像素数（64M px，覆盖 8K×8K 以内，拦截 PNG 解压炸弹）。
pub const MAX_CLIPBOARD_IMAGE_PIXELS: usize = 64_000_000;

/// 计算任意字节切片的 SHA-256 摘要。
pub fn hash_bytes(data: &[u8]) -> [u8; 32] {
    let mut sha = Sha256::new();
    sha.update(data);
    sha.finalize()
}

/// 对原始 RGBA 像素与宽高计算内容摘要，用于轮询期零编码成本去重。
pub fn hash_rgba_image(width: usize, height: usize, rgba: &[u8]) -> [u8; 32] {
    let mut sha = Sha256::new();
    sha.update(&(width as u64).to_be_bytes());
    sha.update(&(height as u64).to_be_bytes());
    sha.update(rgba);
    sha.finalize()
}

/// 将系统剪贴板 RGBA 像素高速编码为无损 PNG，并校验体积不超过 `MAX_CLIPBOARD_IMAGE_BYTES`。
pub fn encode_rgba_to_png_fast(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>> {
    let pixels = width
        .checked_mul(height)
        .filter(|&p| p > 0 && p <= MAX_CLIPBOARD_IMAGE_PIXELS)
        .context("clipboard image dimensions out of bounds")?;
    let expected_len = pixels
        .checked_mul(4)
        .context("clipboard image byte length overflow")?;
    if rgba.len() != expected_len {
        bail!(
            "clipboard rgba length mismatch: got {}, expected {}",
            rgba.len(),
            expected_len
        );
    }
    let w32 = u32::try_from(width).context("clipboard image width exceeds u32")?;
    let h32 = u32::try_from(height).context("clipboard image height exceeds u32")?;

    let mut out = Vec::with_capacity((expected_len / 8).min(512 * 1024));
    {
        let mut encoder = png::Encoder::new(&mut out, w32, h32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().context("write png header")?;
        writer.write_image_data(rgba).context("encode png pixels")?;
    }
    if out.is_empty() || out.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        bail!(
            "encoded clipboard PNG exceeds {} bytes limit ({} bytes)",
            MAX_CLIPBOARD_IMAGE_BYTES,
            out.len()
        );
    }
    Ok(out)
}

/// 将收到的 PNG 字节安全解码为 8-bit RGBA 像素缓冲区（拦截超大尺寸与畸形流）。
pub fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(usize, usize, Vec<u8>)> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        bail!("clipboard PNG payload out of bounds: {} bytes", png_bytes.len());
    }
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().context("read clipboard png header")?;
    let info = reader.info();
    let width = info.width as usize;
    let height = info.height as usize;
    let pixels = width
        .checked_mul(height)
        .filter(|&p| p > 0 && p <= MAX_CLIPBOARD_IMAGE_PIXELS)
        .context("clipboard PNG dimensions out of safe bounds")?;

    let buf_size = reader.output_buffer_size();
    let max_raw = pixels
        .checked_mul(4)
        .context("clipboard PNG output size overflow")?;
    if buf_size == 0 || buf_size > max_raw {
        bail!("clipboard PNG output buffer size invalid: {buf_size}");
    }

    let mut raw = vec![0u8; buf_size];
    let out_info = reader.next_frame(&mut raw).context("decode clipboard png frame")?;
    let bytes = &raw[..out_info.buffer_size()];
    let rgba = match out_info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut dst = Vec::with_capacity(max_raw);
            for px in bytes.chunks_exact(3) {
                dst.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            dst
        }
        png::ColorType::Grayscale => {
            let mut dst = Vec::with_capacity(max_raw);
            for &g in bytes {
                dst.extend_from_slice(&[g, g, g, 255]);
            }
            dst
        }
        png::ColorType::GrayscaleAlpha => {
            let mut dst = Vec::with_capacity(max_raw);
            for px in bytes.chunks_exact(2) {
                dst.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            dst
        }
        other => bail!("unsupported decoded PNG color type: {other:?}"),
    };
    if rgba.len() != max_raw {
        bail!("decoded RGBA length mismatch: {} != {}", rgba.len(), max_raw);
    }
    Ok((width, height, rgba))
}

/// 将完整 PNG 切片为 `<= CLIPBOARD_IMAGE_CHUNK_BYTES` 的控制流分块消息。
pub fn split_clipboard_image_chunks(transfer_id: u32, png_bytes: &[u8]) -> Result<Vec<ControlMessage>> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        bail!("clipboard PNG size out of bounds: {} bytes", png_bytes.len());
    }
    let sha256 = hash_bytes(png_bytes);
    let total_bytes = png_bytes.len() as u32;
    let mut msgs = Vec::with_capacity(png_bytes.len().div_ceil(CLIPBOARD_IMAGE_CHUNK_BYTES));
    let mut offset = 0usize;
    for chunk in png_bytes.chunks(CLIPBOARD_IMAGE_CHUNK_BYTES) {
        msgs.push(ControlMessage::ClipboardImageChunk {
            transfer_id,
            total_bytes,
            offset: offset as u32,
            sha256,
            data: chunk.to_vec(),
        });
        offset += chunk.len();
    }
    Ok(msgs)
}

/// 接收端剪贴板图片分块重组器：顺序拼接、越界拦截、终态 SHA-256 校验。
#[derive(Debug, Default)]
pub struct ClipboardImageReassembler {
    active_id: Option<u32>,
    total_bytes: usize,
    expected_sha256: [u8; 32],
    buf: Vec<u8>,
}

impl ClipboardImageReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.active_id = None;
        self.total_bytes = 0;
        self.expected_sha256 = [0u8; 32];
        self.buf.clear();
    }

    /// 喂入一个分块；完整收到且 SHA-256 一致时返回 `Some(png_bytes)`。
    pub fn push_chunk(
        &mut self,
        transfer_id: u32,
        total_bytes: u32,
        offset: u32,
        sha256: [u8; 32],
        data: &[u8],
    ) -> Option<Vec<u8>> {
        let total = total_bytes as usize;
        let off = offset as usize;
        if total == 0
            || total > MAX_CLIPBOARD_IMAGE_BYTES
            || data.is_empty()
            || data.len() > CLIPBOARD_IMAGE_CHUNK_BYTES
        {
            self.reset();
            return None;
        }
        let end = off.checked_add(data.len())?;
        if end > total {
            self.reset();
            return None;
        }

        if self.active_id != Some(transfer_id) {
            if off != 0 {
                return None;
            }
            self.active_id = Some(transfer_id);
            self.total_bytes = total;
            self.expected_sha256 = sha256;
            self.buf.clear();
            self.buf.reserve(total.min(512 * 1024));
        } else if total != self.total_bytes || sha256 != self.expected_sha256 || off != self.buf.len() {
            self.reset();
            return None;
        }

        self.buf.extend_from_slice(data);
        if self.buf.len() == self.total_bytes {
            let expected = self.expected_sha256;
            let completed = std::mem::take(&mut self.buf);
            self.reset();
            if hash_bytes(&completed) == expected {
                return Some(completed);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_encode_decode_roundtrips_exact_rgba_pixels() {
        let (w, h) = (32, 24);
        let mut rgba = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 7) as u8, (y * 9) as u8, 180, 255]);
            }
        }
        let png = encode_rgba_to_png_fast(w, h, &rgba).expect("encode png");
        let (dw, dh, decoded) = decode_png_to_rgba(&png).expect("decode png");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn reassembler_reassembles_multichunk_and_rejects_tampered_sha256() {
        let fake_png: Vec<u8> = (0..(CLIPBOARD_IMAGE_CHUNK_BYTES * 2 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let chunks = split_clipboard_image_chunks(42, &fake_png).expect("split chunks");
        assert_eq!(chunks.len(), 3);

        let mut reasm = ClipboardImageReassembler::new();
        let mut out = None;
        for msg in chunks {
            if let ControlMessage::ClipboardImageChunk {
                transfer_id,
                total_bytes,
                offset,
                sha256,
                data,
            } = msg
            {
                out = reasm.push_chunk(transfer_id, total_bytes, offset, sha256, &data);
            }
        }
        assert_eq!(out.as_deref(), Some(fake_png.as_slice()));

        // Tampered hash must be rejected
        let bad = reasm.push_chunk(7, 4, 0, [0xAA; 32], b"test");
        assert!(bad.is_none());
        // Oversize total_bytes must be rejected
        let over = reasm.push_chunk(8, (MAX_CLIPBOARD_IMAGE_BYTES + 1) as u32, 0, [0u8; 32], b"a");
        assert!(over.is_none());
    }
}
